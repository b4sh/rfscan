//! Web GUI: an HTTP server with a page for phones and desktop browsers.
//!
//! Runs in its own thread with its own single-threaded tokio runtime, so it never slows down the
//! scanner. It is another consumer of the core events (`events.rs`): a pump task drains them
//! every 50 ms, turns them into JSON messages and broadcasts them to every connected browser
//! over a WebSocket; commands from the browsers go back to the scanner like the TUI keys. The
//! mixed scanner audio (after the 300-3000 Hz band-pass filter) is resampled to 8 kHz and sent
//! continuously as μ-law (G.711), also silence. Plain HTTP only: rfscan is meant for a home
//! network or a VPN, a token protects every address (loopback too).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::audio_dsp::Sos;
use crate::demod::Resampler;
use crate::dsd_fme::DsdState;
use crate::events::{Command, HistoryItem, LockView, ScanState, Spectrum, Status, UiEvent};
use crate::exclusions::TIMED_MINUTES;
use crate::ui::{ActivitySort, CpuMeter, UiContext};

/// The page: HTML, CSS and JavaScript in one file, bundled in the program.
const INDEX_HTML: &str = include_str!("index.html");
/// Icons made from the logo `docs/rfscan-logo.png`: the browser tab, iOS, Android (also
/// maskable: the logo within the safe zone on its background color). Served without the token:
/// they are public.
const ICONS: &[(&str, &[u8])] = &[
    ("favicon-32.png", include_bytes!("icons/favicon-32.png")),
    (
        "apple-touch-icon.png",
        include_bytes!("icons/apple-touch-icon.png"),
    ),
    ("icon-192.png", include_bytes!("icons/icon-192.png")),
    ("icon-512.png", include_bytes!("icons/icon-512.png")),
    (
        "icon-maskable-512.png",
        include_bytes!("icons/icon-maskable-512.png"),
    ),
];
/// Background of the dark theme: the browser and system bars of the web app.
const THEME_COLOR: &str = "#0b0d0f";
/// How often the pump drains the scanner events.
const PUMP_PERIOD: Duration = Duration::from_millis(50);
/// How often the audio tap is drained and encoded.
const AUDIO_PERIOD: Duration = Duration::from_millis(20);
/// Browser audio: 8 kHz μ-law in 20 ms frames.
const AUDIO_RATE: f64 = 8_000.0;
const AUDIO_FRAME: usize = 160;
/// Band of the browser audio.
const AUDIO_BAND: (f64, f64) = (300.0, 3000.0);
/// Anti-alias filter before 8 kHz: flat up to 3.4 kHz, at least 60 dB from 3.9 kHz (the
/// band-pass filter alone gives only 25 dB at 4 kHz, and the aliases sound metallic).
pub(crate) const ANTI_ALIAS: (f64, f64, f64) = (3400.0, 3900.0, 60.0);
/// Messages queued per browser; a slower browser skips the oldest ones.
const BROADCAST_QUEUE: usize = 256;
/// How many finished activities the history keeps (as in the TUI).
const HISTORY_LEN: usize = 200;
/// Longest channel name or exclusion note (as in the TUI).
const TEXT_MAX: usize = 40;
/// Noise reduction strength step (percent, as the TUI keys).
const NR_STEP: i32 = 10;
/// Largest squelch change per command (dB).
const SQUELCH_MAX_STEP: f32 = 10.0;
/// After the scanner finishes, wait at most this long for the server to close.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);

pub struct WebConfig {
    pub addr: SocketAddr,
    /// `--web-token` or the stored token; a random one for this run when missing.
    pub token: Option<String>,
    /// `--local-audio`: without a local output the mute button is hidden.
    pub local_audio: bool,
    /// Sample rate of the audio tap.
    pub audio_rate: f64,
    /// `--exclude-wide`: adjacent channels excluded on each side by the wide exclusion.
    pub exclude_wide: u64,
    /// The server's own errors while it runs go to the log through this.
    pub warnings: crate::log::Warnings,
}

/// The running server: the link to print and the thread to wait for.
pub struct WebServer {
    pub url: String,
    thread: Option<JoinHandle<()>>,
}

impl WebServer {
    /// Waits for the server thread (it ends when the scanner closes its event channel).
    pub fn join(mut self) {
        let Some(t) = self.thread.take() else {
            return;
        };
        let start = Instant::now();
        while !t.is_finished() && start.elapsed() < JOIN_TIMEOUT {
            std::thread::sleep(Duration::from_millis(20));
        }
        if t.is_finished() {
            let _ = t.join();
        }
    }
}

/// A message for the browsers.
#[derive(Clone)]
enum Out {
    Text(Utf8Bytes),
    Audio(Bytes),
}

/// The last state, sent to a browser when it connects.
struct Snapshot {
    hello: String,
    status: Option<Status>,
    lock: Option<LockView>,
    spectrum: Option<String>,
    history: VecDeque<HistoryItem>,
}

/// State shared by the pump and the browser connections.
struct Hub {
    ctx: Mutex<UiContext>,
    /// A copy of the context for the file operations of the commands (the channel file, the
    /// activity log, the recordings). Its shared parts are those of `ctx`; its own lists (names,
    /// `digi` entries) are not used. A file operation holds only this lock, never `ctx`, so the
    /// event pump and the other browsers do not wait for the disk; one file operation at a time.
    disk: Mutex<UiContext>,
    commands: Sender<Command>,
    token: Option<String>,
    snap: Mutex<Snapshot>,
    cpu: Mutex<CpuMeter>,
    tx: broadcast::Sender<Out>,
}

/// Starts the server: binds the address at once (a busy port is an error at startup), then
/// serves in its own thread until the scanner closes `events`.
pub fn start(
    cfg: WebConfig,
    ctx: UiContext,
    events: Receiver<UiEvent>,
    commands: Sender<Command>,
    audio: Option<rtrb::Consumer<f32>>,
) -> Result<WebServer, String> {
    let listener = std::net::TcpListener::bind(cfg.addr).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::AddrInUse {
            " (is another rfscan running? use another port with --web-gui [HOST:]PORT, or --web-gui off)"
        } else {
            ""
        };
        format!("web GUI {}: {e}{hint}", cfg.addr)
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("--web-gui {}: {e}", cfg.addr))?;
    let bound = listener
        .local_addr()
        .map_err(|e| format!("--web-gui {}: {e}", cfg.addr))?;
    // Every address needs the token, loopback too: another page in the same browser must not
    // control the scanner (a WebSocket is not limited by the same-origin policy).
    let token = Some(cfg.token.clone().unwrap_or_else(random_token));
    let url = page_url(bound, token.as_deref());
    let (tx, _) = broadcast::channel(BROADCAST_QUEUE);
    let hello = hello_json(&ctx, &cfg).to_string();
    let hub = Arc::new(Hub {
        disk: Mutex::new(ctx.clone()),
        ctx: Mutex::new(ctx),
        commands,
        token,
        snap: Mutex::new(Snapshot {
            hello,
            status: None,
            lock: None,
            spectrum: None,
            history: VecDeque::new(),
        }),
        cpu: Mutex::new(CpuMeter::new()),
        tx,
    });
    let audio_rate = cfg.audio_rate;
    let warnings = cfg.warnings.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|e| format!("web GUI runtime: {e}"))?;
    let thread = std::thread::Builder::new()
        .name("rfscan-web".into())
        .spawn(move || {
            rt.block_on(serve(hub, listener, events, audio, audio_rate, warnings));
        })
        .map_err(|e| format!("cannot start the web GUI thread: {e}"))?;
    Ok(WebServer {
        url,
        thread: Some(thread),
    })
}

async fn serve(
    hub: Arc<Hub>,
    listener: std::net::TcpListener,
    events: Receiver<UiEvent>,
    audio: Option<rtrb::Consumer<f32>>,
    audio_rate: f64,
    warnings: crate::log::Warnings,
) {
    let (stop_tx, stop_rx) = watch::channel(false);
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            warnings.warn(format!("WARNING: web GUI: {e}"));
            return;
        }
    };
    tokio::spawn(pump(hub.clone(), events, stop_tx));
    if let Some(rx) = audio {
        tokio::spawn(audio_task(hub.clone(), rx, audio_rate, stop_rx.clone()));
    }
    let app = Router::new()
        .route("/", get(index))
        .route("/manifest.json", get(manifest))
        .route("/icons/{name}", get(icon))
        .route("/recording/{id}", get(recording))
        .route("/stream.wav", get(stream))
        .route("/ws", get(ws))
        .with_state((hub, stop_rx.clone()));
    let mut stop = stop_rx;
    let shutdown = async move {
        let _ = stop.wait_for(|s| *s).await;
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        warnings.warn(format!("WARNING: web GUI: {e}"));
    }
}

#[derive(Deserialize)]
struct TokenQuery {
    t: Option<String>,
}

impl Hub {
    fn authorized(&self, q: &TokenQuery) -> bool {
        match &self.token {
            None => true,
            Some(t) => q.t.as_deref() == Some(t.as_str()),
        }
    }

    /// `?t=TOKEN` for links of the page, or nothing without a token.
    fn token_query(&self) -> String {
        self.token
            .as_deref()
            .map_or_else(String::new, |t| format!("?t={t}"))
    }

    fn send(&self, v: Value) {
        let _ = self.tx.send(Out::Text(v.to_string().into()));
    }
}

type AppState = (Arc<Hub>, watch::Receiver<bool>);

async fn index(State((hub, _)): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    if !hub.authorized(&q) {
        return (
            StatusCode::FORBIDDEN,
            "rfscan: missing or wrong token; open the link printed by rfscan at startup (the token is kept in the file web-token in the rfscan configuration directory, or set with --web-token)",
        )
            .into_response();
    }
    // The manifest link carries the token, like every other request of the page.
    let page = INDEX_HTML.replace("{MANIFEST}", &format!("manifest.json{}", hub.token_query()));
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        page,
    )
        .into_response()
}

/// Web app manifest: a shortcut on the home screen opens the page as an app, without
/// the address bar where the browser allows it (Android only over HTTPS or on localhost). The
/// start address has the token, so the shortcut needs a fixed `--web-token`.
async fn manifest(State((hub, _)): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    if !hub.authorized(&q) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let body = json!({
        "name": "rfscan",
        "short_name": "rfscan",
        "description": "Radio scanner",
        "start_url": format!("/{}", hub.token_query()),
        "scope": "/",
        "display": "standalone",
        "background_color": THEME_COLOR,
        "theme_color": THEME_COLOR,
        "icons": [
            { "src": "/icons/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any" },
            { "src": "/icons/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any" },
            { "src": "/icons/icon-maskable-512.png", "sizes": "512x512", "type": "image/png", "purpose": "maskable" },
        ],
    });
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}

