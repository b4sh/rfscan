mod activity;
mod airband;
mod audio;
mod audio_dsp;
mod bench;
mod calibrate;
mod channel_db;
mod cli;
mod config;
mod demod;
mod detector;
mod device;
mod digi_tcp;
mod digi_voice;
mod dsd_fme;
mod events;
mod exclusions;
mod help;
mod log;
mod paths;
mod plan;
mod ranges;
mod record;
mod recorder;
mod recordings;
mod scan_list;
mod scanner;
mod ui;
mod web;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use num_complex::Complex;

use cli::Cli;
use device::soapy::{SoapySource, list_devices};
use device::{IqBuffer, ReadOutcome, SdrSource};
use log::{Level, Log};

/// Timeout of a single stream read.
const READ_TIMEOUT_US: i64 = 100_000;
/// Set by Ctrl+C: loops end normally and the activity log is saved.
static STOP: AtomicBool = AtomicBool::new(false);
/// IQ buffer capacity between the scanner and the DSP thread (seconds of samples).
const IQ_BUFFER_S: f64 = 0.25;
/// Measurement time for hit confirmation (`--confirm`): longer than a TDMA frame (DMR 60 ms), so
/// a bursty signal is not rejected.
const CONFIRM_S: f64 = 0.06;
/// Capacity of the scanner -> TUI event queue (events beyond it are dropped).
const UI_EVENT_QUEUE: usize = 1024;
/// Tolerance for matching a channel file name in the activity report.
const REPORT_NAME_TOLERANCE_HZ: u64 = 4_000;
/// How often to print the power.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Sums for the mean power and the DC component over one report period.
#[derive(Default)]
struct PowerAcc {
    power: f64,
    i: f64,
    q: f64,
    n: u64,
}

impl PowerAcc {
    fn add(&mut self, i: f32, q: f32) {
        let (i, q) = (i as f64, q as f64);
        self.power += i * i + q * q;
        self.i += i;
        self.q += q;
        self.n += 1;
    }

    /// Mean power in dBFS (full-scale complex signal = 0 dBFS).
    fn power_dbfs(&self) -> f64 {
        db(self.power / self.n.max(1) as f64)
    }

    /// DC component power in dBFS.
    fn dc_dbfs(&self) -> f64 {
        let n = self.n.max(1) as f64;
        let (i, q) = (self.i / n, self.q / n);
        db(i * i + q * q)
    }
}

fn db(p: f64) -> f64 {
    10.0 * p.max(1e-30).log10()
}

/// Normalizes `n` samples from the buffer to ±1 according to the full scale and adds them to the
/// sums.
fn accumulate(buf: &IqBuffer, n: usize, full_scale: f64, acc: &mut PowerAcc) {
    let k = (1.0 / full_scale) as f32;
    match buf {
        // Unsigned format: zero lies in the middle of the range (128 for 8 bits).
        // To be checked on a real signal (DC component in the report).
        IqBuffer::Cu8(b) => {
            for s in &b[..n] {
                acc.add((s.re as f32 - 128.0) * k, (s.im as f32 - 128.0) * k);
            }
        }
        IqBuffer::Cs8(b) => {
            for s in &b[..n] {
                acc.add(s.re as f32 * k, s.im as f32 * k);
            }
        }
        IqBuffer::Cs16(b) => {
            for s in &b[..n] {
                acc.add(s.re as f32 * k, s.im as f32 * k);
            }
        }
        IqBuffer::Cf32(b) => {
            for &Complex { re, im } in &b[..n] {
                acc.add(re * k, im * k);
            }
        }
    }
}

/// Default benchmark time when --duration is not given.
const BENCH_DEFAULT_DURATION: Duration = Duration::from_secs(10);
/// Typical maximum NFM channel width; above it only a warning.
const BW_WARN_HZ: f64 = 25_000.0;
/// Default AM channel width and grid step: 8.33 kHz, i.e. exactly 25/3 kHz (the airband
/// channel grid used in Europe, user decision).
const AM_DEFAULT_BW_HZ: f64 = 25_000.0 / 3.0;
const AM_DEFAULT_STEP_HZ: u64 = 8_333;
/// Default NFM grid step.
const NFM_DEFAULT_STEP_HZ: u64 = 12_500;
/// Range scanned when no mode is chosen (step and bw from --step/--bw, default 12.5 kHz).
const DEFAULT_RANGE: (u64, u64) = (144_000_000, 146_000_000);

/// Default width of a listed channel: 12.5 kHz for NFM and digi, 8.33 kHz for AM (user
/// decision).
fn default_channel_bw(mode: plan::Modulation) -> f64 {
    match mode {
        plan::Modulation::Nfm | plan::Modulation::Digi => plan::DIGI_BW_HZ,
        plan::Modulation::Am => AM_DEFAULT_BW_HZ,
    }
}

/// The default sample rate: the highest listed one; without a list the highest upper limit of
/// the ranges (a list wins even when a range reaches higher: the listed rates are the ones the
/// driver recommends).
fn default_sample_rate(list: &[f64], ranges: &[(f64, f64)]) -> Option<f64> {
    list.last()
        .copied()
        .or_else(|| ranges.iter().map(|r| r.1).reduce(f64::max))
}

/// Width of a listed channel in `mode`: its own `bw=`, then the channel file `bw=`, then `--bw`,
/// then the mode default.
fn list_channel_bw(
    own: Option<u64>,
    file: Option<u64>,
    cli: Option<u64>,
    mode: plan::Modulation,
) -> f64 {
    own.or(file)
        .or(cli)
        .map_or(default_channel_bw(mode), |b| b as f64)
}

/// Channel file, always loaded. Without a configuration directory and without
/// `--channels-file` the database is empty, unless the file is the only source of channels
/// (`required`).
fn load_channel_db(
    log: &mut Log,
    cli: &Cli,
    required: bool,
) -> anyhow::Result<Vec<channel_db::ChannelEntry>> {
    let path = match cli.channels_file.clone().or_else(channel_db::default_path) {
        Some(p) => p,
        None if required => {
            bail!(
                "cannot determine the user's home directory (for ~/.config/rfscan), use --channels-file"
            )
        }
        None => return Ok(Vec::new()),
    };
    let (entries, warnings) = channel_db::load(&path).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        logwarn!(log, "WARNING: {}: {w}", path.display());
    }
    logln!(
        log,
        Level::Debug,
        "channel file: {} ({} entries)",
        path.display(),
        entries.len()
    );
    Ok(entries)
}

/// `--digi` or `--digi-tcp`: digi channels are scanned.
fn digi_on(cli: &Cli) -> bool {
    cli.digi || cli.digi_tcp.is_some()
}

/// An explicit `digi` mode on the command line without `--digi` or `--digi-tcp` is a
/// configuration error.
fn check_explicit_digi(cli: &Cli) -> anyhow::Result<()> {
    if digi_on(cli) {
        return Ok(());
    }
    let digi = Some(plan::Modulation::Digi);
    let in_ranges = cli.scan_range.iter().any(|r| r.mode == digi);
    let in_channels = cli
        .scan_channels
        .as_ref()
        .and_then(|l| l.as_ref())
        .is_some_and(|l| l.0.iter().any(|c| c.mode == digi));
    if cli.mode == digi || in_ranges || in_channels {
        bail!(
            "digi mode requires DSD-FME: add --digi (DSD-FME started by rfscan), or --digi-tcp 7355 and then run dsd-fme -i tcp:127.0.0.1:7355"
        );
    }
    Ok(())
}

/// Range channel width: from the range, then `--bw`, then equal to the step (every mode).
fn range_bw(range: Option<u64>, cli: Option<u64>, step_hz: f64) -> f64 {
    range.or(cli).map_or(step_hz, |b| b as f64)
}

/// Names, modes and `bw=` from the channel file for range channels: matching within
/// half a step, the file mode takes precedence over the range suffix, the file `bw=` changes
/// only the demodulator filter and only when the range has no `bw=` of its own. The detector
/// keeps the range `bw`. Returns warnings for entries off the range grid: the scanner listens on
/// the grid channel, not on the entry's frequency.
fn apply_channel_db(
    plan: &mut plan::ScanPlan,
    entries: &[channel_db::ChannelEntry],
) -> Vec<String> {
    let mut warnings = Vec::new();
    for ch in &mut plan.channels {
        let Some(e) = channel_db::nearest(entries, ch.freq, ch.spacing / 2.0) else {
            continue;
        };
        // Above OFF_GRID of the step: not a rounding difference (e.g. 8.33 kHz channels).
        let off = e.freq as f64 - ch.freq as f64;
        if off.abs() > OFF_GRID * ch.spacing {
            warnings.push(format!(
                "WARNING: channel file: {:.6} MHz{} is {:+.1} kHz off the range grid, the scanner listens on the nearest channel {:.6} MHz (change the range start or step to include it)",
                e.freq as f64 / 1e6,
                e.name
                    .as_deref()
                    .map_or(String::new(), |n| format!(" \"{n}\"")),
                off / 1e3,
                ch.freq as f64 / 1e6,
            ));
        }
        ch.name = e.name.clone();
        ch.raster25 = e.raster25;
        if let Some(m) = e.mode {
            ch.mode = m;
        }
        // Without a file bw= the demodulator keeps the range bw (by default the step, in
        // every mode).
        if let (false, Some(b)) = (ch.bw_explicit, e.bw) {
            ch.demod_bw = b as f64;
        }
        // Switched to digi live, the channel gets the same width as with a digi entry.
        ch.digi_bw = ch.demod_bw;
    }
    warnings
}

/// A channel file entry farther than this fraction of the step from the range grid channel gets
/// a warning (`apply_channel_db`).
const OFF_GRID: f64 = 0.01;

/// Checks the channel bw: an error when wider than the window; a warning above 25 kHz in NFM
/// and digi.
fn check_bw(
    log: &mut Log,
    what: &str,
    mode: plan::Modulation,
    bw: f64,
    width: u64,
) -> anyhow::Result<()> {
    if bw > width as f64 {
        bail!(
            "{what}: bw {} kHz is wider than the usable window band {} kHz",
            bw / 1e3,
            width as f64 / 1e3
        );
    }
    if let Some(w) = wide_bw_warning(mode, bw) {
        logwarn!(log, "WARNING: {what}: {w}");
    }
    Ok(())
}

