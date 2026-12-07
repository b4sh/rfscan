//! Demodulation in the Locked state: a DSP thread that receives the window IQ samples
//! from the scanner, extracts the channel and feeds the audio output.
//!
//! Chain: DC removal (long-term, not reset on retune) -> NCO (channel to baseband, without
//! retuning the tuner: the channel lies in the window away from DC) -> multi-stage decimation to
//! about 48 kHz -> channel filter `bw` -> FM/AM demodulator -> resampling to 48 kHz -> audio
//! chain (`audio_dsp`) -> fade-out delay line -> resampling to the sound card rate -> audio
//! buffer.
//!
//! `digi` mode: the same channelizer, then the raw FM discriminator (no
//! de-emphasis) -> resampling to 48 kHz -> s16 to the TCP sender thread (`digi_tcp`). No
//! `audio_dsp` (band-pass filter, AGC, limiter) and no fade; local audio is silent.
//!
//! The scanner and the DSP thread exchange samples through a lock-free ring buffer, and the
//! Start/Stop messages carry a position in the sample stream, so the DSP thread knows exactly
//! at which sample an activity starts and ends. The scanner never waits for the DSP thread.
//! The DSP thread also measures the channel power of every scanner block (`ChannelLevel`), so
//! the scanner does not compute a spectrum of every block while it listens.
//!
//! The channelizer works on blocks: the DC removal and the NCO over a block, then each
//! decimation stage computes only its output samples, several at once, as dot products the
//! compiler vectorizes.

pub mod am;
pub mod fm;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use num_complex::Complex;

use crate::audio_dsp::{AUDIO_RATE, AudioDsp, AudioDspConfig, FADE_S};
use crate::digi_tcp::{DIGI_RATE, to_s16};
use crate::plan::Modulation;
use am::AmDemod;
use fm::FmDemod;

/// Target rate after decimation: the nearest integer divisor not lower than 48 kHz.
const MIN_CHANNEL_RATE: f64 = AUDIO_RATE;
/// Long-term DC removal: `dc += α·(x - dc)`.
const DC_ALPHA: f32 = 1e-4;
/// Channel filter transition width as a fraction of `bw`.
const CHANNEL_TRANSITION: f64 = 0.25;
/// Blackman window: transition width ≈ 5.5 / N (normalized to the input rate).
const BLACKMAN_WIDTH: f64 = 5.5;
const MAX_TAPS: usize = 2047;
/// Report to the scanner every this many seconds of audio.
const REPORT_EVERY_S: f64 = 0.5;
/// Input samples the channelizer processes at once (also the length of the NCO table).
const BLOCK: usize = 1024;
/// Independent partial sums in a FIR dot product (re and im interleaved): enough for the
/// compiler to fill several SIMD registers (NEON, SSE/AVX).
const LANES: usize = 16;
/// Decimator outputs computed together (see `dot_many`).
const OUTPUTS: usize = 4;
/// With nothing to demodulate the DSP thread waits this long for a message at a time (only to
/// discard samples left without an activity).
const IDLE_WAIT: Duration = Duration::from_millis(100);

/// FIR low-pass filter (Blackman window), `cutoff` as a fraction of the input rate.
fn lowpass(cutoff: f64, transition: f64) -> Vec<f32> {
    let n = ((BLACKMAN_WIDTH / transition).ceil() as usize).clamp(3, MAX_TAPS) | 1;
    let m = (n - 1) as f64;
    let taps: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 - m / 2.0;
            let sinc = if t == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * std::f64::consts::PI * cutoff * t).sin() / (std::f64::consts::PI * t)
            };
            let x = 2.0 * std::f64::consts::PI * i as f64 / m;
            let w = 0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = taps.iter().sum();
    taps.iter().map(|&t| (t / sum) as f32).collect()
}

/// FIR decimator (factor 1 = filter only) over blocks of samples stored as interleaved re, im
/// pairs. The history and the new block are one linear buffer, so every output is a dot
/// product over a contiguous slice, and only the outputs kept by the decimation are computed.
/// No allocation after `new`.
struct Decimator {
    /// The taps in reverse order, each twice (for re and im), padded with zeros to a multiple of
    /// `LANES`.
    taps: Vec<f32>,
    /// Filter length (taps).
    len: usize,
    factor: usize,
    /// Input samples since the last output.
    phase: usize,
    /// `len - 1` history samples, then the new block, then room for the padded taps.
    buf: Vec<f32>,
}

impl Decimator {
    fn new(taps: &[f32], factor: usize) -> Self {
        let len = taps.len();
        let padded = (2 * len).div_ceil(LANES) * LANES;
        let mut rev = vec![0.0; padded];
        for (i, &t) in taps.iter().rev().enumerate() {
            rev[2 * i] = t;
            rev[2 * i + 1] = t;
        }
        Decimator {
            taps: rev,
            len,
            factor,
            phase: 0,
            buf: vec![0.0; 2 * (len - 1 + BLOCK) + padded],
        }
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.phase = 0;
    }

    /// Group delay in input samples.
    fn delay(&self) -> f64 {
        (self.len - 1) as f64 / 2.0
    }

    /// Filters `input` (interleaved, at most `BLOCK` samples) and writes the outputs to `out`
    /// (interleaved). Returns the number of output samples.
    fn process(&mut self, input: &[f32], out: &mut [f32]) -> usize {
        let hist = 2 * (self.len - 1);
        let n = input.len() / 2;
        self.buf[hist..hist + input.len()].copy_from_slice(input);
        let mut produced = 0;
        // The new sample that completes the next output, then every `factor`-th one. The window
        // of new sample `j` starts at sample `j` of the buffer (history included).
        let mut j = self.factor - 1 - self.phase;
        while j + (OUTPUTS - 1) * self.factor < n {
            let sums = dot_many(&self.taps, &self.buf[2 * j..], 2 * self.factor);
            for (re, im) in sums {
                out[2 * produced] = re;
                out[2 * produced + 1] = im;
                produced += 1;
            }
            j += OUTPUTS * self.factor;
        }
        while j < n {
            let (re, im) = dot(&self.taps, &self.buf[2 * j..2 * j + self.taps.len()]);
            out[2 * produced] = re;
            out[2 * produced + 1] = im;
            produced += 1;
            j += self.factor;
        }
        self.phase = (self.phase + n) % self.factor;
        self.buf.copy_within(input.len()..input.len() + hist, 0);
        produced
    }
}

/// Dot product of the interleaved taps and samples (equal lengths, a multiple of `LANES`):
/// independent partial sums, so the compiler vectorizes it. Returns (re, im).
fn dot(taps: &[f32], x: &[f32]) -> (f32, f32) {
    let mut acc = [0.0f32; LANES];
    let (t, _) = taps.as_chunks::<LANES>();
    let (s, _) = x.as_chunks::<LANES>();
    for (t, s) in t.iter().zip(s) {
        for i in 0..LANES {
            acc[i] = mac(acc[i], t[i], s[i]);
        }
    }
    reduce(&acc)
}

/// `OUTPUTS` dot products of the taps with windows `stride` floats apart, the first at the
/// start of `x`: independent sums, so the pipeline is not waiting for one chain of additions.
fn dot_many(taps: &[f32], x: &[f32], stride: usize) -> [(f32, f32); OUTPUTS] {
    let n = taps.len();
    let window = |k: usize| x.get(k * stride..k * stride + n).unwrap_or(&[]);
    let (t, _) = taps.as_chunks::<LANES>();
    let (x0, _) = window(0).as_chunks::<LANES>();
    let (x1, _) = window(1).as_chunks::<LANES>();
    let (x2, _) = window(2).as_chunks::<LANES>();
    let (x3, _) = window(3).as_chunks::<LANES>();
    // Separate locals (not an array indexed by the output), so they stay in registers.
    let (mut a0, mut a1, mut a2, mut a3) =
        ([0.0f32; LANES], [0.0; LANES], [0.0; LANES], [0.0; LANES]);
    for ((((t, s0), s1), s2), s3) in t.iter().zip(x0).zip(x1).zip(x2).zip(x3) {
        for i in 0..LANES {
            a0[i] = mac(a0[i], t[i], s0[i]);
            a1[i] = mac(a1[i], t[i], s1[i]);
            a2[i] = mac(a2[i], t[i], s2[i]);
            a3[i] = mac(a3[i], t[i], s3[i]);
        }
    }
    [reduce(&a0), reduce(&a1), reduce(&a2), reduce(&a3)]
}