async fn icon(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    match ICONS.iter().find(|(n, _)| *n == name) {
        Some((_, data)) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "max-age=86400"),
            ],
            *data,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A recording (`--record-dir`) for playback in the browser, by its id from the list.
async fn recording(
    State((hub, _)): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<u64>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if !hub.authorized(&q) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // The recordings may be locked by a file operation (Delete all): not on the server thread.
    let read = move || {
        let path = hub.disk.lock().ok().and_then(|disk| {
            let lib = disk.recordings.as_ref()?.lock().ok()?;
            lib.file(id).map(|f| f.path.clone())
        });
        path.map(std::fs::read)
    };
    match tokio::task::spawn_blocking(read).await {
        Ok(Some(Ok(data))) => (
            [
                (header::CONTENT_TYPE, "audio/wav"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            data,
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The scanner audio as one endless WAV file for a media element: a player of the browser keeps
/// fetching and playing it when the page is hidden or frozen, which Web Audio does not. The audio
/// frames include the silence between signals, so the player never runs out of data. A browser
/// puts a locked page to sleep after some seconds of silent output, so the stream carries the tone.
async fn stream(
    State((hub, stop)): State<AppState>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
) -> Response {
    let range = headers.get(header::RANGE).map(HeaderValue::as_bytes);
    let plan = match stream_plan(hub.authorized(&q), range) {
        Ok(plan) => plan,
        Err(refused) => return refused.into_response(),
    };
    let mut tone = StreamTone::default();
    let start = plan.with_start.then(|| stream_start(&mut tone));
    let state = (start, tone, plan.cut, hub.tx.subscribe(), stop);
    let frames = futures_util::stream::unfold(
        state,
        |(mut start, mut tone, mut cut, mut rx, mut stop)| async move {
            loop {
                let chunk = match start.take() {
                    Some(chunk) => chunk,
                    None if cut.done() => return None,
                    None => tokio::select! {
                        o = rx.recv() => match o {
                            Ok(Out::Audio(frame)) => Bytes::from(mulaw_frame_to_pcm(&frame, &mut tone)),
                            Ok(Out::Text(_)) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return None,
                        },
                        _ = stop.changed() => return None,
                    },
                };
                let chunk = cut.apply(chunk)?;
                if !chunk.is_empty() {
                    return Some((
                        Ok::<_, std::convert::Infallible>(chunk),
                        (None, tone, cut, rx, stop),
                    ));
                }
            }
        },
    );
    let mut response = (
        plan.status,
        [
            (header::CONTENT_TYPE, "audio/wav"),
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCEPT_RANGES, "bytes"),
            // A reverse proxy must pass the live audio on at once (nginx reads this header).
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(frames),
    )
        .into_response();
    if let Some(v) = plan
        .content_range
        .and_then(|v| HeaderValue::from_str(&v).ok())
    {
        response.headers_mut().insert(header::CONTENT_RANGE, v);
    }
    response
}

async fn ws(
    State((hub, stop)): State<AppState>,
    Query(q): Query<TokenQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !hub.authorized(&q) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade.on_upgrade(move |socket| client(socket, hub, stop))
}

/// One browser: the snapshot first, then the broadcast messages; its commands go to the
/// scanner. Audio frames only after the browser asked for them.
async fn client(mut socket: WebSocket, hub: Arc<Hub>, mut stop: watch::Receiver<bool>) {
    let mut rx = hub.tx.subscribe();
    for msg in snapshot_messages(&hub) {
        if socket.send(Message::Text(msg.into())).await.is_err() {
            return;
        }
    }
    let mut audio = false;
    loop {
        tokio::select! {
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    match serde_json::from_str::<ClientMsg>(t.as_str()) {
                        Ok(ClientMsg::Audio { on }) => audio = on,
                        Ok(cmd) => {
                            // Outside the server thread (files, locks); the next command of this
                            // browser waits for the reply, so the order stays.
                            let h = hub.clone();
                            let reply = tokio::task::spawn_blocking(move || handle(&h, cmd)).await;
                            if let Ok(Some(reply)) = reply
                                && socket.send(Message::Text(reply.to_string().into())).await.is_err()
                            {
                                return;
                            }
                        }
                        Err(_) => {}
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            },
            o = rx.recv() => {
                let msg = match o {
                    Ok(Out::Text(t)) => Message::Text(t),
                    Ok(Out::Audio(b)) if audio => Message::Binary(b),
                    Ok(Out::Audio(_)) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                if socket.send(msg).await.is_err() {
                    return;
                }
            }
            _ = stop.changed() => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
    }
}

/// Commands from a browser.
#[derive(Deserialize)]
#[serde(tag = "c", rename_all = "snake_case")]
enum ClientMsg {
    Pause,
    Skip,
    Undo,
    Squelch {
        d: f32,
    },
    Nr,
    NrStep {
        d: i32,
    },
    Mute,
    Audio {
        on: bool,
    },
    Exclude {
        freq: u64,
        channel: Option<usize>,
        wide: bool,
        note: Option<String>,
        /// A timed exclusion (one of `TIMED_MINUTES`); missing or null saves it to the file.
        #[serde(default)]
        minutes: Option<u32>,
    },
    Label {
        freq: u64,
        name: String,
        digi: bool,
    },
    /// Delete a channel from the channel file, with `activity` also from the activity log.
    DeleteChannel {
        freq: u64,
        activity: bool,
    },
    /// Audio recording of a channel on or off (`rec` in the channel file).
    Rec {
        freq: u64,
        on: bool,
    },
    ClearActivity,
    DeleteActivity {
        freq: u64,
    },
    RemoveExclusion {
        freq: u64,
    },
    KeepExclusion {
        freq: u64,
    },
    ExclusionNote {
        freq: u64,
        note: Option<String>,
    },
    Activity,
    /// The channels with recordings; `refresh` (the tab opened) reads the directory first.
    Recordings {
        #[serde(default)]
        refresh: bool,
    },
    /// The files of one channel; `refresh` as above.
    RecFiles {
        channel: u64,
        #[serde(default)]
        refresh: bool,
    },
    /// Delete a recording; the reply is the files of its channel.
    RecDelete {
        id: u64,
        channel: u64,
    },
    /// Delete all the recordings, or those of one channel; the reply is the channels, or the
    /// files of the channel.
    RecDeleteAll {
        channel: Option<u64>,
    },
    /// Switch items of the scan list on or off (as one write).
    Scan {
        items: Vec<usize>,
        on: bool,
    },
    /// Name a range of the scan list (an empty name removes it).
    RangeName {
        item: usize,
        name: String,
    },
}

/// Typed text: trimmed, without control characters, at most `TEXT_MAX` characters.
fn clean_text(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(TEXT_MAX)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Handles a command (outside the server thread); returns a reply for this browser only, if
/// any.
fn handle(hub: &Hub, cmd: ClientMsg) -> Option<Value> {
    let cmd = match file_command(hub, cmd) {
        Ok(reply) => return reply,
        Err(cmd) => cmd,
    };
    let send = |c: Command| {
        let _ = hub.commands.send(c);
    };
    let Ok(ctx) = hub.ctx.lock() else {
        return Some(error_json("the web GUI state is not available"));
    };
    match cmd {
        ClientMsg::Pause => send(Command::TogglePause),
        ClientMsg::Skip => send(Command::Skip),
        ClientMsg::Undo => send(Command::UndoExclusion),
        ClientMsg::Squelch { d } if d.is_finite() => send(Command::Squelch(
            d.clamp(-SQUELCH_MAX_STEP, SQUELCH_MAX_STEP),
        )),
        ClientMsg::Squelch { .. } => {}
        ClientMsg::Nr => {
            ctx.nr.fetch_xor(true, Ordering::Relaxed);
            drop(ctx);
            resend_status(hub);
        }
        ClientMsg::NrStep { d } => {
            let step = d.signum() * NR_STEP;
            let _ = ctx
                .nr_strength
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |m| {
                    Some((m as i32 + step).clamp(0, 100) as u32)
                });
            drop(ctx);
            resend_status(hub);
        }
        ClientMsg::Mute => {
            ctx.muted.fetch_xor(true, Ordering::Relaxed);
            drop(ctx);
            resend_status(hub);
        }
        ClientMsg::Audio { .. } => {}
        ClientMsg::Exclude {
            freq,
            channel,
            wide,
            note,
            minutes,
        } => {
            if minutes.is_some_and(|m| !TIMED_MINUTES.contains(&m)) {
                return Some(error_json("unknown duration of a timed exclusion"));
            }
            // A plan channel index only when it is this frequency's channel.
            let channel = channel.filter(|&c| ctx.channel_freqs.get(c) == Some(&freq));
            let note = note.map(|n| clean_text(&n)).filter(|n| !n.is_empty());
            send(Command::Exclude {
                freq,
                channel,
                wide,
                note,
                minutes,
            });
        }
        ClientMsg::Scan { items, on } => send(Command::SetScan { items, on }),
        ClientMsg::RangeName { item, name } => {
            let name = clean_text(&name);
            send(Command::NameRange {
                item,
                name: (!name.is_empty()).then_some(name),
            });
        }
        ClientMsg::RemoveExclusion { freq } => send(Command::RemoveExclusion(freq)),
        ClientMsg::KeepExclusion { freq } => send(Command::KeepExclusion(freq)),
        ClientMsg::ExclusionNote { freq, note } => {
            let note = note.map(|n| clean_text(&n)).filter(|n| !n.is_empty());
            send(Command::SetExclusionNote { freq, note });
        }
        ClientMsg::Activity => return Some(activity_json(&ctx)),
        // Handled by `file_command`.
        ClientMsg::Label { .. }
        | ClientMsg::DeleteChannel { .. }
        | ClientMsg::Rec { .. }
        | ClientMsg::ClearActivity
        | ClientMsg::DeleteActivity { .. }
        | ClientMsg::Recordings { .. }
        | ClientMsg::RecFiles { .. }
        | ClientMsg::RecDeleteAll { .. }
        | ClientMsg::RecDelete { .. } => {}
    }
    None
}

/// A command with a file operation: the operation holds only `hub.disk`, the shared state
/// (`hub.ctx`) is locked only before and after it. `Err` gives back any other command.
fn file_command(hub: &Hub, cmd: ClientMsg) -> Result<Option<Value>, ClientMsg> {
    let unavailable = || Some(error_json("the web GUI state is not available"));
    let send = |c: Command| {
        let _ = hub.commands.send(c);
    };
    if !matches!(
        cmd,
        ClientMsg::Label { .. }
            | ClientMsg::DeleteChannel { .. }
            | ClientMsg::Rec { .. }
            | ClientMsg::ClearActivity
            | ClientMsg::DeleteActivity { .. }
            | ClientMsg::Recordings { .. }
            | ClientMsg::RecFiles { .. }
            | ClientMsg::RecDeleteAll { .. }
            | ClientMsg::RecDelete { .. }
    ) {
        return Err(cmd);
    }
    let Ok(disk) = hub.disk.lock() else {
        return Ok(unavailable());
    };
    // The state after the file operation: the reply is built from it.
    let state = || hub.ctx.lock().ok();
    let was_digi = |freq: u64| state().is_some_and(|ctx| ctx.digi_near(freq));
    Ok(match cmd {
        ClientMsg::Label { freq, name, digi } => {
            let name = clean_text(&name);
            if name.is_empty() && !digi {
                return Ok(Some(error_json(
                    "the name is empty (with the digital mode it may be)",
                )));
            }
            let name = (!name.is_empty()).then_some(name.as_str());
            let was = was_digi(freq);
            let written = match disk.write_label(freq, name, digi) {
                Ok(w) => w,
                Err(e) => return Ok(Some(error_json(&e))),
            };
            if digi != was {
                send(Command::SetDigi {
                    freq: written,
                    digi,
                });
            }
            let Some(mut ctx) = state() else {
                return Ok(unavailable());
            };
            ctx.note_label(written, name, digi);
            let activity = activity_json(&ctx);
            hub.send(scan_list_json(&ctx));
            drop(ctx);
            // The names in the history and the lock view change at once.
            resend_history(hub);
            Some(activity)
        }
        ClientMsg::DeleteChannel { freq, activity } => {
            let was = was_digi(freq);
            let deleted = match disk.delete_entry(freq) {
                Ok(f) => f,
                Err(e) => return Ok(Some(error_json(&e))),
            };
            if was {
                send(Command::SetDigi {
                    freq: deleted,
                    digi: false,
                });
            }
            let log = if activity {
                disk.delete_activity(freq)
            } else {
                Ok(())
            };
            let Some(mut ctx) = state() else {
                return Ok(unavailable());
            };
            ctx.forget_channel(deleted);
            let reply = match log {
                Ok(()) => activity_json(&ctx),
                Err(e) => error_json(&e),
            };
            hub.send(scan_list_json(&ctx));
            drop(ctx);
            resend_history(hub);
            Some(reply)
        }
        ClientMsg::Rec { freq, on } => {
            if let Err(e) = disk.set_rec(freq, on) {
                return Ok(Some(error_json(&e)));
            }
            let Some(ctx) = state() else {
                return Ok(unavailable());
            };
            let activity = activity_json(&ctx);
            hub.send(scan_list_json(&ctx));
            drop(ctx);
            resend_history(hub);
            Some(activity)
        }
        ClientMsg::ClearActivity | ClientMsg::DeleteActivity { .. } => {
            let done = match cmd {
                ClientMsg::DeleteActivity { freq } => disk.delete_activity(freq),
                _ => disk.clear_activity(),
            };
            match (done, state()) {
                (Err(e), _) => Some(error_json(&e)),
                (Ok(()), Some(ctx)) => Some(activity_json(&ctx)),
                (Ok(()), None) => unavailable(),
            }
        }
        ClientMsg::Recordings { refresh } => {
            if refresh {
                disk.refresh_recordings();
            }
            state().map_or_else(unavailable, |ctx| Some(recordings_json(&ctx)))
        }
        ClientMsg::RecFiles { channel, refresh } => {
            if refresh {
                disk.refresh_recordings();
            }
            state().map_or_else(unavailable, |ctx| Some(rec_files_json(&ctx, channel)))
        }
        ClientMsg::RecDeleteAll { channel } => {
            let error = match disk.delete_all_recordings(channel) {
                Ok((log, error)) => {
                    send(log);
                    error
                }
                Err(e) => Some(e),
            };
            match (error, channel, state()) {
                (Some(e), _, _) => Some(error_json(&e)),
                (None, _, None) => unavailable(),
                (None, None, Some(ctx)) => Some(recordings_json(&ctx)),
                (None, Some(ch), Some(ctx)) => Some(rec_files_json(&ctx, ch)),
            }
        }
        ClientMsg::RecDelete { id, channel } => match disk.delete_recording(id) {
            Ok(path) => {
                send(Command::RecordingDeleted(path));
                state().map_or_else(unavailable, |ctx| Some(rec_files_json(&ctx, channel)))
            }
            Err(e) => Some(error_json(&e)),
        },
        other => return Err(other),
    })
}

fn error_json(msg: &str) -> Value {
    json!({ "t": "error", "msg": msg })
}

/// Drains the scanner events, keeps the snapshot and broadcasts the changes. Ends (and stops
/// the server) when the scanner closes the channel.
async fn pump(hub: Arc<Hub>, events: Receiver<UiEvent>, stop: watch::Sender<bool>) {
    let mut tick = tokio::time::interval(PUMP_PERIOD);
    loop {
        tick.tick().await;
        loop {
            match events.try_recv() {
                Ok(e) => apply(&hub, e),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = stop.send(true);
                    return;
                }
            }
        }
    }
}

fn apply(hub: &Hub, e: UiEvent) {
    let Ok(ctx) = hub.ctx.lock() else {
        return;
    };
    let Ok(mut snap) = hub.snap.lock() else {
        return;
    };
    match e {
        UiEvent::Status(s) => {
            snap.status = Some(s);
            if let Ok(mut cpu) = hub.cpu.lock() {
                cpu.update();
            }
            hub.send(status_json(&ctx, &s, hub));
        }
        UiEvent::Spectrum(s) => {
            let v = spectrum_json(&ctx, &s).to_string();
            snap.spectrum = Some(v.clone());
            let _ = hub.tx.send(Out::Text(v.into()));
        }
        UiEvent::Lock(l) => {
            snap.lock = Some(l);
            hub.send(lock_json(&ctx, &l));
        }
        UiEvent::Unlock => {
            snap.lock = None;
            hub.send(json!({ "t": "unlock" }));
        }
        UiEvent::History(h) => {
            snap.history.push_front(h);
            snap.history.truncate(HISTORY_LEN);
            hub.send(json!({ "t": "history_add", "item": history_item_json(&ctx, &h) }));
        }
        UiEvent::ExclusionsChanged => hub.send(exclusions_json(&ctx)),
        UiEvent::ScanListChanged => {
            hub.send(scan_list_json(&ctx));
            if let Some(e) = ctx.scan_error() {
                hub.send(error_json(&e));
            }
        }
    }
}

/// Sends the status again at once (after a change of the mute or the noise reduction).
fn resend_status(hub: &Hub) {
    let (Ok(ctx), Ok(snap)) = (hub.ctx.lock(), hub.snap.lock()) else {
        return;
    };
    if let Some(s) = snap.status {
        hub.send(status_json(&ctx, &s, hub));
    }
}

/// Sends the whole history and the lock view again (after a channel was named).
fn resend_history(hub: &Hub) {
    let (Ok(ctx), Ok(snap)) = (hub.ctx.lock(), hub.snap.lock()) else {
        return;
    };
    hub.send(history_json(&ctx, &snap.history));
    if let Some(l) = snap.lock {
        hub.send(lock_json(&ctx, &l));
    }
}

/// Messages for a browser that just connected.
fn snapshot_messages(hub: &Hub) -> Vec<String> {
    let (Ok(ctx), Ok(snap)) = (hub.ctx.lock(), hub.snap.lock()) else {
        return Vec::new();
    };
    let mut out = vec![snap.hello.clone()];
    if let Some(s) = snap.status {
        out.push(status_json(&ctx, &s, hub).to_string());
    }
    out.extend(snap.spectrum.clone());
    out.push(match snap.lock {
        Some(l) => lock_json(&ctx, &l).to_string(),
        None => json!({ "t": "unlock" }).to_string(),
    });
    out.push(history_json(&ctx, &snap.history).to_string());
    out.push(exclusions_json(&ctx).to_string());
    out.push(scan_list_json(&ctx).to_string());
    out
}

/// What does not change during the run.
fn hello_json(ctx: &UiContext, cfg: &WebConfig) -> Value {
    json!({
        "t": "hello",
        "version": env!("RFSCAN_VERSION"),
        "source": env!("CARGO_PKG_REPOSITORY"),
        "device": ctx.device,
        "rate": format!("{} MSps", ctx.sample_rate / 1e6),
        "gain": ctx.gain,
        "ranges": ctx.ranges.len(),
        "local_audio": cfg.local_audio,
        "digi": ctx.digi.is_some(),
        "exclude_wide": cfg.exclude_wide,
        "exclude_minutes": TIMED_MINUTES,
        "rec": ctx.recorder.is_some(),
    })
}

fn round1(x: f32) -> f64 {
    (x as f64 * 10.0).round() / 10.0
}

/// Digi output state: `off`, `waiting`, `connected`, `voice`, `restarting`, `failed` (as in the
/// TUI statistics).
fn digi_state(ctx: &UiContext) -> &'static str {
    match ctx.dsd.as_deref().map(DsdState::load) {
        Some(DsdState::Failed) => return "failed",
        Some(DsdState::Restarting) => return "restarting",
        _ => {}
    }
    if ctx.voice.as_ref().is_some_and(|v| v.playing()) {
        return "voice";
    }
    match &ctx.digi {
        None => "off",
        Some((_, st)) if st.connected.load(Ordering::Relaxed) => "connected",
        Some(_) => "waiting",
    }
}

fn status_json(ctx: &UiContext, s: &Status, hub: &Hub) -> Value {
    let w = s.window.min(ctx.window_range.len().saturating_sub(1));
    let r = ctx.window_range.get(w).copied().unwrap_or(0);
    let range = ctx.ranges.get(r);
    // The position bar: the current window, or every window of this range measured since the
    // previous status (fast scanning), as in the TUI.
    let first = (w + 1).saturating_sub(s.visited.max(1));
    let span = (first..=w)
        .filter(|&i| ctx.window_range.get(i) == Some(&r))
        .filter_map(|i| ctx.window_span.get(i).copied())
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
    let pos = match (range, span) {
        (Some(rg), Some((a, b))) if rg.stop > rg.start => {
            let len = (rg.stop - rg.start) as f64;
            let x0 = a.saturating_sub(rg.start) as f64 / len;
            let x1 = b.saturating_sub(rg.start).min(rg.stop - rg.start) as f64 / len;
            json!([x0, (x1 - x0).max(0.01)])
        }
        _ => json!([0.0, 1.0]),
    };
    // Only while the scanner stands still: while scanning, the window sampled for the status
    // would show one range of many.
    let range_name = if s.state.stopped() {
        ctx.range_name(r)
    } else {
        None
    };
    let name = ctx.window_names.get(w).map_or("", String::as_str);
    // The window being measured when the status was sent, also during fast scanning (unlike the
    // TUI, which shows `-` then): the position bar shows all the windows measured meanwhile.
    let (pass, window) = if name.is_empty() {
        ("-".to_string(), "-".to_string())
    } else {
        (name[..1].to_string(), name[1..].to_string())
    };
    let (cpu, temp, ram) = hub
        .cpu
        .lock()
        .map_or((None, None, None), |c| (c.percent, c.temp, c.ram));
    let state = match s.state {
        ScanState::Scanning => "scanning",
        ScanState::Locked => "locked",
        ScanState::Hang => "hang",
        ScanState::Paused => "paused",
        ScanState::Idle => "idle",
    };
    json!({
        "t": "status",
        "state": state,
        "range": r + 1,
        "span": range.map_or("", |r| r.span.as_str()),
        "range_name": range_name,
        "pos": pos,
        "pass": pass,
        "window": window,
        "cycles": s.cycles,
        "mhz_s": s.mhz_per_s.round(),
        "w_s": s.windows_per_s.round(),
        "ovf": s.overflows,
        "timeouts": s.timeouts,
        "rejected": s.rejected,
        "squelch": round1(s.squelch_snr),
        "hyst": round1(s.hysteresis),
        "muted": ctx.muted.load(Ordering::Relaxed),
        "nr": ctx.nr.load(Ordering::Relaxed),
        "nr_strength": ctx.nr_strength.load(Ordering::Relaxed),
        "underruns": ctx.underruns.load(Ordering::Relaxed),
        "cpu": cpu.map(|p| p.round()),
        "temp": temp.map(|t| t.round()),
        "ram_mb": ram.map(|b| b >> 20),
        "exclusions": ctx.exclusions.lock().map_or(0, |l| l.len()),
        "digi": digi_state(ctx),
        "rec": ctx.rec_state(),
        "rec_writing": ctx.rec_writing(),
    })
}

fn spectrum_json(ctx: &UiContext, s: &Spectrum) -> Value {
    let n = s.bins.min(s.snr_db.len());
    let snr: Vec<Value> = s.snr_db[..n]
        .iter()
        .map(|&x| {
            if x.is_finite() {
                json!(round1(x))
            } else {
                Value::Null
            }
        })
        .collect();
    let ex: Vec<u8> = s.excluded[..n].iter().map(|&e| u8::from(e)).collect();
    json!({
        "t": "spectrum",
        "snr": snr,
        "ex": ex,
        "first": ctx.freq_label(s.first_hz),
        "last": ctx.freq_label(s.last_hz),
        "lo": crate::activity::format_lo_mhz(s.lo_hz),
        "strongest": s.strongest.map(|(f, snr)| json!({
            "label": ctx.freq_label(f),
            "snr": round1(snr),
        })),
    })
}

/// The `DIGI` line: the DSD-FME state and the decoded voice (as in the TUI).
fn digi_text(ctx: &UiContext) -> String {
    let Some((addr, st)) = &ctx.digi else {
        return "DIGI · no digital output".to_string();
    };
    let dsd = ctx.dsd.as_deref().map(DsdState::load);
    let mut t = match dsd {
        Some(_) => "DIGI · DSD-FME".to_string(),
        None => format!("DIGI · DSD-FME {addr}"),
    };
    t.push_str(match dsd {
        Some(DsdState::Failed) => " off (too many restarts)",
        Some(DsdState::Restarting) => " restarting",
        _ if st.connected.load(Ordering::Relaxed) => " connected",
        _ => " waiting",
    });
    if let Some(v) = &ctx.voice {
        if v.playing() {
            let rate = v.rate.load(Ordering::Relaxed);
            let stereo = if v.channels.load(Ordering::Relaxed) == 2 {
                " stereo"
            } else {
                ""
            };
            if rate > 0 {
                t.push_str(&format!(" · voice {} kHz{stereo}", rate / 1000));
            } else {
                t.push_str(" · voice playing");
            }
        } else {
            t.push_str(" · voice -");
        }
    }
    t
}

fn lock_json(ctx: &UiContext, l: &LockView) -> Value {
    let now = Instant::now();
    let raster25 = ctx.is_raster25(l.freq);
    let actual = crate::airband::is_airband(l.freq).then(|| {
        format!(
            "frequency: {} MHz ({} kHz channel)",
            crate::airband::actual(l.freq),
            if raster25 { "25" } else { "8.33" }
        )
    });
    let digi = l.mode == crate::plan::Modulation::Digi;
    json!({
        "t": "lock",
        "freq": l.freq,
        "channel": l.channel,
        "label": ctx.freq_label(l.freq),
        "actual": actual,
        "name": ctx.names.get(l.channel).cloned().flatten(),
        "mode": l.mode.name(),
        "bw": format!("{} kHz", khz(l.bw)),
        "rssi": round1(l.rssi_db),
        "noise": round1(l.noise_db),
        "snr": round1(l.rssi_db - l.noise_db),
        "peak_snr": round1(l.peak_snr_db),
        "peak_rssi": round1(l.peak_rssi_db),
        "elapsed": now.saturating_duration_since(l.start).as_secs_f64().round(),
        "hang_left": l.hang.map(|(at, pause)| {
            (pause.saturating_sub(now.saturating_duration_since(at)).as_secs_f64() * 10.0).round() / 10.0
        }),
        "agc": l.agc_db.map(round1),
        "digi": digi.then(|| digi_text(ctx)),
    })
}

/// Frequency in kHz rounded to 2 decimal places, without trailing zeros (8.33, 12.5, 25).
fn khz(hz: f64) -> String {
    let s = format!("{:.2}", hz / 1e3);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

fn history_item_json(ctx: &UiContext, h: &HistoryItem) -> Value {
    json!({
        "time": h.at.format("%H:%M:%S").to_string(),
        "freq": h.freq,
        "channel": h.channel,
        "label": ctx.freq_label(h.freq),
        "name": ctx.names.get(h.channel).cloned().flatten(),
        "mode": h.mode.name(),
        "rec": ctx.rec_near(h.freq),
        "saved": ctx.saved_near(h.freq),
        "snr": round1(h.peak_snr_db),
        "rssi": round1(h.peak_rssi_db),
        "dur": format_duration(h.duration),
    })
}

fn history_json(ctx: &UiContext, history: &VecDeque<HistoryItem>) -> Value {
    let items: Vec<Value> = history.iter().map(|h| history_item_json(ctx, h)).collect();
    json!({ "t": "history", "items": items })
}

fn activity_json(ctx: &UiContext) -> Value {
    let seconds = |s: f64| format_duration(Duration::from_secs_f64(s.max(0.0)));
    let items: Vec<Value> = ctx
        .activity_rows(ActivitySort::default())
        .iter()
        .map(|r| {
            json!({
                "freq": r.freq,
                // For excluding the adjacent channels, as in the history.
                "channel": ctx.channel_near(r.freq),
                "label": ctx.freq_label(r.freq),
                "name": r.name,
                "mode": r.mode,
                "rec": r.rec,
                "saved": ctx.saved_near(r.freq),
                "total": seconds(r.total),
                "session": seconds(r.session),
                // Seconds for sorting in the browser.
                "total_s": r.total,
                "session_s": r.session,
                "hits": r.hits,
                // `last` is ISO 8601 local time: the date and the time without seconds.
                "last": r.last.get(..16).unwrap_or(&r.last).replace('T', " "),
            })
        })
        .collect();
    json!({ "t": "activity", "items": items })
}

fn recordings_json(ctx: &UiContext) -> Value {
    let items: Vec<Value> = ctx
        .rec_channels()
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "label": c.label,
                "name": c.name,
                "count": c.count,
                "listed": c.listed,
                "total": format_duration(Duration::from_secs_f64(c.total)),
                "last": c.last,
            })
        })
        .collect();
    json!({ "t": "recordings", "items": items })
}

fn rec_files_json(ctx: &UiContext, channel: u64) -> Value {
    let chan = ctx.rec_channels().into_iter().find(|c| c.id == channel);
    let items: Vec<Value> = ctx
        .rec_files(channel)
        .iter()
        .map(|f| {
            json!({
                "id": f.id,
                "time": f.time,
                "dur": f.seconds.map(|s| format_duration(Duration::from_secs_f64(s))),
                "size": crate::ui::file_size(f.bytes),
                "writing": f.writing,
            })
        })
        .collect();
    json!({
        "t": "rec_files",
        "channel": channel,
        "label": chan.as_ref().map(|c| c.label.clone()),
        "name": chan.as_ref().and_then(|c| c.name.clone()),
        "count": chan.as_ref().map_or(0, |c| c.count),
        "items": items,
    })
}

/// The scan list: the ranges or the channels with their Scan switch, the counter of the button
/// (scanned items of all) and the kind, which names the list.
fn scan_list_json(ctx: &UiContext) -> Value {
    let (kind, on, all) = ctx.scan_summary();
    let items: Vec<Value> = ctx
        .scan_rows("")
        .iter()
        .map(|r| {
            json!({
                "item": r.item,
                "freq": r.freq,
                "label": r.label,
                "step": r.step,
                "bw": r.bw,
                "mode": r.mode,
                "name": r.name,
                "scan": r.enabled,
                "rec": r.rec,
                "note": r.note,
            })
        })
        .collect();
    json!({
        "t": "scan_list",
        "kind": match kind {
            crate::scan_list::ListKind::Ranges => "ranges",
            crate::scan_list::ListKind::Channels => "channels",
        },
        "on": on,
        "all": all,
        "items": items,
    })
}

fn exclusions_json(ctx: &UiContext) -> Value {
    let now = Instant::now();
    let items: Vec<Value> = ctx
        .exclusion_list()
        .iter()
        .map(|e| {
            json!({
                "freq": e.freq,
                "label": ctx.freq_label(e.freq),
                "name": ctx.name_near(e.freq),
                "note": e.note,
                // Seconds left of a timed exclusion, null for a saved one.
                "left_s": e.until.map(|t| t.saturating_duration_since(now).as_secs()),
            })
        })
        .collect();
    json!({ "t": "exclusions", "items": items })
}

/// Drains the audio tap: band-pass, anti-alias low-pass, resampling to 8 kHz, μ-law, 20 ms
/// frames to the browsers.
async fn audio_task(
    hub: Arc<Hub>,
    mut rx: rtrb::Consumer<f32>,
    rate: f64,
    mut stop: watch::Receiver<bool>,
) {
    let mut encoder = MulawEncoder::new(rate);
    let mut frame: Vec<u8> = Vec::with_capacity(AUDIO_FRAME);
    let mut tick = tokio::time::interval(AUDIO_PERIOD);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.changed() => return,
        }
        let Ok(chunk) = rx.read_chunk(rx.slots()) else {
            continue;
        };
        for x in chunk {
            encoder.push(x, |u| {
                frame.push(u);
                if frame.len() == AUDIO_FRAME {
                    let _ = hub.tx.send(Out::Audio(Bytes::from(std::mem::replace(
                        &mut frame,
                        Vec::with_capacity(AUDIO_FRAME),
                    ))));
                }
            });
        }
    }
}

