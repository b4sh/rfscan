//! TUI: a thin layer over the scanner core.
//!
//! Runs in its own thread. It receives `UiEvent`s from the scanner, sends `Command`s back and
//! redraws about every 50 ms. It contains no scanning logic. The layout adapts to the terminal
//! size on every frame (large or normal frequency font, history rows, statistics column).

mod bigtext;
mod view;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::activity::ActivityLog;
use crate::digi_tcp::DigiStats;
use crate::events::{Command, HistoryItem, LockView, Spectrum, Status, UiEvent};

/// Redraw and input poll period.
const FRAME: Duration = Duration::from_millis(50);
/// How many finished activities the history keeps.
const HISTORY_LEN: usize = 200;
/// After `q`, wait at most this long for the scanner to finish.
const QUIT_TIMEOUT: Duration = Duration::from_secs(3);
/// Squelch change per `+`/`-` press (dB).
const SQUELCH_STEP: f32 = 1.0;
/// Noise reduction strength step (percent, the `<`/`>` keys).
const NR_STRENGTH_STEP: i32 = 10;

/// One scanned range (or the channel list) for the progress view.
#[derive(Clone)]
pub struct RangeLabel {
    /// E.g. `430.000-440.000 MHz` or `12 channels`.
    pub span: String,
    /// First and last channel frequency of the range (Hz), for the position bar.
    pub start: u64,
    pub stop: u64,
}

/// Everything the TUI (and the web GUI) needs that does not change during the run, plus shared
/// state.
#[derive(Clone)]
pub struct UiContext {
    /// Short device name, e.g. `airspy 2064c8703d20018`.
    pub device: String,
    pub sample_rate: f64,
    /// Receiver configuration (`--gain`) or a note that the driver defaults are used.
    pub gain: String,
    pub ranges: Vec<RangeLabel>,
    /// Per window in scan order: the range index and the window name (e.g. `A3`).
    pub window_range: Vec<usize>,
    pub window_names: Vec<String>,
    /// Per window in scan order: its first and last channel frequency (Hz).
    pub window_span: Vec<(u64, u64)>,
    /// Per plan channel: the name from the channel file.
    pub names: Vec<Option<String>>,
    /// Channel file entries with names, for the activity and exclusions screens.
    pub channel_db: Vec<(u64, String)>,
    /// Channel file entries in `digi` mode (the initial state of `[Tab] digi` in the label
    /// popup).
    pub digi_db: Vec<u64>,
    /// Airband channels on the 25 kHz raster (actual frequencies), shown with their 25 kHz
    /// channel numbers.
    pub raster25: Vec<u64>,
    /// Channel file path (naming channels on the activity screen writes to it), and the plan
    /// channel frequencies (to update the names shown in the lock view and history).
    pub channels_path: Option<PathBuf>,
    pub channel_freqs: Vec<u64>,
    pub activity: Arc<Mutex<ActivityLog>>,
    pub activity_path: PathBuf,
    /// Exclusion file entries with their notes.
    pub exclusions: crate::exclusions::SharedList,
    pub exclusions_path: PathBuf,
    pub muted: Arc<AtomicBool>,
    /// Speech noise reduction on (`--nr`, the `n` key).
    pub nr: Arc<AtomicBool>,
    /// Noise reduction strength in percent (`--nr-strength`, the `<`/`>` keys).
    pub nr_strength: Arc<AtomicU32>,
    pub underruns: Arc<AtomicU64>,
    pub digi: Option<(SocketAddr, Arc<DigiStats>)>,
    /// DSD-FME started by rfscan (`--digi`): process state (`dsd_fme::DsdState`).
    pub dsd: Option<Arc<std::sync::atomic::AtomicU8>>,
    /// The last DSD-FME console lines, shown in a window on `digi` channels.
    pub dsd_console: Option<crate::dsd_fme::ConsoleLines>,
    /// Decoded voice from DSD-FME.
    pub voice: Option<Arc<crate::digi_voice::VoiceStats>>,
    /// Channel file entries marked `rec`, shared with the recorder (and the other interface).
    pub rec_list: crate::recorder::RecList,
    /// Audio recording (`--record-dir`), `None` without it.
    pub recorder: Option<Arc<crate::recorder::Shared>>,
    /// The list of recordings (`--record-dir`), `None` without it.
    pub recordings: Option<crate::recordings::SharedLibrary>,
    /// Playback of recordings on the local output (TUI); `None` without a local output.
    pub player: Option<Arc<crate::recordings::Player>>,
    /// The scan list (ranges or channels switched on and off), switched by the scanner.
    pub scan_list: crate::scan_list::SharedScanList,
}

impl UiContext {
    /// Whether `hz` is an airband channel on the 25 kHz raster.
    pub(crate) fn is_raster25(&self, hz: u64) -> bool {
        self.raster25.iter().any(|&f| f.abs_diff(hz) <= 100)
    }

    /// Frequency as shown: the airband channel number, otherwise MHz.
    pub(crate) fn freq_label(&self, hz: u64) -> String {
        crate::airband::display(hz, self.is_raster25(hz))
    }
    /// Name from the channel file nearest to `hz` within 4 kHz (for frequencies outside the
    /// plan, e.g. on the activity screen).
    pub(crate) fn name_near(&self, hz: u64) -> Option<&str> {
        self.channel_db
            .iter()
            .filter(|(f, _)| f.abs_diff(hz) <= NAME_TOLERANCE_HZ)
            .min_by_key(|(f, _)| f.abs_diff(hz))
            .map(|(_, n)| n.as_str())
    }

    /// Plan channel nearest to `hz` within 4 kHz; `None` for a frequency outside the plan.
    pub(crate) fn channel_near(&self, hz: u64) -> Option<usize> {
        self.channel_freqs
            .iter()
            .enumerate()
            .map(|(i, f)| (i, f.abs_diff(hz)))
            .filter(|&(_, d)| d <= NAME_TOLERANCE_HZ)
            .min_by_key(|&(_, d)| d)
            .map(|(i, _)| i)
    }

    /// Whether the channel file entry nearest to `hz` is in `digi` mode.
    pub(crate) fn digi_near(&self, hz: u64) -> bool {
        let nearest = self
            .channel_db
            .iter()
            .map(|(f, _)| *f)
            .chain(self.digi_db.iter().copied())
            .filter(|f| f.abs_diff(hz) <= NAME_TOLERANCE_HZ)
            .min_by_key(|f| f.abs_diff(hz));
        nearest.is_some_and(|f| self.digi_db.contains(&f))
    }

    /// Names the channel nearest to `freq` in the channel file and sets its `digi` mode
    ///, then updates the names shown. Returns the frequency of the written entry.
    pub(crate) fn set_label(
        &mut self,
        freq: u64,
        name: Option<&str>,
        digi: bool,
    ) -> Result<u64, String> {
        let written = self.write_label(freq, name, digi)?;
        self.note_label(written, name, digi);
        Ok(written)
    }

    /// The file part of `set_label`: writes the entry, changes nothing in memory.
    pub(crate) fn write_label(
        &self,
        freq: u64,
        name: Option<&str>,
        digi: bool,
    ) -> Result<u64, String> {
        let Some(path) = &self.channels_path else {
            return Err("no channel file path (use --channels-file)".into());
        };
        crate::channel_db::set_entry(
            path,
            freq,
            NAME_TOLERANCE_HZ as f64,
            name,
            digi,
            self.is_raster25(freq),
        )
    }

    /// The memory part of `set_label`: the name and `digi` of the entry written at `written`.
    pub(crate) fn note_label(&mut self, written: u64, name: Option<&str>, digi: bool) {
        self.set_name(written, name);
        self.digi_db.retain(|&f| f != written);
        if digi {
            self.digi_db.push(written);
        }
    }

    /// Whether the channel at `hz` is saved: named, `digi` or `rec` in the channel file.
    pub(crate) fn saved_near(&self, hz: u64) -> bool {
        self.name_near(hz).is_some() || self.digi_near(hz) || self.rec_near(hz)
    }

    /// Deletes the channel nearest to `freq` from the channel file: its name, `digi` and `rec`
    /// are gone at once. Returns the frequency of the deleted entry.
    pub(crate) fn delete_channel(&mut self, freq: u64) -> Result<u64, String> {
        let deleted = self.delete_entry(freq)?;
        self.forget_channel(deleted);
        Ok(deleted)
    }

    /// The file part of `delete_channel`: deletes the entry, changes nothing in memory.
    pub(crate) fn delete_entry(&self, freq: u64) -> Result<u64, String> {
        let Some(path) = &self.channels_path else {
            return Err("no channel file path (use --channels-file)".into());
        };
        crate::channel_db::delete_entry(path, freq, NAME_TOLERANCE_HZ as f64)
    }

    /// The memory part of `delete_channel`: the entry at `deleted` has no name, `digi` or `rec`.
    pub(crate) fn forget_channel(&mut self, deleted: u64) {
        self.set_name(deleted, None);
        self.digi_db.retain(|&f| f != deleted);
        if let Ok(mut list) = self.rec_list.lock() {
            list.retain(|&f| f != deleted);
        }
    }

    /// Whether the channel at `hz` is marked `rec` (its audio is recorded).
    pub(crate) fn rec_near(&self, hz: u64) -> bool {
        self.rec_list
            .lock()
            .is_ok_and(|l| crate::recorder::is_rec(&l, hz))
    }

    /// Sets `rec` of the channel nearest to `freq` in the channel file; the recorder sees the
    /// change at once. Without `--record-dir` nothing changes.
    pub(crate) fn set_rec(&self, freq: u64, on: bool) -> Result<(), String> {
        if self.recorder.is_none() {
            return Err("recording needs --record-dir".into());
        }
        let Some(path) = &self.channels_path else {
            return Err("no channel file path (use --channels-file)".into());
        };
        let written = crate::channel_db::set_rec(
            path,
            freq,
            NAME_TOLERANCE_HZ as f64,
            on,
            self.is_raster25(freq),
        )?;
        if let Ok(mut list) = self.rec_list.lock() {
            list.retain(|&f| f != written);
            if on {
                list.push(written);
            }
        }
        Ok(())
    }