/// The partial sums of a dot product summed as a tree of vector additions; re and im are in
/// the even and odd lanes.
fn reduce(acc: &[f32; LANES]) -> (f32, f32) {
    let mut v = *acc;
    let mut width = LANES;
    while width > 2 {
        width /= 2;
        for i in 0..width {
            v[i] += v[i + width];
        }
    }
    (v[0], v[1])
}

/// `acc + t·s`, as one fused instruction where the processor has it (always on 64-bit ARM,
/// on x86 only when the build enables FMA; there `mul_add` without it is a slow library call).
#[inline(always)]
fn mac(acc: f32, t: f32, s: f32) -> f32 {
    #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
    {
        t.mul_add(s, acc)
    }
    #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
    {
        acc + t * s
    }
}
/// Prime factorization (ascending): successive decimation stages.
fn factors(mut d: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut p = 2;
    while d > 1 {
        while d.is_multiple_of(p) {
            out.push(p);
            d /= p;
        }
        p += 1;
    }
    out
}

/// Channel extraction: NCO, multi-stage decimation and channel filter, in blocks of `BLOCK`
/// input samples. Also measures the channel power for the scanner (see `take_level`).
struct Channelizer {
    dc: Complex<f32>,
    /// NCO phasor at the start of the next block and its step per sample.
    nco: Complex<f64>,
    step: Complex<f64>,
    /// `step^k` for `k < BLOCK` (the phase inside a block) and `step^BLOCK`.
    table: Vec<Complex<f32>>,
    step_block: Complex<f64>,
    stages: Vec<Decimator>,
    channel: Decimator,
    /// Measurement filter when the measured width differs from the channel filter width
    /// (`None`: the channel filter output is measured).
    meas: Option<Decimator>,
    /// Whether the channel power is measured at all (the measured width fits the chain).
    measures: bool,
    rate: f64,
    /// Warm-up after start (in output samples): the time to fill the history of all filters.
    /// Until then the output ramps up from zero and does not reach the demodulator (AM impulse,
    /// click).
    warmup: usize,
    skip: usize,
    meas_warmup: usize,
    meas_skip: usize,
    meas_sum: f64,
    meas_count: usize,
    /// Delay from the input to the measured output (input samples).
    meas_delay: u64,
    /// Scratch blocks (interleaved re, im).
    a: Vec<f32>,
    b: Vec<f32>,
    c: Vec<f32>,
}

impl Channelizer {
    /// `bw`: the channel filter (demodulator) width; `meas_bw`: the width of the power
    /// measurement (the detection width of the channel).
    fn new(fs: f64, bw: f64, meas_bw: f64) -> Result<Self, String> {
        let total = (fs / MIN_CHANNEL_RATE).floor() as usize;
        if total < 1 {
            return Err(format!(
                "sample rate {fs} Hz is lower than {MIN_CHANNEL_RATE} Hz"
            ));
        }
        let rate = fs / total as f64;
        let pass = bw / 2.0;
        if rate - 2.0 * pass <= 0.0 {
            return Err(format!(
                "bw {} kHz too wide for the demodulation chain ({rate:.0} Hz)",
                bw / 1e3
            ));
        }
        let meas_pass = meas_bw / 2.0;
        let meas_fits = rate - 2.0 * meas_pass > 0.0;
        // The decimation protects the wider of the two bands from aliases.
        let protect = if meas_fits { pass.max(meas_pass) } else { pass };
        let mut stages = Vec::new();
        let mut fs_in = fs;
        let mut fill_s = 0.0;
        let mut delay = 0.0;
        let mut step_in = 1.0;
        for m in factors(total) {
            let fs_out = fs_in / m as f64;
            // Protects the channel band from aliases: stopband from fs_out - bw/2.
            let transition = (fs_out - 2.0 * protect) / fs_in;
            let cutoff = fs_out / 2.0 / fs_in;
            let taps = lowpass(cutoff, transition);
            fill_s += taps.len() as f64 / fs_in;
            let d = Decimator::new(&taps, m);
            delay += d.delay() * step_in;
            step_in *= m as f64;
            stages.push(d);
            fs_in = fs_out;
        }
        let channel_taps = lowpass(pass / rate, CHANNEL_TRANSITION * bw / rate);
        let warmup = ((fill_s + channel_taps.len() as f64 / rate) * rate).ceil() as usize;
        let channel = Decimator::new(&channel_taps, 1);
        let (meas, meas_warmup, meas_delay) = if meas_bw == bw || !meas_fits {
            (None, warmup, delay + channel.delay() * total as f64)
        } else {
            let taps = lowpass(meas_pass / rate, CHANNEL_TRANSITION * meas_bw / rate);
            let w = ((fill_s + taps.len() as f64 / rate) * rate).ceil() as usize;
            let d = Decimator::new(&taps, 1);
            let delay = delay + d.delay() * total as f64;
            (Some(d), w, delay)
        };
        Ok(Channelizer {
            dc: Complex::new(0.0, 0.0),
            nco: Complex::new(1.0, 0.0),
            step: Complex::new(1.0, 0.0),
            table: vec![Complex::new(1.0, 0.0); BLOCK],
            step_block: Complex::new(1.0, 0.0),
            stages,
            channel,
            meas,
            measures: meas_bw == bw || meas_fits,
            rate,
            warmup,
            skip: warmup,
            meas_warmup,
            meas_skip: meas_warmup,
            meas_sum: 0.0,
            meas_count: 0,
            meas_delay: meas_delay.round() as u64,
            a: vec![0.0; 2 * BLOCK],
            b: vec![0.0; 2 * BLOCK],
            c: vec![0.0; 2 * BLOCK],
        })
    }

    /// New activity: channel offset relative to the LO. The DC state is kept.
    fn start(&mut self, offset_hz: f64, fs: f64) {
        self.nco = Complex::new(1.0, 0.0);
        self.step = Complex::from_polar(1.0, -2.0 * std::f64::consts::PI * offset_hz / fs);
        let mut p = Complex::new(1.0f64, 0.0);
        for t in &mut self.table {
            *t = Complex::new(p.re as f32, p.im as f32);
            p *= self.step;
        }
        self.step_block = p;
        for s in &mut self.stages {
            s.reset();
        }
        self.channel.reset();
        if let Some(m) = &mut self.meas {
            m.reset();
        }
        self.skip = self.warmup;
        self.meas_skip = self.meas_warmup;
        self.meas_sum = 0.0;
        self.meas_count = 0;
    }