/// Sample rate of the μ-law audio (browser audio and recordings).
pub(crate) const MULAW_RATE: f64 = AUDIO_RATE;

/// Data size in the header of the endless stream: the largest whole number of 16-bit samples
/// whose RIFF size still fits in 32 bits.
const STREAM_DATA_SIZE: u32 = (u32::MAX - 36) & !1;

/// Length of the stream as one virtual file, for byte ranges: the header and the data.
const STREAM_TOTAL: u64 = STREAM_DATA_SIZE as u64 + 44;

/// WAV header of the audio stream: 16-bit PCM, because browsers do not all play μ-law WAV. The
/// length is not known, so the sizes describe the largest file, consistently, because WebKit
/// reads the stream as a file of that length through byte ranges.
fn stream_wav_header() -> [u8; 44] {
    const CHANNELS: u16 = 1;
    const BITS: u16 = 16;
    let rate = AUDIO_RATE as u32;
    let block = CHANNELS * BITS / 8;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(STREAM_DATA_SIZE + 36).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * u32::from(block)).to_le_bytes());
    h[32..34].copy_from_slice(&block.to_le_bytes());
    h[34..36].copy_from_slice(&BITS.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&STREAM_DATA_SIZE.to_le_bytes());
    h
}

/// How one request for the stream is answered.
#[derive(Debug, PartialEq)]
struct StreamPlan {
    /// `200` without a range, `206` with one.
    status: StatusCode,
    /// `Content-Range` of a `206`.
    content_range: Option<String>,
    /// The header and the start silence first (a range from byte 0, or no range).
    with_start: bool,
    /// What the body leaves out and how much it sends.
    cut: StreamCut,
}