/// The warning for a `bw` above 25 kHz in NFM or digi (wideband FM is not supported); AM may be
/// wider.
fn wide_bw_warning(mode: plan::Modulation, bw: f64) -> Option<String> {
    (mode != plan::Modulation::Am && bw > BW_WARN_HZ).then(|| {
        format!(
            "bw {} kHz above 25 kHz is unusual for {} (WFM is not supported)",
            bw / 1e3,
            mode.name()
        )
    })
}

/// Channels of the --scan-channels mode (from the command line list or from the channel file),
/// the digi channels skipped without a digi output (frequency, bw) and the channel file entries.
type ChannelSet = (
    Vec<plan::ChannelSpec>,
    Vec<(u64, f64)>,
    Vec<channel_db::ChannelEntry>,
);

/// Channels of the --scan-channels mode: from the command line list or from the channel file.
fn scan_channels(
    log: &mut Log,
    cli: &Cli,
    list: Option<&cli::ChannelList>,
) -> anyhow::Result<ChannelSet> {
    let default_mode = cli.mode.unwrap_or(plan::Modulation::Nfm);
    let entries = load_channel_db(log, cli, list.is_none())?;
    let mut specs = Vec::new();
    if let Some(list) = list {
        // Precedence: explicit channel fields, then the file entry, then --mode/--bw, then the
        // defaults.
        for c in &list.0 {
            let guess =
                c.bw.or(cli.bw)
                    .map_or(default_channel_bw(c.mode.unwrap_or(default_mode)), |b| {
                        b as f64
                    });
            let e = channel_db::nearest(&entries, c.freq, guess / 2.0);
            let mode = c.mode.or(e.and_then(|e| e.mode)).unwrap_or(default_mode);
            let file_bw = e.and_then(|e| e.bw);
            specs.push(plan::ChannelSpec {
                freq: c.freq,
                bw: list_channel_bw(c.bw, file_bw, cli.bw, mode),
                digi_bw: list_channel_bw(c.bw, file_bw, cli.bw, plan::Modulation::Digi),
                mode,
                name: e.and_then(|e| e.name.clone()),
                raster25: c.raster25 || e.is_some_and(|e| e.raster25),
            });
        }
    } else {
        for e in &entries {
            let mode = e.mode.unwrap_or(default_mode);
            specs.push(plan::ChannelSpec {
                freq: e.freq,
                bw: list_channel_bw(None, e.bw, cli.bw, mode),
                digi_bw: list_channel_bw(None, e.bw, cli.bw, plan::Modulation::Digi),
                mode,
                raster25: e.raster25,
                name: e.name.clone(),
            });
        }
    }
    // Without --digi or --digi-tcp digi channels (from the file only: explicit digi is an
    // error) are skipped.
    let mut skipped = Vec::new();
    if !digi_on(cli) {
        specs.retain(|s| {
            let digi = s.mode == plan::Modulation::Digi;
            if digi {
                skipped.push((s.freq, s.bw));
            }
            !digi
        });
        if !skipped.is_empty() {
            logln!(
                log,
                Level::Debug,
                "skipped {} digi channel(s) from the channel file (no --digi or --digi-tcp)",
                skipped.len()
            );
        }
    }
    if specs.is_empty() {
        bail!(
            "no channels to scan (the channel file is empty or has only digi channels without --digi or --digi-tcp; give a list: --scan-channels 145.5M,...)"
        );
    }
    Ok((specs, skipped, entries))
}

/// A range argument resolved: the step from the range, then --step, then the modulation default;
/// the bw from the range, then --bw, then the step.
fn resolve_range(cli: &Cli, a: &cli::RangeArg) -> plan::RangeSpec {
    let mode = a.mode.or(cli.mode).unwrap_or(plan::Modulation::Nfm);
    let step = plan::Step::from_hz(a.step.or(cli.step).unwrap_or(match mode {
        plan::Modulation::Nfm | plan::Modulation::Digi => NFM_DEFAULT_STEP_HZ,
        plan::Modulation::Am => AM_DEFAULT_STEP_HZ,
    }));
    plan::RangeSpec {
        start: a.start,
        stop: a.stop,
        step,
        bw: range_bw(a.bw, cli.bw, step.hz()),
        bw_explicit: a.bw.is_some(),
        mode,
    }
}

/// Checks a range against the window band (an error) and warns about a bw below the step.
fn check_range(log: &mut Log, what: &str, r: &plan::RangeSpec, width: u64) -> anyhow::Result<()> {
    check_bw(log, what, r.mode, r.bw, width)?;
    if r.bw < r.step.hz() - 0.5 {
        logwarn!(
            log,
            "WARNING: {what}: bw {} kHz is smaller than the step {:.4} kHz: signals between channels will not be measured",
            r.bw / 1e3,
            r.step.hz() / 1e3
        );
    }
    Ok(())
}

/// The ranges of the range file that pass the range validation: the window band, the plan (DC
/// zone) and the device frequency range of every window. A range that fails it gives a warning
/// with its line number and is skipped.
fn file_ranges(
    cli: &Cli,
    src: &mut SoapySource,
    width: u64,
    log: &mut Log,
    path: &std::path::Path,
) -> anyhow::Result<Vec<(plan::RangeSpec, ranges::RangeEntry)>> {
    let (entries, warnings) = ranges::load(path).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        logwarn!(log, "WARNING: {}: {w}", path.display());
    }
    let mut out = Vec::new();
    for e in entries {
        let spec = resolve_range(cli, &e.arg());
        let what = format!("{}: line {}", path.display(), e.line);
        let checked = check_range(log, &what, &spec, width)
            .map_err(|e| e.to_string())
            .and_then(|()| plan::ranges_plan(&[spec], width, cli.dc_guard))
            .and_then(|p| {
                p.passes
                    .iter()
                    .flatten()
                    .try_for_each(|w| src.set_frequency(w.center as f64).map(|_| ()))
                    .map_err(|e| e.to_string())
            });
        match checked {
            Ok(()) => out.push((spec, e)),
            Err(err) => logwarn!(log, "WARNING: {what}: {err}; the range is skipped"),
        }
    }
    logln!(
        log,
        Level::Debug,
        "range file: {} ({} ranges)",
        path.display(),
        out.len()
    );
    Ok(out)
}