    /// Recording state for the statistics: `off` (no `--record-dir`), `on`, `paused` (disk
    /// over 90%).
    pub(crate) fn rec_state(&self) -> &'static str {
        match self
            .recorder
            .as_deref()
            .map(|r| crate::recorder::RecState::load(&r.state))
        {
            None => "off",
            Some(crate::recorder::RecState::On) => "on",
            Some(crate::recorder::RecState::Paused) => "paused",
        }
    }

    /// A recording is being written.
    pub(crate) fn rec_writing(&self) -> bool {
        self.recorder
            .as_deref()
            .is_some_and(|r| r.writing.load(Ordering::Relaxed))
    }

    /// Updates the names shown after a channel was named (`None`: the name was removed).
    fn set_name(&mut self, freq: u64, name: Option<&str>) {
        let db = &mut self.channel_db;
        db.retain(|(f, _)| *f != freq);
        if let Some(name) = name {
            db.push((freq, name.to_string()));
        }
        for (n, &f) in self.names.iter_mut().zip(&self.channel_freqs) {
            if f.abs_diff(freq) <= NAME_TOLERANCE_HZ {
                *n = name.map(str::to_string);
            }
        }
    }

    /// Activity log rows, sorted as given.
    pub(crate) fn activity_rows(&self, sort: ActivitySort) -> Vec<ActivityRow> {
        let Ok(log) = self.activity.lock() else {
            return Vec::new();
        };
        let mut rows: Vec<ActivityRow> = log
            .entries
            .iter()
            .map(|(&freq, e)| ActivityRow {
                freq,
                name: self.name_near(freq).map(str::to_string),
                total: e.seconds,
                session: log.session.get(&freq).copied().unwrap_or(0.0),
                hits: e.hits,
                last: e.last.clone().unwrap_or_default(),
                // `DIGI` when the channel file marks it digi (also after `[l]` with `[Tab]`),
                // otherwise the mode of its last activity, if logged.
                mode: if self.digi_near(freq) {
                    Some(crate::plan::Modulation::Digi.name())
                } else {
                    e.mode.map(|m| m.name())
                },
                rec: self.rec_near(freq),
            })
            .collect();
        rows.sort_by(|a, b| sort.cmp(a, b));
        rows
    }

    /// Removes one frequency from the activity log and saves the file at once.
    pub(crate) fn delete_activity(&self, freq: u64) -> Result<(), String> {
        match self.activity.lock() {
            Ok(mut log) => {
                log.remove(freq);
                log.save(&self.activity_path)
            }
            Err(_) => Err("the activity log is not available".to_string()),
        }
    }

    /// Clears the activity log and saves the empty file at once (no `.bak`).
    pub(crate) fn clear_activity(&self) -> Result<(), String> {
        match self.activity.lock() {
            Ok(mut log) => {
                log.clear();
                log.save(&self.activity_path)
            }
            Err(_) => Err("the activity log is not available".to_string()),
        }
    }

    /// The channels with recordings, the most recent first (an empty list without
    /// `--record-dir`).
    pub(crate) fn rec_channels(&self) -> Vec<RecChannelRow> {
        let Some(lib) = &self.recordings else {
            return Vec::new();
        };
        let Ok(lib) = lib.lock() else {
            return Vec::new();
        };
        lib.channels()
            .iter()
            .map(|c| RecChannelRow {
                id: c.id,
                label: c.freq.map_or_else(
                    || "-".to_string(),
                    |f| crate::airband::display(f, c.raster25 || self.is_raster25(f)),
                ),
                name: c
                    .freq
                    .and_then(|f| self.name_near(f).map(str::to_string))
                    .or_else(|| c.dir_label()),
                count: c.files.len(),
                listed: c.files.len().min(crate::recordings::LIST_MAX),
                total: c.total_seconds(),
                last: c
                    .last()
                    .map_or_else(String::new, |t| t.format("%Y-%m-%d %H:%M").to_string()),
            })
            .collect()
    }

    /// The listed files of a channel (at most `recordings::LIST_MAX`, the newest first).
    pub(crate) fn rec_files(&self, channel: u64) -> Vec<RecFileRow> {
        let Some(lib) = &self.recordings else {
            return Vec::new();
        };
        let Ok(lib) = lib.lock() else {
            return Vec::new();
        };
        lib.files(channel)
            .iter()
            .map(|f| RecFileRow {
                id: f.id,
                path: f.path.clone(),
                time: f.at.map_or_else(
                    || {
                        f.path
                            .file_name()
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                    },
                    |t| t.format("%Y-%m-%d %H:%M:%S").to_string(),
                ),
                seconds: f.seconds,
                bytes: f.bytes,
                writing: lib.writing.as_deref() == Some(f.path.as_path()),
            })
            .collect()
    }

    /// Deletes a recording (stops it first when it is playing). Returns the path of the deleted
    /// file.
    pub(crate) fn delete_recording(&self, id: u64) -> Result<PathBuf, String> {
        if let Some(p) = &self.player
            && p.playing() == Some(id)
        {
            p.stop();
        }
        match &self.recordings {
            Some(lib) => lib
                .lock()
                .map_err(|_| "the recordings are not available".to_string())?
                .delete(id),
            None => Err("recording needs --record-dir".into()),
        }
    }

    /// Deletes all the recordings, or those of one channel (stops the playback first). Returns
    /// the command that logs it and the error of a file that could not be deleted, if any.
    pub(crate) fn delete_all_recordings(
        &self,
        channel: Option<u64>,
    ) -> Result<(Command, Option<String>), String> {
        let lib = self
            .recordings
            .as_ref()
            .ok_or_else(|| "recording needs --record-dir".to_string())?;
        let mut lib = lib
            .lock()
            .map_err(|_| "the recordings are not available".to_string())?;
        if let Some(p) = &self.player
            && let Some(id) = p.playing()
            && channel.is_none_or(|ch| {
                lib.channel(ch)
                    .is_some_and(|c| c.files.iter().any(|f| f.id == id))
            })
        {
            p.stop();
        }
        let done = lib.delete_all(channel);
        let cmd = Command::RecordingsDeleted {
            dir: done.dir,
            files: done.files,
            skipped: done.skipped,
        };
        Ok((cmd, done.error))
    }

    /// Reads the directory of the recordings again (when the recordings are opened).
    pub(crate) fn refresh_recordings(&self) {
        if let Some(lib) = &self.recordings {
            crate::recordings::Library::refresh(lib);
        }
    }

    /// The kind of the scan list (ranges or channels), the scanned items and all items.
    pub(crate) fn scan_summary(&self) -> (crate::scan_list::ListKind, usize, usize) {
        match self.scan_list.lock() {
            Ok(l) => {
                let (on, all) = l.counts();
                (l.kind, on, all)
            }
            Err(_) => (crate::scan_list::ListKind::Ranges, 0, 0),
        }
    }

    /// The error of the last switch or name of the scan list, if it failed.
    pub(crate) fn scan_error(&self) -> Option<String> {
        self.scan_list.lock().ok().and_then(|l| l.error.clone())
    }

    /// The name of a range of the scan list.
    pub(crate) fn range_name(&self, range: usize) -> Option<String> {
        let l = self.scan_list.lock().ok()?;
        if l.kind != crate::scan_list::ListKind::Ranges {
            return None;
        }
        l.items.get(range).and_then(|i| i.name.clone())
    }

    /// The rows of the scan list matching `filter` (any part of the frequency, name or mode,
    /// letter case ignored). In channel mode from the channel file, channels added to the file
    /// while running are listed too, marked `after restart` (they are not in the plan).
    pub(crate) fn scan_rows(&self, filter: &str) -> Vec<ScanRow> {
        use crate::scan_list::{DIGI_HINT, ListKind, Store};
        let Ok(list) = self.scan_list.lock() else {
            return Vec::new();
        };
        let mut rows: Vec<ScanRow> = list
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                if list.kind == ListKind::Ranges {
                    return ScanRow {
                        item: Some(i),
                        freq: it.start,
                        label: format!(
                            "{} - {}",
                            crate::activity::format_mhz(it.start),
                            crate::activity::format_mhz(it.stop)
                        ),
                        step: crate::ranges::khz_text(it.step)
                            .trim_end_matches('k')
                            .to_string(),
                        bw: crate::ranges::khz_text(it.bw)
                            .trim_end_matches('k')
                            .to_string(),
                        mode: it.mode.name(),
                        name: it.name.clone(),
                        enabled: it.enabled,
                        rec: false,
                        note: None,
                    };
                }
                let digi = it.mode == crate::plan::Modulation::Digi || self.digi_near(it.start);
                ScanRow {
                    item: Some(i),
                    freq: it.start,
                    label: self.freq_label(it.start),
                    step: String::new(),
                    bw: crate::ranges::khz_text(it.bw)
                        .trim_end_matches('k')
                        .to_string(),
                    mode: if digi {
                        crate::plan::Modulation::Digi.name()
                    } else {
                        it.mode.name()
                    },
                    name: self.name_near(it.start).map(str::to_string),
                    enabled: it.enabled,
                    rec: self.rec_near(it.start),
                    note: it
                        .inactive
                        .or((digi && self.digi.is_none()).then_some(DIGI_HINT)),
                }
            })
            .collect();
        // Channels added to the channel file while running (named or marked `rec`).
        if list.kind == ListKind::Channels
            && list.items.iter().any(|i| i.store == Store::ChannelFile)
        {
            let mut added: Vec<u64> = self
                .channel_db
                .iter()
                .map(|(f, _)| *f)
                .chain(self.rec_list.lock().map(|l| l.clone()).unwrap_or_default())
                .chain(self.digi_db.iter().copied())
                .filter(|&f| {
                    !list
                        .items
                        .iter()
                        .any(|i| i.start.abs_diff(f) <= NAME_TOLERANCE_HZ)
                })
                .collect();
            added.sort_unstable();
            added.dedup();
            rows.extend(added.into_iter().map(|f| ScanRow {
                item: None,
                freq: f,
                label: self.freq_label(f),
                step: String::new(),
                bw: String::new(),
                mode: if self.digi_near(f) {
                    crate::plan::Modulation::Digi.name()
                } else {
                    ""
                },
                name: self.name_near(f).map(str::to_string),
                enabled: false,
                rec: self.rec_near(f),
                note: Some(AFTER_RESTART),
            }));
            rows.sort_by_key(|r| r.freq);
        }
        let filter = filter.trim().to_lowercase();
        if !filter.is_empty() {
            rows.retain(|r| {
                [r.label.as_str(), r.name.as_deref().unwrap_or(""), r.mode]
                    .iter()
                    .any(|t| t.to_lowercase().contains(&filter))
            });
        }
        rows
    }

    /// The exclusion list: timed entries, then the file entries with their notes.
    pub(crate) fn exclusion_list(&self) -> Vec<crate::exclusions::Item> {
        self.exclusions
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }
}

/// The note of a channel added to the channel file while running: not in the plan.
pub(crate) const AFTER_RESTART: &str = "after restart";

/// A row of the scan list (TUI screen and web GUI).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScanRow {
    /// The item in the shared list; `None` for a channel added to the channel file while running.
    pub(crate) item: Option<usize>,
    /// Range start or channel frequency.
    pub(crate) freq: u64,
    /// `144.000-146.000` or the channel frequency as shown.
    pub(crate) label: String,
    /// Step and bandwidth in kHz (`12.5`), the step empty for a channel.
    pub(crate) step: String,
    pub(crate) bw: String,
    pub(crate) mode: &'static str,
    pub(crate) name: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) rec: bool,
    /// Why the Scan switch is inactive (`after restart`, a digi channel without a digi output).
    pub(crate) note: Option<&'static str>,
}

impl ScanRow {
    /// The item, when its Scan switch can be changed.
    pub(crate) fn switchable(&self) -> Option<usize> {
        self.item.filter(|_| self.note.is_none())
    }
}

/// A column of the activity list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivityColumn {
    Freq,
    Mode,
    Name,
    Total,
    Session,
    Hits,
    Last,
}

impl ActivityColumn {
    /// In the order shown on the screen.
    pub(crate) const ALL: [Self; 7] = [
        Self::Freq,
        Self::Mode,
        Self::Name,
        Self::Total,
        Self::Session,
        Self::Hits,
        Self::Last,
    ];
}

/// Sorting of the activity list: a column and a direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivitySort {
    pub(crate) column: ActivityColumn,
    pub(crate) descending: bool,
}

impl Default for ActivitySort {
    /// By descending total time.
    fn default() -> Self {
        Self {
            column: ActivityColumn::Total,
            descending: true,
        }
    }
}

impl ActivitySort {
    /// The column `step` places to the right (left when negative), wrapping around. Text
    /// columns start ascending, numbers and times descending.
    fn moved(self, step: isize) -> Self {
        let all = ActivityColumn::ALL;
        let i = all.iter().position(|&c| c == self.column).unwrap_or(0) as isize;
        let column = all[(i + step).rem_euclid(all.len() as isize) as usize];
        let descending = !matches!(
            column,
            ActivityColumn::Freq | ActivityColumn::Mode | ActivityColumn::Name
        );
        Self { column, descending }
    }

    fn reversed(self) -> Self {
        Self {
            descending: !self.descending,
            ..self
        }
    }