/// The answer to a request for the stream before any audio: refused without the token, `416`
/// for a range it cannot serve. Safari and every browser on iOS (WebKit) ask for byte ranges
/// (first `bytes=0-1`) and refuse an answer without them.
fn stream_plan(authorized: bool, range: Option<&[u8]>) -> Result<StreamPlan, Refused> {
    if !authorized {
        return Err(Refused::Token);
    }
    let Some(range) = range else {
        return Ok(StreamPlan {
            status: StatusCode::OK,
            content_range: None,
            with_start: true,
            cut: StreamCut {
                skip: 0,
                left: None,
            },
        });
    };
    let Some((start, end)) = parse_range(range) else {
        return Err(Refused::Range);
    };
    Ok(StreamPlan {
        status: StatusCode::PARTIAL_CONTENT,
        content_range: Some(format!("bytes {start}-{end}/{STREAM_TOTAL}")),
        with_start: start == 0,
        cut: StreamCut {
            // From byte 1 on there is only live audio, which starts on a sample: an odd start
            // sends the second byte of the first sample, so the bytes stay where they belong.
            skip: start % 2,
            left: Some(end - start + 1),
        },
    })
}

/// Why a request for the stream gets no audio.
#[derive(Debug, PartialEq)]
enum Refused {
    Token,
    Range,
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Refused::Token => StatusCode::FORBIDDEN.into_response(),
            Refused::Range => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (header::ACCEPT_RANGES, "bytes".to_string()),
                    (header::CONTENT_RANGE, format!("bytes */{STREAM_TOTAL}")),
                ],
            )
                .into_response(),
        }
    }
}