/// Builds the plan from the chosen mode (ranges, channels or the default range) and the scan list
/// of the session, prints the plan and checks every LO with the device. `files`: the range file
/// is read and the `off` marks apply (the scan); without it (one-time actions such as `--bench`)
/// only the command line ranges are used, and every item of the scan list is on.
fn prepare_plan(
    cli: &Cli,
    src: &mut SoapySource,
    rate: f64,
    log: &mut Log,
    files: bool,
) -> anyhow::Result<(plan::ScanPlan, scan_list::ScanList)> {
    let width = (cli.usable * rate).floor() as u64;
    check_explicit_digi(cli)?;
    let (plan, list) = if let Some(list) = &cli.scan_channels {
        let (specs, skipped, entries) = scan_channels(log, cli, list.as_ref())?;
        for c in &specs {
            check_bw(
                log,
                &format!("channel {:.6} MHz", c.freq as f64 / 1e6),
                c.mode,
                c.bw,
                width,
            )?;
        }
        logln!(log, Level::Debug, "mode: channels");
        let plan = plan::channels_plan(&specs, width, cli.dc_guard).map_err(anyhow::Error::msg)?;
        // Channel mode from the file: the `off` marks of the file. A command line list starts
        // with every channel on.
        let from_file = list.is_none() && files;
        let off = |f: u64| from_file && entries.iter().any(|e| e.freq == f && e.off);
        let skipped = if list.is_none() { skipped } else { Vec::new() };
        let path = cli.channels_file.clone().or_else(channel_db::default_path);
        let scan = scan_list::ScanList::channels(&plan, off, &skipped, from_file, path);
        (plan, scan)
    } else {
        let path = cli.ranges_file.clone().or_else(ranges::default_path);
        let from_file = match (&path, files) {
            (Some(p), true) => file_ranges(cli, src, width, log, p)?,
            _ => Vec::new(),
        };
        let mut from_cli = Vec::with_capacity(cli.scan_range.len());
        for a in &cli.scan_range {
            let r = resolve_range(cli, a);
            let what = format!("range {}-{} MHz", a.start as f64 / 1e6, a.stop as f64 / 1e6);
            check_range(log, &what, &r, width)?;
            from_cli.push(r);
        }
        let default = resolve_range(
            cli,
            &cli::RangeArg {
                start: DEFAULT_RANGE.0,
                stop: DEFAULT_RANGE.1,
                step: None,
                mode: None,
                bw: None,
            },
        );
        let source = if cli.scan_range_from_conf {
            scan_list::RangeSource::Conf
        } else {
            scan_list::RangeSource::CommandLine
        };
        let (session, warnings) = scan_list::merge_ranges(from_file, from_cli, source, default);
        for w in &warnings {
            logwarn!(log, "{w}");
        }
        scan_list::check_overlaps(&session).map_err(anyhow::Error::msg)?;
        if session[0].source == scan_list::RangeSource::Default {
            logln!(
                log,
                Level::Debug,
                "mode: ranges (default range: no range in the range file or --scan-range, no --scan-channels)"
            );
            check_range(log, "default range", &session[0].spec, width)?;
        } else {
            logln!(log, Level::Debug, "mode: ranges");
        }
        for r in &session {
            logln!(
                log,
                Level::Debug,
                "  range {}-{} MHz, step {:.4} kHz, bw {:.4} kHz, {}{}{}",
                r.spec.start as f64 / 1e6,
                r.spec.stop as f64 / 1e6,
                r.spec.step.hz() / 1e3,
                r.spec.bw / 1e3,
                r.spec.mode.name(),
                r.name
                    .as_deref()
                    .map_or(String::new(), |n| format!(" \"{n}\"")),
                if r.off && files { ", switched off" } else { "" }
            );
        }
        let specs: Vec<plan::RangeSpec> = session.iter().map(|r| r.spec).collect();
        let mut plan =
            plan::ranges_plan(&specs, width, cli.dc_guard).map_err(anyhow::Error::msg)?;
        let entries = load_channel_db(log, cli, false)?;
        for w in apply_channel_db(&mut plan, &entries) {
            logwarn!(log, "{w}");
        }
        let scan = scan_list::ScanList::ranges(&session, &plan, path);
        (plan, scan)
    };

    logln!(
        log,
        Level::Debug,
        "channels: {}, sample rate: {} MSps, usable {:.0}% = {} MHz, DC zone: {} channel(s) on each side of the LO, passes: {}",
        plan.total_channels(),
        rate / 1e6,
        cli.usable * 100.0,
        width as f64 / 1e6,
        cli.dc_guard,
        plan.passes.len()
    );
    logln!(log, Level::Debug, "receiver: {}", src.config_summary());
    // Check every center frequency with the device before the measurement loop.
    // The console gets the number of windows per pass, the window list goes to the file only.
    logln!(
        log,
        Level::Debug,
        "{}",
        plan.passes
            .iter()
            .enumerate()
            .map(|(p, pass)| format!(
                "pass {}: {} window{}",
                if p == 0 { 'A' } else { 'B' },
                pass.len(),
                if pass.len() == 1 { "" } else { "s" }
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (p, pass) in plan.passes.iter().enumerate() {
        let name = if p == 0 { 'A' } else { 'B' };
        logfile!(log, Level::Debug, "pass {name}: {} windows", pass.len());
        for (i, w) in pass.iter().enumerate() {
            let actual = src.set_frequency(w.center as f64)?;
            let note = if (actual - w.center as f64).abs() >= 1.0 {
                format!(" (tuner set {:.6} MHz)", actual / 1e6)
            } else {
                String::new()
            };
            let guard = match w.guard {
                Some((g0, g1)) => format!(
                    ", DC zone {:.6}-{:.6} MHz",
                    plan.channel(g0) as f64 / 1e6,
                    plan.channel(g1) as f64 / 1e6
                ),
                None => String::new(),
            };
            logfile!(
                log,
                Level::Debug,
                "  window {i:2}: LO {:.6} MHz, channels {:.6}-{:.6} MHz ({}, measured {}){guard}{note}",
                w.center as f64 / 1e6,
                w.first_channel as f64 / 1e6,
                w.last_channel as f64 / 1e6,
                w.channels,
                w.measured
            );
        }
    }
    Ok((plan, list))
}

fn run_bench(cli: &Cli, src: &mut SoapySource, rate: f64, log: &mut Log) -> anyhow::Result<()> {
    let (plan, _) = prepare_plan(cli, src, rate, log, false)?;
    // Passes alternate: A, B, A, B...
    let windows: Vec<plan::Window> = plan.passes.concat();

    let cfg = bench::BenchConfig {
        settle_samples: (cli.settle * 1e-3 * rate).round() as usize,
        dwell_samples: ((cli.dwell * 1e-3 * rate).round() as usize).max(1),
        duration: cli
            .duration
            .map_or(BENCH_DEFAULT_DURATION, Duration::from_secs_f64),
        sample_rate: rate,
        window_hz: windows.iter().map(|w| plan.measured_hz(w)).collect(),
    };
    logln!(
        log,
        Level::Debug,
        "settle {} ms = {} samples, dwell {} ms = {} samples, read buffer {} samples, time {:.1} s",
        cli.settle,
        cfg.settle_samples,
        cli.dwell,
        cfg.dwell_samples,
        src.buffer_len(),
        cfg.duration.as_secs_f64()
    );
    let stdout = std::io::stdout();
    bench::run(src, &windows, &cfg, &mut stdout.lock())
}

/// `--fft-size`, or a bin not wider than 1/4 of the narrowest of: the range step and the channel
/// bw.
fn fft_size(cli: &Cli, plan: &plan::ScanPlan, rate: f64) -> usize {
    let resolution = plan
        .channels
        .iter()
        .map(|c| c.bw.min(c.spacing))
        .fold(f64::INFINITY, f64::min);
    match cli.fft_size {
        Some(n) => n,
        None => ((rate / (resolution / 4.0)).ceil() as usize).next_power_of_two(),
    }
}

/// A calibrated settle above this (ms) gives a hint about the stream buffers.
const LONG_SETTLE_HINT_MS: f64 = 30.0;

/// Stream read timeout of the recording.
const RECORD_READ_TIMEOUT_US: i64 = 100_000;
/// How often the recording prints its progress.
const RECORD_STATUS_INTERVAL: Duration = Duration::from_secs(10);

/// `--record-iq DIR`: records the raw IQ stream of the one channel of
/// `--scan-channels` to WAV files, tuned as for scanning it, until Ctrl+C or `--duration`.
fn run_record(
    cli: &Cli,
    src: &mut SoapySource,
    rate: f64,
    dir: &std::path::Path,
    log: &mut Log,
) -> anyhow::Result<()> {
    let (plan, _) = prepare_plan(cli, src, rate, log, false)?;
    let (Some(window), Some(channel)) = (
        plan.passes.first().and_then(|p| p.first()),
        plan.channels.first(),
    ) else {
        bail!("--record-iq: the plan contains no channel");
    };
    let lo = src.set_frequency(window.center as f64)?.round() as u64;
    let (format, _) = src.stream_format();
    logln!(
        log,
        Level::Info,
        "recording: channel {} MHz, LO {} MHz (the file's center frequency), {} MSps {}, {:.1} MB/s, to {}",
        activity::format_mhz(channel.freq),
        activity::format_mhz(lo),
        rate / 1e6,
        format.name(),
        rate * record::bytes_per_sample(format) as f64 / 1e6,
        dir.display()
    );
    let mut rec = record::Recorder::new(dir, lo, rate, format);
    let mut buf = IqBuffer::new(format, src.buffer_len());
    let len = src.buffer_len();
    let deadline = cli.duration.map(Duration::from_secs_f64);
    let mut overflows: u64 = 0;
    src.start()?;
    let start = Instant::now();
    let mut status_at = start + RECORD_STATUS_INTERVAL;
    let result = loop {
        let now = Instant::now();
        if STOP.load(Ordering::Relaxed) || deadline.is_some_and(|d| now - start >= d) {
            break Ok(());
        }
        match src.read(&mut buf, len, RECORD_READ_TIMEOUT_US)? {
            ReadOutcome::Samples(n) => match rec.write(&buf, n) {
                Ok(Some(path)) => logev!(log, Level::Info, now, "recording to {}", path.display()),
                Ok(None) => {}
                Err(e) => break Err(anyhow::anyhow!("--record-iq: {e}")),
            },
            ReadOutcome::Overflow => overflows += 1,
            ReadOutcome::Timeout => {}
        }
        if now >= status_at {
            logev!(
                log,
                Level::Debug,
                now,
                "recording {:.0} s  {:.1} MB  overflows {overflows}",
                (now - start).as_secs_f64(),
                rec.total_bytes as f64 / 1e6
            );
            status_at = now + RECORD_STATUS_INTERVAL;
        }
    };
    // The sizes and the stop time go into the last file also after an error.
    let finished = rec.finish();
    logln!(
        log,
        Level::Info,
        "recording finished: {:.1} s, {:.1} MB in {} file(s)",
        start.elapsed().as_secs_f64(),
        rec.total_bytes as f64 / 1e6,
        rec.files.len()
    );
    if overflows > 0 {
        logwarn!(
            log,
            "WARNING: {overflows} stream overflow(s): samples were lost and the recording has gaps (lower --sample-rate or use a faster disk)"
        );
    }
    result?;
    finished.map_err(anyhow::Error::msg)
}

/// `--calibrate`: measures --settle, then asks whether to save it to the configuration
/// file.
fn run_calibrate(cli: &Cli, src: &mut SoapySource, rate: f64, log: &mut Log) -> anyhow::Result<()> {
    let (plan, _) = prepare_plan(cli, src, rate, log, false)?;
    let setup = calibrate::Setup {
        fft_size: fft_size(cli, &plan, rate),
        dc_mask: cli.dc_mask,
        usable_hz: (cli.usable * rate).floor(),
        rate,
        full_scale: src.stream_format().1,
        dwell_ms: cli.dwell,
        budget: cli
            .duration
            .map_or(calibrate::DEFAULT_BUDGET, Duration::from_secs_f64),
    };
    println!(
        "\ncalibration of --settle: up to about {:.0} s with the antenna connected; Ctrl+C stops it without saving",
        setup.budget.as_secs_f64()
    );
    let stdout = std::io::stdout();
    let settle = calibrate::run(src, &plan, &setup, &mut stdout.lock())?;

    println!();
    let Some(ms) = settle else {
        println!(
            "settle: not measured (now {} ms), nothing to save",
            cli.settle
        );
        return Ok(());
    };
    println!("settle: {ms} ms (now {} ms)", cli.settle);
    if ms > LONG_SETTLE_HINT_MS && !src.stream_arg_keys().is_empty() {
        println!(
            "hint: a long settle often comes from large stream buffers of the driver; smaller ones may shorten it. Stream arguments of this driver (--stream-args, details in --list-devices): {}. See the README for settings found for some receivers, then run --calibrate again.",
            src.stream_arg_keys().join(", ")
        );
    }
    let values = [("settle", ms.to_string())];
    let path = match &cli.config {
        Some(p) => p.clone(),
        None => config::default_path().context("cannot determine the user's home directory")?,
    };
    print!("Save to {}? [y/n] ", path.display());
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if STOP.load(Ordering::Relaxed) || !answer.trim().eq_ignore_ascii_case("y") {
        println!("nothing saved");
        return Ok(());
    }
    config::set_values(&path, cli.config.is_none(), &values).map_err(anyhow::Error::msg)?;
    println!("saved to {}", path.display());
    Ok(())
}

fn run_scan(cli: &Cli, src: &mut SoapySource, rate: f64, log: &mut Log) -> anyhow::Result<()> {
    // DSD-FME is found before anything else starts: without it --digi ends here.
    let dsd_exe = if cli.digi {
        Some(dsd_fme::locate(cli.dsd_fme.as_deref()).map_err(anyhow::Error::msg)?)
    } else {
        None
    };
    // --dsd-fme-logs is not created: a mistyped directory would scatter the logs.
    if let Some(dir) = &cli.dsd_fme_logs
        && !dir.is_dir()
    {
        bail!(
            "--dsd-fme-logs: the directory {} does not exist",
            dir.display()
        );
    }
    let (plan, scan) = prepare_plan(cli, src, rate, log, true)?;
    let fft_size = fft_size(cli, &plan, rate);
    let dwell_samples = cli.dwell * 1e-3 * rate;
    let frames = ((dwell_samples / fft_size as f64).round() as usize).max(1);
    let det_cfg = detector::DetectorConfig {
        fft_size,
        frames,
        dc_mask: cli.dc_mask,
        sample_rate: rate,
        usable_hz: (cli.usable * rate).floor(),
    };
    let mut det = detector::Detector::new(&plan, &det_cfg).map_err(anyhow::Error::msg)?;

    let settle_samples = (cli.settle * 1e-3 * rate).round() as usize;
    logln!(
        log,
        Level::Debug,
        "FFT {fft_size} (bin {:.1} Hz), frames per window {frames} ({} samples = {:.3} ms), DC mask ±{} bin(s), settle {} ms = {settle_samples} samples",
        rate / fft_size as f64,
        det.samples_needed(),
        det.samples_needed() as f64 / rate * 1e3,
        cli.dc_mask,
        cli.settle
    );
    logln!(
        log,
        Level::Debug,
        "threshold: SNR >= {} dB{}",
        cli.squelch_snr,
        cli.squelch_abs
            .map_or(String::new(), |a| format!(", power >= {a} dBFS"))
    );

    // Exclusions: the file (persistent) and --exclude (temporary), the channel mask built once.
    let exclude_path = match &cli.exclude_file {
        Some(p) => p.clone(),
        None => exclusions::default_path().context(
            "cannot determine the user's home directory (for ~/.config/rfscan), use --exclude-file",
        )?,
    };
    let (mut excl, warnings) =
        exclusions::Exclusions::load(&exclude_path).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        logwarn!(log, "WARNING: {}: {w}", exclude_path.display());
    }
    if let Some(list) = &cli.exclude {
        excl.add_cli(list).map_err(anyhow::Error::msg)?;
    }
    // Without --digi or --digi-tcp digi channels from the channel file are masked like exclusions
    //, temporarily and without writing to the exclusion file.
    let digi_masked: Vec<bool> = plan
        .channels
        .iter()
        .map(|ch| !digi_on(cli) && ch.mode == plan::Modulation::Digi)
        .collect();
    let skipped = digi_masked.iter().filter(|&&m| m).count();
    if skipped > 0 {
        logln!(
            log,
            Level::Debug,
            "skipped {skipped} digi channel(s) from the channel file (no --digi or --digi-tcp)"
        );
    }
    let (from_file, from_cli) = (excl.entries.len(), excl.temp.len());
    let mut exclusions = scanner::ExclusionCtl::new(
        excl,
        exclude_path.clone(),
        digi_masked,
        cli.exclude_wide,
        &plan,
    );
    logln!(
        log,
        Level::Debug,
        "exclusions: {} ({from_file} entries from the file, {from_cli} from --exclude), masked channels: {}",
        exclude_path.display(),
        exclusions.masked_channels()
    );
    // The scan list: how many items are switched off at the start.
    let (on, all) = scan.counts();
    let what = match scan.kind {
        scan_list::ListKind::Ranges => "ranges",
        scan_list::ListKind::Channels => "channels",
    };
    logln!(
        log,
        if on < all { Level::Info } else { Level::Debug },
        "scan list: {on} of {all} {what} on{}",
        if on < all {
            format!(", {} disabled", all - on)
        } else {
            String::new()
        }
    );
    let scan: scan_list::SharedScanList = Arc::new(Mutex::new(scan));
    logln!(
        log,
        Level::Debug,
        "hysteresis {} dB (leaving Locked at SNR < {} dB), pause {} s, digi hold {} ms",
        cli.hysteresis,
        cli.squelch_snr - cli.hysteresis,
        cli.pause,
        cli.digi_hold
    );

    let cfg = scanner::ScanConfig {
        settle_samples,
        squelch_snr: cli.squelch_snr,
        squelch_abs: cli.squelch_abs,
        hysteresis: cli.hysteresis,
        pause: Duration::from_secs_f64(cli.pause),
        digi_hold: Duration::from_millis(cli.digi_hold),
        duration: cli.duration.map(Duration::from_secs_f64),
        confirm: cli.confirm,
        confirm_blocks: ((CONFIRM_S * rate) / det.samples_needed() as f64)
            .ceil()
            .max(1.0) as usize,
        usable_hz: cli.usable * rate,
    };
    // Activity log.
    let (activity, activity_path) = open_activity(cli, log)?;

    // Audio output and the DSP thread (demodulation in the Locked state). With --local-audio off
    // nothing is played locally; the web GUI gets the mix either way.
    if !cli.local_audio && cli.audio_device.is_some() {
        logwarn!(
            log,
            "WARNING: --audio-device is ignored with --local-audio off"
        );
    }
    // Warnings of the audio output and the web server: written to the log by the scanner.
    let (warnings, warn_queue) = log::Warnings::new();
    let audio::Opened {
        out,
        audio: audio_tx,
        voice: voice_tx,
        web: web_audio,
        rec: rec_tap,
        playback: playback_tx,
    } = audio::AudioOut::open(
        cli.audio_device.as_deref(),
        cli.local_audio,
        cli.web_gui.0.is_some(),
        cli.record_dir.is_some(),
        &warnings,
    )
    .map_err(anyhow::Error::msg)?;
    // Audio recording of the channels marked `rec` (--record-dir). The list is shared with the
    // interfaces, which switch it.
    let channels_path = cli.channels_file.clone().or_else(channel_db::default_path);
    let rec_list: recorder::RecList = Arc::new(Mutex::new(
        channels_path
            .as_deref()
            .and_then(|p| channel_db::load(p).ok())
            .map(|(entries, _)| entries.iter().filter(|e| e.rec).map(|e| e.freq).collect())
            .unwrap_or_default(),
    ));
    // The list of recordings (read again now and then) and their playback on the local output.
    let library = cli
        .record_dir
        .as_deref()
        .map(|d| Arc::new(Mutex::new(recordings::Library::scan(d))));
    let _refresher = match &library {
        Some(lib) => Some(recordings::Refresher::start(lib.clone()).map_err(anyhow::Error::msg)?),
        None => None,
    };
    let player = match playback_tx {
        Some(ring) => Some(Arc::new(
            recordings::Player::start(ring, out.playback_active.clone(), out.rate)
                .map_err(anyhow::Error::msg)?,
        )),
        None => None,
    };
    let rec = match (&cli.record_dir, rec_tap) {
        (Some(dir), Some(tap)) => {
            let r = recorder::start(
                recorder::Config {
                    dir: dir.clone(),
                    rate: out.rate,
                    channels_path: channels_path.clone(),
                    disk_limit: recorder::DISK_LIMIT,
                    library: library.clone(),
                },
                tap,
                rec_list.clone(),
            )
            .map_err(anyhow::Error::msg)?;
            logln!(
                log,
                Level::Debug,
                "recording: {} ({} channel(s) marked rec)",
                dir.display(),
                rec_list.lock().map_or(0, |l| l.len())
            );
            Some(r)
        }
        _ => None,
    };
    // Digi output: listening from startup, an error (e.g. a busy port) ends the program
    //. With --digi on a port chosen by the system, for the DSD-FME started below.
    let digi_addr = match (cli.digi, cli.digi_tcp) {
        (true, _) => Some(std::net::SocketAddr::from(([127, 0, 0, 1], 0))),
        (false, addr) => addr,
    };
    let (digi, digi_input) = match digi_addr {
        Some(addr) => {
            let (server, input) = digi_tcp::start(addr).map_err(anyhow::Error::msg)?;
            if !addr.ip().is_loopback() {
                logwarn!(
                    log,
                    "WARNING: --digi-tcp {addr}: a non-loopback address, the digi stream is reachable from the network"
                );
            }
            if cli.digi {
                logln!(
                    log,
                    Level::Debug,
                    "digi output: listening on {} (PCM s16le mono 48 kHz, gain {} dB) for DSD-FME",
                    server.addr,
                    cli.digi_gain
                );
            } else {
                logln!(
                    log,
                    Level::Debug,
                    "digi output: listening on {} (PCM s16le mono 48 kHz, gain {} dB); now run: dsd-fme -i tcp:{}",
                    server.addr,
                    cli.digi_gain,
                    server.addr
                );
            }
            (Some(server), Some(input))
        }
        None => (None, None),
    };
    // Decoded voice from DSD-FME over UDP.
    let voice_addr = if cli.digi {
        Some(cli::VoiceAddr {
            addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            rate: None,
        })
    } else {
        cli.digi_audio_udp
    };
    let voice = match voice_addr {
        Some(v) => {
            let r = digi_voice::start(v.addr, v.rate, out.rate, voice_tx)
                .map_err(anyhow::Error::msg)?;
            logln!(
                log,
                Level::Debug,
                "digi voice: receiving on UDP {} (s16le mono, sample rate {})",
                r.addr,
                v.rate
                    .map_or("estimated from the stream".to_string(), |r| format!(
                        "{r} Hz"
                    ))
            );
            Some(r)
        }
        None => None,
    };
    // DSD-FME started and supervised by rfscan (--digi).
    let dsd = match (dsd_exe, &digi, &voice) {
        (Some(exe), Some(server), Some(v)) => {
            let dir = match &cli.dsd_fme_logs {
                Some(dir) => dir.clone(),
                None => {
                    let dir = paths::config_dir().context(
                        "cannot determine the user's home directory (for ~/.config/rfscan)",
                    )?;
                    std::fs::create_dir_all(&dir)
                        .with_context(|| format!("cannot create {}", dir.display()))?;
                    dir
                }
            };
            let dsd_cfg = dsd_fme::DsdConfig {
                exe,
                args: cli
                    .dsd_fme_args
                    .split_whitespace()
                    .map(String::from)
                    .collect(),
                tcp: server.addr,
                udp: v.addr,
                log_path: dir.join("dsd-fme.log"),
                events_path: dir.join("dsd-fme-events.log"),
            };
            logln!(
                log,
                Level::Info,
                "DSD-FME: {} {} (console output: {})",
                dsd_cfg.exe.display(),
                dsd_cfg.command_args().join(" "),
                dsd_cfg.log_path.display()
            );
            Some(dsd_fme::start(dsd_cfg, server.event_sender.clone()).map_err(anyhow::Error::msg)?)
        }
        _ => None,
    };
    // Channel chains for every width a channel can get, also after its mode is changed from the
    // TUI (`[l]` with `[Tab] digi`): the plan widths, the widths without the channel file and
    // the digi width.
    // Each with the detection width of the channel, which the DSP thread measures for the
    // scanner.
    let mut widths: Vec<(f64, f64)> = plan
        .channels
        .iter()
        .flat_map(|c| [(c.demod_bw, c.bw), (c.base.1, c.bw), (c.digi_bw, c.bw)])
        .collect();
    widths.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    widths.dedup();
    let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
    let (report_tx, report_rx) = crossbeam_channel::bounded(64);
    // Levels of about a second of blocks: the scanner reads them after every block.
    let (level_tx, level_rx) =
        crossbeam_channel::bounded((rate / det.samples_needed() as f64).ceil() as usize + 16);
    let iq_capacity = ((IQ_BUFFER_S * rate) as usize).max(4 * det.samples_needed());
    let (iq_tx, iq_rx) = rtrb::RingBuffer::new(iq_capacity);
    let nr = Arc::new(std::sync::atomic::AtomicBool::new(cli.nr));
    let nr_strength = Arc::new(std::sync::atomic::AtomicU32::new(cli.nr_strength));
    let audio_cfg = audio_dsp::AudioDspConfig {
        band: cli.audio_band.0,
        agc: cli.agc,
        agc_target_db: cli.agc_target,
        agc_target_am_db: cli.agc_target_am,
        agc_max_gain_db: cli.agc_max_gain,
    };
    let worker = demod::spawn_worker(
        demod::WorkerConfig {
            sample_rate: rate,
            widths,
            meas_block: det.samples_needed(),
            levels: level_tx,
            deemph_us: cli.deemph.0,
            audio: audio_cfg,
            output_rate: out.rate,
            output_channels: out.channels,
            // Tail: the time to confirm the signal loss plus a margin for the measurement block
            // length, the levels arriving a block or two later and the filter delay.
            tail_max_s: scanner::EXIT_HOLD.as_secs_f64()
                + 6.0 * det.samples_needed() as f64 / rate
                + 0.005,
            digi_gain: 10f32.powf(cli.digi_gain / 20.0),
            nr: nr.clone(),
            nr_strength: nr_strength.clone(),
        },
        ctrl_rx,
        iq_rx,
        audio_tx,
        out.active.clone(),
        report_tx,
        digi_input,
    )
    .map_err(anyhow::Error::msg)?;
    logln!(
        log,
        Level::Debug,
        "audio: {} ({} Hz, {} channels), de-emphasis {}, noise reduction {}, filter {}, AGC {}",
        out.device,
        out.rate,
        out.channels,
        cli.deemph
            .0
            .map_or("off".to_string(), |us| format!("{us} µs")),
        if cli.nr {
            format!("rnnoise {}%", cli.nr_strength)
        } else {
            "off".to_string()
        },
        cli.audio_band
            .0
            .map_or("off".to_string(), |(lo, hi)| format!("{lo}-{hi} Hz")),
        if cli.agc {
            format!(
                "target NFM {} dBFS, AM {} dBFS, max {} dB",
                cli.agc_target, cli.agc_target_am, cli.agc_max_gain
            )
        } else {
            "off".to_string()
        }
    );

    // The console mode with the web GUI by default; the TUI with --tui, the web GUI off with
    // --web-gui off. Both read the same context and send the same commands.
    let tui = cli.tui;
    let ctx = (tui || cli.web_gui.0.is_some()).then(|| {
        let db_entries = cli
            .channels_file
            .clone()
            .or_else(channel_db::default_path)
            .and_then(|p| channel_db::load(&p).ok())
            .map(|(entries, _)| entries)
            .unwrap_or_default();
        ui::UiContext {
            device: short_device_name(src.description()),
            sample_rate: rate,
            gain: cli
                .gain
                .as_ref()
                .map_or("driver defaults".to_string(), |k| {
                    k.0.iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(",")
                }),
            ranges: range_labels(cli, &plan),
            window_range: plan
                .passes
                .iter()
                .flatten()
                .map(|w| plan.channels[w.first_index as usize].range)
                .collect(),
            window_span: plan
                .passes
                .iter()
                .flatten()
                .map(|w| (w.first_channel, w.last_channel))
                .collect(),
            window_names: plan
                .passes
                .iter()
                .enumerate()
                .flat_map(|(p, pass)| {
                    (0..pass.len()).map(move |i| format!("{}{i}", if p == 0 { 'A' } else { 'B' }))
                })
                .collect(),
            names: plan.channels.iter().map(|c| c.name.clone()).collect(),
            channel_db: db_entries
                .iter()
                .filter_map(|e| e.name.clone().map(|n| (e.freq, n)))
                .collect(),
            digi_db: db_entries
                .iter()
                .filter(|e| e.mode == Some(plan::Modulation::Digi))
                .map(|e| e.freq)
                .collect(),
            // Airband channels on the 25 kHz raster (channel file and command line).
            raster25: plan
                .channels
                .iter()
                .filter(|c| c.raster25)
                .map(|c| c.freq)
                .chain(db_entries.iter().filter(|e| e.raster25).map(|e| e.freq))
                .collect(),
            channels_path: cli.channels_file.clone().or_else(channel_db::default_path),
            channel_freqs: plan.channels.iter().map(|c| c.freq).collect(),
            activity: activity.clone(),
            activity_path: activity_path.clone(),
            exclusions: exclusions.shared.clone(),
            exclusions_path: exclude_path.clone(),
            muted: out.muted.clone(),
            nr: nr.clone(),
            nr_strength: nr_strength.clone(),
            underruns: out.underruns.clone(),
            digi: digi.as_ref().map(|d| (d.addr, d.stats.clone())),
            dsd: dsd.as_ref().map(|d| d.state.clone()),
            dsd_console: dsd.as_ref().map(|d| d.console.clone()),
            voice: voice.as_ref().map(|v| v.stats.clone()),
            rec_list: rec_list.clone(),
            recorder: rec.as_ref().map(|r| r.shared.clone()),
            recordings: library.clone(),
            player: player.clone(),
            scan_list: scan.clone(),
        }
    });
    let mut ui_link = None;
    let mut ui_thread = None;
    let mut web_server = None;
    if let Some(ctx) = ctx {
        let (ev_tx, ev_rx) = crossbeam_channel::bounded(UI_EVENT_QUEUE);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        // With both interfaces the scanner's events are copied to each of them by a thread of
        // its own, so the scanner loop stays unchanged.
        let (tui_rx, web_rx) = match (tui, cli.web_gui.0.is_some()) {
            (true, true) => {
                let (tui_tx, tui_rx) = crossbeam_channel::bounded(UI_EVENT_QUEUE);
                let (web_tx, web_rx) = crossbeam_channel::bounded(UI_EVENT_QUEUE);
                std::thread::Builder::new()
                    .name("rfscan-ui-events".into())
                    .spawn(move || {
                        for e in ev_rx {
                            let _ = tui_tx.try_send(e);
                            let _ = web_tx.try_send(e);
                        }
                    })
                    .context("cannot start the UI event thread")?;
                (Some(tui_rx), Some(web_rx))
            }
            (true, false) => (Some(ev_rx), None),
            _ => (None, Some(ev_rx)),
        };
        if let (Some(addr), Some(web_rx)) = (cli.web_gui.0, web_rx) {
            // A fixed token on every address, loopback too: --web-token, else the one kept in
            // the configuration directory (created at the first start).
            let dir = paths::config_dir();
            let (token, source) = web::choose_token(cli.web_token.clone(), dir.as_deref())
                .map_err(anyhow::Error::msg)?;
            match (source, &dir) {
                (web::TokenSource::File { created: true }, Some(dir)) => lognote!(
                    log,
                    "web GUI: a new token saved in {} (delete the file for a new one, or set one with --web-token)",
                    dir.join(web::TOKEN_FILE).display()
                ),
                (web::TokenSource::Random, _) => logwarn!(
                    log,
                    "WARNING: web GUI: no configuration directory, the token is random for this run (set a fixed one with --web-token)"
                ),
                _ => {}
            }
            let token = Some(token);
            let server = web::start(
                web::WebConfig {
                    addr,
                    token,
                    local_audio: cli.local_audio,
                    audio_rate: out.rate,
                    exclude_wide: cli.exclude_wide,
                    warnings: warnings.clone(),
                },
                ctx.clone(),
                web_rx,
                cmd_tx.clone(),
                web_audio,
            )
            .map_err(anyhow::Error::msg)?;
            lognote!(log, "web GUI: {}", server.url);
            if !addr.ip().is_loopback() {
                logwarn!(
                    log,
                    "WARNING: --web-gui {addr}: reachable from the network; plain HTTP without advanced security, for a home network or a VPN only"
                );
            }
            web_server = Some(server);
        }
        if let Some(tui_rx) = tui_rx {
            let handle = std::thread::Builder::new()
                .name("rfscan-ui".into())
                .spawn(move || ui::run(ctx, tui_rx, cmd_tx))
                .context("cannot start the UI thread")?;
            // The TUI owns the terminal: the log goes only to the file from now on.
            log.set_console(false);
            ui_thread = Some(handle);
        }
        ui_link = Some(scanner::UiLink {
            events: ev_tx,
            commands: cmd_rx,
        });
    }

    let mut link =
        scanner::AudioLink::new(ctrl_tx, iq_tx, report_rx, level_rx, out.underruns.clone());
    let result = scanner::run(
        src,
        &plan,
        &mut det,
        &cfg,
        scanner::Session {
            audio: Some(&mut link),
            activity: &activity,
            activity_path: &activity_path,
            stop: &STOP,
            digi: digi.as_ref(),
            exclusions: &mut exclusions,
            ui: ui_link,
            recorder: rec.as_ref().map(|r| &r.link),
            scan_list: &scan,
            warnings: Some(&warn_queue),
        },
        log,
    );
    // The scanner dropped its UI link: the TUI sees the closed channel, restores the terminal
    // and ends.
    if let Some(h) = ui_thread {
        let ui_result = h.join();
        log.set_console(true);
        match ui_result {
            Ok(Err(e)) => logwarn!(log, "WARNING: TUI error: {e:#}"),
            Err(_) => logwarn!(log, "WARNING: the TUI thread panicked"),
            Ok(Ok(())) => {}
        }
    }
    // The web GUI also ends when the scanner closes its event channel.
    if let Some(w) = web_server {
        w.join();
    }
    log.take_warnings(&warn_queue);
    // Closing the message channel ends the DSP thread.
    drop(link);
    let _ = worker.join();
    // The open recording is closed; its last messages go to the log.
    if let Some(r) = rec {
        for e in r.finish() {
            match e {
                recorder::Event::Info(m) => logln!(log, Level::Info, "{m}"),
                recorder::Event::Warning(m) => logwarn!(log, "WARNING: {m}"),
            }
        }
    }
    // DSD-FME first, while its TCP input is still open.
    drop(dsd);
    drop(voice);
    drop(digi);
    drop(out);
    result
}

/// Short device name for the TUI header, e.g. `airspy 2064c8703d20018`.
fn short_device_name(description: &str) -> String {
    let field = |key: &str| {
        description
            .split(',')
            .map(str::trim)
            .find_map(|kv| kv.strip_prefix(key).map(str::to_string))
    };
    match (field("driver="), field("serial=")) {
        (Some(d), Some(s)) => format!("{d} {s}"),
        (Some(d), None) => d,
        _ => description.to_string(),
    }
}

/// Labels of the scanned ranges (or the channel list) for the TUI progress view.
fn range_labels(cli: &Cli, plan: &plan::ScanPlan) -> Vec<ui::RangeLabel> {
    if cli.scan_channels.is_some() {
        let freqs = plan.channels.iter().map(|c| c.freq);
        return vec![ui::RangeLabel {
            span: format!("{} channels", plan.channels.len()),
            start: freqs.clone().min().unwrap_or(0),
            stop: freqs.max().unwrap_or(0),
        }];
    }
    let count = plan.channels.iter().map(|c| c.range + 1).max().unwrap_or(0);
    (0..count)
        .map(|r| {
            let mut chans = plan.channels.iter().filter(|c| c.range == r);
            let first = chans.next();
            let last = chans.next_back().or(first);
            match (first, last) {
                (Some(a), Some(b)) => ui::RangeLabel {
                    span: format!(
                        "{:.3} - {:.3} MHz",
                        a.freq as f64 / 1e6,
                        b.freq as f64 / 1e6
                    ),
                    start: a.freq,
                    stop: b.freq,
                },
                _ => ui::RangeLabel {
                    span: String::new(),
                    start: 0,
                    stop: 0,
                },
            }
        })
        .collect()
}

/// Activity log path from --activity-file or from the configuration directory.
fn activity_path(cli: &Cli) -> anyhow::Result<PathBuf> {
    match &cli.activity_file {
        Some(p) => Ok(p.clone()),
        None => activity::default_path().context(
            "cannot determine the user's home directory (for ~/.config/rfscan), use --activity-file",
        ),
    }
}

/// Loads the activity log (after --activity-reset starts from zero) and sets up saving on
/// panic.
fn open_activity(
    cli: &Cli,
    log: &mut Log,
) -> anyhow::Result<(Arc<Mutex<activity::ActivityLog>>, PathBuf)> {
    let path = activity_path(cli)?;
    if cli.activity_reset
        && let Some(bak) = activity::reset(&path).map_err(anyhow::Error::msg)?
    {
        logln!(
            log,
            Level::Debug,
            "activity log archived: {}",
            bak.display()
        );
    }
    let (activity_log, warnings) =
        activity::ActivityLog::load(&path).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        logwarn!(log, "WARNING: {}: {w}", path.display());
    }
    logln!(
        log,
        Level::Debug,
        "activity log: {} ({} frequencies)",
        path.display(),
        activity_log.entries.len()
    );
    let activity_log = Arc::new(Mutex::new(activity_log));
    // Saving on panic (the hook runs also with panic = "abort", before aborting).
    let (hook_log, hook_path) = (activity_log.clone(), path.clone());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut l) = hook_log.try_lock() {
            let _ = l.save(&hook_path);
        }
        previous(info);
    }));
    Ok((activity_log, path))
}