    /// Processes the input samples and calls `emit` for every channel sample (after the
    /// warm-up).
    fn process(&mut self, input: &[Complex<f32>], mut emit: impl FnMut(Complex<f32>)) {
        for block in input.chunks(BLOCK) {
            let n = block.len();
            // DC removal, `dc = β·dc + α·x` with β = 1 - α: a recurrence, unrolled by four so
            // the chain from one group to the next is one multiplication and one addition.
            let (a, b) = (DC_ALPHA, 1.0 - DC_ALPHA);
            let (b2, b3) = (b * b, b * b * b);
            let b4 = b2 * b2;
            let mut dc = self.dc;
            let (quads, rest) = block.as_chunks::<4>();
            let (out_quads, _) = self.a.as_chunks_mut::<8>();
            for (q, o) in quads.iter().zip(out_quads.iter_mut()) {
                let u = [q[0] * a, q[1] * a, q[2] * a, q[3] * a];
                let d = [
                    dc * b + u[0],
                    dc * b2 + (u[0] * b + u[1]),
                    dc * b3 + (u[0] * b2 + u[1] * b + u[2]),
                    dc * b4 + (u[0] * b3 + u[1] * b2 + u[2] * b + u[3]),
                ];
                for i in 0..4 {
                    o[2 * i] = q[i].re - d[i].re;
                    o[2 * i + 1] = q[i].im - d[i].im;
                }
                dc = d[3];
            }
            let (pairs, _) = self.a.as_chunks_mut::<2>();
            for (&x, o) in rest.iter().zip(&mut pairs[4 * quads.len()..]) {
                dc = dc * b + x * a;
                *o = [x.re - dc.re, x.im - dc.im];
            }
            self.dc = dc;
            let (pairs, _) = self.a.as_chunks_mut::<2>();
            // The mix with the NCO: independent samples.
            let base = Complex::new(self.nco.re as f32, self.nco.im as f32);
            for (o, &t) in pairs[..n].iter_mut().zip(&self.table) {
                let p = base * t;
                let x = Complex::new(o[0], o[1]);
                let m = x * p;
                *o = [m.re, m.im];
            }
            self.nco *= if n == BLOCK {
                self.step_block
            } else {
                self.step.powi(n as i32)
            };
            // Phasor renormalization, so rounding errors do not change the amplitude.
            self.nco /= self.nco.norm();

            let mut len = n;
            for s in &mut self.stages {
                len = s.process(&self.a[..2 * len], &mut self.b);
                std::mem::swap(&mut self.a, &mut self.b);
            }
            let out = self.channel.process(&self.a[..2 * len], &mut self.b);
            let same = self.meas.is_none() && self.measures;
            for p in self.b[..2 * out].as_chunks::<2>().0 {
                if self.skip > 0 {
                    self.skip -= 1;
                    continue;
                }
                let y = Complex::new(p[0], p[1]);
                if same {
                    self.meas_sum += y.norm_sqr() as f64;
                    self.meas_count += 1;
                }
                emit(y);
            }
            if let Some(m) = &mut self.meas {
                let k = m.process(&self.a[..2 * len], &mut self.c);
                for p in self.c[..2 * k].as_chunks::<2>().0 {
                    if self.meas_skip > 0 {
                        self.meas_skip -= 1;
                        continue;
                    }
                    self.meas_sum += (p[0] * p[0] + p[1] * p[1]) as f64;
                    self.meas_count += 1;
                }
            }
        }
    }

    /// Mean channel power (linear, full scale = 1) since the previous call, `None` without
    /// measured samples.
    fn take_level(&mut self) -> Option<f64> {
        let level = (self.meas_count > 0).then(|| self.meas_sum / self.meas_count as f64);
        self.meas_sum = 0.0;
        self.meas_count = 0;
        level
    }
}

/// Fractional resampler (3rd-order Hermite interpolation), fully sufficient for speech.
pub struct Resampler {
    step: f64,
    pos: f64,
    hist: [f32; 4],
}

impl Resampler {
    pub fn new(fs_in: f64, fs_out: f64) -> Self {
        Resampler {
            step: fs_in / fs_out,
            pos: 0.0,
            hist: [0.0; 4],
        }
    }

    pub fn is_identity(&self) -> bool {
        (self.step - 1.0).abs() < 1e-9
    }

    /// Adds an input sample and calls `out` for each output sample.
    pub fn push(&mut self, x: f32, mut out: impl FnMut(f32)) {
        if self.is_identity() {
            out(x);
            return;
        }
        self.hist = [self.hist[1], self.hist[2], self.hist[3], x];
        while self.pos < 1.0 {
            let t = self.pos as f32;
            let [y0, y1, y2, y3] = self.hist;
            let c0 = y1;
            let c1 = 0.5 * (y2 - y0);
            let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
            out(((c3 * t + c2) * t + c1) * t + c0);
            self.pos += self.step;
        }
        self.pos -= 1.0;
    }
}

/// Message from the scanner to the DSP thread. `at` is the position in the stream of samples
/// passed through the ring buffer (the number of all samples pushed so far).
#[derive(Clone, Copy, Debug)]
pub enum Ctrl {
    Start {
        at: u64,
        freq: u64,
        offset_hz: f64,
        mode: Modulation,
        /// The demodulator filter width.
        bw: f64,
        /// The width of the channel power measurement (the detection width).
        meas_bw: f64,
    },
    /// End of an activity. Samples from `tail_from` to `at` are the tail after the signal
    /// disappeared (the time to confirm the drop below the threshold): their audio is cut out
    /// before the fade-out.
    Stop { at: u64, tail_from: u64 },
}

impl Ctrl {
    fn at(&self) -> u64 {
        match *self {
            Ctrl::Start { at, .. } | Ctrl::Stop { at, .. } => at,
        }
    }
}

/// DSP thread report: demodulated audio time since the previous report and the chain state.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub freq: u64,
    pub audio_seconds: f64,
    pub agc_gain_db: f32,
    pub limiter_hits: u64,
    pub frozen_seconds: f64,
    pub audio_dropped: u64,
    /// Digi samples dropped because the send buffer was full.
    pub digi_dropped: u64,
}

/// The channel power measured by the DSP thread over one scanner block, so the scanner does
/// not need its own spectrum of every block in the Locked state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelLevel {
    /// The activity (number of Start messages so far, from 1): levels of an ended activity are
    /// recognized and ignored.
    pub activity: u64,
    /// Stream position of the start of the measured samples, corrected for the filter delay.
    pub start: u64,
    /// Mean channel power over the block (dBFS, a full-scale tone is 0 dBFS).
    pub power_db: f32,
}

pub struct WorkerConfig {
    pub sample_rate: f64,
    /// (Demodulator width, measurement width) pairs of the plan channels: channel chains are
    /// built once, at startup.
    pub widths: Vec<(f64, f64)>,
    /// Scanner block length (samples): one `ChannelLevel` per block, at the block boundaries.
    pub meas_block: usize,
    /// Where the levels go (to the scanner).
    pub levels: Sender<ChannelLevel>,
    pub deemph_us: Option<f64>,
    pub audio: AudioDspConfig,
    pub output_rate: f64,
    /// Audio output channels (each sample is copied to all of them).
    pub output_channels: usize,
    /// The longest tail to cut on Stop (s): extends the audio delay line.
    pub tail_max_s: f64,
    /// Digi stream gain (linear, `--digi-gain`).
    pub digi_gain: f32,
    /// Speech noise reduction on (`--nr`, switched by the TUI).
    pub nr: Arc<AtomicBool>,
    /// Noise reduction strength in percent (`--nr-strength`, changed by the TUI).
    pub nr_strength: Arc<AtomicU32>,
}