/// One `bytes=START-END` or `bytes=START-` range within the stream, as (start, end) with the end
/// included and kept within the stream. Anything else (several ranges, a suffix, a start beyond
/// the stream, an end before the start) cannot be served.
fn parse_range(v: &[u8]) -> Option<(u64, u64)> {
    let v = std::str::from_utf8(v).ok()?.trim();
    let (start, end) = v.strip_prefix("bytes=")?.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end = match end.trim() {
        "" => STREAM_TOTAL - 1,
        e => e.parse::<u64>().ok()?.min(STREAM_TOTAL - 1),
    };
    (start < STREAM_TOTAL && end >= start).then_some((start, end))
}

/// Cuts the stream bytes for a range: leaves out the first `skip` bytes, then sends at most `left`.
#[derive(Debug, PartialEq)]
struct StreamCut {
    skip: u64,
    left: Option<u64>,
}

impl StreamCut {
    /// The part of `chunk` to send (may be empty), or `None` once the range is complete.
    fn apply(&mut self, mut chunk: Bytes) -> Option<Bytes> {
        if self.left == Some(0) {
            return None;
        }
        let skip = usize::try_from(self.skip)
            .unwrap_or(usize::MAX)
            .min(chunk.len());
        self.skip -= skip as u64;
        chunk = chunk.slice(skip..);
        if let Some(left) = &mut self.left {
            let n = usize::try_from(*left)
                .unwrap_or(usize::MAX)
                .min(chunk.len());
            *left -= n as u64;
            chunk.truncate(n);
        }
        Some(chunk)
    }

    fn done(&self) -> bool {
        self.left == Some(0)
    }
}

/// Seconds of silence at the start of the stream (`START_SILENCE` in the page). A browser starts
/// playing only after about 229 kB, over 14 s of this audio, and the lock screen buttons appear
/// only then. Sent at once, this silence starts it immediately, and the page skips through it.
const STREAM_START_SILENCE: usize = 15;

/// The keep-alive tone: too low and too weak to hear, the same as `TONE_HZ` and `TONE_GAIN` in the
/// page. It runs through the whole stream, so the output of a locked page is never silent.
const STREAM_TONE_HZ: f64 = 30.0;
const STREAM_TONE_GAIN: f64 = 0.001;

/// The tone of one stream, sample by sample.
#[derive(Default)]
struct StreamTone {
    /// Position within one second, which holds a whole number of periods.
    n: u32,
}

impl StreamTone {
    fn next_sample(&mut self) -> i16 {
        let phase = std::f64::consts::TAU * STREAM_TONE_HZ * f64::from(self.n) / AUDIO_RATE;
        self.n = (self.n + 1) % AUDIO_RATE as u32;
        (phase.sin() * STREAM_TONE_GAIN * f64::from(i16::MAX)).round() as i16
    }
}

/// The first bytes of the stream: the header and the silence with the tone.
fn stream_start(tone: &mut StreamTone) -> Bytes {
    let samples = STREAM_START_SILENCE * AUDIO_RATE as usize;
    let mut start = Vec::with_capacity(44 + samples * 2);
    start.extend_from_slice(&stream_wav_header());
    for _ in 0..samples {
        start.extend_from_slice(&tone.next_sample().to_le_bytes());
    }
    Bytes::from(start)
}

/// One μ-law sample as 16-bit PCM.
fn mulaw_to_pcm(u: u8) -> i16 {
    let u = !u;
    let exponent = i32::from((u >> 4) & 7);
    let mantissa = i32::from(u & 0x0F);
    // At most 32124, so it fits.
    let mag = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    (if u & 0x80 != 0 { -mag } else { mag }) as i16
}

/// A μ-law frame with the tone added, as little-endian 16-bit PCM.
fn mulaw_frame_to_pcm(frame: &[u8], tone: &mut StreamTone) -> Vec<u8> {
    frame
        .iter()
        .flat_map(|&u| {
            mulaw_to_pcm(u)
                .saturating_add(tone.next_sample())
                .to_le_bytes()
        })
        .collect()
}

/// The browser audio chain, also used for recordings: band-pass, anti-alias low-pass,
/// resampling to 8 kHz, μ-law.
pub(crate) struct MulawEncoder {
    band: Sos,
    anti_alias: Sos,
    resampler: Resampler,
}

impl MulawEncoder {
    /// An encoder of samples at `rate`.
    pub(crate) fn new(rate: f64) -> Self {
        MulawEncoder {
            band: Sos::bandpass(AUDIO_BAND.0, AUDIO_BAND.1, rate),
            anti_alias: Sos::lowpass(ANTI_ALIAS.0, ANTI_ALIAS.1, ANTI_ALIAS.2, rate),
            resampler: Resampler::new(rate, AUDIO_RATE),
        }
    }

    /// Takes one sample; `out` gets the μ-law bytes at 8 kHz.
    pub(crate) fn push(&mut self, x: f32, mut out: impl FnMut(u8)) {
        let y = self.anti_alias.process(self.band.process(x));
        self.resampler.push(y, |s| out(mulaw(s)));
    }
}

/// G.711 μ-law encoding of a sample in ±1.
pub(crate) fn mulaw(x: f32) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32635;
    let s = (x.clamp(-1.0, 1.0) * 32767.0) as i32;
    let sign = if s < 0 { 0x80 } else { 0 };
    let mag = (s.abs().min(CLIP) + BIAS) as u32;
    // Segment: the position of the highest set bit above bit 7.
    let exponent = (31 - mag.leading_zeros()).saturating_sub(7).min(7);
    let mantissa = (mag >> (exponent + 3)) & 0x0F;
    !(sign | (exponent << 4) as u8 | mantissa as u8)
}

/// The file in the configuration directory that keeps the token of the web GUI.
pub const TOKEN_FILE: &str = "web-token";

/// Where the token of the web GUI comes from.
#[derive(Debug, PartialEq, Eq)]
pub enum TokenSource {
    /// `--web-token` (not saved).
    Given,
    /// The file in the configuration directory, `created` at this start.
    File { created: bool },
    /// No configuration directory: random, for this run only.
    Random,
}