/// --report: a table from the activity log, sorted by descending time.
fn report(cli: &Cli) -> anyhow::Result<()> {
    let path = activity_path(cli)?;
    let (log, warnings) = activity::ActivityLog::load(&path).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        eprintln!("WARNING: {}: {w}", path.display());
    }
    // Names from the channel file (if any).
    let names = match cli.channels_file.clone().or_else(channel_db::default_path) {
        Some(p) => channel_db::load(&p).map(|(e, _)| e).unwrap_or_default(),
        None => Vec::new(),
    };
    let nearest = |hz: u64| {
        names
            .iter()
            .filter(|e| e.freq.abs_diff(hz) <= REPORT_NAME_TOLERANCE_HZ)
            .min_by_key(|e| e.freq.abs_diff(hz))
    };
    let name_of = |hz: u64| nearest(hz).and_then(|e| e.name.clone()).unwrap_or_default();
    // As on the activity screens: DIGI for a digi channel file entry, otherwise the mode of the
    // last activity (older log lines have none).
    let mode_of = |hz: u64, e: &activity::Entry| {
        if nearest(hz).is_some_and(|n| n.mode == Some(plan::Modulation::Digi)) {
            plan::Modulation::Digi.name()
        } else {
            e.mode.map_or("-", |m| m.name())
        }
    };
    let mut rows: Vec<_> = log.entries.iter().collect();
    rows.sort_by(|a, b| b.1.seconds.total_cmp(&a.1.seconds));
    println!(
        "activity log: {} ({} frequencies)",
        path.display(),
        rows.len()
    );
    println!(
        "{:>12}  {:<4}  {:<30}  {:>10}  {:>6}  last",
        "MHz", "mode", "name", "time [s]", "hits"
    );
    for (&hz, e) in rows {
        println!(
            "{:>12}  {:<4}  {:<30}  {:>10.1}  {:>6}  {}",
            // Airband: the channel number (25 kHz raster when the channel file says so).
            airband::display(
                hz,
                names
                    .iter()
                    .any(|n| n.raster25 && n.freq.abs_diff(hz) <= 100)
            ),
            mode_of(hz, e),
            name_of(hz),
            e.seconds,
            e.hits,
            e.last.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

/// Module directory of SoapySDR relative to its root (`SoapySDR::getRootPath`).
const SOAPY_MODULES: &str = "lib/SoapySDR/modules0.8";

/// The Windows package has `SoapySDR.dll` next to `rfscan.exe` and the driver modules
/// in `lib\SoapySDR\modules0.8` below it. SoapySDR would look for them relative to the directory
/// above its DLL (the `bin\` layout of an installation), so rfscan points it to its own
/// directory. Only when that module directory exists and `SOAPY_SDR_ROOT` is not set by the
/// user; a build that uses an installed SoapySDR is not affected.
fn use_packaged_soapy() {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    else {
        return;
    };
    if dir.join(SOAPY_MODULES).is_dir() && std::env::var_os("SOAPY_SDR_ROOT").is_none() {
        // SAFETY: called first in `main`, before any other thread exists, so nothing reads or
        // writes the environment at the same time.
        unsafe { std::env::set_var("SOAPY_SDR_ROOT", &dir) };
    }
}

/// Printed after an error from a failed retune: it usually means the receiver stopped
/// responding, most often because of a too short settle or a too high sample rate.
const TUNE_HINT: &str =
    "The receiver stopped responding. Unplug it and plug it in again: it may stay stuck until then.
Then check --settle and --sample-rate for your receiver; see DOC.md, Receiver setup.";

/// Printed after the stream stopped delivering samples: an unplugged or hung receiver.
const NO_SAMPLES_HINT: &str = "The receiver stopped delivering samples. Unplug it and plug it in again: it may stay stuck until then.
Then check the USB connection, --settle and --sample-rate for your receiver; see DOC.md, Receiver setup.";

fn main() -> std::process::ExitCode {
    use_packaged_soapy();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // The same output as returning the error from `main`, followed by the hint.
            eprintln!("Error: {e:?}");
            if let Some(hint) = receiver_hint(&e) {
                eprintln!("{hint}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

/// The SoapySDR log threshold for `--console-level error` and `warn`; with `info` and `debug`
/// the SoapySDR default (info) stays. Text a driver prints by itself is not affected.
fn set_soapy_log_level(level: log::ConsoleLevel) {
    let soapy = match level {
        log::ConsoleLevel::Error => soapysdr_sys::SOAPY_SDR_ERROR,
        log::ConsoleLevel::Warn => soapysdr_sys::SOAPY_SDR_WARNING,
        log::ConsoleLevel::Info | log::ConsoleLevel::Debug => return,
    };
    // SAFETY: SoapySDR_setLogLevel only stores the threshold (an integer) in the library; it
    // takes no pointers and is called before any device is opened.
    unsafe { soapysdr_sys::SoapySDR_setLogLevel(soapy) };
}

/// A hint for an error (or one of its causes) that points to the receiver settings.
fn receiver_hint(e: &anyhow::Error) -> Option<&'static str> {
    e.chain()
        .find_map(|c| match c.downcast_ref::<device::SdrError>()? {
            device::SdrError::Tune { .. } => Some(TUNE_HINT),
            device::SdrError::NoSamples { .. } => Some(NO_SAMPLES_HINT),
            _ => None,
        })
}

fn run() -> anyhow::Result<()> {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // -h and --help before parsing, so they work also with other options or a broken file.
    if let Some(long) = help::requested(&argv) {
        print!("{}", help::render(long, help::terminal_width()));
        return Ok(());
    }
    let (cli, config_note) = config::parse_args(argv).map_err(anyhow::Error::msg)?;
    if let Some(file) = &cli.gen_conf {
        let path = config::write(file.as_deref()).map_err(anyhow::Error::msg)?;
        println!("configuration file written: {}", path.display());
        return Ok(());
    }

    if cli.list_devices {
        let stdout = std::io::stdout();
        list_devices(&mut stdout.lock()).context("writing the device list")?;
        println!(
            "
Audio outputs (--audio-device):"
        );
        match audio::list_outputs() {
            Ok(list) => {
                for (name, is_default) in list {
                    println!("  {name}{}", if is_default { " (default)" } else { "" });
                }
            }
            Err(e) => println!("  error: {e}"),
        }
        return Ok(());
    }
    if cli.report {
        return report(&cli);
    }
    // --record-iq: checked before the device is opened.
    if let Some(dir) = &cli.record_iq {
        if !dir.is_dir() {
            bail!(
                "--record-iq: the directory {} does not exist",
                dir.display()
            );
        }
        if !matches!(&cli.scan_channels, Some(Some(list)) if list.0.len() == 1) {
            bail!(
                "--record-iq needs --scan-channels with exactly one frequency, e.g. --scan-channels 145.5M"
            );
        }
    }
    // --record-dir: rfscan never creates it; checked before the device is opened.
    if let Some(dir) = &cli.record_dir
        && !dir.is_dir()
    {
        bail!(
            "--record-dir: the directory {} does not exist (rfscan does not create it)",
            dir.display()
        );
    }
    // --tui is used only by the scan; checked before the device is opened.
    let one_time = cli.bench || cli.calibrate || cli.power.is_some() || cli.record_iq.is_some();
    if cli.tui && !one_time && !std::io::stdout().is_terminal() {
        bail!("--tui needs a terminal as the output (without --tui the log goes to the console)");
    }
    // Ctrl+C, and SIGTERM on Linux (systemctl stop): the same clean exit.
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))
        .context("cannot set the Ctrl+C handler")?;

    // Log: the console, and with --log also a file (level --log-level).
    let mut log = match &cli.log {
        Some(path) => Log::open(path, cli.log_level).map_err(anyhow::Error::msg)?,
        None => Log::console(),
    };
    log.set_console_level(cli.console_level);
    set_soapy_log_level(cli.console_level);
    if let Some(path) = &cli.log {
        logln!(
            log,
            Level::Debug,
            "log: {} (level {:?})",
            path.display(),
            cli.log_level
        );
    }
    if let Some(note) = &config_note {
        logln!(log, Level::Debug, "{note}");
    }
    let stream_args = cli.stream_args.as_ref().map_or(&[][..], |k| &k.0[..]);
    let mut src = SoapySource::open(&cli.device, cli.channel, stream_args)?;
    logln!(log, Level::Debug, "device: {}", src.description());

    let (format, full_scale) = src.stream_format();
    if format.name() != src.native_format_name() {
        logwarn!(
            log,
            "WARNING: native format {} is not supported, using {} (conversion in SoapySDR costs CPU)",
            src.native_format_name(),
            format.name()
        );
    }

    let rate = match cli.sample_rate {
        Some(r) => r as f64,
        None => match default_sample_rate(src.sample_rates(), &src.sample_rate_ranges()) {
            Some(r) => r,
            None => bail!("the device reported no sample rates, use --sample-rate"),
        },
    };
    let rate = src.set_sample_rate(rate)?;

    if let Some(cfg) = &cli.gain {
        src.configure(&cfg.0).context("--gain")?;
    }
    if let Some(ppm) = cli.ppm {
        let actual = src.set_frequency_correction(ppm).context("--ppm")?;
        logln!(log, Level::Debug, "frequency correction: {actual} ppm");
    }

    if cli.bench {
        return run_bench(&cli, &mut src, rate, &mut log);
    }
    if cli.calibrate {
        return run_calibrate(&cli, &mut src, rate, &mut log);
    }
    if let Some(dir) = &cli.record_iq {
        return run_record(&cli, &mut src, rate, dir, &mut log);
    }
    // Without --power: scanning (ranges, channels or the default range).
    let Some(freq) = cli.power else {
        let args: Vec<String> = std::env::args().skip(1).collect();
        logln!(
            log,
            Level::Info,
            "=== rfscan: session start ({}) ===",
            args.join(" ")
        );
        let result = run_scan(&cli, &mut src, rate, &mut log);
        match &result {
            Ok(()) => logln!(log, Level::Info, "=== rfscan: session end ==="),
            Err(e) => logerr!(log, "=== rfscan: session ended with an error: {e:#} ==="),
        }
        return result;
    };

    let actual_freq = src.set_frequency(freq as f64)?;

    let buf_len = src.buffer_len();
    println!(
        "frequency: {:.6} MHz (requested {:.6}), sample rate: {} MSps",
        actual_freq / 1e6,
        freq as f64 / 1e6,
        rate / 1e6
    );
    println!("receiver: {}", src.config_summary());
    println!(
        "format: {}, full scale {full_scale}, MTU {} samples, buffer {buf_len} samples",
        format.name(),
        src.mtu()
    );

    let mut buf = IqBuffer::new(format, buf_len);
    src.start()?;

    let start = Instant::now();
    let deadline = cli.duration.map(Duration::from_secs_f64);
    let mut acc = PowerAcc::default();
    let mut overflows = 0u64;
    let mut timeouts = 0u64;
    let mut period_start = Instant::now();
    let stdout = std::io::stdout();

    loop {
        match src.read(&mut buf, buf_len, READ_TIMEOUT_US)? {
            ReadOutcome::Samples(n) => accumulate(&buf, n, full_scale, &mut acc),
            ReadOutcome::Overflow => overflows += 1,
            ReadOutcome::Timeout => timeouts += 1,
        }

        let now = Instant::now();
        let period = now - period_start;
        if period >= REPORT_INTERVAL {
            let secs = period.as_secs_f64();
            let per_sec = acc.n as f64 / secs;
            let mut out = stdout.lock();
            writeln!(
                out,
                "{:7.1} s  {:.6} MHz  power {:6.1} dBFS  DC {:6.1} dBFS  samples {:.0}/s ({:.1}%)  overflows {overflows}  timeouts {timeouts}",
                (now - start).as_secs_f64(),
                actual_freq / 1e6,
                acc.power_dbfs(),
                acc.dc_dbfs(),
                per_sec,
                100.0 * per_sec / rate,
            )?;
            if overflows > 0 {
                writeln!(
                    out,
                    "WARNING: stream overflows (samples lost), consider a lower --sample-rate (available: {:?} Hz)",
                    src.sample_rates()
                )?;
            }
            acc = PowerAcc::default();
            overflows = 0;
            timeouts = 0;
            period_start = now;
        }

        if STOP.load(Ordering::Relaxed) || deadline.is_some_and(|d| now - start >= d) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use plan::{Modulation, RangeSpec, Step};

    fn entry(freq: u64, mode: Option<Modulation>, bw: Option<u64>) -> channel_db::ChannelEntry {
        channel_db::ChannelEntry {
            freq,
            mode,
            bw,
            name: Some(format!("K{freq}")),
            rec: false,
            off: false,
            raster25: false,
            freq_text: String::new(),
            line: 1,
        }
    }

    /// A failed retune names the frequency; receiver errors get a hint, also below a context.
    #[test]
    fn tune_error() {
        let e = device::SdrError::Tune {
            hz: 433_200_000.0,
            message: "Other: setFrequency failed".into(),
        };
        assert_eq!(
            e.to_string(),
            "setFrequency 433.200 MHz failed: Other: setFrequency failed"
        );
        let e = anyhow::Error::from(e).context("scanning");
        assert_eq!(receiver_hint(&e), Some(TUNE_HINT));
        let e = anyhow::Error::from(device::SdrError::NoSamples { timeouts: 20 });
        assert_eq!(receiver_hint(&e), Some(NO_SAMPLES_HINT));
        let e = anyhow::Error::from(device::SdrError::Unsupported("x".into()));
        assert_eq!(receiver_hint(&e), None);
    }

    /// The systemd unit of the package and of `install.sh --service`: rfscan as the user named
    /// after the `@`, restarted on failure; the package enables and starts nothing.
    #[test]
    fn service_unit_template() {
        let unit = include_str!("../packaging/linux/rfscan@.service");
        let lines: Vec<&str> = unit.lines().map(str::trim).collect();
        for want in [
            "[Service]",
            "User=%i",
            "ExecStart=/usr/bin/rfscan --console-level warn",
            "Restart=on-failure",
            "NoNewPrivileges=yes",
            "ProtectSystem=full",
            "PrivateTmp=yes",
            "WantedBy=multi-user.target",
        ] {
            assert!(lines.contains(&want), "{want}");
        }
        assert!(!unit.contains('\r'), "LF line endings");
        let script = include_str!("../packaging/linux/install.sh");
        assert!(!script.contains('\r'), "LF line endings");
        assert!(script.contains("s|^ExecStart=/usr/bin/rfscan |ExecStart=$BIN |"));
        for script in [
            include_str!("../packaging/linux/deb/postinst"),
            include_str!("../packaging/linux/deb/prerm"),
            include_str!("../packaging/linux/deb/postrm"),
        ] {
            assert!(!script.contains('\r'), "LF line endings");
            // Commands only: the note of postinst prints `sudo systemctl enable`.
            for line in script.lines().map(str::trim) {
                assert!(
                    !line.starts_with("systemctl enable") && !line.starts_with("systemctl start"),
                    "{line}"
                );
            }
        }
        // The shell syntax, where a POSIX shell is available.
        for file in ["install.sh", "deb/postinst", "deb/prerm", "deb/postrm"] {
            if let Ok(out) = std::process::Command::new("sh")
                .args(["-n", &format!("packaging/linux/{file}")])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .output()
            {
                assert!(
                    out.status.success(),
                    "{file}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    /// The one-line installer: LF line endings, valid shell syntax, the same apt packages as
    /// `install.sh`, and the service command it prints works without a build.
    #[test]
    fn one_line_installer() {
        let get = include_str!("../packaging/linux/get.sh");
        let install = include_str!("../packaging/linux/install.sh");
        assert!(!get.contains('\r'), "LF line endings");
        fn packages<'a>(script: &'a str, prefix: &str) -> Vec<&'a str> {
            let line = script
                .lines()
                .find_map(|l| l.strip_prefix(prefix))
                .unwrap_or_default();
            let mut list: Vec<&str> = line
                .trim_end_matches('"')
                .split_whitespace()
                .filter(|w| !["sudo", "apt", "install"].contains(w))
                .collect();
            list.sort_unstable();
            list
        }
        // The fixed list is the one of install.sh without the modules, which are chosen from
        // the modules apt offers: no module name is fixed in get.sh.
        let from_get = packages(get, "PACKAGES=\"");
        assert!(from_get.contains(&"libsoapysdr-dev"), "{from_get:?}");
        let mut from_install = packages(install, "APT=\"");
        from_install.retain(|p| !p.starts_with("soapysdr-module-"));
        assert_eq!(from_get, from_install);
        for (i, _) in get.match_indices("soapysdr-module-") {
            let next = get[i + "soapysdr-module-".len()..].chars().next();
            assert!(
                matches!(next, Some('\\' | '\'' | '$' | '*')),
                "a fixed module name in get.sh: {}",
                &get[i..(i + 40).min(get.len())]
            );
        }
        assert!(get.contains("install.sh\" --no-build --service"));
        // libsoapysdr recommends every module: only the chosen ones are installed.
        assert!(get.contains("apt-get install -y --no-install-recommends $missing"));
        assert!(install.contains("service_only=1"));
        assert!(
            get.trim_end().ends_with("main \"$@\""),
            "runs only when fully read"
        );
        if let Ok(out) = std::process::Command::new("sh")
            .args(["-n", "packaging/linux/get.sh"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
        {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// A channel switched to digi live gets the width (and, switched off, the mode and width)
    /// it gets at startup with (without) a digi entry in the channel file, in a range.
    #[test]
    fn live_digi_width_in_a_range_matches_startup() {
        // (step, range bw=, --bw, file bw=, expected digi width)
        let cases = [
            (12_500, None, None, None, 12_500.0),
            (6_250, None, None, None, 6_250.0),
            (25_000, None, None, None, 25_000.0),
            (25_000, Some(12_500), None, Some(10_000), 12_500.0),
            (12_500, None, None, Some(10_000), 10_000.0),
            (25_000, None, Some(12_500), None, 12_500.0),
            (25_000, None, Some(12_500), Some(10_000), 10_000.0),
        ];
        let freq = 438_800_000;
        for (step, own, cli_bw, file_bw, want) in cases {
            let what = format!("step {step} bw= {own:?} --bw {cli_bw:?} file {file_bw:?}");
            let spec = RangeSpec {
                start: 438_000_000,
                stop: 439_000_000,
                step: Step::from_hz(step),
                bw: range_bw(own, cli_bw, step as f64),
                bw_explicit: own.is_some(),
                mode: Modulation::Nfm,
            };
            let channel = |mode| {
                let mut p = plan::ranges_plan(&[spec], 4_800_000, 1).unwrap();
                apply_channel_db(&mut p, &[entry(freq, mode, file_bw)]);
                p.channels.into_iter().find(|c| c.freq == freq).unwrap()
            };
            let startup = channel(Some(Modulation::Digi));
            let plain = channel(None);
            let current = (plain.mode, plain.demod_bw);
            let live = scanner::switched_mode(&plain, current, true);
            assert_eq!(live, (startup.mode, startup.demod_bw), "{what}");
            assert_eq!(live, (Modulation::Digi, want), "{what}");
            // Switched off: as at startup without the digi entry.
            assert_eq!(
                scanner::switched_mode(&plain, live, false),
                current,
                "{what}"
            );
            // A digi channel from the file switched off gets the range mode, the same width.
            assert_eq!(
                scanner::switched_mode(&startup, live, false),
                (Modulation::Nfm, want),
                "{what}"
            );
        }
        // Without any channel file entry the range width as well.
        let spec = RangeSpec {
            start: 438_000_000,
            stop: 439_000_000,
            step: Step::from_hz(6_250),
            bw: 6_250.0,
            bw_explicit: false,
            mode: Modulation::Am,
        };
        let p = plan::ranges_plan(&[spec], 4_800_000, 1).unwrap();
        let ch = &p.channels[0];
        assert_eq!(
            scanner::switched_mode(ch, (ch.mode, ch.demod_bw), true),
            (Modulation::Digi, 6_250.0)
        );
    }

    /// In a channel list a channel switched to digi live gets the digi default (12.5 kHz), also
    /// an AM channel, unless a width is given: the same as a digi channel at startup.
    #[test]
    fn live_digi_width_in_a_channel_list_matches_startup() {
        // (mode, own bw=, file bw=, --bw, expected width in the mode, expected digi width)
        let cases = [
            (Modulation::Nfm, None, None, None, 12_500.0, 12_500.0),
            (Modulation::Am, None, None, None, AM_DEFAULT_BW_HZ, 12_500.0),
            (Modulation::Am, Some(10_000), None, None, 10_000.0, 10_000.0),
            (Modulation::Am, None, Some(6_250), None, 6_250.0, 6_250.0),
            (Modulation::Am, None, None, Some(25_000), 25_000.0, 25_000.0),
        ];
        for (mode, own, file, cli_bw, want_bw, want_digi) in cases {
            let what = format!("{mode:?} bw= {own:?} file {file:?} --bw {cli_bw:?}");
            let spec = |mode| plan::ChannelSpec {
                freq: 145_500_000,
                bw: list_channel_bw(own, file, cli_bw, mode),
                digi_bw: list_channel_bw(own, file, cli_bw, Modulation::Digi),
                mode,
                name: None,
                raster25: false,
            };
            let ch = |mode| {
                plan::channels_plan(&[spec(mode)], 4_800_000, 1)
                    .unwrap()
                    .channels
                    .remove(0)
            };
            let plain = ch(mode);
            let startup = ch(Modulation::Digi);
            let current = (plain.mode, plain.demod_bw);
            assert_eq!(current, (mode, want_bw), "{what}");
            let live = scanner::switched_mode(&plain, current, true);
            assert_eq!(live, (startup.mode, startup.demod_bw), "{what}");
            assert_eq!(live, (Modulation::Digi, want_digi), "{what}");
            assert_eq!(
                scanner::switched_mode(&plain, live, false),
                current,
                "{what}"
            );
        }
    }

    /// The default sample rate: the last listed one (also with a higher range), else the
    /// highest upper limit of the ranges, else none.
    #[test]
    fn default_sample_rate_from_list_or_ranges() {
        let ranges = [(900_000.0, 3_200_000.0), (225_001.0, 300_000.0)];
        assert_eq!(
            default_sample_rate(&[1_024_000.0, 2_560_000.0], &ranges),
            Some(2_560_000.0)
        );
        assert_eq!(default_sample_rate(&[], &ranges), Some(3_200_000.0));
        assert_eq!(
            default_sample_rate(&[], &[(2_000_000.0, 10_000_000.0)]),
            Some(10_000_000.0)
        );
        assert_eq!(default_sample_rate(&[], &[]), None);
    }

    /// A bw above 25 kHz warns only in NFM and digi (wideband FM is not supported); AM may be
    /// wide.
    #[test]
    fn wide_bw_warns_only_in_fm_and_digi() {
        let w = wide_bw_warning(Modulation::Nfm, 30_000.0).unwrap();
        assert!(w.contains("30 kHz") && w.contains("NFM"), "{w}");
        let w = wide_bw_warning(Modulation::Digi, 50_000.0).unwrap();
        assert!(w.contains("50 kHz") && w.contains("DIGI"), "{w}");
        assert_eq!(wide_bw_warning(Modulation::Am, 30_000.0), None);
        assert_eq!(wide_bw_warning(Modulation::Nfm, 25_000.0), None);
        assert_eq!(wide_bw_warning(Modulation::Digi, 25_000.0), None);
    }

    /// Range bw: range bw=, then --bw, then the step (AM included).
    #[test]
    fn range_bw_defaults_to_step() {
        assert_eq!(range_bw(None, None, 12_500.0), 12_500.0);
        assert_eq!(range_bw(None, None, 25_000.0 / 3.0), 25_000.0 / 3.0);
        assert_eq!(range_bw(None, Some(10_000), 12_500.0), 10_000.0);
        assert_eq!(range_bw(Some(25_000), Some(10_000), 12_500.0), 25_000.0);
    }

    /// Channel file in a range: name and mode from the file, bw= from the file only for the
    /// demodulator and only without an explicit range bw=; the detector keeps the range bw.
    #[test]
    fn channel_file_applies_to_ranges() {
        let range = |bw_explicit| RangeSpec {
            start: 438_000_000,
            stop: 439_000_000,
            step: Step::from_hz(12_500),
            bw: 12_500.0,
            bw_explicit,
            mode: Modulation::Nfm,
        };
        let entries = [
            // 2 kHz off the grid: matching within half a step.
            entry(438_802_000, Some(Modulation::Digi), None),
            entry(438_500_000, Some(Modulation::Am), None),
            entry(438_250_000, None, Some(10_000)),
            // `off` switches a channel off only in channel mode: no effect in a range.
            channel_db::ChannelEntry {
                off: true,
                ..entry(438_600_000, Some(Modulation::Am), None)
            },
        ];
        let find = |p: &plan::ScanPlan, f: u64| p.channels.iter().find(|c| c.freq == f).cloned();

        let mut p = plan::ranges_plan(&[range(false)], 4_800_000, 1).unwrap();
        // Only the entry off the grid gets a warning.
        let warnings = apply_channel_db(&mut p, &entries);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("438.802000 MHz \"K438802000\" is +2.0 kHz off the range grid")
                && warnings[0].contains("nearest channel 438.800000 MHz"),
            "{warnings:?}"
        );
        let digi = find(&p, 438_800_000).unwrap();
        assert_eq!(digi.mode, Modulation::Digi);
        assert_eq!(digi.name.as_deref(), Some("K438802000"));
        assert_eq!(digi.demod_bw, 12_500.0);
        let am = find(&p, 438_500_000).unwrap();
        assert_eq!(
            (am.mode, am.demod_bw, am.bw),
            (Modulation::Am, 12_500.0, 12_500.0)
        );
        let off = find(&p, 438_600_000).unwrap();
        assert_eq!(
            (off.name.as_deref(), off.mode),
            (Some("K438600000"), Modulation::Am)
        );
        let narrow = find(&p, 438_250_000).unwrap();
        assert_eq!((narrow.mode, narrow.demod_bw), (Modulation::Nfm, 10_000.0));
        let unknown = find(&p, 438_262_500).unwrap();
        assert_eq!(
            (unknown.name.clone(), unknown.mode),
            (None, Modulation::Nfm)
        );

        // An explicit range bw= wins over the file bw=, the file mode still applies.
        let mut p = plan::ranges_plan(&[range(true)], 4_800_000, 1).unwrap();
        apply_channel_db(&mut p, &entries);
        assert_eq!(find(&p, 438_250_000).unwrap().demod_bw, 12_500.0);
        assert_eq!(find(&p, 438_500_000).unwrap().mode, Modulation::Am);
    }
}