    /// Order of two rows. Rows without a name, mode or last time stay at the end in both
    /// directions; equal rows are ordered by frequency.
    fn cmp(self, a: &ActivityRow, b: &ActivityRow) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let dir = |o: Ordering| if self.descending { o.reverse() } else { o };
        let text = |x: Option<&str>, y: Option<&str>| match (
            x.filter(|s| !s.is_empty()),
            y.filter(|s| !s.is_empty()),
        ) {
            (Some(x), Some(y)) => dir(x
                .chars()
                .flat_map(char::to_lowercase)
                .cmp(y.chars().flat_map(char::to_lowercase))),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        match self.column {
            ActivityColumn::Freq => dir(a.freq.cmp(&b.freq)),
            ActivityColumn::Mode => text(a.mode, b.mode),
            ActivityColumn::Name => text(a.name.as_deref(), b.name.as_deref()),
            ActivityColumn::Total => dir(a.total.total_cmp(&b.total)),
            ActivityColumn::Session => dir(a.session.total_cmp(&b.session)),
            ActivityColumn::Hits => dir(a.hits.cmp(&b.hits)),
            ActivityColumn::Last => text(Some(&a.last), Some(&b.last)),
        }
        .then(a.freq.cmp(&b.freq))
    }
}

/// A question on the activity screen, answered with `y` or `n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfirmAction {
    /// `[c] clear`: empty the whole activity log.
    Clear,
    /// `[d] delete` on a channel that is not saved: remove this frequency from the activity log.
    Delete(u64),
    /// `[d] delete` on a saved channel: remove it from the channel file and, with `activity`
    /// (`[Tab]`), its entry from the activity log.
    DeleteChannel { freq: u64, activity: bool },
    /// `[d] delete` on the exclusions screen: remove this exclusion (`timed`: it ends now).
    DeleteExclusion { freq: u64, timed: bool },
    /// `[d] delete` on the recordings screen: delete this file.
    DeleteRecording(u64),
    /// `[D] delete all` on the recordings screen: all the files, or those of this channel.
    DeleteAllRecordings(Option<u64>),
}

/// Matching tolerance of channel file names on the activity and exclusions screens.
const NAME_TOLERANCE_HZ: u64 = 4_000;
/// Longest text typed in a popup (channel name or exclusion note).
const LABEL_MAX: usize = 40;

/// Why `[X]` does nothing on an activity entry outside the scan plan.
const NO_ADJACENT: &str = "not in the scan plan: no adjacent channels, [x] excludes it alone";

/// What the text popup is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// A channel name and the `digi` mode (`[l] edit channel` on the activity screen and in the
    /// detection history, `[Tab]` switches `digi`), saved to the channel file; `was`: the `digi`
    /// mode when the popup opened.
    Label { digi: bool, was: bool },
    /// An optional note for an exclusion (`[x]`/`[X]`); `wide` also excludes the adjacent
    /// channels of `channel`. `[Tab]` chooses `minutes` for a timed exclusion (`None`: saved).
    Exclude {
        channel: Option<usize>,
        wide: bool,
        minutes: Option<u32>,
    },
    /// The note of an existing exclusion (`[Enter]` on the exclusions screen).
    Note,
    /// The name of a range of the scan list (`[l]` on the scan list screen), saved to the range
    /// file; an empty name removes it.
    RangeName { item: usize },
}

/// The next duration of a timed exclusion after `[Tab]`: permanent, then each of
/// `TIMED_MINUTES`, then permanent again.
fn next_minutes(m: Option<u32>) -> Option<u32> {
    let all = crate::exclusions::TIMED_MINUTES;
    match m {
        None => all.first().copied(),
        Some(m) => all.iter().copied().skip_while(|&x| x != m).nth(1),
    }
}

/// A text popup: the frequency, the typed text and an error, if the last save failed.
pub struct LabelEdit {
    kind: EditKind,
    freq: u64,
    text: String,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Main,
    Activity,
    Exclusions,
    Recordings,
    ScanList,
}

/// Linux thermal zone of the processor (millidegrees Celsius); missing on Windows and on
/// computers without a sensor, then no temperature is shown.
const CPU_TEMP_FILE: &str = "/sys/class/thermal/thermal_zone0/temp";

/// Program CPU usage (percent of one core), processor temperature (°C) and physical memory
/// (working set / RSS, bytes), measured once per second.
pub(crate) struct CpuMeter {
    last: Option<(Instant, Duration)>,
    pub(crate) percent: Option<f64>,
    pub(crate) temp: Option<f64>,
    pub(crate) ram: Option<usize>,
}

impl CpuMeter {
    pub(crate) fn new() -> Self {
        CpuMeter {
            last: None,
            percent: None,
            temp: None,
            ram: None,
        }
    }

    pub(crate) fn update(&mut self) {
        let now = Instant::now();
        let Ok(cpu) = cpu_time::ProcessTime::try_now().map(|t| t.as_duration()) else {
            return;
        };
        match self.last {
            Some((t, c)) if now - t >= Duration::from_secs(1) => {
                let wall = (now - t).as_secs_f64();
                self.percent = Some(100.0 * cpu.saturating_sub(c).as_secs_f64() / wall);
                self.last = Some((now, cpu));
            }
            Some(_) => return,
            None => self.last = Some((now, cpu)),
        }
        self.temp = std::fs::read_to_string(CPU_TEMP_FILE)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|m| m / 1000.0);
        self.ram = memory_stats::memory_stats().map(|m| m.physical_mem);
    }

    /// `9 %` or, with a temperature, `9 % / 48C`; `sep` and `unit` set the spacing for the
    /// one-line statistics (`9%/48C`).
    pub(crate) fn text(&self, unit: &str, sep: &str) -> String {
        match (self.percent, self.temp) {
            (None, _) => "-".to_string(),
            (Some(p), None) => format!("{p:.0}{unit}"),
            (Some(p), Some(t)) => format!("{p:.0}{unit}{sep}{t:.0}C"),
        }
    }
}

struct App {
    ctx: UiContext,
    status: Option<Status>,
    spectrum: Option<Spectrum>,
    lock: Option<LockView>,
    history: VecDeque<HistoryItem>,
    screen: Screen,
    activity_sel: usize,
    activity_sort: ActivitySort,
    exclusions_sel: usize,
    /// The selected detection history row (`[Tab]` on the main screen), `None` without one.
    history_sel: Option<usize>,
    cpu: CpuMeter,
    edit: Option<LabelEdit>,
    /// A confirmation (`[c] clear`, `[d] delete`, `[D] delete all`), with an error if saving
    /// failed.
    confirm: Option<(ConfirmAction, Option<String>)>,
    /// A message shown for a few seconds instead of the key help (e.g. why `[r]` did nothing).
    notice: Option<(String, Instant)>,
    /// A message in a popup until `[Esc]` (e.g. no local audio output for playback).
    message: Option<String>,
    /// Recordings screen: the selected channel, the channel whose files are listed and the
    /// selected file.
    rec_sel: usize,
    rec_channel: Option<u64>,
    rec_file_sel: usize,
    /// Scan list screen: the selected row, the text filter (channels) and whether it is being
    /// typed.
    scan_sel: usize,
    scan_filter: String,
    scan_filter_edit: bool,
}