/// The token of the web GUI: `given` (`--web-token`), else the one kept in `dir` (created at
/// the first start), else a random one for this run.
pub fn choose_token(
    given: Option<String>,
    dir: Option<&std::path::Path>,
) -> Result<(String, TokenSource), String> {
    if let Some(t) = given {
        return Ok((t, TokenSource::Given));
    }
    match dir {
        Some(dir) => stored_token(dir).map(|(t, created)| (t, TokenSource::File { created })),
        None => Ok((random_token(), TokenSource::Random)),
    }
}

/// The token kept in `dir/web-token`, and whether it was created now. A missing or empty file
/// gets a new random token (the directory is created when needed); on Unix the file is
/// readable by the owner only.
pub fn stored_token(dir: &std::path::Path) -> Result<(String, bool), String> {
    let path = dir.join(TOKEN_FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) if !t.trim().is_empty() => return Ok((t.trim().to_string(), false)),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let token = random_token();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    std::io::Write::write_all(&mut file, format!("{token}\n").as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((token, true))
}

/// A random token from the standard library's randomly seeded hasher (no extra dependency;
/// enough for a home network).
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    (0..2u64)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(nanos);
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// The link printed at startup. For an address of all interfaces (`0.0.0.0`) the address of
/// the interface with the default route is shown.
fn page_url(addr: SocketAddr, token: Option<&str>) -> String {
    let host = if addr.ip().is_unspecified() {
        local_ip().map_or_else(|| addr.ip().to_string(), |ip| ip.to_string())
    } else {
        addr.ip().to_string()
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    match token {
        Some(t) => format!("http://{host}:{}/?t={t}", addr.port()),
        None => format!("http://{host}:{}/", addr.port()),
    }
}

/// The local address of the default route: a UDP socket "connected" to a documentation address
/// (TEST-NET-1); connecting a UDP socket sends nothing.
fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The web GUI server of rfscan (`start`) on a free loopback port, without `--web-token`.
    struct TestServer {
        port: u16,
        /// The token in the printed link.
        token: String,
        events: Option<Sender<UiEvent>>,
        server: Option<WebServer>,
    }

    impl TestServer {
        fn start() -> Self {
            Self::start_with(crate::ui::test_context())
        }

        fn start_with(ctx: UiContext) -> Self {
            let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
            let (cmd_tx, _) = crossbeam_channel::unbounded();
            let server = super::start(
                WebConfig {
                    addr: "127.0.0.1:0".parse().unwrap(),
                    token: None,
                    local_audio: false,
                    audio_rate: 48_000.0,
                    exclude_wide: 1,
                    warnings: crate::log::Warnings::new().0,
                },
                ctx,
                ev_rx,
                cmd_tx,
                None,
            )
            .unwrap();
            // http://127.0.0.1:PORT/?t=TOKEN
            let rest = server.url.strip_prefix("http://127.0.0.1:").unwrap();
            let (port, query) = rest.split_once('/').unwrap();
            let token = query.strip_prefix("?t=").unwrap_or("").to_string();
            TestServer {
                port: port.parse().unwrap(),
                token,
                events: Some(ev_tx),
                server: Some(server),
            }
        }

        /// The status code of a GET of `path` with extra header lines.
        fn status(&self, path: &str, extra: &[&str]) -> u16 {
            use std::io::{BufRead, Write};
            let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n", self.port);
            for h in extra {
                req.push_str(h);
                req.push_str("\r\n");
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut line = String::new();
            std::io::BufReader::new(s).read_line(&mut line).unwrap();
            line.split(' ').nth(1).unwrap().parse().unwrap()
        }

        /// The status code of a WebSocket handshake on `/ws` with `query` and extra headers.
        fn ws(&self, query: &str, extra: &[&str]) -> u16 {
            let mut headers = vec![
                "Connection: Upgrade",
                "Upgrade: websocket",
                "Sec-WebSocket-Version: 13",
                "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
            ];
            headers.extend_from_slice(extra);
            self.status(&format!("/ws{query}"), &headers)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            // Closing the event channel ends the server.
            self.events.take();
            if let Some(server) = self.server.take() {
                server.join();
            }
        }
    }

    /// Every address of the server needs the token, also on loopback: a page of another site
    /// (a WebSocket from it, or DNS rebinding) does not know it.
    #[test]
    fn loopback_needs_the_token() {
        let server = TestServer::start();
        assert_eq!(server.token.len(), 32, "the printed link has the token");
        let t = format!("?t={}", server.token);
        for q in ["", "?t=bad", "?t="] {
            for path in ["/", "/manifest.json", "/stream.wav", "/recording/1"] {
                assert_eq!(server.status(&format!("{path}{q}"), &[]), 403, "{path}{q}");
            }
            assert_eq!(server.ws(q, &[]), 403, "/ws{q}");
            assert_eq!(
                server.ws(q, &["Origin: http://evil.example"]),
                403,
                "/ws{q}"
            );
        }
        assert_eq!(server.status(&format!("/{t}"), &[]), 200);
        assert_eq!(server.status(&format!("/manifest.json{t}"), &[]), 200);
        assert_eq!(server.status(&format!("/stream.wav{t}"), &[]), 200);
        // No recordings directory: not found, but not refused.
        assert_eq!(server.status(&format!("/recording/1{t}"), &[]), 404);
        assert_eq!(server.ws(&t, &[]), 101);
        // The icons need no token (browsers fetch them without it).
        assert_eq!(server.status("/icons/icon-192.png", &[]), 200);
        // Behind a reverse proxy the page has the public name as its origin.
        assert_eq!(server.ws(&t, &["Origin: https://rfscan.example.org"]), 101);
    }

    /// A minimal WebSocket client: text messages only, a read timeout instead of blocking.
    struct Browser(std::net::TcpStream);

    impl Browser {
        /// Connects to `/ws` with the token; `None` when the server does not answer in time.
        fn connect(server: &TestServer) -> Option<Browser> {
            use std::io::{Read, Write};
            let mut s = std::net::TcpStream::connect(("127.0.0.1", server.port)).ok()?;
            s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
            let req = format!(
                "GET /ws?t={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
                server.token, server.port
            );
            s.write_all(req.as_bytes()).ok()?;
            // The response headers, byte by byte up to the empty line.
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).ok()?;
                head.push(b[0]);
            }
            head.starts_with(b"HTTP/1.1 101").then_some(Browser(s))
        }

        /// Sends a command (a masked text frame, as browsers do).
        fn send(&mut self, text: &str) {
            use std::io::Write;
            let mask = [1u8, 2, 3, 4];
            let mut f = vec![0x81];
            match text.len() {
                n @ 0..126 => f.push(0x80 | n as u8),
                n => {
                    f.push(0x80 | 126);
                    f.extend_from_slice(&(n as u16).to_be_bytes());
                }
            }
            f.extend_from_slice(&mask);
            f.extend(text.bytes().enumerate().map(|(i, c)| c ^ mask[i % 4]));
            self.0.write_all(&f).unwrap();
        }

        /// The next text message, `None` after the timeout.
        fn recv(&mut self) -> Option<Value> {
            use std::io::Read;
            loop {
                let mut h = [0u8; 2];
                self.0.read_exact(&mut h).ok()?;
                let len = match h[1] & 0x7f {
                    126 => {
                        let mut l = [0u8; 2];
                        self.0.read_exact(&mut l).ok()?;
                        u16::from_be_bytes(l) as usize
                    }
                    127 => {
                        let mut l = [0u8; 8];
                        self.0.read_exact(&mut l).ok()?;
                        u64::from_be_bytes(l) as usize
                    }
                    n => n as usize,
                };
                let mut data = vec![0u8; len];
                self.0.read_exact(&mut data).ok()?;
                if h[0] & 0x0f == 1 {
                    return serde_json::from_slice(&data).ok();
                }
            }
        }

        /// The next message of type `t`, skipping the others; `None` after the timeout.
        fn wait_for(&mut self, t: &str) -> Option<Value> {
            loop {
                let m = self.recv()?;
                if m["t"] == t {
                    return Some(m);
                }
            }
        }
    }

    /// A command whose file operation waits (here for the activity log, held by another
    /// thread as when the scanner saves it) does not stop the server: another browser still
    /// connects and gets the scanner events; afterwards the commands of the waiting browser are
    /// answered in the order they were sent.
    #[test]
    fn file_operation_does_not_stop_the_server() {
        let dir = std::env::temp_dir().join(format!("rfscan-web-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = crate::ui::test_context();
        ctx.activity_path = dir.join("rfscan-activity.txt");
        let activity = ctx.activity.clone();
        let server = TestServer::start_with(ctx);
        let mut a = Browser::connect(&server).unwrap();
        a.wait_for("scan_list").unwrap();

        let held = activity.lock().unwrap();
        a.send(r#"{"c":"clear_activity"}"#);
        a.send(r#"{"c":"recordings","refresh":false}"#);
        std::thread::sleep(Duration::from_millis(300));
        let b = Browser::connect(&server);
        assert!(
            b.is_some(),
            "a new browser connects during the file operation"
        );
        let mut b = b.unwrap();
        assert!(b.wait_for("scan_list").is_some(), "it gets the snapshot");
        let events = server.events.as_ref().unwrap();
        events.send(UiEvent::ExclusionsChanged).unwrap();
        assert!(
            b.wait_for("exclusions").is_some(),
            "the scanner events reach the other browser"
        );
        drop(held);

        let mut replies = Vec::new();
        while replies.last().is_none_or(|t| t != "recordings") {
            let m = a.recv().expect("the replies arrive after the release");
            if let Some(t @ ("activity" | "recordings")) = m["t"].as_str() {
                replies.push(t.to_string());
            }
        }
        assert_eq!(replies, ["activity", "recordings"], "in the order sent");
        assert!(
            dir.join("rfscan-activity.txt").exists(),
            "the empty log is saved"
        );
        drop(server);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The token: `--web-token` wins and is not saved; otherwise the file in the configuration
    /// directory, created once; without a configuration directory a random one.
    #[test]
    fn token_choice() {
        let dir = std::env::temp_dir()
            .join(format!("rfscan-choose-{}", std::process::id()))
            .join("conf");
        let given = choose_token(Some("mine".into()), Some(&dir)).unwrap();
        assert_eq!(given, ("mine".to_string(), TokenSource::Given));
        assert!(!dir.join(TOKEN_FILE).exists());
        let (t1, src) = choose_token(None, Some(&dir)).unwrap();
        assert_eq!(src, TokenSource::File { created: true });
        let (t2, src) = choose_token(None, Some(&dir)).unwrap();
        assert_eq!(
            (t2.as_str(), src),
            (t1.as_str(), TokenSource::File { created: false })
        );
        let (t3, src) = choose_token(None, None).unwrap();
        assert_eq!(src, TokenSource::Random);
        assert!(t3.len() == 32 && t3 != t1);
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// The recordings messages carry the number of files on the disk and of those listed, so the
    /// page can name both in the Delete all confirmation.
    #[test]
    fn recordings_count_and_listed() {
        use crate::recordings::{LIST_MAX, Library, write_wav};
        let root = std::env::temp_dir().join(format!("rfscan-rec-listed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["145.500-A", "433.450-B"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for i in 0..LIST_MAX + 2 {
            let (h, m, s) = (i / 3600, i / 60 % 60, i % 60);
            write_wav(
                &root.join(format!("145.500-A/20261020-{h:02}{m:02}{s:02}.wav")),
                8,
            );
        }
        write_wav(&root.join("433.450-B/20261020-100000.wav"), 8);
        let mut ctx = crate::ui::test_context();
        ctx.recordings = Some(Arc::new(Mutex::new(Library::scan(&root))));
        let rec = recordings_json(&ctx);
        let items = rec["items"].as_array().unwrap();
        let big = items.iter().find(|c| c["count"] == LIST_MAX + 2).unwrap();
        assert_eq!(big["listed"], LIST_MAX);
        let small = items.iter().find(|c| c["count"] == 1).unwrap();
        assert_eq!(small["listed"], 1);
        let files = rec_files_json(&ctx, big["id"].as_u64().unwrap());
        assert_eq!(files["count"], LIST_MAX + 2);
        assert_eq!(files["items"].as_array().unwrap().len(), LIST_MAX);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A deleted channel loses its name, `digi` and `rec` at once; others stay saved.
    #[test]
    fn deleted_channel_is_not_saved() {
        let dir = std::env::temp_dir().join(format!("rfscan-delch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("channels.txt");
        std::fs::write(&path, "145.500 digi rec \"CALLING\"\n433.375 rec\n").unwrap();
        let mut ctx = crate::ui::test_context();
        ctx.channels_path = Some(path.clone());
        ctx.digi_db = vec![145_500_000];
        ctx.rec_list.lock().unwrap().push(145_500_000);
        assert!(ctx.saved_near(145_500_000) && ctx.saved_near(433_375_000));
        assert!(!ctx.saved_near(433_500_000));
        assert_eq!(ctx.delete_channel(145_500_000), Ok(145_500_000));
        assert!(!ctx.saved_near(145_500_000) && ctx.saved_near(433_375_000));
        assert_eq!(ctx.names[0], None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "433.375 rec\n");
        assert!(ctx.delete_channel(145_500_000).is_err());
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(
                r#"{"c":"delete_channel","freq":145500000,"activity":true}"#
            )
            .unwrap(),
            ClientMsg::DeleteChannel {
                freq: 145_500_000,
                activity: true
            }
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Activity entries carry the plan channel (for excluding the adjacent channels), except
    /// outside the plan.
    #[test]
    fn activity_has_the_plan_channel() {
        let ctx = crate::ui::test_context();
        {
            let mut log = ctx.activity.lock().unwrap();
            for f in [433_375_000, 145_501_000, 145_600_000] {
                log.hit(f, crate::plan::Modulation::Nfm);
            }
        }
        let v = activity_json(&ctx);
        let channel = |f: u64| {
            let items = v["items"].as_array().unwrap();
            items.iter().find(|i| i["freq"] == f).unwrap()["channel"].as_u64()
        };
        assert_eq!(channel(433_375_000), Some(1));
        assert_eq!(channel(145_501_000), Some(0));
        assert_eq!(channel(145_600_000), None);
    }

    /// The channel sheet leads to the exclude sheet, which alone has the durations and the
    /// adjacent channels.
    #[test]
    fn page_has_one_exclude_sheet() {
        for id in [
            "itSave",
            "itDelete",
            "itExclude",
            "exDurs",
            "exWide",
            "exDo",
        ] {
            let n = INDEX_HTML.matches(&format!("id=\"{id}\"")).count();
            assert_eq!(n, 1, "{id}");
        }
        assert!(!INDEX_HTML.contains("itDurs"));
    }

    #[test]
    fn token_is_created_once_and_reused() {
        let dir = std::env::temp_dir()
            .join(format!("rfscan-token-{}", std::process::id()))
            .join("conf");
        let (t1, created) = stored_token(&dir).unwrap();
        assert!(created && t1.len() == 32, "{t1}");
        let (t2, created) = stored_token(&dir).unwrap();
        assert_eq!((t2.as_str(), created), (t1.as_str(), false));
        // A token edited by hand, with spaces around it, is kept.
        std::fs::write(dir.join(TOKEN_FILE), "  my-token \n").unwrap();
        assert_eq!(stored_token(&dir).unwrap(), ("my-token".to_string(), false));
        // An empty file gets a new token.
        std::fs::write(dir.join(TOKEN_FILE), "\n").unwrap();
        let (t3, created) = stored_token(&dir).unwrap();
        assert!(created && t3.len() == 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_file(dir.join(TOKEN_FILE)).unwrap();
            stored_token(&dir).unwrap();
            let mode = std::fs::metadata(dir.join(TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// Decodes μ-law (the page does the same in JavaScript).
    fn decode(u: u8) -> f32 {
        f32::from(mulaw_to_pcm(u)) / 32768.0
    }

    #[test]
    fn stream_header_describes_8khz_mono_pcm() {
        let h = stream_wav_header();
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(&h[36..40], b"data");
        let u16_at = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        assert_eq!(u32_at(16), 16);
        assert_eq!(u16_at(20), 1, "PCM");
        assert_eq!(u16_at(22), 1, "mono");
        assert_eq!(u32_at(24), 8000);
        assert_eq!(u32_at(28), 16000, "bytes per second");
        assert_eq!(u16_at(32), 2, "block size");
        assert_eq!(u16_at(34), 16, "bits");
        // The largest file, described consistently: RIFF size = data + 36, whole samples.
        let data = u32_at(40);
        assert_eq!(data % 2, 0);
        assert_eq!(u64::from(u32_at(4)), u64::from(data) + 36);
        assert!(u32_at(4) > u32::MAX - 2);
        assert_eq!(u64::from(u32_at(4)) + 8, STREAM_TOTAL);
    }

    fn plan(range: &str) -> StreamPlan {
        stream_plan(true, Some(range.as_bytes())).unwrap()
    }

    fn refused(authorized: bool, range: Option<&str>) -> Response {
        stream_plan(authorized, range.map(str::as_bytes))
            .unwrap_err()
            .into_response()
    }

    #[test]
    fn stream_without_a_range_is_the_whole_stream() {
        let p = stream_plan(true, None).unwrap();
        assert_eq!(p.status, StatusCode::OK);
        assert_eq!(p.content_range, None);
        assert!(p.with_start);
        assert_eq!(
            p.cut,
            StreamCut {
                skip: 0,
                left: None
            }
        );
    }

    #[test]
    fn stream_token_is_checked_before_the_range() {
        for range in [None, Some("bytes=0-1"), Some("nonsense")] {
            assert_eq!(refused(false, range).status(), StatusCode::FORBIDDEN);
        }
    }

    #[test]
    fn stream_ranges_from_the_start() {
        let p = plan("bytes=0-1");
        assert_eq!(p.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            p.content_range.as_deref(),
            Some(&*format!("bytes 0-1/{STREAM_TOTAL}"))
        );
        assert!(p.with_start);
        assert_eq!(
            p.cut,
            StreamCut {
                skip: 0,
                left: Some(2)
            }
        );

        let p = plan("bytes=0-");
        let last = STREAM_TOTAL - 1;
        assert_eq!(
            p.content_range.as_deref(),
            Some(&*format!("bytes 0-{last}/{STREAM_TOTAL}"))
        );
        assert_eq!(p.cut.left, Some(STREAM_TOTAL));
        // An end beyond the stream is cut to its last byte.
        assert_eq!(
            plan(&format!("bytes=0-{}", STREAM_TOTAL + 5)).cut.left,
            Some(STREAM_TOTAL)
        );
    }

    #[test]
    fn stream_ranges_later_in_the_stream() {
        let p = plan("bytes=1000-1999");
        assert!(!p.with_start);
        assert_eq!(
            p.content_range.as_deref(),
            Some(&*format!("bytes 1000-1999/{STREAM_TOTAL}"))
        );
        assert_eq!(
            p.cut,
            StreamCut {
                skip: 0,
                left: Some(1000)
            }
        );
        let p = plan(" bytes=1001- ");
        assert!(!p.with_start);
        assert_eq!(
            p.cut,
            StreamCut {
                skip: 1,
                left: Some(STREAM_TOTAL - 1001)
            }
        );
    }

    #[test]
    fn stream_ranges_it_cannot_serve() {
        let start_beyond = format!("bytes={STREAM_TOTAL}-");
        for range in [
            "bytes=0-1,4-5",
            "bytes=-500",
            "bytes=5-4",
            "items=0-1",
            "bytes=x-1",
            &start_beyond,
        ] {
            let r = refused(true, Some(range));
            assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
            assert_eq!(
                r.headers()[header::CONTENT_RANGE],
                format!("bytes */{STREAM_TOTAL}").as_str(),
                "{range}"
            );
        }
    }

    /// The bytes a cut sends from the given chunks, and whether it ended.
    fn run_cut(mut cut: StreamCut, chunks: &[&[u8]]) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        for c in chunks {
            match cut.apply(Bytes::copy_from_slice(c)) {
                Some(b) => out.extend_from_slice(&b),
                None => return (out, true),
            }
        }
        (out, cut.done())
    }

    #[test]
    fn stream_cut_sends_the_range() {
        let start = stream_start(&mut StreamTone::default());
        // bytes=0-1: the first two bytes of the header, then the end.
        let (out, ended) = run_cut(plan("bytes=0-1").cut, &[&start, b"live"]);
        assert_eq!((out.as_slice(), ended), (&b"RI"[..], true));
        // bytes=0-: the header and the silence, then the live audio.
        let (out, ended) = run_cut(plan("bytes=0-").cut, &[&start, b"live"]);
        assert_eq!(out[..44], stream_wav_header());
        assert_eq!(out.len(), start.len() + 4);
        assert!(!ended);
        // An odd start: the second byte of the first sample, then whole samples.
        let (out, ended) = run_cut(plan("bytes=1001-1004").cut, &[b"aAbB", b"cCdD"]);
        assert_eq!((out.as_slice(), ended), (&b"AbBc"[..], true));
        // An even start: whole samples from the first one.
        let (out, _) = run_cut(plan("bytes=1000-").cut, &[b"aAbB"]);
        assert_eq!(out, b"aAbB");
    }

    #[test]
    fn mulaw_frame_becomes_little_endian_pcm() {
        assert_eq!(mulaw_to_pcm(0xFF), 0, "silence stays silence");
        assert_eq!(mulaw_to_pcm(0x7F), 0, "negative zero");
        assert_eq!(mulaw_to_pcm(0x80), 32124, "largest positive");
        assert_eq!(mulaw_to_pcm(0x00), -32124, "largest negative");
        // The tone starts at zero and is small, so the first samples stay close to the signal.
        let pcm = mulaw_frame_to_pcm(&[0xFF, 0x80, 0x00], &mut StreamTone::default());
        assert_eq!(pcm.len(), 6);
        assert_eq!(pcm[..2], 0i16.to_le_bytes());
        let at = |i: usize| i16::from_le_bytes([pcm[i], pcm[i + 1]]);
        assert!((at(2) - 32124).abs() <= 33);
        assert!((at(4) + 32124).abs() <= 33);
    }

    #[test]
    fn stream_tone_is_never_silent_and_stays_weak() {
        let mut tone = StreamTone::default();
        let one_second: Vec<i16> = (0..8000).map(|_| tone.next_sample()).collect();
        // 0.001 of full scale.
        assert_eq!(one_second.iter().copied().max(), Some(33));
        assert_eq!(one_second.iter().copied().min(), Some(-33));
        // 30 periods in a second: the rise at the very start has no sample before it.
        let rising = one_second
            .windows(2)
            .filter(|w| w[0] < 0 && w[1] >= 0)
            .count();
        assert_eq!(rising, 29);
        // The next second repeats it without a jump.
        assert_eq!(tone.next_sample(), one_second[0]);
    }

    #[test]
    fn tone_cannot_overflow_a_loud_signal() {
        let mut tone = StreamTone::default();
        let frame = [0x80u8; 200];
        let pcm = mulaw_frame_to_pcm(&frame, &mut tone);
        for b in pcm.as_chunks::<2>().0 {
            let x = i16::from_le_bytes([b[0], b[1]]);
            assert!(x >= 32124 - 33);
        }
    }

    #[test]
    fn quiet_band_carries_the_tone_after_the_start() {
        let mut tone = StreamTone::default();
        let start = stream_start(&mut tone);
        let silent_frame = [0xFFu8; 800];
        let pcm = mulaw_frame_to_pcm(&silent_frame, &mut tone);
        assert!(pcm.iter().any(|&b| b != 0), "a quiet band is not silent");
        // The tone goes on from the start: 15 s are whole periods, so the frame begins at zero.
        assert_eq!(pcm[..2], 0i16.to_le_bytes());
        assert!(start.len() > 44);
    }

    #[test]
    fn lo_label_has_three_decimals() {
        use crate::activity::format_lo_mhz;
        assert_eq!(format_lo_mhz(433_606_250), "433.606");
        assert_eq!(format_lo_mhz(145_250_000), "145.250");
        assert_eq!(format_lo_mhz(118_008_334), "118.008");
    }

    #[test]
    fn page_has_the_same_tone() {
        let expected = format!("TONE_HZ: {STREAM_TONE_HZ}, TONE_GAIN: {STREAM_TONE_GAIN},");
        assert!(include_str!("index.html").contains(&expected));
    }

    #[test]
    fn stream_starts_with_the_header_and_enough_silence() {
        let start = stream_start(&mut StreamTone::default());
        assert_eq!(start[..44], stream_wav_header());
        assert_eq!(start.len() - 44, 240_000);
        // Nothing audible, but not digital silence either.
        let samples = start[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]));
        assert_eq!(samples.map(i16::abs).max(), Some(33));
    }

    #[test]
    fn page_knows_the_start_silence() {
        let expected = format!("START_SILENCE: {STREAM_START_SILENCE},");
        assert!(include_str!("index.html").contains(&expected));
    }

    #[test]
    fn mulaw_round_trip() {
        assert_eq!(mulaw(0.0), 0xFF);
        for x in [-1.0f32, -0.5, -0.01, 0.001, 0.02, 0.3, 0.9, 1.0] {
            let y = decode(mulaw(x));
            // μ-law keeps about 3 % relative precision (plus a small absolute step near 0).
            assert!((y - x).abs() <= 0.035 * x.abs() + 0.001, "{x} -> {y}");
        }
    }

    /// The anti-alias filter keeps the band and removes what would alias at 8 kHz.
    #[test]
    fn anti_alias_filter() {
        for fs in [44_100.0, 48_000.0] {
            let f = Sos::lowpass(ANTI_ALIAS.0, ANTI_ALIAS.1, ANTI_ALIAS.2, fs);
            assert!(f.attenuation_db(3000.0, fs) < 1.0);
            assert!(f.attenuation_db(ANTI_ALIAS.0, fs) <= 3.01);
            let mut hz = 4000.0;
            while hz < fs / 2.0 {
                assert!(f.attenuation_db(hz, fs) >= 59.9, "{fs}: {hz} Hz");
                hz += 50.0;
            }
        }
    }

    #[test]
    fn token_and_url() {
        let t = random_token();
        assert_eq!(t.len(), 32);
        assert_ne!(t, random_token());
        let a: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(page_url(a, None), "http://127.0.0.1:8080/");
        assert_eq!(page_url(a, Some("abc")), "http://127.0.0.1:8080/?t=abc");
    }

    #[test]
    fn client_messages() {
        let m: ClientMsg = serde_json::from_str(
            r#"{"c":"exclude","freq":145500000,"channel":3,"wide":true,"note":"x"}"#,
        )
        .unwrap();
        assert!(matches!(
            m,
            ClientMsg::Exclude {
                freq: 145_500_000,
                channel: Some(3),
                wide: true,
                ..
            }
        ));
        // A duration tapped in the item sheet; an activity entry has no plan channel.
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(
                r#"{"c":"exclude","freq":145500000,"channel":null,"wide":false,"note":null,"minutes":10}"#,
            )
            .unwrap(),
            ClientMsg::Exclude {
                freq: 145_500_000,
                channel: None,
                wide: false,
                note: None,
                minutes: Some(10),
            }
        ));
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(r#"{"c":"nr_step","d":-1}"#).unwrap(),
            ClientMsg::NrStep { d: -1 }
        ));
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(r#"{"c":"rec","freq":145550000,"on":true}"#).unwrap(),
            ClientMsg::Rec {
                freq: 145_550_000,
                on: true
            }
        ));
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(r#"{"c":"rec_delete","id":7,"channel":3}"#).unwrap(),
            ClientMsg::RecDelete { id: 7, channel: 3 }
        ));
        assert_eq!(clean_text("  a\u{7}b  "), "ab");
    }

    /// The scan list messages: switching (one or all as one command) and naming a range.
    #[test]
    fn scan_list_messages() {
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(r#"{"c":"scan","items":[0,2],"on":false}"#).unwrap(),
            ClientMsg::Scan { items, on: false } if items == [0, 2]
        ));
        assert!(matches!(
            serde_json::from_str::<ClientMsg>(r#"{"c":"range_name","item":1,"name":"2m"}"#).unwrap(),
            ClientMsg::RangeName { item: 1, name } if name == "2m"
        ));
    }

    /// The list per mode: ranges with their fields and the button counter; channels with names,
    /// rec and a channel added while running.
    #[test]
    fn scan_list_contents_per_mode() {
        let mut ctx = crate::ui::test_context();
        let v = scan_list_json(&ctx);
        assert_eq!(
            (v["t"].as_str(), v["kind"].as_str()),
            (Some("scan_list"), Some("ranges"))
        );
        assert_eq!((v["on"].as_u64(), v["all"].as_u64()), (Some(1), Some(2)));
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["label"], "118.000 - 136.675");
        assert_eq!(
            (items[0]["step"].as_str(), items[0]["bw"].as_str()),
            (Some("8.33"), Some("8.33"))
        );
        assert_eq!(
            (items[0]["mode"].as_str(), items[0]["name"].as_str()),
            (Some("AM"), Some("Airband"))
        );
        assert_eq!(
            (items[0]["scan"].as_bool(), items[1]["scan"].as_bool()),
            (Some(true), Some(false))
        );
        assert_eq!(items[1]["item"].as_u64(), Some(1));

        {
            use crate::scan_list::{ListKind, ScanItem, Store};
            let mut l = ctx.scan_list.lock().unwrap();
            l.kind = ListKind::Channels;
            l.items = vec![ScanItem {
                start: 433_375_000,
                stop: 433_375_000,
                step: 0.0,
                bw: 12_500.0,
                mode: crate::plan::Modulation::Nfm,
                name: None,
                enabled: true,
                store: Store::ChannelFile,
                channels: 0..1,
                inactive: None,
            }];
        }
        ctx.channel_db.push((433_450_000, "NEW".into()));
        let v = scan_list_json(&ctx);
        assert_eq!(v["kind"], "channels");
        assert_eq!((v["on"].as_u64(), v["all"].as_u64()), (Some(1), Some(1)));
        let items = v["items"].as_array().unwrap();
        // The named channels of the file that are not in the plan come after a restart.
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["note"], "after restart");
        assert_eq!(items[1]["rec"].as_bool(), Some(true));
        assert!(items[1]["note"].is_null());
        assert_eq!(items[1]["item"].as_u64(), Some(0));
        assert!(items[2]["item"].is_null());
        assert_eq!(
            (items[2]["name"].as_str(), items[2]["note"].as_str()),
            (Some("NEW"), Some("after restart"))
        );
    }

    /// The page has the scan list button above the list tabs and above the bottom bar, the list
    /// pane with All and None, and the messages it sends.
    #[test]
    fn page_has_the_scan_list() {
        for id in [
            "id=\"bScanWide\"",
            "id=\"bScanPhone\"",
            "id=\"pane-scan\"",
            "id=\"scanAll\"",
            "id=\"scanNone\"",
            "id=\"scanFilter\"",
        ] {
            assert!(INDEX_HTML.contains(id), "{id}");
        }
        assert!(INDEX_HTML.find("bScanWide") < INDEX_HTML.find("class=\"listtabs\""));
        assert!(INDEX_HTML.find("id=\"bScanPhone\"") < INDEX_HTML.find("<nav class=\"tabs\">"));
        for msg in ["c: \"scan\"", "c: \"range_name\"", "case \"scan_list\""] {
            assert!(INDEX_HTML.contains(msg), "{msg}");
        }
    }
}