/// Starts the DSP thread. Returns the thread handle; the thread ends when `ctrl` is closed.
pub fn spawn_worker(
    cfg: WorkerConfig,
    ctrl: Receiver<Ctrl>,
    mut iq: rtrb::Consumer<Complex<f32>>,
    mut audio: rtrb::Producer<f32>,
    audio_active: Arc<AtomicBool>,
    reports: Sender<Report>,
    mut digi: Option<rtrb::Producer<i16>>,
) -> Result<JoinHandle<()>, String> {
    let mut chains = Vec::new();
    for &w in &cfg.widths {
        if !chains
            .iter()
            .any(|(k, _): &((f64, f64), Channelizer)| *k == w)
        {
            chains.push((w, Channelizer::new(cfg.sample_rate, w.0, w.1)?));
        }
    }
    let meas_block = cfg.meas_block.max(1) as u64;
    let fade_len = (FADE_S as f64 * AUDIO_RATE) as usize;
    // The audio buffer should not grow beyond about 0.25 s (SDR and sound card clock drift).
    let max_fill = (0.25 * cfg.output_rate) as usize * cfg.output_channels;
    let prefill = crate::audio::prefill_samples(cfg.output_rate, cfg.output_channels);

    let handle = std::thread::Builder::new()
        .name("rfscan-dsp".into())
        .spawn(move || {
            let mut dsp = AudioDsp::new(&cfg.audio);
            let mut out_rs = Resampler::new(AUDIO_RATE, cfg.output_rate);
            let mut fm = FmDemod::new(
                chains.first().map_or(AUDIO_RATE, |c| c.1.rate),
                cfg.deemph_us,
            );
            let mut am = AmDemod::new(chains.first().map_or(AUDIO_RATE, |c| c.1.rate));
            // Raw discriminator for digi: no de-emphasis.
            let mut raw = FmDemod::new(chains.first().map_or(AUDIO_RATE, |c| c.1.rate), None);
            let mut digi_dropped: u64 = 0;
            let mut to_48k = Resampler::new(AUDIO_RATE, AUDIO_RATE);
            // Delay line (48 kHz samples): fade-out and the tail to cut (extra audio delay).
            let tail_len = (cfg.tail_max_s * AUDIO_RATE).ceil() as usize;
            let mut delay = vec![0.0f32; (fade_len + tail_len).max(1)];
            let mut delay_fill = 0usize;
            let mut delay_pos = 0usize;

            let mut consumed: u64 = 0;
            let mut pending: Option<Ctrl> = None;
            // Active channel: chain index, frequency, modulation.
            let mut active: Option<(usize, u64, Modulation)> = None;
            let mut audio_samples: u64 = 0;
            let mut reported_samples: u64 = 0;
            let mut dropped: u64 = 0;
            let report_every = (REPORT_EVERY_S * AUDIO_RATE) as u64;
            let mut last_frozen: u64 = 0;
            // Start messages so far (the scanner counts them the same way).
            let mut activity: u64 = 0;

            // The current activity has sent audio and the output buffer has reached the prefill:
            // only then the output counts an empty buffer as an underrun. Until the delay line
            // fills the new activity is silent on purpose, while the rest of the previous one
            // may still be playing. When the new audio comes just before that rest ends, it
            // plays without the prefill and the buffer may run empty: the end of the pause, not
            // an underrun. The output then collects the prefill as at any start.
            let mut playing = false;

            // Sends a 48 kHz sample to the sound card output (through the resampler), without
            // blocking. Returns whether a sample reached the output buffer and the buffer holds
            // at least the prefill.
            let emit = |y: f32,
                        audio: &mut rtrb::Producer<f32>,
                        out_rs: &mut Resampler,
                        dropped: &mut u64| {
                let mut filled = false;
                out_rs.push(y, |s| {
                    let used = audio.buffer().capacity() - audio.slots();
                    if used >= max_fill || audio.slots() < cfg.output_channels {
                        *dropped += 1;
                        return;
                    }
                    for _ in 0..cfg.output_channels {
                        let _ = audio.push(s);
                    }
                    filled = used + cfg.output_channels >= prefill;
                });
                filled
            };

            loop {
                if pending.is_none() {
                    // Without an activity no samples come, so there is nothing to poll for:
                    // waiting long does not keep the thread busy while scanning.
                    let wait = if active.is_none() && iq.slots() == 0 {
                        IDLE_WAIT
                    } else {
                        Duration::from_millis(1)
                    };
                    match ctrl.recv_timeout(wait) {
                        Ok(m) => pending = Some(m),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                let limit = pending.map_or(u64::MAX, |m| m.at());
                let available = iq.slots() as u64;
                let take = available.min(limit.saturating_sub(consumed)) as usize;
                if take > 0 {
                    if let Ok(chunk) = iq.read_chunk(take) {
                        let (a, b) = chunk.as_slices();
                        if let Some((ci, freq, mode)) = active {
                            dsp.nr_on = cfg.nr.load(Ordering::Relaxed);
                            dsp.nr_mix =
                                crate::audio_dsp::nr_mix(cfg.nr_strength.load(Ordering::Relaxed));
                            let ch = &mut chains[ci].1;
                            let mut demod = |bb: Complex<f32>| {
                                let v = match mode {
                                    Modulation::Nfm => fm.process(bb),
                                    Modulation::Am => am.process(bb),
                                    Modulation::Digi => {
                                        // Straight to the TCP sender, bypassing the audio chain.
                                        let v = raw.process(bb);
                                        to_48k.push(v, |s| {
                                            audio_samples += 1;
                                            let ok = digi.as_mut().is_some_and(|d| {
                                                d.push(to_s16(s, cfg.digi_gain)).is_ok()
                                            });
                                            if !ok {
                                                digi_dropped += 1;
                                            }
                                        });
                                        return;
                                    }
                                };
                                to_48k.push(v, |s| {
                                    // The analysis enters the line, the gain is applied at the
                                    // output.
                                    let y = dsp.analyze(s);
                                    audio_samples += 1;
                                    // Delay line: the oldest sample leaves.
                                    let old = delay[delay_pos];
                                    delay[delay_pos] = y;
                                    delay_pos = (delay_pos + 1) % delay.len();
                                    if delay_fill < delay.len() {
                                        delay_fill += 1;
                                    } else if emit(
                                        dsp.finish(old),
                                        &mut audio,
                                        &mut out_rs,
                                        &mut dropped,
                                    ) && !playing
                                    {
                                        playing = true;
                                        audio_active.store(true, Ordering::Relaxed);
                                    }
                                });
                            };
                            // Split at the scanner block boundaries: one level per block.
                            let mut pos = consumed;
                            for part in [a, b] {
                                let mut rest = part;
                                while !rest.is_empty() {
                                    let left = (meas_block - pos % meas_block) as usize;
                                    let (seg, r) = rest.split_at(left.min(rest.len()));
                                    rest = r;
                                    ch.process(seg, &mut demod);
                                    pos += seg.len() as u64;
                                    if pos.is_multiple_of(meas_block)
                                        && let Some(p) = ch.take_level()
                                    {
                                        let _ = cfg.levels.try_send(ChannelLevel {
                                            activity,
                                            start: (pos - meas_block).saturating_sub(ch.meas_delay),
                                            power_db: (10.0 * p.max(1e-20).log10()) as f32,
                                        });
                                    }
                                }
                            }
                            if audio_samples - reported_samples >= report_every {
                                let _ = reports.try_send(Report {
                                    freq,
                                    audio_seconds: (audio_samples - reported_samples) as f64
                                        / AUDIO_RATE,
                                    agc_gain_db: dsp.gain_db(),
                                    limiter_hits: dsp.limiter_hits,
                                    frozen_seconds: (dsp.frozen_samples - last_frozen) as f64
                                        / AUDIO_RATE,
                                    audio_dropped: dropped,
                                    digi_dropped,
                                });
                                last_frozen = dsp.frozen_samples;
                                reported_samples = audio_samples;
                            }
                        }
                        chunk.commit_all();
                        consumed += take as u64;
                    }
                    continue;
                }

                let Some(m) = pending else { continue };
                if consumed < m.at() {
                    // The samples have not reached the ring buffer yet.
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                }
                pending = None;
                match m {
                    Ctrl::Start {
                        freq,
                        offset_hz,
                        mode,
                        bw,
                        meas_bw,
                        ..
                    } => {
                        activity += 1;
                        let Some(ci) = chains.iter().position(|(k, _)| *k == (bw, meas_bw)) else {
                            continue;
                        };
                        let rate = chains[ci].1.rate;
                        chains[ci].1.start(offset_hz, cfg.sample_rate);
                        fm = FmDemod::new(rate, cfg.deemph_us);
                        am = AmDemod::new(rate);
                        raw = FmDemod::new(rate, None);
                        fm.reset();
                        am.reset();
                        to_48k = Resampler::new(rate, AUDIO_RATE);
                        delay_fill = 0;
                        delay_pos = 0;
                        active = Some((ci, freq, mode));
                        match mode {
                            Modulation::Nfm => dsp.start(cfg.audio.agc_target_db),
                            Modulation::Am => dsp.start(cfg.audio.agc_target_am_db),
                            // Local audio is silent, the stream goes to DSD-FME.
                            Modulation::Digi => to_48k = Resampler::new(rate, DIGI_RATE),
                        }
                        // Set when the audio fills the output buffer to the prefill (digi: never).
                        playing = false;
                        audio_active.store(false, Ordering::Relaxed);
                    }
                    Ctrl::Stop { at, tail_from } => {
                        // The tail (noise after the signal disappeared) is the newest samples
                        // of the line: cut it out.
                        let tail = ((at - tail_from) as f64 / cfg.sample_rate * AUDIO_RATE).round()
                            as usize;
                        let n = delay_fill;
                        let cut = tail.min(n);
                        let keep = n - cut;
                        // Fade-out on the last samples before the tail.
                        let f = fade_len.min(keep);
                        let start = (delay_pos + delay.len() - n) % delay.len();
                        for i in 0..keep {
                            let g = if i + f >= keep {
                                AudioDsp::fade_out_gain(i + f - keep, f)
                            } else {
                                1.0
                            };
                            emit(
                                dsp.finish(delay[(start + i) % delay.len()]) * g,
                                &mut audio,
                                &mut out_rs,
                                &mut dropped,
                            );
                        }
                        delay_fill = 0;
                        // The cut tail is not activity time. In digi the tail flows to DSD-FME
                        // unchanged (the signal is not modified), but it is not counted either.
                        let not_counted = match active {
                            Some((_, _, Modulation::Digi)) => tail,
                            _ => cut,
                        };
                        audio_samples = audio_samples
                            .saturating_sub(not_counted as u64)
                            .max(reported_samples);
                        if let Some((_, freq, _)) = active.take() {
                            let _ = reports.try_send(Report {
                                freq,
                                audio_seconds: (audio_samples - reported_samples) as f64
                                    / AUDIO_RATE,
                                agc_gain_db: dsp.gain_db(),
                                limiter_hits: dsp.limiter_hits,
                                frozen_seconds: (dsp.frozen_samples - last_frozen) as f64
                                    / AUDIO_RATE,
                                audio_dropped: dropped,
                                digi_dropped,
                            });
                            last_frozen = dsp.frozen_samples;
                            reported_samples = audio_samples;
                        }
                        playing = false;
                        audio_active.store(false, Ordering::Relaxed);
                    }
                }
            }
        })
        .map_err(|e| format!("cannot start the DSP thread: {e}"))?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The previous channelizer, sample by sample: the reference for the block one.
    #[allow(dead_code)] // kept as it was
    mod reference {
        use super::super::*;

        /// FIR decimator (factor 1 = filter only). History in a double buffer, so the sample window is
        /// always a contiguous slice. No allocation in `push`.
        pub(super) struct RefDecimator {
            taps: Vec<f32>,
            hist: Vec<Complex<f32>>,
            pos: usize,
            factor: usize,
            phase: usize,
        }

        impl RefDecimator {
            pub(super) fn new(taps: Vec<f32>, factor: usize) -> Self {
                let n = taps.len();
                RefDecimator {
                    taps,
                    hist: vec![Complex::new(0.0, 0.0); 2 * n],
                    pos: 0,
                    factor,
                    phase: 0,
                }
            }

            fn reset(&mut self) {
                self.hist.fill(Complex::new(0.0, 0.0));
                self.pos = 0;
                self.phase = 0;
            }

            pub(super) fn push(&mut self, x: Complex<f32>) -> Option<Complex<f32>> {
                let n = self.taps.len();
                self.hist[self.pos] = x;
                self.hist[self.pos + n] = x;
                self.pos = (self.pos + 1) % n;
                self.phase += 1;
                if self.phase < self.factor {
                    return None;
                }
                self.phase = 0;
                // Window: the oldest sample at position `pos`, the newest at `pos + n - 1`.
                let window = &self.hist[self.pos..self.pos + n];
                let mut acc = Complex::new(0.0f32, 0.0);
                for (s, &t) in window.iter().zip(self.taps.iter().rev()) {
                    acc += s * t;
                }
                Some(acc)
            }
        }

        /// Channel extraction: NCO, multi-stage decimation and channel filter.
        pub(super) struct RefChannelizer {
            dc: Complex<f32>,
            nco: Complex<f64>,
            nco_step: Complex<f64>,
            nco_count: u32,
            stages: Vec<RefDecimator>,
            channel: RefDecimator,
            rate: f64,
            /// Warm-up after start (in output samples): the time to fill the history of all filters.
            /// Until then the output ramps up from zero and does not reach the demodulator (AM impulse,
            /// click).
            pub(super) warmup: usize,
            skip: usize,
        }

        impl RefChannelizer {
            pub(super) fn new(fs: f64, bw: f64) -> Result<Self, String> {
                let total = (fs / MIN_CHANNEL_RATE).floor() as usize;
                if total < 1 {
                    return Err(format!(
                        "sample rate {fs} Hz is lower than {MIN_CHANNEL_RATE} Hz"
                    ));
                }
                let rate = fs / total as f64;
                let pass = bw / 2.0;
                if rate - 2.0 * pass <= 0.0 {
                    return Err(format!(
                        "bw {} kHz too wide for the demodulation chain ({rate:.0} Hz)",
                        bw / 1e3
                    ));
                }
                let mut stages = Vec::new();
                let mut fs_in = fs;
                let mut fill_s = 0.0;
                for m in factors(total) {
                    let fs_out = fs_in / m as f64;
                    // Protects the channel band from aliases: stopband from fs_out - bw/2.
                    let transition = (fs_out - 2.0 * pass) / fs_in;
                    let cutoff = fs_out / 2.0 / fs_in;
                    let taps = lowpass(cutoff, transition);
                    fill_s += taps.len() as f64 / fs_in;
                    stages.push(RefDecimator::new(taps, m));
                    fs_in = fs_out;
                }
                let channel_taps = lowpass(pass / rate, CHANNEL_TRANSITION * bw / rate);
                fill_s += channel_taps.len() as f64 / rate;
                let channel = RefDecimator::new(channel_taps, 1);
                let warmup = (fill_s * rate).ceil() as usize;
                Ok(RefChannelizer {
                    dc: Complex::new(0.0, 0.0),
                    nco: Complex::new(1.0, 0.0),
                    nco_step: Complex::new(1.0, 0.0),
                    nco_count: 0,
                    stages,
                    channel,
                    rate,
                    warmup,
                    skip: warmup,
                })
            }

            /// New activity: channel offset relative to the LO. The DC state is kept.
            pub(super) fn start(&mut self, offset_hz: f64, fs: f64) {
                self.nco = Complex::new(1.0, 0.0);
                self.nco_step =
                    Complex::from_polar(1.0, -2.0 * std::f64::consts::PI * offset_hz / fs);
                for s in &mut self.stages {
                    s.reset();
                }
                self.channel.reset();
                self.skip = self.warmup;
            }

            pub(super) fn push(&mut self, x: Complex<f32>) -> Option<Complex<f32>> {
                self.dc += (x - self.dc) * DC_ALPHA;
                let x = x - self.dc;
                let mixed = x * Complex::new(self.nco.re as f32, self.nco.im as f32);
                self.nco *= self.nco_step;
                self.nco_count += 1;
                if self.nco_count >= 4096 {
                    // Phasor renormalization, so rounding errors do not change the amplitude.
                    self.nco /= self.nco.norm();
                    self.nco_count = 0;
                }
                let mut v = mixed;
                for s in &mut self.stages {
                    v = s.push(v)?;
                }
                let y = self.channel.push(v)?;
                if self.skip > 0 {
                    self.skip -= 1;
                    return None;
                }
                Some(y)
            }
        }
    }

    use reference::RefChannelizer;

    /// Deterministic test signal: tones (offset from the LO, amplitude), uniform noise of
    /// amplitude `noise` on each component and a DC component.
    fn signal(fs: f64, len: usize, tones: &[(f64, f32)], noise: f32, dc: f32) -> Vec<Complex<f32>> {
        let mut seed: u32 = 12345;
        let mut rnd = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 2.0
        };
        (0..len)
            .map(|i| {
                let t = i as f64 / fs;
                let mut x = Complex::new(dc + noise * rnd(), noise * rnd());
                for &(f, a) in tones {
                    let ph = (std::f64::consts::TAU * f * t).rem_euclid(std::f64::consts::TAU);
                    x += Complex::from_polar(a, ph as f32);
                }
                x
            })
            .collect()
    }

    /// Runs the block channelizer over `input` in chunks of the given sizes (cycled).
    fn run_blocks(
        ch: &mut Channelizer,
        input: &[Complex<f32>],
        sizes: &[usize],
    ) -> Vec<Complex<f32>> {
        let mut out = Vec::new();
        let mut rest = input;
        let mut i = 0;
        while !rest.is_empty() {
            let (seg, r) = rest.split_at(sizes[i % sizes.len()].min(rest.len()));
            rest = r;
            i += 1;
            ch.process(seg, |y| out.push(y));
        }
        out
    }

    #[test]
    fn factorization() {
        assert_eq!(factors(125), vec![5, 5, 5]);
        assert_eq!(factors(62), vec![2, 31]);
        assert_eq!(factors(50), vec![2, 5, 5]);
        assert_eq!(factors(1), Vec::<usize>::new());
    }

    /// The block channelizer gives the output of the sample-by-sample one: FM and AM widths,
    /// offsets on both sides, decimation factors from 2.4, 6 and 10 MSps, chunk sizes that are
    /// not multiples of anything, a second activity after a restart.
    #[test]
    fn block_channelizer_matches_reference() {
        for (fs, bw, offset) in [
            (2_400_000.0, 12_500.0, 300_000.0),
            (6_000_000.0, 12_500.0, -1_200_000.0),
            (6_000_000.0, 8_333.0, 700_000.0),
            (10_000_000.0, 25_000.0, 2_100_000.0),
            (10_000_000.0, 12_500.0, -310_000.0),
        ] {
            let input = signal(
                fs,
                (0.03 * fs) as usize,
                &[
                    (offset + 1_500.0, 0.3),
                    (offset - 4_000.0, 0.1),
                    (offset + 40_000.0, 0.5),
                ],
                0.05,
                0.02,
            );
            let mut old = RefChannelizer::new(fs, bw).unwrap();
            let mut new = Channelizer::new(fs, bw, bw).unwrap();
            assert_eq!(new.warmup, old.warmup, "{fs} {bw}: warm-up");
            for (activity, off) in [offset, offset + 12_500.0].into_iter().enumerate() {
                old.start(off, fs);
                new.start(off, fs);
                let want: Vec<Complex<f32>> = input.iter().filter_map(|&x| old.push(x)).collect();
                let got = run_blocks(&mut new, &input, &[1000, 4097, 333, 9000, 1, 12_345]);
                assert_eq!(got.len(), want.len(), "{fs} {bw} {off}: output samples");
                assert!(want.len() > 500, "{fs} {bw}: {} outputs", want.len());
                let err = got
                    .iter()
                    .zip(&want)
                    .map(|(a, b)| (a - b).norm())
                    .fold(0.0f32, f32::max);
                assert!(
                    err < 1e-4,
                    "{fs} {bw} {off} activity {activity}: error {err}"
                );
            }
        }
    }

    /// A tone in a channel offset by 1.2 MHz from the LO passes, a tone 25 kHz away is
    /// attenuated.
    #[test]
    fn channelizer_selects_channel() {
        let fs = 6_000_000.0;
        let offset = 1_200_000.0;
        let power = |f: f64| {
            let mut ch = Channelizer::new(fs, 12_500.0, 12_500.0).unwrap();
            ch.start(offset, fs);
            let input = signal(fs, 600_000, &[(f, 1.0)], 0.0, 0.0);
            let out = run_blocks(&mut ch, &input, &[4096]);
            let tail = &out[1000..];
            10.0 * (tail.iter().map(|y| y.norm_sqr() as f64).sum::<f64>() / tail.len() as f64)
                .log10()
        };
        let inside = power(offset + 1_000.0);
        let adjacent = power(offset + 25_000.0);
        let far = power(offset + 1_000_000.0);
        assert!(inside.abs() < 0.5, "in channel {inside} dB");
        assert!(adjacent < -50.0, "adjacent channel {adjacent} dB");
        assert!(far < -50.0, "far away {far} dB");
    }

    #[test]
    fn channel_rate_near_48k() {
        for (fs, expect) in [(6e6, 48_000.0), (3e6, 3e6 / 62.0), (2.4e6, 48_000.0)] {
            let ch = Channelizer::new(fs, 12_500.0, 12_500.0).unwrap();
            assert!((ch.rate - expect).abs() < 1e-6, "{fs}: {}", ch.rate);
        }
    }

    /// The level of the DSP thread agrees with the spectrum measurement of the scanner
    /// (`measure_channel`) for a tone and for noise, also with a measurement width different
    /// from the demodulator width.
    #[test]
    fn level_matches_spectrum_measurement() {
        use crate::detector::{Detector, DetectorConfig};
        use crate::plan::{RangeSpec, Step, ranges_plan};
        let fs = 6_000_000.0;
        let r = RangeSpec {
            start: 430_000_000,
            stop: 440_000_000,
            step: Step::from_hz(12_500),
            bw: 12_500.0,
            bw_explicit: false,
            mode: Modulation::Nfm,
        };
        let plan = ranges_plan(&[r], 4_800_000, 1).unwrap();
        let mut det = Detector::new(
            &plan,
            &DetectorConfig {
                fft_size: 2048,
                frames: 2,
                dc_mask: 1,
                sample_rate: fs,
                usable_hz: 4_800_000.0,
            },
        )
        .unwrap();
        let block = det.samples_needed();
        let offset = 1_212_500.0;
        let db = |p: f64| 10.0 * p.log10();
        for (name, tones, noise, bw, meas_bw) in [
            (
                "tone",
                vec![(offset + 1_000.0, 0.5f32)],
                0.0,
                12_500.0,
                12_500.0,
            ),
            ("noise", vec![], 0.1, 12_500.0, 12_500.0),
            ("noise, wider measurement", vec![], 0.1, 12_500.0, 25_000.0),
            (
                "noise, narrower measurement",
                vec![],
                0.1,
                25_000.0,
                12_500.0,
            ),
        ] {
            let input = signal(fs, 200 * block, &tones, noise, 0.0);
            let mut ch = Channelizer::new(fs, bw, meas_bw).unwrap();
            ch.start(offset, fs);
            let (mut dsp, mut fft) = (0.0, 0.0);
            let mut n = 0;
            for (i, b) in input.chunks(block).enumerate() {
                ch.process(b, |_| {});
                let level = ch.take_level();
                // After the warm-up of the filters.
                if i >= 4 {
                    dsp += level.unwrap_or(0.0);
                    fft += 10f64.powf(det.measure_channel(b, offset, meas_bw).0 as f64 / 10.0);
                    n += 1;
                }
            }
            let (dsp, fft) = (db(dsp / n as f64), db(fft / n as f64));
            assert!(
                (dsp - fft).abs() < 0.5,
                "{name}: DSP {dsp:.2} dB, spectrum {fft:.2} dB"
            );
        }
    }

    /// The measurement delay: the level of a tone switched on at a known sample rises half
    /// way at that sample plus `meas_delay`.
    #[test]
    fn level_delay_matches_filters() {
        for (fs, bw, meas_bw) in [
            (6_000_000.0, 12_500.0, 12_500.0),
            (6_000_000.0, 12_500.0, 25_000.0),
            (2_400_000.0, 8_333.0, 8_333.0),
        ] {
            let offset = 400_000.0;
            let on_at = 150_000;
            let mut input = signal(fs, 300_000, &[(offset + 500.0, 1.0)], 0.0, 0.0);
            input[..on_at].fill(Complex::new(0.0, 0.0));
            let mut ch = Channelizer::new(fs, bw, meas_bw).unwrap();
            ch.start(offset, fs);
            // One level per output sample of the measurement: blocks of one decimation step.
            let total = (fs / ch.rate).round() as usize;
            let mut crossed = None;
            for (i, b) in input.chunks(total).enumerate() {
                ch.process(b, |_| {});
                if let Some(p) = ch.take_level()
                    && p >= 0.25
                {
                    crossed = Some((i + 1) * total);
                    break;
                }
            }
            let crossed = crossed.unwrap() as f64;
            let want = (on_at as u64 + ch.meas_delay) as f64;
            assert!(
                (crossed - want).abs() <= 2.0 * total as f64,
                "{fs} {bw}/{meas_bw}: half level at {crossed}, expected {want}"
            );
        }
    }

    /// The DSP thread sends one level per scanner block of an activity, with the activity
    /// number and the block position corrected for the delay, and none outside an activity.
    #[test]
    fn worker_sends_levels_per_block() {
        let fs = 6_000_000.0;
        let block = 4096usize;
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (report_tx, _report_rx) = crossbeam_channel::bounded(64);
        let (level_tx, level_rx) = crossbeam_channel::unbounded();
        let (mut iq_tx, iq_rx) = rtrb::RingBuffer::new(100 * block);
        let (audio_tx, _audio_rx) = rtrb::RingBuffer::new(48_000);
        let delay = Channelizer::new(fs, 12_500.0, 12_500.0).unwrap().meas_delay;
        let worker = spawn_worker(
            WorkerConfig {
                sample_rate: fs,
                widths: vec![(12_500.0, 12_500.0)],
                meas_block: block,
                levels: level_tx,
                deemph_us: None,
                audio: AudioDspConfig {
                    band: None,
                    agc: false,
                    agc_target_db: -20.0,
                    agc_target_am_db: -20.0,
                    agc_max_gain_db: 30.0,
                },
                output_rate: AUDIO_RATE,
                output_channels: 1,
                tail_max_s: 0.1,
                digi_gain: 1.0,
                nr: Arc::new(AtomicBool::new(false)),
                nr_strength: Arc::new(AtomicU32::new(50)),
            },
            ctrl_rx,
            iq_rx,
            audio_tx,
            Arc::new(AtomicBool::new(false)),
            report_tx,
            None,
        )
        .unwrap();
        let input = signal(fs, 30 * block, &[(101_000.0, 0.1)], 0.01, 0.0);
        let mut pushed = 0u64;
        let mut push = |blocks: std::ops::Range<usize>| {
            for b in blocks {
                for &x in &input[b * block..(b + 1) * block] {
                    iq_tx.push(x).unwrap();
                }
                pushed += block as u64;
            }
            pushed
        };
        let start = |at: u64| Ctrl::Start {
            at,
            freq: 430_100_000,
            offset_hz: 100_000.0,
            mode: Modulation::Nfm,
            bw: 12_500.0,
            meas_bw: 12_500.0,
        };
        // Blocks before the first activity, then two activities with a gap between them.
        let at = push(0..2);
        ctrl_tx.send(start(at)).unwrap();
        let at = push(2..12);
        ctrl_tx.send(Ctrl::Stop { at, tail_from: at }).unwrap();
        let at = push(12..15);
        ctrl_tx.send(start(at)).unwrap();
        let at = push(15..25);
        ctrl_tx.send(Ctrl::Stop { at, tail_from: at }).unwrap();
        // The worker ends when the messages are gone (after the last one is handled).
        drop(ctrl_tx);
        worker.join().unwrap();
        let levels: Vec<ChannelLevel> = level_rx.try_iter().collect();
        for (activity, blocks) in [(1, 2..12u64), (2, 15..25u64)] {
            let got: Vec<&ChannelLevel> =
                levels.iter().filter(|l| l.activity == activity).collect();
            // The first block of an activity may fall in the warm-up of the filters.
            assert!(
                got.len() >= 7 && got.len() <= 10,
                "activity {activity}: {got:?}"
            );
            let first_end = blocks.end - got.len() as u64;
            for (l, b) in got.iter().zip(first_end..) {
                assert_eq!(l.start, (b * block as u64).saturating_sub(delay), "{l:?}");
                assert!((l.power_db + 20.0).abs() < 1.0, "{l:?}");
            }
        }
        assert!(levels.iter().all(|l| l.activity == 1 || l.activity == 2));
    }

    /// The DSP thread with an IQ ring, a 1-channel audio ring at 48 kHz and the activity flag of
    /// the audio output.
    struct TestWorker {
        ctrl: Option<crossbeam_channel::Sender<Ctrl>>,
        iq: rtrb::Producer<Complex<f32>>,
        audio: rtrb::Consumer<f32>,
        active: Arc<AtomicBool>,
        reports: Receiver<Report>,
        handle: Option<JoinHandle<()>>,
        input: Vec<Complex<f32>>,
        pushed: u64,
    }

    const TW_FS: f64 = 2_400_000.0;
    const TW_BLOCK: usize = 2400;

    impl TestWorker {
        fn new() -> Self {
            let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
            let (report_tx, report_rx) = crossbeam_channel::bounded(64);
            let (level_tx, _level_rx) = crossbeam_channel::unbounded();
            let (iq_tx, iq_rx) = rtrb::RingBuffer::new(16 * TW_BLOCK);
            let (audio_tx, audio_rx) = rtrb::RingBuffer::new(48_000);
            let active = Arc::new(AtomicBool::new(false));
            let handle = spawn_worker(
                WorkerConfig {
                    sample_rate: TW_FS,
                    widths: vec![(12_500.0, 12_500.0)],
                    meas_block: TW_BLOCK,
                    levels: level_tx,
                    deemph_us: None,
                    audio: AudioDspConfig {
                        band: None,
                        agc: false,
                        agc_target_db: -20.0,
                        agc_target_am_db: -20.0,
                        agc_max_gain_db: 30.0,
                    },
                    output_rate: AUDIO_RATE,
                    output_channels: 1,
                    tail_max_s: 0.02,
                    digi_gain: 1.0,
                    nr: Arc::new(AtomicBool::new(false)),
                    nr_strength: Arc::new(AtomicU32::new(50)),
                },
                ctrl_rx,
                iq_rx,
                audio_tx,
                active.clone(),
                report_tx,
                None,
            )
            .unwrap();
            TestWorker {
                ctrl: Some(ctrl_tx),
                iq: iq_tx,
                audio: audio_rx,
                active,
                reports: report_rx,
                handle: Some(handle),
                input: signal(TW_FS, TW_BLOCK, &[(101_000.0, 0.1)], 0.01, 0.0),
                pushed: 0,
            }
        }

        fn send(&self, m: Ctrl) {
            self.ctrl.as_ref().unwrap().send(m).unwrap();
        }

        fn start(&self, mode: Modulation) {
            self.send(Ctrl::Start {
                at: self.pushed,
                freq: 430_100_000,
                offset_hz: 100_000.0,
                mode,
                bw: 12_500.0,
                meas_bw: 12_500.0,
            });
        }

        fn stop(&self) {
            self.send(Ctrl::Stop {
                at: self.pushed,
                tail_from: self.pushed,
            });
        }

        /// Pushes one block (1 ms) and waits until the thread has processed it.
        fn block(&mut self) {
            self.blocks(1);
        }

        /// Pushes blocks (at most 16) and waits until the thread has processed them.
        fn blocks(&mut self, n: usize) {
            for _ in 0..n {
                for &x in &self.input {
                    self.iq.push(x).unwrap();
                }
            }
            self.pushed += (n * TW_BLOCK) as u64;
            let t = std::time::Instant::now();
            while self.iq.slots() < self.iq.buffer().capacity() {
                assert!(t.elapsed() < Duration::from_secs(5), "IQ not consumed");
                std::thread::sleep(Duration::from_micros(100));
            }
        }

        /// Takes the audio samples sent so far.
        fn take_audio(&mut self) -> usize {
            let n = self.audio.slots();
            self.audio.read_chunk(n).unwrap().commit_all();
            n
        }

        fn active(&self) -> bool {
            self.active.load(Ordering::Relaxed)
        }

        /// Stop, and waits until the thread has handled it: the report of the activity comes
        /// after the rest of its audio, then the flag is cleared.
        fn stop_and_wait(&self) {
            while self.reports.try_recv().is_ok() {}
            self.stop();
            self.reports
                .recv_timeout(Duration::from_secs(5))
                .expect("no report after Stop");
            let t = std::time::Instant::now();
            while self.active() {
                assert!(t.elapsed() < Duration::from_secs(5), "flag not cleared");
                std::thread::sleep(Duration::from_micros(100));
            }
        }

        /// Blocks of an activity until the flag is set: exactly when its audio has come and the
        /// buffer (`rest`: samples of the previous activity in it) holds the prefill. Returns
        /// the number of blocks to the first audio.
        fn until_active(&mut self, rest: usize) -> usize {
            let prefill = crate::audio::prefill_samples(AUDIO_RATE, 1);
            let mut first = None;
            for i in 1..=200 {
                self.block();
                let level = self.audio.slots();
                if level > rest {
                    first.get_or_insert(i);
                }
                let want = level > rest && level >= prefill;
                assert_eq!(self.active(), want, "block {i}, {level} samples");
                if want {
                    return first.unwrap_or(i);
                }
            }
            panic!("the flag is not set");
        }
    }

    impl Drop for TestWorker {
        fn drop(&mut self) {
            self.ctrl.take();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// The activity flag of the audio output is set when the audio of an activity has filled
    /// the buffer to the prefill, not by Start, and cleared by Stop, also when the next activity
    /// starts at once.
    #[test]
    fn worker_audio_flag_set_by_prefill() {
        let mut w = TestWorker::new();
        w.block();
        w.start(Modulation::Nfm);
        // The delay line (fade + tail) and the filter warm-up: tens of milliseconds.
        let first = w.until_active(0);
        assert!(first > 10, "audio after {first} blocks");
        // Set for the rest of the activity, also with a low buffer.
        for _ in 0..20 {
            w.take_audio();
            w.block();
            assert!(w.active());
        }
        w.take_audio();
        w.stop_and_wait();
        // A quick return: the rest of the previous activity, sent at Stop, is in the buffer.
        let rest = w.audio.slots();
        assert!(rest > 0, "no rest of the previous activity");
        w.start(Modulation::Nfm);
        let first = w.until_active(rest);
        assert!(first > 10, "audio after {first} blocks");
        // With more than the prefill left the flag still waits for the new audio.
        w.stop_and_wait();
        let rest = w.audio.slots();
        assert!(rest > crate::audio::prefill_samples(AUDIO_RATE, 1));
        w.start(Modulation::Nfm);
        let first = w.until_active(rest);
        assert!(first > 10, "audio after {first} blocks");
    }

    /// Digi sends no local audio and never sets the flag.
    #[test]
    fn worker_audio_flag_never_set_in_digi() {
        let mut w = TestWorker::new();
        w.start(Modulation::Digi);
        for _ in 0..200 {
            w.block();
            assert!(!w.active());
        }
        assert_eq!(w.take_audio(), 0);
        w.stop();
        w.block();
        assert!(!w.active());
    }

    /// The DSP thread and the mixer of the output in step: the sound card takes 10 ms of audio
    /// every 10 ms of the IQ stream. The times are exact, no matter how fast the test runs.
    struct Chain {
        w: TestWorker,
        out: crate::audio::tests::TestOutput,
        ms: usize,
    }

    impl Chain {
        const CALLBACK_MS: usize = 10;

        fn new() -> Self {
            let mut w = TestWorker::new();
            let (_, unused) = rtrb::RingBuffer::new(1);
            let rx = std::mem::replace(&mut w.audio, unused);
            let out = crate::audio::tests::TestOutput::new(rx, w.active.clone());
            Chain { w, out, ms: 0 }
        }

        /// Time passes, with the receiver sending samples to the DSP thread or not. Returns the
        /// number of callbacks that played something.
        fn run(&mut self, ms: usize, iq: bool) -> usize {
            let mut played = 0;
            let end = self.ms + ms;
            while self.ms < end {
                // To the next callback, or to the end.
                let step = (Self::CALLBACK_MS - self.ms % Self::CALLBACK_MS).min(end - self.ms);
                if iq {
                    self.w.blocks(step);
                }
                self.ms += step;
                if self.ms.is_multiple_of(Self::CALLBACK_MS) {
                    let n = (AUDIO_RATE / 1000.0) as usize * Self::CALLBACK_MS;
                    played += usize::from(self.out.callback(n).iter().any(|&s| s != 0.0));
                }
            }
            played
        }
    }

    /// A flapping signal: the pauses of every length around the time in which the rest of the
    /// previous activity plays out. The new audio then comes just before the buffer runs empty
    /// and plays without the prefill; running empty is not an underrun.
    #[test]
    fn flapping_signal_counts_no_underruns() {
        let mut c = Chain::new();
        let mut counted = Vec::new();
        for pause in 30..=80 {
            let before = c.out.underruns();
            c.w.start(Modulation::Nfm);
            assert!(c.run(153, true) > 0, "nothing played");
            c.w.stop_and_wait();
            c.run(pause, false);
            if c.out.underruns() > before {
                counted.push(pause);
            }
        }
        assert!(
            counted.is_empty(),
            "underruns before the pauses {counted:?} ms"
        );
    }

    /// The audio missing in the middle of an activity is still counted, once per gap, in a
    /// first activity and after a quick return.
    #[test]
    fn missing_audio_counts_underruns() {
        let mut c = Chain::new();
        for activity in 0..2 {
            c.w.start(Modulation::Nfm);
            c.run(300, true);
            for gap in 1..=2 {
                c.run(150, false);
                assert_eq!(c.out.underruns(), activity * 2 + gap);
                c.run(200, true);
            }
            c.w.stop_and_wait();
            c.run(60, false);
        }
        assert_eq!(c.out.underruns(), 4);
    }

    /// Throughput of the old and the new channelizer at 6 MSps (`cargo test --release --
    /// --ignored --nocapture throughput`).
    #[test]
    #[ignore]
    fn throughput() {
        let fs = 6_000_000.0;
        let input = signal(fs, 6_000_000, &[(1_200_000.0, 0.5)], 0.05, 0.0);
        let mut old = RefChannelizer::new(fs, 12_500.0).unwrap();
        old.start(1_200_000.0, fs);
        let t = std::time::Instant::now();
        let n = input.iter().filter_map(|&x| old.push(x)).count();
        let old_s = t.elapsed().as_secs_f64();
        let mut new = Channelizer::new(fs, 12_500.0, 12_500.0).unwrap();
        new.start(1_200_000.0, fs);
        let t = std::time::Instant::now();
        let mut m = 0;
        for b in input.chunks(32_768) {
            new.process(b, |_| m += 1);
        }
        let new_s = t.elapsed().as_secs_f64();
        assert_eq!(n, m);
        println!(
            "channelizer 6 MSps: old {:.1} MS/s, new {:.1} MS/s",
            input.len() as f64 / old_s / 1e6,
            input.len() as f64 / new_s / 1e6
        );
    }

    #[test]
    fn resampler_keeps_tone() {
        let mut r = Resampler::new(48_387.0, 48_000.0);
        let mut out = Vec::new();
        for i in 0..48_387 {
            let x = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_387.0).sin() as f32;
            r.push(x, |y| out.push(y));
        }
        assert!((out.len() as i64 - 48_000).abs() <= 2, "{}", out.len());
        let peak = out[1000..].iter().fold(0.0f32, |m, &y| m.max(y.abs()));
        assert!((peak - 1.0).abs() < 0.01, "{peak}");
    }
}