/// Runs the TUI until the scanner finishes (the event channel closes).
pub fn run(
    ctx: UiContext,
    events: Receiver<UiEvent>,
    commands: Sender<Command>,
) -> anyhow::Result<()> {
    // `init` enters the alternate screen and raw mode and installs a panic hook that restores
    // the terminal.
    let mut terminal = ratatui::init();
    let mut app = App {
        ctx,
        status: None,
        spectrum: None,
        lock: None,
        history: VecDeque::new(),
        screen: Screen::Main,
        activity_sel: 0,
        activity_sort: ActivitySort::default(),
        exclusions_sel: 0,
        history_sel: None,
        cpu: CpuMeter::new(),
        edit: None,
        confirm: None,
        notice: None,
        message: None,
        rec_sel: 0,
        rec_channel: None,
        rec_file_sel: 0,
        scan_sel: 0,
        scan_filter: String::new(),
        scan_filter_edit: false,
    };
    let result = event_loop(&mut terminal, &mut app, &events, &commands);
    ratatui::restore();
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    events: &Receiver<UiEvent>,
    commands: &Sender<Command>,
) -> anyhow::Result<()> {
    let mut quitting: Option<Instant> = None;
    loop {
        loop {
            match events.try_recv() {
                Ok(e) => app.apply(e),
                Err(TryRecvError::Empty) => break,
                // The scanner finished.
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if quitting.is_some_and(|t| t.elapsed() > QUIT_TIMEOUT) {
            return Ok(());
        }
        app.cpu.update();
        terminal.draw(|f| view::draw(f, app))?;
        if event::poll(FRAME)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            // The label popup takes all keys (also `q`), except Ctrl+C.
            if app.edit.is_some() && !ctrl_c {
                if let Some(cmd) = app.edit_key(key.code) {
                    let _ = commands.send(cmd);
                }
                continue;
            }
            // A message takes all keys (except Ctrl+C) until `[Esc]`.
            if app.message.is_some() && !ctrl_c {
                if key.code == KeyCode::Esc {
                    app.message = None;
                }
                continue;
            }
            if app.confirm.is_some() && !ctrl_c {
                if let Some(cmd) = app.confirm_key(key.code) {
                    let _ = commands.send(cmd);
                }
                continue;
            }
            if ctrl_c || key.code == KeyCode::Char('q') {
                let _ = commands.send(Command::Quit);
                quitting.get_or_insert_with(Instant::now);
                continue;
            }
            if let Some(cmd) = app.key(key.code) {
                let _ = commands.send(cmd);
            }
        }
    }
}

impl App {
    fn change_nr_strength(&self, step: i32) {
        let _ = self
            .ctx
            .nr_strength
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |m| {
                Some((m as i32 + step).clamp(0, 100) as u32)
            });
    }

    fn apply(&mut self, e: UiEvent) {
        match e {
            UiEvent::Status(s) => self.status = Some(s),
            UiEvent::Spectrum(s) => self.spectrum = Some(s),
            UiEvent::Lock(l) => self.lock = Some(l),
            UiEvent::Unlock => self.lock = None,
            UiEvent::History(h) => {
                self.history.push_front(h);
                self.history.truncate(HISTORY_LEN);
                // The selection stays on the same activity.
                if let Some(sel) = &mut self.history_sel {
                    *sel = (*sel + 1).min(self.history.len() - 1);
                }
            }
            UiEvent::ExclusionsChanged | UiEvent::ScanListChanged => {}
        }
    }

    /// Handles a key; returns a command for the scanner, if any.
    fn key(&mut self, code: KeyCode) -> Option<Command> {
        match self.screen {
            Screen::Main => match code {
                KeyCode::Char('p') => Some(Command::TogglePause),
                KeyCode::Char(' ') => Some(Command::Skip),
                KeyCode::Char(c @ ('x' | 'X')) => {
                    // The note popup; the exclusion is sent on Enter. With a history row
                    // selected, `x`/`X` exclude that row's channel.
                    if let Some(sel) = self.history_sel {
                        if let Some(h) = self.history.get(sel) {
                            self.edit = Some(LabelEdit {
                                kind: EditKind::Exclude {
                                    channel: Some(h.channel),
                                    wide: c == 'X',
                                    minutes: None,
                                },
                                freq: h.freq,
                                text: String::new(),
                                error: None,
                            });
                        }
                    } else if let Some(l) = self.lock {
                        self.edit = Some(LabelEdit {
                            kind: EditKind::Exclude {
                                channel: Some(l.channel),
                                wide: c == 'X',
                                minutes: None,
                            },
                            freq: l.freq,
                            text: String::new(),
                            error: None,
                        });
                    }
                    None
                }
                KeyCode::Char('u') => Some(Command::UndoExclusion),
                KeyCode::Char('+') | KeyCode::Char('=') => Some(Command::Squelch(SQUELCH_STEP)),
                KeyCode::Char('-') => Some(Command::Squelch(-SQUELCH_STEP)),
                KeyCode::Char('m') => {
                    self.ctx.muted.fetch_xor(true, Ordering::Relaxed);
                    None
                }
                KeyCode::Char('n') => {
                    self.ctx.nr.fetch_xor(true, Ordering::Relaxed);
                    None
                }
                KeyCode::Char('<') | KeyCode::Char(',') => {
                    self.change_nr_strength(-NR_STRENGTH_STEP);
                    None
                }
                KeyCode::Char('>') | KeyCode::Char('.') => {
                    self.change_nr_strength(NR_STRENGTH_STEP);
                    None
                }
                KeyCode::Char('a') => {
                    self.screen = Screen::Activity;
                    None
                }
                KeyCode::Char('e') => {
                    self.screen = Screen::Exclusions;
                    None
                }
                KeyCode::Char('g') => {
                    self.screen = Screen::ScanList;
                    None
                }
                KeyCode::Char('w') if self.ctx.recordings.is_some() => {
                    self.ctx.refresh_recordings();
                    self.screen = Screen::Recordings;
                    self.rec_channel = None;
                    None
                }
                // The history selection: `[l]` names the selected channel.
                KeyCode::Tab => {
                    self.history_sel = match self.history_sel {
                        None if !self.history.is_empty() => Some(0),
                        _ => None,
                    };
                    None
                }
                KeyCode::Esc => {
                    self.history_sel = None;
                    None
                }
                KeyCode::Char('l') => {
                    if let Some(h) = self.history_sel.and_then(|s| self.history.get(s)) {
                        self.open_label(h.freq);
                    }
                    None
                }
                KeyCode::Char('r') => {
                    if let Some(freq) = self
                        .history_sel
                        .and_then(|s| self.history.get(s))
                        .map(|h| h.freq)
                    {
                        self.toggle_rec(freq);
                    }
                    None
                }
                KeyCode::Char('d') => {
                    if let Some(h) = self.history_sel.and_then(|s| self.history.get(s)) {
                        self.open_delete(h.freq);
                    }
                    None
                }
                _ => {
                    if let Some(sel) = &mut self.history_sel {
                        scroll(sel, self.history.len(), code);
                    }
                    None
                }
            },
            Screen::Activity => {
                let rows = self.activity_rows();
                match code {
                    KeyCode::Char('a') | KeyCode::Esc => self.screen = Screen::Main,
                    KeyCode::Char(c @ ('x' | 'X')) => {
                        if let Some(r) = rows.get(self.activity_sel) {
                            let wide = c == 'X';
                            // The adjacent channels need the grid of the plan channel.
                            let channel = wide.then(|| self.ctx.channel_near(r.freq)).flatten();
                            if wide && channel.is_none() {
                                self.notice = Some((NO_ADJACENT.into(), Instant::now()));
                                return None;
                            }
                            self.edit = Some(LabelEdit {
                                kind: EditKind::Exclude {
                                    channel,
                                    wide,
                                    minutes: None,
                                },
                                freq: r.freq,
                                text: String::new(),
                                error: None,
                            });
                        }
                    }
                    KeyCode::Char('c') => self.confirm = Some((ConfirmAction::Clear, None)),
                    KeyCode::Char('d') => {
                        if let Some(r) = rows.get(self.activity_sel) {
                            self.open_delete(r.freq);
                        }
                    }
                    KeyCode::Left => self.sort_activity(self.activity_sort.moved(-1), &rows),
                    KeyCode::Right => self.sort_activity(self.activity_sort.moved(1), &rows),
                    KeyCode::Char('s') => self.sort_activity(self.activity_sort.reversed(), &rows),
                    KeyCode::Char('l') => {
                        if let Some(r) = rows.get(self.activity_sel) {
                            self.open_label(r.freq);
                        }
                    }
                    KeyCode::Char('r') => {
                        if let Some(r) = rows.get(self.activity_sel) {
                            self.toggle_rec(r.freq);
                        }
                    }
                    _ => scroll(&mut self.activity_sel, rows.len(), code),
                }
                None
            }
            Screen::Exclusions => {
                let list = self.exclusion_list();
                match code {
                    KeyCode::Char('e') | KeyCode::Esc => self.screen = Screen::Main,
                    KeyCode::Enter => {
                        if let Some(e) = list.get(self.exclusions_sel) {
                            self.edit = Some(LabelEdit {
                                kind: EditKind::Note,
                                freq: e.freq,
                                text: e.note.clone().unwrap_or_default(),
                                error: None,
                            });
                        }
                    }
                    KeyCode::Char('d') => {
                        if let Some(e) = list.get(self.exclusions_sel) {
                            let action = ConfirmAction::DeleteExclusion {
                                freq: e.freq,
                                timed: e.until.is_some(),
                            };
                            self.confirm = Some((action, None));
                        }
                    }
                    // A timed exclusion becomes permanent.
                    KeyCode::Char('s') => {
                        return list
                            .get(self.exclusions_sel)
                            .filter(|e| e.until.is_some())
                            .map(|e| Command::KeepExclusion(e.freq));
                    }
                    _ => scroll(&mut self.exclusions_sel, list.len(), code),
                }
                None
            }
            Screen::ScanList => self.scan_list_key(code),
            Screen::Recordings => {
                match self.rec_channel {
                    None => {
                        let chans = self.ctx.rec_channels();
                        match code {
                            KeyCode::Char('w') | KeyCode::Esc => self.screen = Screen::Main,
                            KeyCode::Enter => {
                                if let Some(c) = chans.get(self.rec_sel) {
                                    self.rec_channel = Some(c.id);
                                    self.rec_file_sel = 0;
                                }
                            }
                            KeyCode::Char('D') if !chans.is_empty() => {
                                self.confirm =
                                    Some((ConfirmAction::DeleteAllRecordings(None), None));
                            }
                            _ => scroll(&mut self.rec_sel, chans.len(), code),
                        }
                    }
                    Some(ch) => {
                        let files = self.ctx.rec_files(ch);
                        match code {
                            KeyCode::Esc => self.rec_channel = None,
                            KeyCode::Enter => {
                                if let Some(f) = files.get(self.rec_file_sel) {
                                    self.play(f.id, f.path.clone());
                                }
                            }
                            KeyCode::Char('d') => {
                                if let Some(f) = files.get(self.rec_file_sel) {
                                    self.confirm =
                                        Some((ConfirmAction::DeleteRecording(f.id), None));
                                }
                            }
                            KeyCode::Char('D') if !files.is_empty() => {
                                self.confirm =
                                    Some((ConfirmAction::DeleteAllRecordings(Some(ch)), None));
                            }
                            _ => scroll(&mut self.rec_file_sel, files.len(), code),
                        }
                    }
                }
                None
            }
        }
    }

    /// Plays a recording on the local output, or stops it when it is playing.
    fn play(&mut self, id: u64, path: PathBuf) {
        match &self.ctx.player {
            None => self.message = Some("Audio output disabled".into()),
            Some(p) if p.playing() == Some(id) => p.stop(),
            Some(p) => p.play(id, path),
        }
    }

    /// Switches the recording of `freq` (`[r]`); an error is shown instead of the key help.
    fn toggle_rec(&mut self, freq: u64) {
        if let Err(e) = self.ctx.set_rec(freq, !self.ctx.rec_near(freq)) {
            self.notice = Some((e, Instant::now()));
        }
    }

    /// Opens the delete confirmation for `freq`: a saved channel is deleted from the channel
    /// file, one that is not saved has only its activity log entry.
    fn open_delete(&mut self, freq: u64) {
        let action = if self.ctx.saved_near(freq) {
            ConfirmAction::DeleteChannel {
                freq,
                activity: false,
            }
        } else {
            ConfirmAction::Delete(freq)
        };
        self.confirm = Some((action, None));
    }

    /// Opens the label popup for `freq`, prefilled with the current name and `digi` mode.
    fn open_label(&mut self, freq: u64) {
        let digi = self.ctx.digi_near(freq);
        self.edit = Some(LabelEdit {
            kind: EditKind::Label { digi, was: digi },
            freq,
            text: self.ctx.name_near(freq).unwrap_or("").to_string(),
            error: None,
        });
    }

    /// Sorts the activity list, keeping the selection on the same frequency.
    fn sort_activity(&mut self, sort: ActivitySort, rows: &[ActivityRow]) {
        let freq = rows.get(self.activity_sel).map(|r| r.freq);
        self.activity_sort = sort;
        if let Some(freq) = freq {
            self.activity_sel = self
                .activity_rows()
                .iter()
                .position(|r| r.freq == freq)
                .unwrap_or(0);
        }
    }

    /// A key in the confirmation: `y` does the action, `n` or Esc cancels, Tab switches the
    /// option of a saved channel. Returns a command for the scanner (the mode of a deleted
    /// `digi` channel, an exclusion to remove, a deleted recording to log), if any.
    fn confirm_key(&mut self, code: KeyCode) -> Option<Command> {
        let (mut action, _) = self.confirm.clone()?;
        let mut cmd = None;
        match code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let result = match action {
                    ConfirmAction::Clear => self.ctx.clear_activity(),
                    ConfirmAction::Delete(freq) => self.ctx.delete_activity(freq),
                    ConfirmAction::DeleteChannel { freq, activity } => {
                        let was = self.ctx.digi_near(freq);
                        self.ctx.delete_channel(freq).and_then(|deleted| {
                            // The scanner changes the channel mode at once.
                            cmd = was.then_some(Command::SetDigi {
                                freq: deleted,
                                digi: false,
                            });
                            if !activity {
                                return Ok(());
                            }
                            // The channel is gone: after an error only the log entry is left.
                            action = ConfirmAction::Delete(freq);
                            self.ctx.delete_activity(freq)
                        })
                    }
                    ConfirmAction::DeleteExclusion { freq, .. } => {
                        cmd = Some(Command::RemoveExclusion(freq));
                        let len = self.exclusion_list().len();
                        self.exclusions_sel = self.exclusions_sel.min(len.saturating_sub(2));
                        Ok(())
                    }
                    ConfirmAction::DeleteRecording(id) => {
                        self.ctx.delete_recording(id).map(|path| {
                            cmd = Some(Command::RecordingDeleted(path));
                        })
                    }
                    ConfirmAction::DeleteAllRecordings(ch) => {
                        self.ctx.delete_all_recordings(ch).and_then(|(log, error)| {
                            cmd = Some(log);
                            error.map_or(Ok(()), Err)
                        })
                    }
                };
                // Some files may be gone also after an error.
                if action == ConfirmAction::DeleteAllRecordings(None) {
                    self.rec_sel = 0;
                }
                match result {
                    Ok(()) => {
                        self.confirm = None;
                        if action == ConfirmAction::Clear {
                            self.activity_sel = 0;
                        }
                        if matches!(action, ConfirmAction::Delete(_)) {
                            let len = self.activity_rows().len();
                            self.activity_sel = self.activity_sel.min(len.saturating_sub(1));
                        }
                        // Back to the channels when the last file of the channel went.
                        if let (
                            ConfirmAction::DeleteRecording(_)
                            | ConfirmAction::DeleteAllRecordings(Some(_)),
                            Some(ch),
                        ) = (action, self.rec_channel)
                        {
                            let n = self.ctx.rec_files(ch).len();
                            if n == 0 {
                                self.rec_channel = None;
                            }
                            self.rec_file_sel = self.rec_file_sel.min(n.saturating_sub(1));
                        }
                    }
                    Err(e) => self.confirm = Some((action, Some(e))),
                }
            }
            KeyCode::Tab => {
                if let Some((ConfirmAction::DeleteChannel { activity, .. }, _)) = &mut self.confirm
                {
                    *activity = !*activity;
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => self.confirm = None,
            _ => {}
        }
        cmd
    }

    /// A key in the text popup: typing, Backspace, Enter saves (a label) or excludes (with the
    /// note, if any), Esc cancels. Returns a command for the scanner, if any.
    fn edit_key(&mut self, code: KeyCode) -> Option<Command> {
        let edit = self.edit.as_mut()?;
        match code {
            KeyCode::Esc => self.edit = None,
            KeyCode::Backspace => {
                edit.text.pop();
            }
            KeyCode::Tab => match &mut edit.kind {
                EditKind::Label { digi, .. } => *digi = !*digi,
                EditKind::Exclude { minutes, .. } => *minutes = next_minutes(*minutes),
                EditKind::Note | EditKind::RangeName { .. } => {}
            },
            KeyCode::Char(c) if edit.text.chars().count() < LABEL_MAX && !c.is_control() => {
                edit.text.push(c);
            }
            KeyCode::Enter => {
                let text = edit.text.trim().to_string();
                let freq = edit.freq;
                match edit.kind {
                    EditKind::Exclude {
                        channel,
                        wide,
                        minutes,
                    } => {
                        self.edit = None;
                        return Some(Command::Exclude {
                            freq,
                            channel,
                            wide,
                            note: (!text.is_empty()).then_some(text),
                            minutes,
                        });
                    }
                    EditKind::Note => {
                        self.edit = None;
                        return Some(Command::SetExclusionNote {
                            freq,
                            note: (!text.is_empty()).then_some(text),
                        });
                    }
                    EditKind::RangeName { item } => {
                        self.edit = None;
                        return Some(Command::NameRange {
                            item,
                            name: (!text.is_empty()).then_some(text),
                        });
                    }
                    EditKind::Label { digi, was } => {
                        if text.is_empty() && !digi {
                            edit.error =
                                Some("the name is empty (with [Tab] digi it may be)".into());
                            return None;
                        }
                        let name = (!text.is_empty()).then_some(text.as_str());
                        match self.ctx.set_label(freq, name, digi) {
                            Ok(written) => {
                                self.edit = None;
                                // The scanner changes the channel mode at once.
                                if digi != was {
                                    return Some(Command::SetDigi {
                                        freq: written,
                                        digi,
                                    });
                                }
                            }
                            Err(e) => edit.error = Some(e),
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn activity_rows(&self) -> Vec<ActivityRow> {
        self.ctx.activity_rows(self.activity_sort)
    }

    /// The rows of the scan list screen (with the text filter in channel mode).
    fn scan_rows(&self) -> Vec<ScanRow> {
        self.ctx.scan_rows(&self.scan_filter)
    }

    /// A key on the scan list screen: `[space]` switches the selected row, `[l]` names it,
    /// `[A]`/`[N]` switch all (filtered) rows on or off as one write; channels also `[r]` rec
    /// and `[/]` the text filter.
    fn scan_list_key(&mut self, code: KeyCode) -> Option<Command> {
        use crate::scan_list::ListKind;
        let channels = self.ctx.scan_summary().0 == ListKind::Channels;
        if self.scan_filter_edit {
            match code {
                KeyCode::Enter => self.scan_filter_edit = false,
                KeyCode::Esc => {
                    self.scan_filter_edit = false;
                    self.scan_filter.clear();
                }
                KeyCode::Backspace => {
                    self.scan_filter.pop();
                }
                KeyCode::Char(c)
                    if self.scan_filter.chars().count() < LABEL_MAX && !c.is_control() =>
                {
                    self.scan_filter.push(c);
                }
                _ => {}
            }
            self.scan_sel = 0;
            return None;
        }
        let rows = self.scan_rows();
        let sel = rows.get(self.scan_sel.min(rows.len().saturating_sub(1)));
        match code {
            KeyCode::Char('g') | KeyCode::Esc => self.screen = Screen::Main,
            KeyCode::Char(' ') => {
                if let Some(r) = sel
                    && let Some(item) = r.switchable()
                {
                    return Some(Command::SetScan {
                        items: vec![item],
                        on: !r.enabled,
                    });
                }
            }
            KeyCode::Char(c @ ('A' | 'N')) => {
                let items: Vec<usize> = rows.iter().filter_map(ScanRow::switchable).collect();
                if !items.is_empty() {
                    return Some(Command::SetScan {
                        items,
                        on: c == 'A',
                    });
                }
            }
            KeyCode::Char('l') => match sel {
                Some(r) if !channels => {
                    if let Some(item) = r.item {
                        self.edit = Some(LabelEdit {
                            kind: EditKind::RangeName { item },
                            freq: r.freq,
                            text: r.name.clone().unwrap_or_default(),
                            error: None,
                        });
                    }
                }
                Some(r) => {
                    let freq = r.freq;
                    self.open_label(freq);
                }
                None => {}
            },
            KeyCode::Char('r') if channels => {
                if let Some(freq) = sel.map(|r| r.freq) {
                    self.toggle_rec(freq);
                }
            }
            KeyCode::Char('/') if channels => {
                self.scan_filter_edit = true;
            }
            _ => scroll(&mut self.scan_sel, rows.len(), code),
        }
        None
    }

    fn exclusion_list(&self) -> Vec<crate::exclusions::Item> {
        self.ctx.exclusion_list()
    }
}

/// File size: `1.2 MB`, below 1 MB in kB (`37 kB`).
pub(crate) fn file_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{} kB", bytes.div_ceil(1 << 10))
    }
}

/// A channel on the recordings screen.
pub(crate) struct RecChannelRow {
    pub(crate) id: u64,
    pub(crate) label: String,
    pub(crate) name: Option<String>,
    /// Files on the disk.
    pub(crate) count: usize,
    /// Files listed (at most `recordings::LIST_MAX`).
    pub(crate) listed: usize,
    pub(crate) total: f64,
    pub(crate) last: String,
}

/// A file on the recordings screen.
pub(crate) struct RecFileRow {
    pub(crate) id: u64,
    pub(crate) path: PathBuf,
    pub(crate) time: String,
    pub(crate) seconds: Option<f64>,
    pub(crate) bytes: u64,
    /// Being recorded now.
    pub(crate) writing: bool,
}

pub(crate) struct ActivityRow {
    pub(crate) freq: u64,
    /// Name from the channel file, if known.
    pub(crate) name: Option<String>,
    pub(crate) total: f64,
    pub(crate) session: f64,
    pub(crate) hits: u64,
    pub(crate) last: String,
    /// Mode shown: `DIGI` for a digi channel file entry, otherwise the mode of the last
    /// activity (older log lines have none).
    pub(crate) mode: Option<&'static str>,
    /// Marked `rec` in the channel file.
    pub(crate) rec: bool,
}

/// Moves a list selection with the arrow, page and home/end keys.
fn scroll(sel: &mut usize, len: usize, code: KeyCode) {
    let last = len.saturating_sub(1);
    *sel = match code {
        KeyCode::Up => sel.saturating_sub(1),
        KeyCode::Down => (*sel + 1).min(last),
        KeyCode::PageUp => sel.saturating_sub(10),
        KeyCode::PageDown => (*sel + 10).min(last),
        KeyCode::Home => 0,
        KeyCode::End => last,
        _ => *sel,
    }
    .min(last);
}

/// The context of the interface tests: two ranges (the airband named, 430-440 MHz switched off),
/// a named channel, exclusions and one channel marked `rec`.
#[cfg(test)]
pub(crate) fn test_context() -> UiContext {
    UiContext {
        device: "airspy 2064c8703d20018".into(),
        sample_rate: 6e6,
        gain: "agc=true,VGA=7".into(),
        ranges: vec![
            RangeLabel {
                span: "118.000 - 136.675 MHz".into(),
                start: 118_000_000,
                stop: 136_675_000,
            },
            RangeLabel {
                span: "430.000-440.000 MHz".into(),
                start: 430_000_000,
                stop: 440_000_000,
            },
        ],
        window_range: vec![0, 0, 0, 0, 1, 1, 1, 1, 1, 1],
        window_names: (0..10).map(|i| format!("A{i}")).collect(),
        window_span: (0..10u64)
            .map(|i| match i {
                0..4 => (
                    118_000_000 + i * 4_700_000,
                    118_000_000 + i * 4_700_000 + 4_690_000,
                ),
                _ => {
                    let s = 430_000_000 + (i - 4) * 1_600_000;
                    (s, s + 1_590_000)
                }
            })
            .collect(),
        names: vec![Some("AMATEUR CALLING FREQ".into()), None],
        channel_db: vec![(145_500_000, "AMATEUR CALLING FREQ".into())],
        digi_db: Vec::new(),
        raster25: Vec::new(),
        channels_path: None,
        channel_freqs: vec![145_500_000, 433_375_000],
        activity: Arc::new(Mutex::new(ActivityLog::default())),
        activity_path: PathBuf::from("rfscan-activity.txt"),
        exclusions: Arc::new(Mutex::new(vec![
            crate::exclusions::Item {
                freq: 433_625_000,
                note: Some("beacon".into()),
                until: Some(Instant::now() + Duration::from_secs(23 * 60)),
            },
            crate::exclusions::Item {
                freq: 120_000_000,
                note: Some("receiver carrier".into()),
                until: None,
            },
            crate::exclusions::Item {
                freq: 136_975_000,
                note: None,
                until: None,
            },
        ])),
        exclusions_path: PathBuf::from("rfscan-exclude.txt"),
        muted: Arc::new(AtomicBool::new(false)),
        nr: Arc::new(AtomicBool::new(true)),
        nr_strength: Arc::new(AtomicU32::new(70)),
        underruns: Arc::new(AtomicU64::new(0)),
        digi: None,
        dsd: None,
        dsd_console: None,
        voice: None,
        rec_list: Arc::new(Mutex::new(vec![433_375_000])),
        recorder: None,
        recordings: None,
        player: None,
        scan_list: Arc::new(Mutex::new(test_ranges())),
    }
}

#[cfg(test)]
/// The ranges of the test context: the airband named, 430-440 MHz switched off.
pub(crate) fn test_ranges() -> crate::scan_list::ScanList {
    use crate::plan::Modulation;
    use crate::scan_list::{ListKind, ScanItem, ScanList, Store};
    let item = |start, stop, step, mode, name: Option<&str>, enabled| ScanItem {
        start,
        stop,
        step,
        bw: step,
        mode,
        name: name.map(str::to_string),
        enabled,
        store: Store::RangeFile,
        channels: 0..0,
        inactive: None,
    };
    ScanList {
        kind: ListKind::Ranges,
        items: vec![
            item(
                118_000_000,
                136_675_000,
                25_000.0 / 3.0,
                Modulation::Am,
                Some("Airband"),
                true,
            ),
            item(
                430_000_000,
                440_000_000,
                25_000.0,
                Modulation::Nfm,
                None,
                false,
            ),
        ],
        ranges_path: None,
        channels_path: None,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{LockView, SPECTRUM_BINS, ScanState, Spectrum, Status};
    use crate::plan::Modulation;
    use ratatui::backend::TestBackend;

    fn app() -> App {
        let ctx = test_context();
        let mut a = App {
            ctx,
            status: None,
            spectrum: None,
            lock: None,
            history: VecDeque::new(),
            screen: Screen::Main,
            activity_sel: 0,
            activity_sort: ActivitySort::default(),
            exclusions_sel: 0,
            history_sel: None,
            cpu: CpuMeter {
                last: None,
                percent: Some(9.0),
                temp: None,
                ram: Some(48 << 20),
            },
            edit: None,
            confirm: None,
            notice: None,
            message: None,
            rec_sel: 0,
            rec_channel: None,
            rec_file_sel: 0,
            scan_sel: 0,
            scan_filter: String::new(),
            scan_filter_edit: false,
        };
        a.apply(UiEvent::Status(Status {
            state: ScanState::Scanning,
            window: 6,
            visited: 0,
            cycles: 128,
            windows_per_s: 41.2,
            mhz_per_s: 203.4,
            overflows: 0,
            timeouts: 0,
            rejected: 4,
            squelch_snr: 10.0,
            hysteresis: 3.0,
        }));
        let mut snr = [0.0f32; SPECTRUM_BINS];
        snr[40] = 22.0;
        snr[10] = 8.0;
        a.apply(UiEvent::Spectrum(Spectrum {
            window: 6,
            first_hz: 432_806_250,
            last_hz: 434_393_750,
            lo_hz: 433_606_250,
            bins: SPECTRUM_BINS,
            snr_db: snr,
            excluded: [false; SPECTRUM_BINS],
            noise_db: -88.1,
            strongest: Some((433_612_500, 22.0)),
        }));
        for (ch, freq) in [(0usize, 145_500_000u64), (1, 433_375_000)] {
            a.apply(UiEvent::History(crate::events::HistoryItem {
                at: chrono::Local::now(),
                channel: ch,
                freq,
                mode: Modulation::Nfm,
                peak_snr_db: 35.3,
                peak_rssi_db: -53.4,
                duration: Duration::from_millis(4300),
            }));
        }
        a
    }

    fn lock() -> UiEvent {
        UiEvent::Lock(LockView {
            channel: 0,
            freq: 145_500_000,
            mode: Modulation::Nfm,
            bw: 12_500.0,
            rssi_db: -53.8,
            noise_db: -88.2,
            peak_rssi_db: -53.4,
            peak_snr_db: 35.3,
            start: Instant::now(),
            hang: None,
            agc_db: Some(5.6),
        })
    }

    fn render(app: &App, w: u16, h: u16) -> String {
        let mut t = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| view::draw(f, app)).unwrap();
        let buf = t.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Renders the main screens at the typical sizes (printed with `--nocapture` for review).
    #[test]
    fn layouts_fit() {
        let mut a = app();
        let scan = render(&a, 100, 30);
        println!("{scan}\n");
        assert!(scan.contains("SCANNING") && scan.contains("430.000-440.000 MHz"));
        let row = |s: &str| s.lines().position(|l| l.contains("detection history"));
        let scan_small = render(&a, 80, 24);
        // Pause: the message appears above SCANNING, which stays in place.
        let big_row = |s: &str| s.lines().position(|l| l.contains("██████ ██████ ██████"));
        let mut paused = app();
        if let Some(st) = paused.status.as_mut() {
            st.state = ScanState::Paused;
        }
        let p = render(&paused, 100, 30);
        println!("{p}\n");
        assert_eq!(big_row(&scan), big_row(&p));
        assert!(p.contains("PAUSED: press [p] to resume"));
        // Label popup on the activity screen.
        paused.screen = Screen::Activity;
        paused.edit = Some(LabelEdit {
            kind: EditKind::Label {
                digi: false,
                was: false,
            },
            freq: 145_500_000,
            text: "CALLING".into(),
            error: None,
        });
        paused.edit_key(KeyCode::Tab);
        let pop = render(&paused, 100, 30);
        println!("{pop}\n");
        assert!(pop.contains("channel: 145.500 MHz") && pop.contains("> CALLING"));
        assert!(pop.contains("digi: [x]") && pop.contains("[Tab] digi"));
        paused.edit = None;
        paused.confirm = Some((ConfirmAction::Clear, None));
        let confirm = render(&paused, 100, 30);
        println!("{confirm}\n");
        assert!(confirm.contains("Are you sure? [y]es / [n]o"));
        // Exclusion note popup and the list with notes.
        paused.confirm = None;
        paused.screen = Screen::Exclusions;
        paused.edit = Some(LabelEdit {
            kind: EditKind::Exclude {
                channel: Some(0),
                wide: true,
                minutes: None,
            },
            freq: 145_500_000,
            text: "interference".into(),
            error: None,
        });
        let note = render(&paused, 100, 30);
        println!("{note}\n");
        assert!(note.contains("exclude with adjacent channels: 145.500 MHz"));
        assert!(note.contains("note: interference") && note.contains("receiver carrier"));
        assert!(note.contains("for: [permanent]") && note.contains("[Tab] duration"));
        // The timed entry on top, with the minutes left.
        assert!(note.contains("23 min") && note.contains("beacon"));
        // `[Tab]` goes through the durations and back to permanent.
        paused.edit_key(KeyCode::Tab);
        assert!(render(&paused, 100, 30).contains("[10 min]"));
        for _ in 0..3 {
            paused.edit_key(KeyCode::Tab);
        }
        assert!(render(&paused, 100, 30).contains("for: [permanent]"));
        paused.edit_key(KeyCode::Tab);
        // Enter sends the exclusion with the note; an empty note is no note.
        assert_eq!(
            paused.edit_key(KeyCode::Enter),
            Some(Command::Exclude {
                freq: 145_500_000,
                channel: Some(0),
                wide: true,
                note: Some("interference".into()),
                minutes: Some(10),
            })
        );
        // `[s]` keeps the timed exclusion, a file entry has nothing to keep.
        assert_eq!(
            paused.key(KeyCode::Char('s')),
            Some(Command::KeepExclusion(433_625_000))
        );
        paused.key(KeyCode::Down);
        assert_eq!(paused.key(KeyCode::Char('s')), None);
        // `[Enter]` edits the note of the selected exclusion; an empty note removes it.
        paused.key(KeyCode::Enter);
        let edit = paused.edit.as_ref().unwrap();
        assert!(edit.kind == EditKind::Note && edit.text == "receiver carrier");
        let pop = render(&paused, 100, 30);
        assert!(pop.contains("note: 120.005 MHz") && pop.contains("empty removes"));
        for _ in 0.."receiver carrier".len() {
            paused.edit_key(KeyCode::Backspace);
        }
        assert_eq!(
            paused.edit_key(KeyCode::Enter),
            Some(Command::SetExclusionNote {
                freq: 120_000_000,
                note: None,
            })
        );
        paused.key(KeyCode::Up);
        assert!(paused.edit.is_none());
        paused.edit = Some(LabelEdit {
            kind: EditKind::Exclude {
                channel: None,
                wide: false,
                minutes: None,
            },
            freq: 433_375_000,
            text: "  ".into(),
            error: None,
        });
        assert_eq!(
            paused.edit_key(KeyCode::Enter),
            Some(Command::Exclude {
                freq: 433_375_000,
                channel: None,
                wide: false,
                note: None,
                minutes: None,
            })
        );
        a.apply(lock());
        let big = render(&a, 100, 30);
        // Fixed slots: the large text starts on the same row on both screens, and the
        // measurement line does not move whether the channel has a name or not.
        let first_big = |s: &str| s.lines().skip(3).position(|l| l.contains("██"));
        assert_eq!(first_big(&scan), first_big(&big));
        let snr_row = |s: &str| {
            s.lines()
                .position(|l| l.contains("SNR:") && l.contains("RSSI:"))
        };
        let mut unnamed = app();
        if let UiEvent::Lock(mut l) = lock() {
            l.channel = 1;
            unnamed.apply(UiEvent::Lock(l));
        }
        let no_name = render(&unnamed, 100, 30);
        println!("{no_name}\n");
        assert_eq!(snr_row(&big), snr_row(&no_name));
        assert_eq!(first_big(&big), first_big(&no_name));
        assert_eq!(
            snr_row(&render(&a, 80, 24)),
            snr_row(&render(&unnamed, 80, 24))
        );
        // The history does not move between the scanning and the lock view.
        assert_eq!(row(&scan), row(&big));
        assert_eq!(row(&scan_small), row(&render(&a, 80, 24)));
        println!("{big}\n");
        assert!(big.contains("██████") && big.contains("AMATEUR CALLING FREQ"));
        let compact = render(&a, 80, 24);
        println!("{compact}\n");
        assert!(compact.contains("145.500 MHz") && !compact.contains("██   ██"));
        // The position bar takes the free width of a large window too.
        let wide140 = render(&a, 140, 30);
        println!("{wide140}\n");
        assert!(wide140.contains("pass: A   window: 6   cycle: 128 │"));
        // On a digi channel the DSD-FME console covers the history.
        let console: crate::dsd_fme::ConsoleLines = Arc::default();
        if let Ok(mut l) = console.lock() {
            for i in 0..20 {
                l.push_back(format!("line {i}"));
            }
            l.push_back(" SLOT 1 TGT=1234 SRC=567 Group Call".into());
        }
        a.ctx.dsd_console = Some(console);
        let analog = a.lock;
        a.lock = analog.map(|l| LockView {
            mode: crate::plan::Modulation::Digi,
            ..l
        });
        let digi = render(&a, 100, 30);
        println!("{digi}\n");
        assert!(digi.contains("DSD-FME console") && digi.contains("TGT=1234 SRC=567"));
        assert!(!digi.contains("detection history") && !digi.contains("line 0 "));
        a.lock = analog;
        a.ctx.dsd_console = None;
        // Fast scanning: every window measured since the last refresh is lit, no number.
        let exact = a.status;
        for visited in [3, 10] {
            a.status = exact.map(|s| Status { visited, ..s });
            let sweep = render(&a, 100, 30);
            println!("{}\n", sweep.lines().nth(1).unwrap_or(""));
            assert!(sweep.contains("pass: -   window: -   cycle: 128"));
        }
        a.status = exact;
        let small = render(&a, 70, 20);
        println!("{small}\n");
        assert!(small.contains("too small"));
        a.screen = Screen::Exclusions;
        let excl = render(&a, 80, 24);
        println!("{excl}");
        // Airband: the channel number (136.975 MHz is channel 136.980 on the 8.33 kHz raster).
        assert!(excl.contains("136.980"));
        // Lock view on an airband channel: the channel number as the headline, the actual
        // frequency below; a 25 kHz channel keeps its number.
        let mut air = app();
        if let UiEvent::Lock(mut l) = lock() {
            l.freq = 118_033_333;
            l.mode = Modulation::Am;
            l.bw = 25_000.0 / 3.0;
            air.apply(UiEvent::Lock(l));
        }
        let air_view = render(&air, 100, 30);
        println!("{air_view}\n");
        assert!(air_view.contains("frequency: 118.0333 MHz  (8.33 kHz channel)"));
        assert!(render(&air, 80, 24).contains("118.035 MHz"));
        air.ctx.raster25 = vec![121_500_000];
        if let UiEvent::Lock(mut l) = lock() {
            l.freq = 121_500_000;
            air.apply(UiEvent::Lock(l));
        }
        let guard = render(&air, 80, 24);
        assert!(guard.contains("121.500 MHz") && guard.contains("(25 kHz channel)"));
        // Activity screen: the mode of the last activity, DIGI for a digi channel file entry.
        let mut act = app();
        if let Ok(mut log) = act.ctx.activity.lock() {
            log.hit(145_500_000, Modulation::Nfm);
            log.add_seconds(145_500_000, 12.0);
            log.hit(438_800_000, Modulation::Nfm);
        }
        act.ctx.digi_db = vec![438_800_000];
        act.screen = Screen::Activity;
        let screen = render(&act, 80, 24);
        println!("{screen}\n");
        assert!(screen.contains("mode") && screen.contains("145.500  NFM"));
        assert!(screen.contains("438.800  DIGI"));
    }

    /// The activity screen sorts by any column (`←`/`→`, `s` reverses) with the selection kept
    /// on the same frequency, and `[d]` deletes the selected entry of a channel that is not
    /// saved after a confirmation.
    #[test]
    fn activity_sort_delete() {
        let mut a = app();
        let path =
            std::env::temp_dir().join(format!("rfscan-test-activity-{}.txt", std::process::id()));
        a.ctx.activity_path = path.clone();
        if let Ok(mut log) = a.ctx.activity.lock() {
            log.hit(145_500_000, Modulation::Nfm);
            log.add_seconds(145_500_000, 30.0);
            log.hit(433_500_000, Modulation::Nfm);
            log.hit(433_500_000, Modulation::Nfm);
            log.add_seconds(433_500_000, 10.0);
            log.hit(434_000_000, Modulation::Nfm);
            log.add_seconds(434_000_000, 20.0);
        }
        a.ctx.channel_db = vec![
            (433_500_000, "calling".into()),
            (434_000_000, "Repeater".into()),
        ];
        a.screen = Screen::Activity;
        let freqs = |a: &App| a.activity_rows().iter().map(|r| r.freq).collect::<Vec<_>>();
        // By descending total time at first.
        assert_eq!(freqs(&a), [145_500_000, 434_000_000, 433_500_000]);
        assert!(render(&a, 100, 30).contains("total▼"));
        a.key(KeyCode::Down);
        a.key(KeyCode::Right);
        a.key(KeyCode::Right);
        assert_eq!(a.activity_sort.column, ActivityColumn::Hits);
        assert_eq!(freqs(&a)[0], 433_500_000);
        assert_eq!(a.activity_rows()[a.activity_sel].freq, 434_000_000);
        // Name: ascending, case-insensitive, without a name at the end in both directions.
        for _ in 0..3 {
            a.key(KeyCode::Left);
        }
        assert_eq!(
            a.activity_sort,
            ActivitySort {
                column: ActivityColumn::Name,
                descending: false
            }
        );
        assert_eq!(freqs(&a), [433_500_000, 434_000_000, 145_500_000]);
        a.key(KeyCode::Char('s'));
        assert_eq!(freqs(&a), [434_000_000, 433_500_000, 145_500_000]);
        let screen = render(&a, 100, 30);
        println!("{screen}\n");
        assert!(screen.contains("name▼") && screen.contains("[←→] sort"));
        // Delete: `n` keeps the entry, `y` removes it and saves the file; `[Tab]` has nothing to
        // switch.
        a.ctx.channel_db.pop();
        a.activity_sel = freqs(&a).iter().position(|&f| f == 434_000_000).unwrap();
        a.key(KeyCode::Char('d'));
        assert_eq!(a.confirm, Some((ConfirmAction::Delete(434_000_000), None)));
        let pop = render(&a, 100, 30);
        println!("{pop}\n");
        assert!(pop.contains("delete 434.000 MHz from Activity") && !pop.contains("[Tab]"));
        a.confirm_key(KeyCode::Tab);
        assert_eq!(a.confirm, Some((ConfirmAction::Delete(434_000_000), None)));
        a.confirm_key(KeyCode::Char('n'));
        assert_eq!(a.confirm, None);
        assert_eq!(freqs(&a).len(), 3);
        a.key(KeyCode::Char('d'));
        a.confirm_key(KeyCode::Char('y'));
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert_eq!(a.confirm, None);
        assert_eq!(freqs(&a), [433_500_000, 145_500_000]);
        assert!(saved.contains("145.500:") && !saved.contains("434.000"));
    }

    /// An app with 145.500 (`digi rec`, named) in the channel file and the activity log, 433.500
    /// only in the log; both files are in `dir`.
    fn delete_app(dir: &std::path::Path) -> App {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let channels = dir.join("channels.txt");
        std::fs::write(
            &channels,
            "# mine\n145.500 digi rec \"CALLING\"\n433.375 rec\n",
        )
        .unwrap();
        let mut a = app();
        a.ctx.channels_path = Some(channels);
        a.ctx.activity_path = dir.join("activity.txt");
        a.ctx.digi_db = vec![145_500_000];
        a.ctx.rec_list.lock().unwrap().push(145_500_000);
        let mut log = a.ctx.activity.lock().unwrap();
        log.hit(145_500_000, Modulation::Nfm);
        log.add_seconds(145_500_000, 30.0);
        log.hit(433_500_000, Modulation::Nfm);
        log.add_seconds(433_500_000, 10.0);
        drop(log);
        a
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rfscan-ui-{name}-{}", std::process::id()))
    }

    const CHANNEL_145: ConfirmAction = ConfirmAction::DeleteChannel {
        freq: 145_500_000,
        activity: false,
    };
    const DIGI_OFF_145: Command = Command::SetDigi {
        freq: 145_500_000,
        digi: false,
    };

    /// `[d]` on a saved channel, from the history and from the activity screen: `n` and Esc
    /// change nothing, `y` deletes it from the channel file, with `[Tab]` also from the log.
    #[test]
    fn delete_saved_channel() {
        let dir = test_dir("delete");
        let mut a = delete_app(&dir);
        let file =
            |a: &App| std::fs::read_to_string(a.ctx.channels_path.as_ref().unwrap()).unwrap();
        let before = file(&a);
        // Without a selected history row nothing happens.
        a.key(KeyCode::Char('d'));
        assert_eq!(a.confirm, None);
        a.key(KeyCode::Tab);
        a.key(KeyCode::Down);
        assert!(render(&a, 80, 24).contains("[d] delete"));
        for cancel in [KeyCode::Char('n'), KeyCode::Esc] {
            a.key(KeyCode::Char('d'));
            assert_eq!(a.confirm, Some((CHANNEL_145, None)));
            assert_eq!(a.confirm_key(cancel), None);
            assert_eq!(a.confirm, None);
            assert!(file(&a) == before && a.ctx.saved_near(145_500_000));
        }
        a.key(KeyCode::Char('d'));
        let pop = render(&a, 80, 24);
        println!("{pop}\n");
        assert!(pop.contains("delete channel 145.500 MHz AMATEUR CALLING FREQ"));
        assert!(pop.contains("removed from the channel file.") && pop.contains("recordings stay"));
        assert!(pop.contains("[ ] also delete from Activity"));
        assert!(pop.contains("Are you sure? [y]es / [n]o"));
        assert_eq!(a.confirm_key(KeyCode::Char('y')), Some(DIGI_OFF_145));
        assert_eq!(a.confirm, None);
        assert_eq!(file(&a), "# mine\n433.375 rec\n");
        assert!(!a.ctx.saved_near(145_500_000) && a.ctx.saved_near(433_375_000));
        assert!(!render(&a, 80, 24).contains("AMATEUR"));
        assert_eq!(a.activity_rows().len(), 2);

        // The activity screen, with the log entry.
        let mut a = delete_app(&dir);
        a.screen = Screen::Activity;
        a.key(KeyCode::Char('d'));
        assert_eq!(a.confirm, Some((CHANNEL_145, None)));
        a.confirm_key(KeyCode::Tab);
        assert!(render(&a, 80, 24).contains("[x] also delete from Activity"));
        assert_eq!(a.confirm_key(KeyCode::Char('y')), Some(DIGI_OFF_145));
        assert_eq!(a.confirm, None);
        assert_eq!(file(&a), "# mine\n433.375 rec\n");
        let freqs: Vec<u64> = a.activity_rows().iter().map(|r| r.freq).collect();
        assert_eq!(freqs, [433_500_000]);
        let log = std::fs::read_to_string(&a.ctx.activity_path).unwrap();
        assert!(log.contains("433.500") && !log.contains("145.500"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `[d]` on a history row that is not saved deletes only the activity log entry.
    #[test]
    fn delete_unsaved_from_history() {
        let dir = test_dir("unsaved");
        let mut a = delete_app(&dir);
        a.history[0].freq = 433_500_000;
        a.key(KeyCode::Tab);
        a.key(KeyCode::Char('d'));
        assert_eq!(a.confirm, Some((ConfirmAction::Delete(433_500_000), None)));
        assert_eq!(a.confirm_key(KeyCode::Char('y')), None);
        let freqs: Vec<u64> = a.activity_rows().iter().map(|r| r.freq).collect();
        assert_eq!(freqs, [145_500_000]);
        assert!(a.ctx.saved_near(145_500_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A channel file that cannot be written changes nothing; an activity log that cannot be
    /// saved after the channel was deleted leaves the popup for the log entry.
    #[test]
    fn delete_errors() {
        let dir = test_dir("delete-errors");
        let mut a = delete_app(&dir);
        a.screen = Screen::Activity;
        let channels = a.ctx.channels_path.clone();
        a.ctx.channels_path = Some(dir.join("missing.txt"));
        a.key(KeyCode::Char('d'));
        a.confirm_key(KeyCode::Tab);
        assert_eq!(a.confirm_key(KeyCode::Char('y')), None);
        assert!(matches!(
            a.confirm,
            Some((ConfirmAction::DeleteChannel { activity: true, .. }, Some(_)))
        ));
        assert!(render(&a, 80, 24).contains("cannot read channel file"));
        assert!(a.ctx.saved_near(145_500_000) && a.activity_rows().len() == 2);

        a.ctx.channels_path = channels;
        // The path of the log is a directory, so it cannot be replaced.
        let log = std::mem::replace(&mut a.ctx.activity_path, dir.join("blocked.txt"));
        std::fs::create_dir_all(dir.join("blocked.txt/x")).unwrap();
        assert_eq!(a.confirm_key(KeyCode::Char('y')), Some(DIGI_OFF_145));
        assert!(matches!(
            a.confirm,
            Some((ConfirmAction::Delete(145_500_000), Some(_)))
        ));
        let pop = render(&a, 80, 24);
        println!("{pop}\n");
        assert!(pop.contains("delete 145.500 MHz from Activity") && pop.contains("writing"));
        assert!(!a.ctx.saved_near(145_500_000));
        a.ctx.activity_path = log;
        assert_eq!(a.confirm_key(KeyCode::Char('y')), None);
        assert_eq!(a.confirm, None);
        let saved = std::fs::read_to_string(&a.ctx.activity_path).unwrap();
        assert!(saved.contains("433.500") && !saved.contains("145.500"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `[X]` on the activity screen excludes with the adjacent channels of the plan channel;
    /// outside the plan it only says why not. `[x]` excludes the frequency alone.
    #[test]
    fn activity_exclude_adjacent() {
        let mut a = app();
        let mut log = a.ctx.activity.lock().unwrap();
        log.add_seconds(433_375_000, 30.0);
        log.add_seconds(438_800_000, 10.0);
        drop(log);
        a.screen = Screen::Activity;
        let screen = render(&a, 80, 24);
        println!("{screen}\n");
        assert!(screen.contains("[x/X] exclude") && screen.contains("[q] quit"));
        let exclude = |freq, channel, wide| {
            Some(Command::Exclude {
                freq,
                channel,
                wide,
                note: None,
                minutes: Some(10),
            })
        };
        a.key(KeyCode::Char('X'));
        assert!(render(&a, 80, 24).contains("exclude with adjacent channels: 433.375 MHz"));
        a.edit_key(KeyCode::Tab);
        assert_eq!(
            a.edit_key(KeyCode::Enter),
            exclude(433_375_000, Some(1), true)
        );
        a.key(KeyCode::Down);
        assert_eq!(a.key(KeyCode::Char('X')), None);
        assert!(a.edit.is_none());
        assert!(render(&a, 80, 24).contains(NO_ADJACENT));
        a.key(KeyCode::Char('x'));
        a.edit_key(KeyCode::Tab);
        assert_eq!(
            a.edit_key(KeyCode::Enter),
            exclude(438_800_000, None, false)
        );
    }

    /// `[d]` on the exclusions screen asks first and removes the entry it was opened for, also
    /// when the list has changed.
    #[test]
    fn delete_exclusion() {
        let mut a = app();
        a.screen = Screen::Exclusions;
        assert_eq!(a.key(KeyCode::Char('d')), None);
        let pop = render(&a, 80, 24);
        println!("{pop}\n");
        assert!(pop.contains("delete exclusion 433.625 MHz"));
        assert!(pop.contains("The timed exclusion ends now."));
        assert_eq!(a.confirm_key(KeyCode::Char('n')), None);
        assert_eq!(a.confirm, None);
        a.key(KeyCode::Down);
        a.key(KeyCode::Char('d'));
        assert_eq!(a.confirm_key(KeyCode::Esc), None);
        assert_eq!(a.confirm, None);
        a.key(KeyCode::Char('d'));
        assert!(render(&a, 80, 24).contains("removed from the exclusion file."));
        // The timed one ends while the popup is open.
        a.ctx.exclusions.lock().unwrap().remove(0);
        assert_eq!(
            a.confirm_key(KeyCode::Char('y')),
            Some(Command::RemoveExclusion(120_000_000))
        );
        assert_eq!((a.confirm.is_none(), a.exclusions_sel), (true, 0));
    }

    /// `[Tab]` selects a history row, the selection follows its activity when new ones arrive,
    /// `[l]` opens the label popup and `[x]`/`[X]` the exclusion popup for it.
    #[test]
    fn history_label() {
        let mut a = app();
        a.key(KeyCode::Down);
        assert_eq!(a.history_sel, None);
        a.key(KeyCode::Tab);
        assert_eq!(a.history_sel, Some(0));
        a.key(KeyCode::Down);
        a.key(KeyCode::Down);
        assert_eq!(a.history_sel, Some(1));
        let screen = render(&a, 100, 30);
        println!(
            "{screen}
"
        );
        assert!(screen.contains("[l] edit channel"));
        a.apply(UiEvent::History(crate::events::HistoryItem {
            at: chrono::Local::now(),
            channel: 1,
            freq: 433_375_000,
            mode: Modulation::Nfm,
            peak_snr_db: 20.0,
            peak_rssi_db: -60.0,
            duration: Duration::from_millis(900),
        }));
        assert_eq!(a.history_sel, Some(2));
        a.key(KeyCode::Char('l'));
        let edit = a.edit.as_ref().unwrap();
        assert_eq!(edit.freq, 145_500_000);
        assert_eq!(edit.text, "AMATEUR CALLING FREQ");
        a.edit = None;
        a.key(KeyCode::Char('X'));
        let edit = a.edit.as_ref().unwrap();
        assert_eq!(edit.freq, 145_500_000);
        assert!(matches!(
            edit.kind,
            EditKind::Exclude {
                channel: Some(0),
                wide: true,
                minutes: None,
            }
        ));
        a.edit = None;
        a.key(KeyCode::Tab);
        assert_eq!(a.history_sel, None);
        a.key(KeyCode::Char('l'));
        assert!(a.edit.is_none());
    }

    /// A channel marked `rec` has the check mark; without `--record-dir`, `[r]` changes
    /// nothing and says why instead of the key help.
    #[test]
    fn rec_mark_and_notice() {
        let mut a = app();
        let screen = render(&a, 100, 30);
        let row = |s: &str, f: &str| s.lines().find(|l| l.contains(f)).map(str::to_string);
        assert!(row(&screen, "433.375").is_some_and(|l| l.contains('✓')));
        assert!(row(&screen, "145.500").is_some_and(|l| !l.contains('✓')));
        a.key(KeyCode::Tab);
        a.key(KeyCode::Char('r'));
        let screen = render(&a, 100, 30);
        println!("{screen}\n");
        assert!(screen.contains("recording needs --record-dir"));
        assert!(a.ctx.rec_near(433_375_000));
    }

    /// The recordings screen: the channels, the files of one, no local output for playback,
    /// deleting after the confirmation.
    #[test]
    fn recordings_screen() {
        let root =
            std::env::temp_dir().join(format!("rfscan-ui-recordings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("145.500-Calling")).unwrap();
        let file = root.join("145.500-Calling/20261025-120000.wav");
        std::fs::write(&file, b"RIFF").unwrap();
        let mut a = app();
        a.key(KeyCode::Char('w'));
        assert!(a.screen == Screen::Main);
        a.ctx.recordings = Some(Arc::new(Mutex::new(crate::recordings::Library::scan(
            &root,
        ))));
        assert!(render(&a, 100, 30).contains("[w] rec"));
        a.key(KeyCode::Char('w'));
        let chans = render(&a, 100, 30);
        println!("{chans}\n");
        assert!(chans.contains("recordings (1 channel)") && chans.contains("AMATEUR CALLING"));
        a.key(KeyCode::Enter);
        a.key(KeyCode::Enter);
        let files = render(&a, 100, 30);
        println!("{files}\n");
        assert!(files.contains("2026-10-25 12:00:00") && files.contains("Audio output disabled"));
        // The message is closed by the event loop on `[Esc]`.
        a.message = None;
        a.key(KeyCode::Char('d'));
        assert_eq!(
            a.confirm_key(KeyCode::Char('y')),
            Some(Command::RecordingDeleted(file.clone()))
        );
        assert!(a.confirm.is_none() && a.rec_channel.is_none());
        assert!(!file.exists() && !root.join("145.500-Calling").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The scan list screen with ranges: `[g]` opens it, `[space]` switches the selected range,
    /// `[A]`/`[N]` all of them as one command, `[l]` names it, `[g]`/`[Esc]` return; the range
    /// name is shown next to the scan progress.
    #[test]
    fn scan_list_screen_ranges() {
        let mut a = app();
        let main = render(&a, 120, 32);
        assert!(main.contains("[g] scan list"), "{main}");
        // The current window is in the second range (no name); the first one is named.
        assert!(!main.contains("\"Airband\""), "{main}");
        assert_eq!(a.key(KeyCode::Char('g')), None);
        assert!(a.screen == Screen::ScanList);
        let screen = render(&a, 120, 32);
        println!("{screen}");
        assert!(screen.contains("scan list: Ranges 1/2"), "{screen}");
        assert!(
            screen.contains("118.000 - 136.675")
                && screen.contains("8.33")
                && screen.contains("Airband"),
            "{screen}"
        );
        assert!(screen.contains("[x]") && screen.contains("[ ]"), "{screen}");
        assert!(
            screen.contains("[space] scan on/off") && !screen.contains("[/] filter"),
            "{screen}"
        );
        assert_eq!(
            a.key(KeyCode::Char(' ')),
            Some(Command::SetScan {
                items: vec![0],
                on: false
            })
        );
        a.key(KeyCode::Down);
        assert_eq!(
            a.key(KeyCode::Char(' ')),
            Some(Command::SetScan {
                items: vec![1],
                on: true
            })
        );
        assert_eq!(
            a.key(KeyCode::Char('A')),
            Some(Command::SetScan {
                items: vec![0, 1],
                on: true
            })
        );
        assert_eq!(
            a.key(KeyCode::Char('N')),
            Some(Command::SetScan {
                items: vec![0, 1],
                on: false
            })
        );
        // No filter and no rec on ranges.
        assert_eq!(a.key(KeyCode::Char('/')), None);
        assert!(!a.scan_filter_edit);
        // Naming: the popup with the current name, Enter sends it, empty removes it.
        a.key(KeyCode::Up);
        a.key(KeyCode::Char('l'));
        let edit = a.edit.as_ref().unwrap();
        assert!(matches!(edit.kind, EditKind::RangeName { item: 0 }));
        assert_eq!(edit.text, "Airband");
        let popup = render(&a, 120, 32);
        assert!(popup.contains("range: 118.000 - 136.675 MHz"), "{popup}");
        for _ in 0..7 {
            a.edit_key(KeyCode::Backspace);
        }
        assert_eq!(
            a.edit_key(KeyCode::Enter),
            Some(Command::NameRange {
                item: 0,
                name: None
            })
        );
        a.key(KeyCode::Char('l'));
        a.edit_key(KeyCode::Char('!'));
        assert_eq!(
            a.edit_key(KeyCode::Enter),
            Some(Command::NameRange {
                item: 0,
                name: Some("Airband!".into())
            })
        );
        a.key(KeyCode::Esc);
        assert!(a.screen == Screen::Main);
        // While scanning no range name: the sampled window would show one range of many.
        if let Some(s) = &mut a.status {
            s.window = 1;
            s.state = ScanState::Scanning;
        }
        let scanning = render(&a, 120, 32);
        assert!(!scanning.contains("Airband"), "{scanning}");
        // The name on the rule below the scan progress when the scanner stands in the named
        // range; the progress line itself does not change with the name.
        if let Some(s) = &mut a.status {
            s.state = ScanState::Paused;
        }
        let main = render(&a, 120, 32);
        assert!(main.contains("├─ Airband ─"), "{main}");
        let progress = main.lines().find(|l| l.contains("118.000 - 136.675 MHz"));
        assert!(progress.is_some_and(|l| !l.contains("Airband")), "{main}");
        // The title, the scan position and the range name start in the same column.
        let col = |word: &str| {
            main.lines()
                .find_map(|l| l.find(word).map(|b| l[..b].chars().count()))
        };
        let title = col("rfscan");
        assert!(title.is_some(), "{main}");
        assert_eq!(col("range:"), title, "{main}");
        assert_eq!(col("Airband"), title, "{main}");
        // Everything off: the idle view says so.
        if let Some(s) = &mut a.status {
            s.state = ScanState::Idle;
        }
        let idle = render(&a, 120, 32);
        assert!(
            idle.contains("NOTHING TO SCAN") && idle.contains("IDLE"),
            "{idle}"
        );
    }

    /// The scan list screen with channels: filter, rec, `[A]`/`[N]` on the filtered rows, and a
    /// channel added to the channel file while running marked `after restart`.
    #[test]
    fn scan_list_screen_channels() {
        use crate::scan_list::{ListKind, ScanItem, Store};
        let mut a = app();
        let ch = |f: u64, enabled| ScanItem {
            start: f,
            stop: f,
            step: 0.0,
            bw: 12_500.0,
            mode: Modulation::Nfm,
            name: None,
            enabled,
            store: Store::ChannelFile,
            channels: 0..0,
            inactive: None,
        };
        {
            let mut l = a.ctx.scan_list.lock().unwrap();
            l.kind = ListKind::Channels;
            l.items = vec![ch(145_500_000, true), ch(433_375_000, false)];
        }
        // A channel named while running is not in the plan.
        a.ctx.channel_db.push((433_450_000, "NEW".into()));
        a.key(KeyCode::Char('g'));
        let rows = a.scan_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name.as_deref(), Some("AMATEUR CALLING FREQ"));
        assert!(rows[1].rec && !rows[1].enabled);
        assert_eq!((rows[2].item, rows[2].note), (None, Some(AFTER_RESTART)));
        let screen = render(&a, 120, 32);
        println!("{screen}");
        assert!(screen.contains("scan list: Channels 1/2"), "{screen}");
        assert!(
            screen.contains("after restart") && screen.contains("[/] filter"),
            "{screen}"
        );
        // `[A]`: only the rows that can be switched.
        assert_eq!(
            a.key(KeyCode::Char('A')),
            Some(Command::SetScan {
                items: vec![0, 1],
                on: true
            })
        );
        // The row added while running cannot be switched.
        a.key(KeyCode::End);
        assert_eq!(a.key(KeyCode::Char(' ')), None);
        // The filter: typed after `/`, matching the name; `[N]` on the filtered rows only.
        a.key(KeyCode::Char('/'));
        for c in "calling".chars() {
            a.key(KeyCode::Char(c));
        }
        a.key(KeyCode::Enter);
        assert!(!a.scan_filter_edit);
        assert_eq!(a.scan_rows().len(), 1);
        assert_eq!(
            a.key(KeyCode::Char('N')),
            Some(Command::SetScan {
                items: vec![0],
                on: false
            })
        );
        // `[l]` names the channel in the channel file popup; `[r]` without --record-dir says why.
        a.key(KeyCode::Char('l'));
        assert!(matches!(
            a.edit.as_ref().unwrap().kind,
            EditKind::Label { .. }
        ));
        a.edit = None;
        a.key(KeyCode::Char('r'));
        assert!(
            a.notice
                .as_ref()
                .is_some_and(|(m, _)| m.contains("--record-dir"))
        );
        // `[Esc]` while typing clears the filter.
        a.key(KeyCode::Char('/'));
        a.key(KeyCode::Char('x'));
        a.key(KeyCode::Esc);
        assert!(a.scan_filter.is_empty() && a.screen == Screen::ScanList);
    }
}
