//! Native desktop client for the Workbench server.
//!
//! A distinct `eframe`/`egui` front end for the same server the web UI and
//! the `workbench` CLI talk to. It speaks only the server's JSON HTTP API
//! (`/api/v1/...`) through `reqwest`; it never spawns provider processes and
//! never touches the database directly.
//!
//! # Concurrency model
//!
//! The egui event loop only renders widgets and collects intents. Every
//! network operation runs as a Tokio task on a dedicated multi-thread
//! runtime owned by the app: the UI thread never blocks on the network.
//! Tasks send results back through a channel and call
//! [`egui::Context::request_repaint`], so completions are picked up on the
//! next frame. Requests are single-flight per kind (polling included) via a
//! pending-key set, so a slow server cannot pile up duplicate work.
//!
//! Transcript updates follow the server's SSE stream at
//! `GET /threads/{id}/events`, which sends a snapshot on connect and one per
//! change to that thread. Polling of `GET /threads/{id}` remains as the
//! watchdog (12 s of silence while streaming) and as the fallback when the
//! stream closes; it is the only source when the stream cannot be opened.
//!
//! Besides the transcript, each thread has workspace tabs backed by the
//! server's JSON APIs: Git status/diff with explicit stage/commit/push,
//! file browse/read/save with revision checks, an interactive terminal
//! (open/input/interrupt/close plus one-off commands), and source-control
//! issue/pull-request listing and creation through the generic `/forge`
//! routes. Remote mutations (push, forge creation) require an explicit
//! confirmation checkbox in the UI; nothing runs automatically on load
//! beyond read-only status/list fetches for the visible tab.
//!
//! # Connection and security defaults
//!
//! * Server URL comes from `--url` / `WORKBENCH_URL`
//!   (default `http://127.0.0.1:7878`) and stays editable in the top bar.
//! * The bearer token comes from, in order: the password field in the top
//!   bar (kept in memory only, never persisted), then a token file from
//!   `--token-file` / `WORKBENCH_TOKEN_FILE`, then the default
//!   `<data-local-dir>/Workbench/access-token` used by the CLI. A missing
//!   token file simply means "no token", which is correct for an
//!   unauthenticated loopback server; a protected server answers 401 and
//!   the UI says so.
//! * URL validation mirrors the CLI: credentials in the URL are rejected,
//!   plain HTTP is accepted only for loopback hosts, everything else must
//!   be HTTPS. Redirects are never followed (so a token cannot leak to a
//!   redirect target), request/response sizes are bounded in the UI layer,
//!   and tokens containing whitespace/control/non-ASCII characters are
//!   rejected before any request is sent.
//! * No `Origin` header is sent, matching the CLI; the server's CSRF guard
//!   accepts header-less non-browser requests.
//! * Managed local server (opt-in, see `workbench::desktop_local`): for a
//!   loopback HTTP URL the desktop can spawn `workbench serve
//!   --require-token` itself and stop only that child. A server that is
//!   already running at the URL is adopted as external and never owned
//!   or stopped; remote/HTTPS URLs always use the plain Connect flow.

#[path = "../t3_theme.rs"]
mod t3_theme;

use t3_theme::type_scale;
#[path = "../markdown_measure.rs"]
mod markdown_measure;
#[path = "../icons.rs"]
mod icons;
#[path = "../provider_registry.rs"]
mod provider_registry;

/// T3's `Select` trigger: `border-input bg-background` with the state carried
/// by a `focus-visible` 3 px inset ring rather than by the fill, so opening the
/// popup does not change what sits behind the label. egui paints the trigger's
/// frame from `widgets.open` (which the theme points at the page) and draws no
/// inset ring of its own, so the ring is painted here over the same rect.
fn t3_select<R>(
    ui: &mut egui::Ui,
    id_salt: &str,
    selected: impl Into<egui::WidgetText>,
    width: Option<f32>,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    // The same id egui's own `show_ui` builds, so the open state can be read back.
    let button_id = ui.make_persistent_id(egui::Id::new(id_salt));
    let mut combo = egui::ComboBox::from_id_salt(id_salt).selected_text(selected);
    if let Some(width) = width {
        combo = combo.width(width);
    }
    let out = combo.show_ui(ui, add);
    if egui::ComboBox::is_open(ui.ctx(), button_id) || out.response.has_focus() {
        let pal = t3_theme::palette();
        ui.painter().rect_stroke(
            out.response.rect,
            egui::CornerRadius::same(pal.radius_control),
            t3_theme::focus_ring(&pal),
            egui::StrokeKind::Inside,
        );
    }
    out
}

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Parser;
use egui::{self, Color32, RichText};
use reqwest::{Client, Method, Url};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Message as SocketMessage, client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION}, protocol::WebSocketConfig,
    },
};
use workbench::desktop_local::{
    LocalServerConfig, LocalStartOutcome, ManagedLocalServer, loopback_http_origin,
};

const DEFAULT_URL: &str = "http://127.0.0.1:7878";

/// Port this app falls back to when the default one is held by a server it
/// did not spawn. Derived from the data directory so the same install always
/// lands on the same port and can re-adopt its own server after a restart.
fn local_fallback_port(data_dir: &std::path::Path) -> u16 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data_dir.display().to_string().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    8800 + (hash % 200) as u16
}
/// Mirrors the server's prompt size limit (`MAX_PROMPT` in `server.rs`).
const MAX_PROMPT_BYTES: usize = 60_000;
/// Upper bound on a single API response body the desktop will parse.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const POLL_RUNNING: Duration = Duration::from_secs(2);
const POLL_IDLE: Duration = Duration::from_secs(5);
const POLL_THREADS: Duration = Duration::from_secs(10);
/// While the event stream is open the timer only guards against a stream that
/// has gone quiet, so it is slower than any poll interval was.
const STREAM_WATCHDOG: Duration = Duration::from_secs(12);
/// The event stream's own request timeout: long enough that the client's
/// default never cuts a healthy stream, short enough to end a hung one.
const STREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const POLL_TERMINAL: Duration = Duration::from_secs(2);
/// Mirrors the server's terminal input/command limits in `panels.rs`.
const MAX_TERMINAL_INPUT_BYTES: usize = 16_384;
/// Mirrors the files route body limit in `panels.rs` (4 MiB).
const MAX_FILE_SAVE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "workbench-desktop",
    version,
    about = "Gravel desktop client"
)]
struct Cli {
    /// Workbench server URL. Plain HTTP is only allowed for loopback;
    /// remote servers must use HTTPS.
    #[arg(long, env = "WORKBENCH_URL", default_value = DEFAULT_URL)]
    url: String,
    /// File containing the bearer access token (first line, trimmed).
    #[arg(long, env = "WORKBENCH_TOKEN_FILE")]
    token_file: Option<PathBuf>,
    /// UI language setting (`system` or a supported locale code such as
    /// `de` or `pt-BR`). Defaults to `<data-dir>/language` when present,
    /// else the host locale negotiation.
    #[arg(long, env = "WORKBENCH_LANGUAGE")]
    language: Option<String>,
    /// `workbench` server binary the managed local server is spawned
    /// from. Defaults to a sibling of this executable, then PATH.
    #[arg(long, env = "WORKBENCH_SERVER_BIN")]
    server_bin: Option<PathBuf>,
    /// Data directory of the managed local server (its access token
    /// lives at `<data-dir>/access-token`). Defaults to the CLI's
    /// per-user Workbench data directory.
    #[arg(long, env = "WORKBENCH_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// A deep link to open: `gravel://thread/<id>`, `t3code://thread/<id>` or a
    /// bare `thread/<id>`. With an instance already running the link is handed
    /// to it and this process exits.
    #[arg(long, env = "WORKBENCH_OPEN")]
    open: Option<String>,
    /// The same link passed positionally, which is how a desktop hands one over
    /// from a `%u` in the desktop entry (`Exec=gravel %u`).
    #[arg(value_name = "LINK")]
    link: Option<String>,
    /// Start the managed local server at launch when the server URL is
    /// loopback HTTP; an already-running server is adopted, not owned.
    /// Remote/HTTPS URLs are unaffected (plain Connect).
    #[arg(long, env = "WORKBENCH_MANAGED_LOCAL_SERVER")]
    managed_local: bool,
}

/// Default project tile used by the workspace breadcrumb. Match the upstream
/// alphanumeric initials and colour hash for ordinary project names; custom
/// favicons, Lucide overrides and script-aware monograms are separate work.
fn project_breadcrumb_mark(ui: &mut egui::Ui, project: &Project) {
    const COLORS: [(u8, u8, u8); 18] = [
        (75, 85, 99), (220, 38, 38), (234, 88, 12), (217, 119, 6),
        (202, 138, 4), (101, 163, 13), (22, 163, 74), (5, 150, 105),
        (13, 148, 136), (8, 145, 178), (2, 132, 199), (37, 99, 235),
        (79, 70, 229), (124, 58, 237), (147, 51, 234), (192, 38, 211),
        (219, 39, 119), (225, 29, 72),
    ];
    let seed = project.name.trim().to_lowercase();
    let idx = seed.chars().fold(0, |i, c| (i * 31 + c as usize) % COLORS.len());
    let (r, g, b) = COLORS[idx];
    let mut words = project.name.split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty());
    let first_word = words.next().unwrap_or("PR");
    let first = first_word.chars().next().unwrap_or('P');
    let second = first_word.chars().skip(1).find(|c| c.is_numeric())
        .or_else(|| words.last().and_then(|word| word.chars().next()))
        .or_else(|| first_word.chars().last())
        .unwrap_or(first);
    let label = format!("{}{}", first.to_uppercase().next().unwrap_or(first), second.to_uppercase().next().unwrap_or(second));
    let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 3.5, Color32::from_rgba_unmultiplied(r, g, b, 36));
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::monospace(8.0), Color32::from_rgb(r, g, b));
}


// Run 29 probe: the three right-hand header toggles paint enabled, sit on the
// measured coordinates, and never receive a click, while the sidebar toggle and
// the window controls in the same strip do. This writes what the frame actually
// sees to a file (app stdout does not reach the capture output).
thread_local! {
    static HDR_PROBE_N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn probe_hdr(
    ui: &egui::Ui,
    tag: &str,
    i: u8,
    rect: egui::Rect,
    header: egui::Rect,
    enabled: bool,
    response: &egui::Response,
) {
    if std::env::var_os("GRAVEL_HDR_PROBE").is_none() {
        return;
    }
    let Some(pos) = ui.ctx().input(|inp| inp.pointer.hover_pos()) else {
        return;
    };
    if !rect.expand(60.0).contains(pos) {
        return;
    }
    let n = HDR_PROBE_N.with(|cell| {
        let n = cell.get() + 1;
        cell.set(n);
        n
    });
    let down_now = ui.ctx().input(|inp| inp.pointer.any_down());
    if n % 4 != 0 && !down_now && !response.clicked() {
        return;
    }
    let clip = ui.clip_rect();
    let layer_at = ui.ctx().layer_id_at(pos);
    let down = ui.ctx().input(|inp| inp.pointer.any_down());
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/hdr-probe.log")
    else {
        return;
    };
    use std::io::Write as _;
    let (hovered_raw, contains_raw, clicked_id) = ui.ctx().interaction_snapshot(|snap| {
        (
            snap.hovered.iter().copied().collect::<Vec<_>>(),
            snap.contains_pointer.iter().copied().collect::<Vec<_>>(),
            snap.clicked,
        )
    });
    let describe = |id: egui::Id| {
        let rect = ui.ctx().read_response(id).map(|resp| resp.rect);
        format!("{id:?}@{rect:?}")
    };
    let hovered_ids = hovered_raw.iter().map(|id| describe(*id)).collect::<Vec<_>>();
    let contains_ids = contains_raw.iter().map(|id| describe(*id)).collect::<Vec<_>>();
    let _ = writeln!(
        f,
        "{tag}[{i}] ui_id={:?} my_id={:?} hovered_set={hovered_ids:?} contains_set={contains_ids:?} clicked_id={clicked_id:?} rect=({:.1},{:.1})-({:.1},{:.1}) clip=({:.1},{:.1})-({:.1},{:.1}) hdr_right={:.1} pos=({:.1},{:.1}) layer_at={layer_at:?} layer={:?} enabled={enabled} inside={} hovered={} clicked={} down={down}",
        ui.id(),
        response.id,
        rect.min.x,
        rect.min.y,
        rect.max.x,
        rect.max.y,
        clip.min.x,
        clip.min.y,
        clip.max.x,
        clip.max.y,
        header.right(),
        pos.x,
        pos.y,
        ui.layer_id(),
        rect.contains(pos),
        response.hovered(),
        response.clicked()
    );
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    let token_path = cli
        .token_file
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| data_dir.join("access-token").display().to_string());

    // One instance per data directory, the way T3's shell behaves: a second
    // launch asks the window that is already open to come forward and exits,
    // instead of starting a second copy over the same data.
    let open = cli
        .open
        .as_deref()
        .or(cli.link.as_deref())
        .and_then(parse_deep_link);
    if let Some(thread_id) = open {
        PENDING_OPEN_THREAD.store(thread_id, std::sync::atomic::Ordering::Relaxed);
    }
    if claim_instance(&data_dir, open) == InstanceClaim::Raised {
        match open {
            Some(thread_id) => {
                println!("Gravel is already running; opened thread {thread_id} in it.")
            }
            None => println!("Gravel is already running; asked the open window to come forward."),
        }
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Could not start the background network runtime")?;
    let handle = runtime.handle().clone();

    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-desktop/0.1")
        .build()
        .context("Could not build the HTTP client")?;

    let language_cli = cli.language;
    let url = cli.url;
    let server_bin = cli.server_bin;
    let managed_local = cli.managed_local;
    let icon = load_window_icon(include_bytes!("../../assets/t3-code-icon.png"))?;
    let mut settings = egui_software_backend::SoftwareBackendAppConfiguration::new();
    // Probe: the crate's triangle-to-rectangle fast path may be squaring off
    // rounded fills. Set WB_NO_TRIS_TO_RECTS=1 to disable it for an A/B.
    if std::env::var_os("WB_NO_TRIS_TO_RECTS").is_some() {
        settings.convert_tris_to_rects = false;
    }
    // T3's desktop shell reopens the window it was closed at. Without this the
    // app came back at a fixed 1280x800 on every launch, whatever the screen and
    // whatever the user had resized it to.
    let saved = DesktopSettings::load();
    let start_size = egui::Vec2::new(
        if saved.window_width >= 720.0 { saved.window_width } else { 1280.0 },
        if saved.window_height >= 480.0 { saved.window_height } else { 800.0 },
    );
    settings.viewport_builder = egui::ViewportBuilder::default()
        .with_title("Gravel")
        .with_icon(icon)
        .with_app_id("workbench-desktop")
        .with_inner_size(start_size)
        .with_maximized(saved.window_maximized)
        .with_min_inner_size(egui::Vec2::new(720.0, 480.0));
    // The backend's app factory is `FnMut`, so the state it hands to the app is
    // taken once out of an Option. If the backend ever called the factory more
    // than once this panics loudly rather than silently building a second app.
    let mut init = Some((
        runtime,
        handle,
        client,
        url,
        token_path,
        server_bin,
        data_dir,
        managed_local,
        language_cli,
    ));
    egui_software_backend::run_app_with_software_backend(
        settings,
        move |ctx| {
            // Configure the atlas before the first egui-winit input pass. The
            // app's palette is light even when egui falls back to its dark style.
            // Change coverage only, not the rest of the selected style.
            for theme in [egui::Theme::Light, egui::Theme::Dark] {
                let mut style = (*ctx.style_of(theme)).clone();
                style.visuals.text_options.alpha_from_coverage = egui::epaint::AlphaFromCoverage::Linear;
                ctx.set_style_of(theme, style);
            }
            let (
                runtime,
                handle,
                client,
                url,
                token_path,
                server_bin,
                data_dir,
                managed_local,
                language_cli,
            ) = init.take().expect("app factory must be called at most once");
            DesktopApp::new(
                runtime,
                handle,
                client,
                url,
                token_path,
                server_bin,
                data_dir,
                managed_local,
                language_cli,
            )
        },
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(())
}

/// Set by the instance listener when another launch asked this window to come
/// forward. The UI thread takes it on its next frame.
static RAISE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A thread a deep link asked for, applied on the next frame. Zero means none.
static PENDING_OPEN_THREAD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// The thread id in a deep link: `gravel://thread/3`, `t3code://thread/3` and a
/// bare `thread/3` all read the same, and anything after `?` or `#` is ignored.
fn parse_deep_link(link: &str) -> Option<i64> {
    let rest = link.split_once("://").map_or(link, |(_, rest)| rest);
    let rest = rest.trim_start_matches('/');
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let mut parts = rest.split('/');
    if parts.next()? != "thread" {
        return None;
    }
    parts.next()?.parse().ok()
}
/// The UI's context, so the instance listener can ask for a frame. Without this
/// the request sat in the flag until some unrelated repaint, which on an idle
/// window means never.
static APP_CONTEXT: std::sync::OnceLock<egui::Context> = std::sync::OnceLock::new();

#[derive(PartialEq, Eq)]
enum InstanceClaim {
    /// This process owns the data directory and should draw the window.
    Primary,
    /// Another process already had it; this launch asked it to come forward.
    Raised,
}

/// Take the data directory's instance socket. A second launch connects to the
/// first and writes `raise`, which the first turns into a focus request. The
/// socket is a plain Unix socket in the data directory, so it disappears with
/// the process; a stale file left by a crash is removed before binding, and a
/// directory that cannot be claimed at all lets the app run rather than
/// refusing to start.
fn claim_instance(data_dir: &std::path::Path, open: Option<i64>) -> InstanceClaim {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    let path = data_dir.join("instance.sock");
    let message = match open {
        Some(thread_id) => format!("open {thread_id}\n"),
        None => "raise\n".to_owned(),
    };
    let _ = std::fs::create_dir_all(data_dir);
    if let Ok(mut stream) = UnixStream::connect(&path) {
        let _ = stream.write_all(message.as_bytes());
        return InstanceClaim::Raised;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            // Someone won the race between the connect and the bind.
            if let Ok(mut stream) = UnixStream::connect(&path) {
                let _ = stream.write_all(message.as_bytes());
                return InstanceClaim::Raised;
            }
            eprintln!("instance: could not listen on {}: {error}", path.display());
            return InstanceClaim::Primary;
        }
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 32];
            // Only the bytes actually read: the buffer is zero-filled, and the
            // trailing NULs made `open 3` unparseable while still raising the
            // window, which looked like the link half-working.
            let read = stream.read(&mut buffer).unwrap_or(0);
            let text = String::from_utf8_lossy(&buffer[..read]).trim().to_owned();
            if let Some(rest) = text.strip_prefix("open ") {
                if let Ok(thread_id) = rest.trim().parse::<i64>() {
                    PENDING_OPEN_THREAD.store(thread_id, std::sync::atomic::Ordering::Relaxed);
                }
                RAISE_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
            } else if text.starts_with("raise") {
                RAISE_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
            } else {
                continue;
            }
            if std::env::var_os("WB_INSTANCE_DEBUG").is_some() {
                eprintln!("instance: another launch sent \"{text}\"");
            }
            if let Some(context) = APP_CONTEXT.get() {
                context.request_repaint();
            }
        }
    });
    InstanceClaim::Primary
}

/// Same default data directory as the `workbench` CLI.
fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "Workbench")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("workbench-data"))
}

// ---------------------------------------------------------------------------
// API data types (mirror the server's JSON; see `store.rs` / `provider.rs`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Project {
    id: i64,
    name: String,
    path: String,
    /// Epoch seconds from `GET /api/v1/projects`, which has always sent them;
    /// the client ignored them until the sidebar's project order needed one.
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Thread {
    id: i64,
    project_id: i64,
    title: String,
    provider: String,
    model: Option<String>,
    status: String,
    writable: bool,
    cwd: String,
    archived: bool,
    /// A side chat is split from another thread; T3 keeps it out of the
    /// thread list and marks it with the thread it came from.
    #[serde(default)]
    side_chat: bool,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    archived_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Message {
    id: i64,
    thread_id: i64,
    role: String,
    text: String,
    created_at: i64,
    #[serde(default)]
    images: Vec<MessageImage>,
}

#[derive(Debug, Clone, Deserialize)]
struct MessageImage {
    position: i64,
    filename: String,
}

#[derive(Clone)]
struct ComposerFile {
    name: String,
    bytes: Vec<u8>,
    mime: &'static str,
    thumbnail: Option<egui::TextureHandle>,
}

enum ImagePreview {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

fn image_thumb(bytes: &[u8]) -> Result<egui::ColorImage> {
    let rgba = workbench::composer_image::decode(bytes)?.thumbnail(640, 480).to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize], rgba.as_raw(),
    ))
}

fn is_composer_image_path(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg"))
}

fn fit_image(size: egui::Vec2, max: egui::Vec2) -> egui::Vec2 {
    size * (max.x / size.x).min(max.y / size.y)
}

fn cover_rect(original: egui::Vec2, target: egui::Vec2) -> egui::Rect {
    let ratio = (original.x / original.y) / (target.x / target.y);
    let size = if ratio > 1.0 { egui::vec2(1.0 / ratio, 1.0) } else { egui::vec2(1.0, ratio) };
    egui::Rect::from_center_size(egui::pos2(0.5, 0.5), size)
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Run {
    id: i64,
    thread_id: i64,
    status: String,
    started_at: i64,
    ended_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct QueuedPrompt {
    id: i64,
    prompt: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Snapshot {
    thread: Thread,
    messages: Vec<Message>,
    runs: Vec<Run>,
    queue: Vec<QueuedPrompt>,
    #[serde(default)]
    approvals: Vec<PendingApproval>,
    /// The commands this thread's provider advertised for the slash menu.
    #[serde(default)]
    commands: Vec<SnapshotCommand>,
    /// A side chat's parent thread: the server reports it beside `thread`.
    #[serde(default)]
    parent_id: Option<i64>,
}

/// One provider command, as the server reports it.
#[derive(Debug, Clone, Deserialize)]
struct SnapshotCommand {
    name: String,
    #[serde(default)]
    description: String,
}

/// One issue linked to a thread (upstream `issues.linkedThreads`).
#[derive(Debug, Clone, Deserialize)]
struct LinkedIssue {
    id: i64,
    tracker: String,
    scope: String,
    key: String,
    title: String,
    #[serde(default)]
    host: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RunDiffData {
    run_id: i64,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PendingApproval {
    request_id: String,
    title: String,
    details: String,
}

/// One persisted agent-awareness inbox row (`GET /api/v1/agent-awareness/deliveries`).
#[derive(Debug, Clone, Deserialize)]
struct AwarenessDelivery {
    id: i64,
    #[serde(default, rename = "deviceId")]
    device_id: String,
    #[serde(default, rename = "threadId")]
    thread_id: String,
    #[serde(default)]
    phase: String,
    #[serde(default)]
    headline: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default, rename = "channel")]
    channel: String,
    #[serde(default, rename = "status")]
    status: String,
    #[serde(default, rename = "createdAt")]
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct AwarenessDeliveries {
    #[serde(default)]
    deliveries: Vec<AwarenessDelivery>,
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderModelInfo {
    slug: String,
    name: String,
    #[serde(rename = "isDefault", default)]
    is_default: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderInfo {
    id: String,
    label: String,
    #[allow(dead_code)]
    command: String,
    available: bool,
    /// T3 carries each provider's catalogue in its status payload; the picker
    /// lists these instead of asking for a typed identifier.
    #[serde(default)]
    models: Vec<ProviderModelInfo>,
    /// What the provider's own CLI says about its sign-in. Absent when the
    /// server could not ask.
    #[serde(default)]
    auth: Option<ProviderAuthInfo>,
    /// The sign-in methods this build runs for the provider. Empty means the
    /// credential is the CLI's alone on this host, so no control is drawn.
    #[serde(default, rename = "signInMethods")]
    sign_in_methods: Vec<SignInMethodInfo>,
}

/// One method a provider offers for signing in; `provider.auth.start` takes
/// its `id`.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct SignInMethodInfo {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    /// `agent`, `terminal` or `credentials`.
    #[serde(default, rename = "type")]
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderAuthInfo {
    /// `signed_in`, `signed_out` or `unknown`.
    state: String,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct AcceptedRun {
    thread_id: i64,
    run_id: Option<i64>,
    queued_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct EnvironmentInfo {
    #[serde(default)]
    name: String,
}

struct ListsData {
    environment: EnvironmentInfo,
    providers: Vec<ProviderInfo>,
    projects: Vec<Project>,
    threads: Vec<Thread>,
    settled: Vec<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct SettledState {
    #[serde(default)]
    settled: Vec<i64>,
    #[serde(default)]
    limited: Vec<i64>,
}

// -- Workspace tools data (Git / Files / Terminal / Source control) --------
// These mirror the JSON shapes in `panels.rs` (`GitView`, untagged
// `FileContent`, `Output`, the generic `/forge` routes, and the terminal
// session snapshot from `pty.rs`, whose `text` still contains ANSI escapes).

#[derive(Debug, Clone, Deserialize)]
struct GitView {
    status: String,
    diff: String,
    log: String,
}

#[derive(Debug, Clone, Deserialize)]
struct OutputData {
    output: String,
}

#[derive(Debug, Clone, Deserialize)]
struct FileEntryData {
    name: String,
    path: String,
    #[allow(dead_code)]
    directory: bool,
}

/// Mirrors the server's untagged `FileContent`: a directory listing carries
/// `entries`, a file carries `text` + `revision`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum FileContentData {
    Directory { entries: Vec<FileEntryData> },
    File { text: String, revision: String },
}

#[derive(Debug, Clone, Deserialize)]
struct TerminalSnapshotData {
    text: String,
    running: bool,
}

/// One skill from `GET /api/v1/skills`: what T3 lists under the composer's `$`
/// menu. `providers` names the agents the skill applies to, and `enabled` is the
/// server's own state for it.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct SkillInfo {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    providers: Vec<String>,
    #[serde(default)]
    enabled: bool,
}

/// One event from the terminal's stream: a full snapshot on connect, a chunk of
/// raw output after that, and a request to resync when the server's buffer was
/// cleared or the client fell behind it.
enum TerminalEvent {
    Snapshot(TerminalSnapshotData),
    Output(Vec<u8>),
    Resync,
}

/// Width the Issues and Linked items rows reserve for their action, so a
/// title ellipsizes before it instead of running under it.
const ISSUE_ACTION_WIDTH: f32 = 70.0;

/// Default grid the parser starts at before the panel measures itself.
const TERMINAL_DEFAULT_ROWS: u16 = 24;
const TERMINAL_DEFAULT_COLS: u16 = 80;
/// Lines kept above the screen so scrolling back shows earlier output.
const TERMINAL_SCROLLBACK: usize = 2000;

/// A terminal screen: the PTY's escape sequences parsed into cells.
///
/// The panel used to print the session text with the escapes stripped, which
/// is a log, not a terminal: no cursor, no colours, and no size the shell can
/// see. Parsing into a grid gives all three, and the grid's real rows and
/// columns are what the PTY is told about.
struct TerminalGrid {
    parser: vt100::Parser,
    /// The session text already fed in. Each poll returns the whole session,
    /// so only the part past this length is new.
    seen: String,
    rows: u16,
    cols: u16,
}

impl TerminalGrid {
    fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, TERMINAL_SCROLLBACK),
            seen: String::new(),
            rows,
            cols,
        }
    }

    /// Feed the session's full text. A poll that extends what the parser has
    /// already seen only feeds the new tail; a poll whose text no longer
    /// matches (the server's buffer rolled off the front, or the shell
    /// restarted) starts the parser over so the screen is never a splice of
    /// two different streams.
    fn sync(&mut self, text: &str) {
        if text.starts_with(self.seen.as_str()) {
            let start = self.seen.len();
            if text.len() > start {
                let delta = text[start..].to_owned();
                self.parser.process(delta.as_bytes());
                self.seen.push_str(&delta);
            }
        } else if !self.seen.starts_with(text) {
            self.parser = vt100::Parser::new(self.rows, self.cols, TERMINAL_SCROLLBACK);
            self.parser.process(text.as_bytes());
            self.seen.clear();
            self.seen.push_str(text);
        }
    }

    /// Feed raw output bytes from the terminal's stream. The bytes are the
    /// same escape-coded output the poll's full text carries, so the parser
    /// takes them directly and `seen` grows with them - a later full-text
    /// sync then continues from the right place instead of starting over.
    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.parser.process(bytes);
        self.seen.push_str(&String::from_utf8_lossy(bytes));
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == (self.rows, self.cols) {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        self.parser.set_size(rows, cols);
    }
}

/// The bytes a key press sends to the shell. Printable text arrives as its
/// own event; this covers the keys that are escape sequences on a terminal.
fn terminal_key_bytes(key: egui::Key) -> Option<&'static str> {
    match key {
        egui::Key::Enter => Some("\r"),
        egui::Key::Tab => Some("\t"),
        egui::Key::Backspace => Some("\u{7f}"),
        egui::Key::Escape => Some("\u{1b}"),
        egui::Key::ArrowUp => Some("\u{1b}[A"),
        egui::Key::ArrowDown => Some("\u{1b}[B"),
        egui::Key::ArrowRight => Some("\u{1b}[C"),
        egui::Key::ArrowLeft => Some("\u{1b}[D"),
        egui::Key::Home => Some("\u{1b}[H"),
        egui::Key::End => Some("\u{1b}[F"),
        _ => None,
    }
}

/// One parsed colour turned into the pixel colour egui paints with.
fn terminal_color(color: vt100::Color, pal: &t3_theme::Palette) -> egui::Color32 {
    match color {
        vt100::Color::Default => pal.text,
        vt100::Color::Idx(index) => terminal_palette_color(index, pal),
        vt100::Color::Rgb(red, green, blue) => egui::Color32::from_rgb(red, green, blue),
    }
}

/// The 16 ANSI colours, on the terminal's own background.
fn terminal_palette_color(index: u8, pal: &t3_theme::Palette) -> egui::Color32 {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 49, 49),
        (13, 188, 121),
        (229, 229, 16),
        (36, 114, 200),
        (188, 63, 188),
        (17, 168, 205),
        (229, 229, 229),
        (102, 102, 102),
        (241, 76, 76),
        (35, 209, 139),
        (245, 245, 67),
        (59, 142, 234),
        (214, 112, 214),
        (41, 184, 219),
        (255, 255, 255),
    ];
    match index {
        0..=15 => {
            let (red, green, blue) = ANSI[usize::from(index)];
            egui::Color32::from_rgb(red, green, blue)
        }
        // 6x6x6 colour cube, then the 24-step grey ramp.
        16..=231 => {
            let value = index - 16;
            let steps = [0u8, 95, 135, 175, 215, 255];
            let red = steps[usize::from(value / 36) % 6];
            let green = steps[usize::from((value / 6) % 6)];
            let blue = steps[usize::from(value % 6)];
            egui::Color32::from_rgb(red, green, blue)
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            egui::Color32::from_rgb(level, level, level)
        }
        _ => pal.text,
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ForgeInfo {
    kind: String,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    repository: Option<String>,
}

impl ForgeInfo {
    fn label(&self) -> &'static str {
        match self.kind.as_str() {
            "gitlab" => "GitLab",
            "forgejo" => "Forgejo",
            _ => "GitHub",
        }
    }

    fn is_merge_request(&self) -> bool {
        self.kind == "gitlab"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForgeReview {
    number: i64,
    title: String,
    url: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    head_ref_name: Option<String>,
    #[serde(default)]
    base_ref_name: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForgeIssue {
    number: i64,
    title: String,
    url: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct CreatedForgeItem {
    url: String,
}

/// Forge details plus per-section list results: a repository whose forge
/// is unreachable should still show its info and the per-section error.
struct ForgeData {
    info: ForgeInfo,
    reviews: std::result::Result<Vec<ForgeReview>, String>,
    issues: std::result::Result<Vec<ForgeIssue>, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteAction {
    Refresh,
    Notifications,
    Tab(WorkspaceTab),
    Thread(i64),
}

/// Built-in desktop palette commands plus one entry per loaded thread.
fn palette_commands(threads: &[Thread]) -> Vec<(String, PaletteAction)> {
    let mut commands = vec![
        ("Refresh server data".to_string(), PaletteAction::Refresh),
        (
            "Open notifications".to_string(),
            PaletteAction::Notifications,
        ),
        ("Show chat".to_string(), PaletteAction::Tab(WorkspaceTab::Chat)),
        ("Show Git".to_string(), PaletteAction::Tab(WorkspaceTab::Git)),
        (
            "Show files".to_string(),
            PaletteAction::Tab(WorkspaceTab::Files),
        ),
        (
            "Show terminal".to_string(),
            PaletteAction::Tab(WorkspaceTab::Terminal),
        ),
        (
            "Show source control".to_string(),
            PaletteAction::Tab(WorkspaceTab::SourceControl),
        ),
    ];
    for thread in threads {
        let title = if thread.title.trim().is_empty() {
            format!("Thread #{}", thread.id)
        } else {
            thread.title.clone()
        };
        commands.push((title, PaletteAction::Thread(thread.id)));
    }
    commands
}

/// Which workspace view the central panel shows for the selected thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WorkspaceTab {
    #[default]
    Chat,
    Git,
    Files,
    Terminal,
    SourceControl,
    /// T3's right panel lists these two among its surfaces; both read data we
    /// already fetch for the thread (forge reviews and forge issues).
    PullRequest,
    LinkedItems,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarForm { Project, Thread }

impl WorkspaceTab {
    fn label(self, locale: &str) -> String {
        workbench::i18n::t(
            locale,
            match self {
                WorkspaceTab::Chat => "chat",
                WorkspaceTab::Git => "git",
                WorkspaceTab::Files => "files",
                WorkspaceTab::Terminal => "terminal",
                WorkspaceTab::SourceControl => "source_control",
                WorkspaceTab::PullRequest => "pull_request",
                WorkspaceTab::LinkedItems => "linked_items",
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Connection configuration: URL and token handling
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenSource {
    /// No connection attempt has resolved a token yet.
    Unresolved,
    /// Resolved and the server is expected to need no token.
    None,
    /// Read from the token file.
    File,
    /// Typed into the password field this session (memory only).
    Entered,
}

impl TokenSource {
    fn describe(self) -> &'static str {
        match self {
            TokenSource::Unresolved => "Token: not loaded yet",
            TokenSource::None => {
                "Token: none (unauthenticated server). For a protected server, \
                 set WORKBENCH_TOKEN_FILE or enter a token, then Connect."
            }
            TokenSource::File => "Token: loaded from the token file (memory only)",
            TokenSource::Entered => "Token: entered in this session (memory only)",
        }
    }
}

/// Validate and normalize a server URL to its origin. Mirrors the CLI's
/// rules in `main.rs`: no embedded credentials, HTTPS everywhere except
/// plain HTTP to a loopback host.
fn forge_link(ui: &mut egui::Ui, raw_url: &str, label: String) {
    if Url::parse(raw_url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    }) {
        ui.hyperlink_to(label, raw_url);
    } else {
        ui.label(label);
    }
}

/// One saved entry in the connection catalog (`<data-dir>/connections.json`):
/// a labeled server URL + token-file path. Token values are never stored
/// (the typed session token stays session-only, as before).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConnectionProfile {
    label: String,
    url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    token_file: String,
}

/// The desktop connection catalog (upstream `connectionCatalog`): named
/// server profiles plus the last-used label, persisted device-locally.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ConnectionCatalog {
    #[serde(default)]
    profiles: Vec<ConnectionProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<String>,
}

impl ConnectionCatalog {
    fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(data_dir.join("connections.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).expect("catalog serializes");
        std::fs::write(data_dir.join("connections.json"), text)
    }

    fn find(&self, url: &str, token_file: &str) -> Option<&ConnectionProfile> {
        self.profiles
            .iter()
            .find(|p| p.url == url && p.token_file == token_file)
    }

    fn active_profile(&self) -> Option<&ConnectionProfile> {
        let label = self.active.as_ref()?;
        self.profiles.iter().find(|p| &p.label == label)
    }

    /// Insert, or replace the label of, the profile with this
    /// (url, token_file) pair. Returns the stored label.
    fn upsert(&mut self, profile: ConnectionProfile) -> String {
        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.url == profile.url && p.token_file == profile.token_file)
        {
            existing.label.clone_from(&profile.label);
            return profile.label;
        }
        let label = profile.label.clone();
        self.profiles.push(profile);
        label
    }

    fn remove(&mut self, label: &str) {
        self.profiles.retain(|p| p.label != label);
        if self.active.as_deref() == Some(label) {
            self.active = None;
        }
    }
}

fn default_profile_label(url: &str) -> String {
    match Url::parse(url) {
        Ok(parsed) => match (parsed.host_str(), parsed.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => url.to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// Whether the thread-settings editor must be reseeded: its seed key is
/// (connection generation, thread id), so the same numeric id on a new
/// connection (server switch) reseeds while same-connection polls never
/// overwrite in-progress edits.
fn editor_needs_seed(seeded_for: Option<(u64, i64)>, generation: u64, thread_id: i64) -> bool {
    seeded_for != Some((generation, thread_id))
}

fn validate_server_url(raw: &str) -> std::result::Result<Url, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(
            "Server URL is empty. Enter e.g. http://127.0.0.1:7878 or https://your-server.example"
                .into(),
        );
    }
    let mut url =
        Url::parse(raw).map_err(|error| format!("Invalid server URL {raw:?}: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "Server URL cannot contain credentials. Use the token field or token file instead."
                .into(),
        );
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err("Server URL must contain a host.".into());
    }
    let loopback = workbench::server::local_url(&url);
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(
                "Remote server URLs must use HTTPS. Plain HTTP is only allowed for \
                 loopback hosts (localhost, 127.0.0.0/8, ::1)."
                    .into(),
            );
        }
        other => {
            return Err(format!(
                "Unsupported server URL scheme {other:?}; use http (loopback only) or https."
            ));
        }
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Trim a token and reject anything that cannot safely appear in an
/// `Authorization: Bearer …` header (whitespace, controls, non-ASCII).
fn clean_token(raw: &str) -> std::result::Result<String, String> {
    let token = raw.trim();
    if token.is_empty() {
        return Err("Access token is empty.".into());
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("Access token contains whitespace, control, or non-ASCII characters.".into());
    }
    Ok(token.to_owned())
}

fn expand_tilde(path: &str) -> PathBuf {
    let path = path.trim();
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Resolve the effective bearer token for a fresh connection. A typed
/// token wins; otherwise the token file is read. A missing file yields
/// `None` (unauthenticated loopback servers need no token).
async fn resolve_token(
    typed: &str,
    token_path: &str,
) -> std::result::Result<(Option<String>, TokenSource), String> {
    if !typed.trim().is_empty() {
        return clean_token(typed).map(|token| (Some(token), TokenSource::Entered));
    }
    if token_path.trim().is_empty() {
        return Ok((None, TokenSource::None));
    }
    let path = expand_tilde(token_path);
    match tokio::fs::read_to_string(&path).await {
        Ok(contents) => {
            if contents.trim().is_empty() {
                Ok((None, TokenSource::None))
            } else {
                clean_token(&contents).map(|token| (Some(token), TokenSource::File))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((None, TokenSource::None)),
        Err(error) => Err(format!(
            "Could not read access token file {}: {error}",
            path.display()
        )),
    }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Mirror the server's model validation so mistakes are reported locally
/// instead of as a round-trip error (the server still validates).
fn validated_model(value: &str) -> std::result::Result<Option<String>, String> {
    let Some(model) = nonempty(value) else {
        return Ok(None);
    };
    if model.len() > 256
        || model.starts_with('-')
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "Model must be 1-256 bytes with no whitespace and must not start with '-'.".into(),
        );
    }
    Ok(Some(model))
}

/// Make a user-entered project path absolute against the desktop client's
/// working directory (the server canonicalizes what it receives, so a
/// relative path must be resolved on this machine, like the CLI does).
fn absolutize(path: &str) -> std::result::Result<String, String> {
    let path = Path::new(path.trim());
    let absolute = if path.is_relative() {
        std::env::current_dir()
            .map_err(|error| format!("Could not determine the current directory: {error}"))?
            .join(path)
    } else {
        path.to_path_buf()
    };
    Ok(absolute.display().to_string())
}

// ---------------------------------------------------------------------------
// Background transport: commands in, messages out
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutationKind {
    AddProject,
    RemoveProject,
    AddThread,
    Send,
    Cancel,
    Archive,
    Restore,
    Pin,
    Delete,
    Settings,
    QueueStart,
    QueueRemove,
    Approval,
}

impl MutationKind {
    fn key(self) -> &'static str {
        match self {
            MutationKind::AddProject => "add_project",
            MutationKind::RemoveProject => "remove_project",
            MutationKind::AddThread => "add_thread",
            MutationKind::Send => "send",
            MutationKind::Cancel => "cancel",
            MutationKind::Archive | MutationKind::Restore => "archive",
            MutationKind::Pin => "pin",
            MutationKind::Delete => "delete",
            MutationKind::Settings => "settings",
            MutationKind::QueueStart => "queue_start",
            MutationKind::QueueRemove => "queue_remove",
            MutationKind::Approval => "approval",
        }
    }
}

/// One mutation request. Fields not relevant to a kind stay at their
/// defaults; [`MutationSpec::new`] keeps call sites terse.
#[derive(Clone)]
struct MutationSpec {
    kind: MutationKind,
    thread_id: Option<i64>,
    prompt: Option<String>,
    archived: bool,
    pinned: bool,
    queue_prompt_id: Option<i64>,
    approval: Option<workbench::provider::ApprovalDecision>,
    project_path: String,
    project_name: Option<String>,
    /// Project targeted by [`MutationKind::RemoveProject`].
    project_id: i64,
    thread_project: i64,
    title: String,
    provider: String,
    model: Option<String>,
    /// T3's effort column: `Some("")` clears an encoded `model#effort`
    /// suffix, `Some(level)` sets it, `None` leaves the stored model alone.
    effort: Option<String>,
    writable: bool,
    branch: Option<String>,
}

impl MutationSpec {
    fn new(kind: MutationKind) -> Self {
        Self {
            kind,
            thread_id: None,
            prompt: None,
            archived: false,
            pinned: false,
            queue_prompt_id: None,
            approval: None,
            project_path: String::new(),
            project_name: None,
            project_id: 0,
            thread_project: 0,
            title: String::new(),
            provider: String::new(),
            model: None,
            effort: None,
            writable: false,
            branch: None,
        }
    }
}

/// One write operation against a thread's workspace. Grouped kinds share a
/// single-flight pending key so related requests cannot race each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceKind {
    GitStage,
    GitUnstage,
    GitCommit,
    GitPush,
    GitSwitch,
    GitBranches,
    FileSave,
    TerminalOpen,
    TerminalInput,
    TerminalInterrupt,
    TerminalClose,
    TerminalResize,
    TerminalCommand,
    ForgeCreateReview,
    ForgeCreateIssue,
}

impl WorkspaceKind {
    fn key(self) -> &'static str {
        match self {
            WorkspaceKind::GitStage
            | WorkspaceKind::GitUnstage
            | WorkspaceKind::GitCommit
            | WorkspaceKind::GitPush
            | WorkspaceKind::GitSwitch
            | WorkspaceKind::GitBranches => "git_action",
            WorkspaceKind::FileSave => "file_save",
            WorkspaceKind::TerminalOpen
            | WorkspaceKind::TerminalInput
            | WorkspaceKind::TerminalInterrupt
            | WorkspaceKind::TerminalClose
            | WorkspaceKind::TerminalResize => "terminal_session",
            WorkspaceKind::TerminalCommand => "terminal_command",
            WorkspaceKind::ForgeCreateReview => "forge_review",
            WorkspaceKind::ForgeCreateIssue => "forge_issue",
        }
    }
}

/// Parameters for one workspace write. Fields not relevant to a kind stay
/// at their defaults; [`WorkspaceSpec::new`] keeps call sites terse.
struct WorkspaceSpec {
    kind: WorkspaceKind,
    thread_id: i64,
    /// Git stage path or commit message.
    value: String,
    /// File path for a save.
    path: String,
    file_text: String,
    file_revision: String,
    /// One line of input for the interactive terminal.
    terminal_input: String,
    /// Send the input byte for byte, without a trailing newline.
    terminal_raw: bool,
    /// Grid size for a resize, so the shell lays out for the width it has.
    terminal_rows: u16,
    terminal_columns: u16,
    /// One-off shell command.
    command: String,
    forge_title: String,
    forge_body: String,
    forge_base: Option<String>,
    forge_draft: bool,
}

impl WorkspaceSpec {
    fn new(kind: WorkspaceKind, thread_id: i64) -> Self {
        Self {
            kind,
            thread_id,
            value: String::new(),
            path: String::new(),
            file_text: String::new(),
            file_revision: String::new(),
            terminal_input: String::new(),
            terminal_raw: false,
            terminal_rows: 0,
            terminal_columns: 0,
            command: String::new(),
            forge_title: String::new(),
            forge_body: String::new(),
            forge_base: None,
            forge_draft: false,
        }
    }
}

struct SavedFile {
    path: String,
    text: String,
    revision: String,
}

struct WorkspaceOutcome {
    note: String,
    /// Command output where the server returns one (Git actions, one-off
    /// terminal commands).
    output: Option<String>,
    /// Fresh contents after a file save.
    saved_file: Option<SavedFile>,
    /// Terminal snapshot after a session operation (`None` inside means
    /// the terminal is closed).
    terminal: Option<Option<TerminalSnapshotData>>,
    /// URL of a created issue/review.
    created_url: Option<String>,
}

/// One row of `GET /api/v1/schedules` (`GlobalSchedule` in `src/panels.rs`,
/// which flattens the schedule itself into the row).
#[derive(Debug, Clone, serde::Deserialize)]
struct ScheduleRow {
    id: i64,
    thread_id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    next_at: i64,
    #[serde(default)]
    interval_seconds: Option<i64>,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    run_count: i64,
    #[serde(default)]
    last_run_at: Option<i64>,
    #[serde(default)]
    schedule_type: String,
    #[serde(default)]
    thread_title: String,
    #[serde(default)]
    project_name: String,
}

/// `GET /api/v1/schedules/{id}/runs` (`ScheduleRunRow` in `src/panels.rs`).
#[derive(Debug, Clone, serde::Deserialize)]
struct ScheduleRunRow {
    prompt_id: i64,
    /// Zero when the row predates the timestamp column: unknown, not guessed.
    #[serde(default)]
    dispatched_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleActionKind {
    Create,
    Stop,
}

impl ScheduleActionKind {
    fn key(self) -> &'static str {
        match self {
            ScheduleActionKind::Create => "schedule_create",
            ScheduleActionKind::Stop => "schedule_stop",
        }
    }
}

/// `GET /api/v1/auth/devices` (`Device` in `src/devices.rs`).
#[derive(Debug, Clone, serde::Deserialize)]
struct DeviceRow {
    id: i64,
    #[serde(default)]
    label: String,
    #[serde(default)]
    access: String,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    last_seen_at: i64,
}

/// `GET /api/v1/auth/pairings` (`Pairing` in `src/devices.rs`).
#[derive(Debug, Clone, serde::Deserialize)]
struct PairingRow {
    id: i64,
    #[serde(default)]
    label: String,
    #[serde(default)]
    access: String,
    #[serde(default)]
    expires_at: i64,
}

/// `PairingCredential`: the pairing plus the code that is shown once.
#[derive(Debug, Clone, serde::Deserialize)]
struct PairingCredentialRow {
    #[serde(default)]
    label: String,
    #[serde(default)]
    code: String,
}

struct AccessData {
    devices: Vec<DeviceRow>,
    pairings: Vec<PairingRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessActionKind {
    RevokeDevice,
    RevokePairing,
    IssuePairing,
}

impl AccessActionKind {
    fn key(self) -> &'static str {
        match self {
            AccessActionKind::RevokeDevice => "revoke_device",
            AccessActionKind::RevokePairing => "revoke_pairing",
            AccessActionKind::IssuePairing => "issue_pairing",
        }
    }
}

struct Outcome {
    note: String,
    project_id: Option<i64>,
    thread_id: Option<i64>,
}

enum Command {
    Connect {
        origin: Url,
        typed_token: String,
        token_path: String,
        archived: bool,
    },
    RefreshLists {
        origin: Url,
        token: Option<String>,
        archived: bool,
    },
    LanguageFetch {
        origin: Url,
        token: Option<String>,
    },
    /// `GET /api/v1/keybindings`: the effective bindings, defaults merged with
    /// the stored overrides.
    Keybindings {
        origin: Url,
        token: Option<String>,
    },
    /// `GET /api/v1/provider-instances`: every stored instance with the
    /// sign-in state its own CLI reports under that instance's environment.
    ProviderInstances {
        origin: Url,
        token: Option<String>,
    },
    /// `POST /api/v1/provider-instances` with `{operation, instanceId, instance}`.
    ProviderInstanceCreate {
        origin: Url,
        token: Option<String>,
        body: serde_json::Value,
    },
    /// The same route, for an account that already exists: T3's
    /// `ProviderInstanceMutation` with `operation: "remove"` or `"upsert"`.
    ProviderInstanceMutate {
        origin: Url,
        token: Option<String>,
        body: serde_json::Value,
    },
    /// `GET /api/v1/providers`: the catalogue and each provider's own sign-in
    /// line, without re-reading threads and projects.
    Providers {
        origin: Url,
        token: Option<String>,
    },
    /// `POST /api/v1/provider-auth/state`: the flow running on one instance,
    /// or idle with the account's own CLI answer.
    ProviderAuthState {
        origin: Url,
        token: Option<String>,
        instance_id: String,
    },
    /// `POST /api/v1/provider-auth/start`: begin one method's flow. T3 picks
    /// the interaction by `callbackMode`: `server` for the browser link the
    /// CLI's own listener serves, `client` for a device code.
    ProviderAuthStart {
        origin: Url,
        token: Option<String>,
        instance_id: String,
        method_id: String,
        callback_mode: String,
    },
    /// `POST /api/v1/provider-auth/respond`: the credential form's values.
    ProviderAuthRespond {
        origin: Url,
        token: Option<String>,
        body: serde_json::Value,
    },
    /// `POST /api/v1/provider-auth/cancel`: stop the flow on an instance.
    ProviderAuthCancel {
        origin: Url,
        token: Option<String>,
        instance_id: String,
        flow_id: String,
    },
    /// `GET /api/v1/diagnostics`: the server, its host and its live descendants.
    Diagnostics {
        origin: Url,
        token: Option<String>,
    },
    /// Linked issues for one thread: read them, link one, or unlink one.
    LinkedIssues {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        link: Option<(String, String, String)>,
        unlink: Option<i64>,
    },
    LanguageSave {
        origin: Url,
        token: Option<String>,
        language: String,
    },
    /// `GET /api/v1/threads/{id}` for the side pane's thread, kept apart from
    /// the selected thread's snapshot so the two can be drawn together.
    SideSnapshot {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    /// `POST /api/v1/threads/{id}/side`: T3's `/side` splits a side chat off
    /// the thread it is run in and opens it.
    OpenSide {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    Awareness {
        origin: Url,
        token: Option<String>,
    },
    AwarenessRegister {
        origin: Url,
        token: Option<String>,
        body: serde_json::Value,
    },
    Update {
        origin: Url,
        token: Option<String>,
    },
    Usage {
        origin: Url,
        token: Option<String>,
        days: i64,
    },
    Threads {
        origin: Url,
        token: Option<String>,
        archived: bool,
    },
    Snapshot {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    /// The server's event stream for one thread (`/threads/{id}/events`).
    /// Unlike every other command this one reports many times, so it is handled
    /// before the one-message match in `spawn_command`.
    Subscribe {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
        epoch: u64,
    },
    /// One directory of the thread's workspace (`GET /threads/{id}/files`),
    /// read when the composer's `@` menu is first opened.
    Files {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        /// Empty for the thread's root listing, otherwise the directory the
        /// composer's `@` token has walked into.
        path: String,
    },
    /// The skill catalogue (`GET /api/v1/skills`), read when the composer's `$`
    /// menu is first opened.
    Skills {
        origin: Url,
        token: Option<String>,
    },
    /// The MCP servers the agents' own config files name
    /// (`GET /api/v1/mcp/servers`), read when Settings > MCP is first opened.
    McpServers {
        origin: Url,
        token: Option<String>,
    },
    /// `server.reclaimDatabaseSpace`: hand the freed database pages back to
    /// the filesystem.
    ReclaimDatabaseSpace {
        origin: Url,
        token: Option<String>,
    },
    /// `server.getDatabaseStorage`: the database's own size and the space
    /// history cleanup freed but the file still holds. T3 draws its Database
    /// section from this, and only when there is something to reclaim.
    FetchDatabaseStorage {
        origin: Url,
        token: Option<String>,
    },
    /// `server.getStorageCleanupReport`: the last cleanup run the server
    /// persisted, read when Settings > Worktrees is first opened. It is a
    /// stream that sends the stored report first, so one frame is enough.
    FetchCleanupReport {
        origin: Url,
        token: Option<String>,
    },
    /// `server.runStorageCleanup`: run the server's own worktree, log and
    /// artifact cleanup now and hand back the report it wrote.
    RunStorageCleanup {
        origin: Url,
        token: Option<String>,
    },
    /// `server.refreshProviders`: re-read the installed provider CLIs and stamp
    /// the check time. T3's Maintenance page offers this as a switch for
    /// automatic checks; this server exposes the one-shot check itself.
    RefreshProviders {
        origin: Url,
        token: Option<String>,
    },
    /// One `{name, config}` change to the environment's own servers
    /// (`POST /api/v1/mcp/servers`): a config sets the server, `None` removes it.
    McpServerSave {
        origin: Url,
        token: Option<String>,
        name: String,
        config: Option<Value>,
    },
    /// The server's event stream for one thread's terminal
    /// (`/threads/{id}/terminal/events`). Also reports many times.
    SubscribeTerminal {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
        epoch: u64,
    },
    Mutate {
        origin: Url,
        token: Option<String>,
        spec: Box<MutationSpec>,
    },
    GitView {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        /// T3's `diffIgnoreWhitespace`, sent as the server's own cookie: the
        /// route reads it per request, so the setting has to travel with it.
        ignore_whitespace: bool,
    },
    FileContent {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        path: String,
        file: bool,
    },
    TerminalGet {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    ForgeList {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    Schedules {
        origin: Url,
        token: Option<String>,
    },
    Access {
        origin: Url,
        token: Option<String>,
    },
    /// `GET /api/connect/link-state`, plus the reachability probe
    /// `POST /api/connect/reachability` when asked for one.
    ConnectRead {
        origin: Url,
        token: Option<String>,
        probe: bool,
    },
    LoadComposerImage {
        origin: Url,
        token: Option<String>,
        workspace_epoch: u64,
        path: String,
        thread_id: i64,
    },
    MessageImage {
        origin: Url,
        token: Option<String>,
        workspace_epoch: u64,
        thread_id: i64,
        message: i64,
        position: i64,
    },
    /// `POST /thread/{id}/send` as multipart, shared with the web composer.
    SendFiles {
        connection_generation: u64,
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        prompt: String,
        files: Vec<ComposerFile>,
        steer: bool,
    },
    /// `GET /api/v1/settings`, and the single-pair write the Labs toggles use.
    SettingsRead {
        origin: Url,
        token: Option<String>,
    },
    SettingsWrite {
        origin: Url,
        token: Option<String>,
        key: String,
        value: serde_json::Value,
    },
    /// `POST /api/v1/threads/{id}/guest-share`: mint a guest link for a thread.
    GuestShare {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
    },
    /// `POST /api/connect/preferences`: T3's two Connect switches.
    ConnectPrefs {
        origin: Url,
        token: Option<String>,
        publish: bool,
        hold: bool,
    },
    ScheduleRuns {
        origin: Url,
        token: Option<String>,
        schedule_id: i64,
    },
    ScheduleAction {
        origin: Url,
        token: Option<String>,
        kind: ScheduleActionKind,
        thread_id: i64,
        schedule_id: i64,
        prompt: String,
        delay_seconds: i64,
        interval_seconds: i64,
    },
    AccessAction {
        origin: Url,
        token: Option<String>,
        kind: AccessActionKind,
        id: i64,
        label: String,
        access: String,
    },
    RunDiff {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        run_id: i64,
    },
    PullDiff {
        origin: Url,
        token: Option<String>,
        project_id: i64,
        repository: String,
        number: i64,
    },
    RestoreRun {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        run_id: i64,
    },
    WorkspaceMutate {
        origin: Url,
        token: Option<String>,
        spec: Box<WorkspaceSpec>,
    },
    StartLocal {
        config: LocalServerConfig,
    },
}

enum Msg {
    Connect {
        origin: Url,
        token: Option<String>,
        source: TokenSource,
        result: std::result::Result<ListsData, String>,
    },
    Lists(std::result::Result<ListsData, String>),
    LanguageFetched(std::result::Result<String, String>),
    Keybindings(std::result::Result<serde_json::Value, String>),
    ProviderInstances(std::result::Result<serde_json::Value, String>),
    ProviderInstanceCreated(std::result::Result<serde_json::Value, String>),
    ProviderInstanceMutated(std::result::Result<serde_json::Value, String>),
    Providers(std::result::Result<Vec<ProviderInfo>, String>),
    ProviderAuthState(std::result::Result<serde_json::Value, String>),
    ProviderAuthStarted(std::result::Result<serde_json::Value, String>),
    ProviderAuthResponded(std::result::Result<serde_json::Value, String>),
    ProviderAuthCancelled(std::result::Result<serde_json::Value, String>),
    Diagnostics(std::result::Result<serde_json::Value, String>),
    LinkedIssues {
        thread_id: i64,
        result: std::result::Result<serde_json::Value, String>,
    },
    LanguageSaved(std::result::Result<(), String>),
    SideOpened(std::result::Result<serde_json::Value, String>),
    SideSnapshot {
        thread_id: i64,
        result: std::result::Result<Snapshot, String>,
    },
    Awareness(std::result::Result<Vec<AwarenessDelivery>, String>),
    AwarenessRegistered(std::result::Result<serde_json::Value, String>),
    Threads(std::result::Result<Vec<Thread>, String>),
    Usage(std::result::Result<serde_json::Value, String>),
    Update(std::result::Result<serde_json::Value, String>),
    Skills(std::result::Result<Vec<SkillInfo>, String>),
    McpServers(std::result::Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String>),
    ProvidersRefreshed(std::result::Result<serde_json::Value, String>),
    StorageCleaned(std::result::Result<serde_json::Value, String>),
    DatabaseReclaimed(std::result::Result<serde_json::Value, String>),
    CleanupReportFetched(std::result::Result<serde_json::Value, String>),
    DatabaseStorageFetched(std::result::Result<serde_json::Value, String>),
    McpServerSaved(std::result::Result<serde_json::Value, String>),
    Files {
        thread_id: i64,
        path: String,
        result: std::result::Result<Vec<FileEntryData>, String>,
    },
    Snapshot {
        thread_id: i64,
        result: std::result::Result<Snapshot, String>,
    },
    /// The thread's stream ended (or never opened). The app falls back to
    /// polling and retries the stream after a pause.
    StreamClosed {
        thread_id: i64,
        reason: String,
    },
    TerminalEvent {
        thread_id: i64,
        event: TerminalEvent,
    },
    TerminalStreamClosed {
        thread_id: i64,
        reason: String,
    },
    Mutation {
        kind: MutationKind,
        thread_id: Option<i64>,
        result: std::result::Result<Outcome, String>,
    },
    GitView {
        thread_id: i64,
        result: std::result::Result<GitView, String>,
    },
    FileContent {
        thread_id: i64,
        path: String,
        result: std::result::Result<FileContentData, String>,
    },
    TerminalGet {
        thread_id: i64,
        result: std::result::Result<Option<TerminalSnapshotData>, String>,
    },
    ForgeList {
        thread_id: i64,
        result: std::result::Result<ForgeData, String>,
    },
    Schedules {
        result: std::result::Result<Vec<ScheduleRow>, String>,
    },
    Access {
        result: std::result::Result<AccessData, String>,
    },
    ConnectRead {
        result: std::result::Result<ConnectData, String>,
    },
    ConnectPrefs {
        result: std::result::Result<(), String>,
    },
    GuestShare {
        result: std::result::Result<serde_json::Value, String>,
    },
    SettingsRead {
        result: std::result::Result<serde_json::Value, String>,
    },
    ComposerImage {
        workspace_epoch: u64,
        path: String,
        result: std::result::Result<Vec<u8>, String>,
    },
    MessageImage {
        workspace_epoch: u64,
        message: i64,
        position: i64,
        result: std::result::Result<egui::ColorImage, String>,
    },
    SendFiles {
        connection_generation: u64,
        thread_id: i64,
        prompt: String,
        result: std::result::Result<(), String>,
    },
    SettingsWrite {
        result: std::result::Result<serde_json::Value, String>,
    },
    ScheduleRuns {
        schedule_id: i64,
        result: std::result::Result<Vec<ScheduleRunRow>, String>,
    },
    ScheduleAction {
        kind: ScheduleActionKind,
        result: std::result::Result<String, String>,
    },
    AccessAction {
        kind: AccessActionKind,
        result: std::result::Result<(String, Option<String>), String>,
    },
    RunDiff {
        thread_id: i64,
        run_id: i64,
        result: std::result::Result<RunDiffData, String>,
    },
    PullDiff {
        number: i64,
        result: std::result::Result<String, String>,
    },
    RestoreRun {
        thread_id: i64,
        run_id: i64,
        result: std::result::Result<String, String>,
    },
    WorkspaceMutation {
        kind: WorkspaceKind,
        thread_id: i64,
        result: std::result::Result<WorkspaceOutcome, String>,
    },
    LocalStarted {
        origin: Url,
        outcome: std::result::Result<LocalStartOutcome, String>,
    },
    LocalStopped {
        pid: u32,
        result: std::result::Result<String, String>,
    },
}

fn ws_find_defect(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(defect) = map.get("defect").and_then(Value::as_str) {
                return Some(defect.to_owned());
            }
            map.values().find_map(ws_find_defect)
        }
        Value::Array(items) => items.iter().find_map(ws_find_defect),
        _ => None,
    }
}

/// One `server.*` settings RPC over a fresh `/ws` connection (the same
/// Effect-RPC transport the mobile client uses for `server.getConfig`).
async fn ws_rpc_call(
    origin: &Url,
    token: Option<&str>,
    tag: &str,
    payload: Value,
) -> std::result::Result<Value, String> {
    let mut url = origin
        .join("/ws?orchestrationProtocol=2")
        .map_err(|error| format!("Could not resolve the settings URL: {error}"))?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| "Could not set the settings scheme.".to_string())?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| format!("Could not build the settings request: {error}"))?;
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "Access token contains invalid characters.".to_string())?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let envelope = serde_json::json!({
        "_tag": "Request", "id": 1, "tag": tag, "payload": payload, "headers": [],
    });
    let work = async {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_RESPONSE_BYTES))
            .max_frame_size(Some(MAX_RESPONSE_BYTES));
        let (mut socket, _) = connect_async_with_config(request, Some(config), false)
            .await
            .map_err(|error| format!("Could not open the {tag} connection: {error}"))?;
        socket
            .send(SocketMessage::Text(envelope.to_string().into()))
            .await
            .map_err(|error| format!("Could not send the {tag} request: {error}"))?;
        while let Some(message) = socket.next().await {
            match message.map_err(|error| format!("Could not read the {tag} reply: {error}"))? {
                SocketMessage::Text(text) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|error| format!("Invalid {tag} reply: {error}"))?;
                    if value["_tag"] == "Ping" {
                        socket
                            .send(SocketMessage::Text(r#"{"_tag":"Pong"}"#.into()))
                            .await
                            .map_err(|error| format!("Could not acknowledge the server: {error}"))?;
                        continue;
                    }
                    if value["_tag"] == "Exit" && (value["requestId"] == 1 || value["requestId"] == "1") {
                        let _ = socket.close(None).await;
                        return match value.get("exit").and_then(|exit| exit.get("_tag")).and_then(Value::as_str) {
                            Some("Success") => Ok(value["exit"]["value"].clone()),
                            _ => Err(format!(
                                "Server refused {tag}: {}",
                                ws_find_defect(&value).unwrap_or_else(|| "unknown server error".to_string())
                            )),
                        };
                    }
                }
                SocketMessage::Close(_) => break,
                _ => {}
            }
        }
        Err(format!("Server closed the {tag} connection."))
    };
    match tokio::time::timeout(Duration::from_secs(10), work).await {
        Ok(result) => result,
        Err(_) => Err(format!("The {tag} request timed out.")),
    }
}

/// The first value of a `server.*` stream RPC over a fresh `/ws` connection.
/// `server.getStorageCleanupReport` is a subscription: the stored report comes
/// as the first chunk and every later run pushes a replacement, so the desktop
/// reads that one frame and closes.
async fn ws_stream_first(
    origin: &Url,
    token: Option<&str>,
    tag: &str,
    payload: Value,
) -> std::result::Result<Value, String> {
    let mut url = origin
        .join("/ws?orchestrationProtocol=2")
        .map_err(|error| format!("Could not resolve the settings URL: {error}"))?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| "Could not set the settings scheme.".to_string())?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| format!("Could not build the settings request: {error}"))?;
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "Access token contains invalid characters.".to_string())?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let envelope = serde_json::json!({
        "_tag": "Request", "id": 1, "tag": tag, "payload": payload, "headers": [],
    });
    let work = async {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_RESPONSE_BYTES))
            .max_frame_size(Some(MAX_RESPONSE_BYTES));
        let (mut socket, _) = connect_async_with_config(request, Some(config), false)
            .await
            .map_err(|error| format!("Could not open the {tag} connection: {error}"))?;
        socket
            .send(SocketMessage::Text(envelope.to_string().into()))
            .await
            .map_err(|error| format!("Could not send the {tag} request: {error}"))?;
        while let Some(message) = socket.next().await {
            match message.map_err(|error| format!("Could not read the {tag} reply: {error}"))? {
                SocketMessage::Text(text) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|error| format!("Invalid {tag} reply: {error}"))?;
                    if value["_tag"] == "Ping" {
                        socket
                            .send(SocketMessage::Text(r#"{"_tag":"Pong"}"#.into()))
                            .await
                            .map_err(|error| format!("Could not acknowledge the server: {error}"))?;
                        continue;
                    }
                    if value["_tag"] == "Chunk" {
                        let _ = socket.close(None).await;
                        return Ok(value["values"]
                            .as_array()
                            .and_then(|values| values.first())
                            .cloned()
                            .unwrap_or(Value::Null));
                    }
                    if value["_tag"] == "Exit" && (value["requestId"] == 1 || value["requestId"] == "1") {
                        let _ = socket.close(None).await;
                        return match value.get("exit").and_then(|exit| exit.get("_tag")).and_then(Value::as_str) {
                            Some("Success") => Ok(value["exit"]["value"].clone()),
                            _ => Err(format!(
                                "Server refused {tag}: {}",
                                ws_find_defect(&value).unwrap_or_else(|| "unknown server error".to_string())
                            )),
                        };
                    }
                }
                SocketMessage::Close(_) => break,
                _ => {}
            }
        }
        Err(format!("Server closed the {tag} connection."))
    };
    match tokio::time::timeout(Duration::from_secs(10), work).await {
        Ok(result) => result,
        Err(_) => Err(format!("The {tag} request timed out.")),
    }
}

/// Follow the server's thread event stream (`GET /api/v1/threads/{id}/events`)
/// and report every snapshot it sends. The server sends one snapshot on
/// subscribe and one per change to that thread, so a run's messages arrive as
/// they are written instead of on the next poll. When the stream ends - a
/// dropped connection, a restarted server, an expired session - the app is told
/// and falls back to polling until it retries.
async fn stream_thread_events(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    epoch: u64,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) {
    // The client's default 30 second timeout applies to the whole response
    // body, which for a stream means the connection is cut half a minute in -
    // observed as `operation timed out` on the first run of this reader. A
    // per-request timeout replaces it; the server's keep-alives are what
    // actually detect a dead connection.
    let reason = match send_request_multi(
        client,
        Method::GET,
        origin,
        token,
        format!("/threads/{thread_id}/events"),
        Vec::new(),
        None,
        Some(STREAM_REQUEST_TIMEOUT),
    )
    .await
    {
        Ok(response) => match follow_event_stream(response, thread_id, &generation, epoch, tx, ctx)
            .await
        {
            Ok(()) => "the stream ended".to_owned(),
            Err(error) => format!("{error:#}"),
        },
        Err(error) => format!("{error:#}"),
    };
    let _ = tx.send(Msg::StreamClosed { thread_id, reason });
    ctx.request_repaint();
}

/// Read an SSE body a chunk at a time and hand every `snapshot` event to the
/// app. A chunk is not a frame, so the text is buffered and cut on the blank
/// line that ends an event; keep-alive comments carry no `data:` line and fall
/// through. The generation counter lets a stream for a thread the user has left
/// stop instead of running for the life of the app.
async fn follow_event_stream(
    mut response: reqwest::Response,
    thread_id: i64,
    generation: &std::sync::atomic::AtomicU64,
    epoch: u64,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> Result<()> {
    let mut buffer = String::new();
    while let Some(chunk) = response.chunk().await? {
        if generation.load(std::sync::atomic::Ordering::Relaxed) != epoch {
            return Ok(());
        }
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buffer.find("\n\n") {
            let block = buffer[..end].to_owned();
            buffer.drain(..end + 2);
            for line in block.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let snapshot: Snapshot = serde_json::from_str(data)?;
                if std::env::var_os("WB_STREAM_DEBUG").is_some() {
                    eprintln!(
                        "stream: snapshot thread={thread_id} messages={} status={}",
                        snapshot.messages.len(),
                        snapshot.thread.status
                    );
                }
                let _ = tx.send(Msg::Snapshot {
                    thread_id,
                    result: Ok(snapshot),
                });
                ctx.request_repaint();
            }
        }
    }
    Ok(())
}

/// Follow the server's terminal stream (`GET /api/v1/threads/{id}/terminal/
/// events`): a snapshot on connect, then a chunk of raw output per write, with
/// `cleared` and `reset` asking for a resync. The same per-request timeout as
/// the transcript stream, for the same reason - the client's 30 second default
/// would cut a healthy stream in half.
async fn stream_terminal_events(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    epoch: u64,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) {
    let reason = match send_request_multi(
        client,
        Method::GET,
        origin,
        token,
        format!("/threads/{thread_id}/terminal/events"),
        Vec::new(),
        None,
        Some(STREAM_REQUEST_TIMEOUT),
    )
    .await
    {
        Ok(response) => {
            match follow_terminal_stream(response, thread_id, &generation, epoch, tx, ctx).await {
                Ok(()) => "the stream ended".to_owned(),
                Err(error) => format!("{error:#}"),
            }
        }
        Err(error) => format!("{error:#}"),
    };
    let _ = tx.send(Msg::TerminalStreamClosed { thread_id, reason });
    ctx.request_repaint();
}

async fn follow_terminal_stream(
    mut response: reqwest::Response,
    thread_id: i64,
    generation: &std::sync::atomic::AtomicU64,
    epoch: u64,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> Result<()> {
    let mut buffer = String::new();
    while let Some(chunk) = response.chunk().await? {
        if generation.load(std::sync::atomic::Ordering::Relaxed) != epoch {
            return Ok(());
        }
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buffer.find("\n\n") {
            let block = buffer[..end].to_owned();
            buffer.drain(..end + 2);
            let mut name = String::new();
            let mut data = String::new();
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("event:") {
                    name = value.trim().to_owned();
                } else if let Some(value) = line.strip_prefix("data:") {
                    data.push_str(value.trim());
                }
            }
            if data.is_empty() {
                continue;
            }
            let event = match name.as_str() {
                "snapshot" => {
                    serde_json::from_str::<TerminalSnapshotData>(&data).map(TerminalEvent::Snapshot)?
                }
                "output" => serde_json::from_str::<Vec<u8>>(&data).map(TerminalEvent::Output)?,
                "cleared" | "reset" => TerminalEvent::Resync,
                _ => continue,
            };
            if std::env::var_os("WB_STREAM_DEBUG").is_some() {
                eprintln!("stream: terminal thread={thread_id} event={name}");
            }
            let _ = tx.send(Msg::TerminalEvent { thread_id, event });
            ctx.request_repaint();
        }
    }
    Ok(())
}

/// Run one command on the background runtime and report back. The egui
/// context is woken so the result is applied on the very next frame.
fn spawn_command(
    handle: &tokio::runtime::Handle,
    client: Client,
    tx: Sender<Msg>,
    ctx: egui::Context,
    command: Command,
) {
    handle.spawn(async move {
        if let Command::SubscribeTerminal {
            origin,
            token,
            thread_id,
            generation,
            epoch,
        } = &command
        {
            stream_terminal_events(
                &client,
                origin,
                token.as_deref(),
                *thread_id,
                generation.clone(),
                *epoch,
                &tx,
                &ctx,
            )
            .await;
            return;
        }
        if let Command::Subscribe {
            origin,
            token,
            thread_id,
            generation,
            epoch,
        } = &command
        {
            stream_thread_events(
                &client,
                origin,
                token.as_deref(),
                *thread_id,
                generation.clone(),
                *epoch,
                &tx,
                &ctx,
            )
            .await;
            return;
        }
        let msg = match command {
            Command::Files {
                origin,
                token,
                thread_id,
                path,
            } => {
                let result =
                    get_file_entries(&client, &origin, token.as_deref(), thread_id, &path).await;
                Msg::Files {
                    thread_id,
                    path,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::Skills { origin, token } => {
                let result = get_skills(&client, &origin, token.as_deref()).await;
                Msg::Skills(result.map_err(|error| format!("{error:#}")))
            }
            Command::ReclaimDatabaseSpace { origin, token } => {
                let result = ws_rpc_call(
                    &origin,
                    token.as_deref(),
                    "server.reclaimDatabaseSpace",
                    serde_json::json!({}),
                )
                .await;
                Msg::DatabaseReclaimed(result.map_err(|error| format!("{error:#}")))
            }
            Command::FetchDatabaseStorage { origin, token } => {
                let result = ws_stream_first(
                    &origin,
                    token.as_deref(),
                    "server.getDatabaseStorage",
                    serde_json::json!({}),
                )
                .await;
                Msg::DatabaseStorageFetched(result.map_err(|error| format!("{error:#}")))
            }
            Command::FetchCleanupReport { origin, token } => {
                let result = ws_stream_first(
                    &origin,
                    token.as_deref(),
                    "server.getStorageCleanupReport",
                    serde_json::json!({}),
                )
                .await;
                Msg::CleanupReportFetched(result.map_err(|error| format!("{error:#}")))
            }
            Command::RunStorageCleanup { origin, token } => {
                let result = ws_rpc_call(
                    &origin,
                    token.as_deref(),
                    "server.runStorageCleanup",
                    serde_json::json!({}),
                )
                .await;
                Msg::StorageCleaned(result.map_err(|error| format!("{error:#}")))
            }
            Command::RefreshProviders { origin, token } => {
                let result = ws_rpc_call(
                    &origin,
                    token.as_deref(),
                    "server.refreshProviders",
                    serde_json::json!({}),
                )
                .await;
                Msg::ProvidersRefreshed(result.map_err(|error| format!("{error:#}")))
            }
            Command::McpServers { origin, token } => {
                let result = get_mcp_servers(&client, &origin, token.as_deref()).await;
                Msg::McpServers(result.map_err(|error| format!("{error:#}")))
            }
            Command::McpServerSave {
                origin,
                token,
                name,
                config,
            } => {
                let result =
                    save_mcp_server(&client, &origin, token.as_deref(), &name, config).await;
                Msg::McpServerSaved(result.map_err(|error| format!("{error:#}")))
            }
            Command::Subscribe { .. } => unreachable!("the thread stream reports on its own"),
            Command::SubscribeTerminal { .. } => unreachable!("the terminal stream reports on its own"),
            Command::Connect {
                origin,
                typed_token,
                token_path,
                archived,
            } => {
                let (token, source, result) = match resolve_token(&typed_token, &token_path).await {
                    Ok((token, source)) => {
                        let result = get_lists(&client, &origin, token.as_deref(), archived).await;
                        (token, source, result)
                    }
                    Err(error) => (None, TokenSource::None, Err(anyhow::anyhow!(error))),
                };
                Msg::Connect {
                    origin,
                    token,
                    source,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::LanguageFetch { origin, token } => {
                let result = ws_rpc_call(&origin, token.as_deref(), "server.getSettings", serde_json::json!({}))
                    .await
                    .and_then(|value| {
                        value
                            .get("language")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .ok_or_else(|| "server settings had no language".to_string())
                    });
                Msg::LanguageFetched(result)
            }
            Command::Keybindings { origin, token } => {
                let result = get_keybindings(&client, &origin, token.as_deref()).await;
                Msg::Keybindings(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderInstances { origin, token } => {
                let result =
                    get_json(&client, &origin, token.as_deref(), "/provider-instances").await;
                Msg::ProviderInstances(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderInstanceCreate {
                origin,
                token,
                body,
            } => {
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-instances",
                    body,
                )
                .await;
                Msg::ProviderInstanceCreated(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderInstanceMutate {
                origin,
                token,
                body,
            } => {
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-instances",
                    body,
                )
                .await;
                Msg::ProviderInstanceMutated(result.map_err(|error| format!("{error:#}")))
            }
            Command::Providers { origin, token } => {
                let result = get_json(&client, &origin, token.as_deref(), "/providers")
                    .await
                    .and_then(|value| {
                        serde_json::from_value::<Vec<ProviderInfo>>(value)
                            .map_err(|error| anyhow::anyhow!("providers: {error}"))
                    });
                Msg::Providers(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderAuthState {
                origin,
                token,
                instance_id,
            } => {
                let body = serde_json::json!({ "instanceId": instance_id });
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-auth/state",
                    body,
                )
                .await;
                Msg::ProviderAuthState(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderAuthStart {
                origin,
                token,
                instance_id,
                method_id,
                callback_mode,
            } => {
                let body = serde_json::json!({
                    "instanceId": instance_id,
                    "methodId": method_id,
                    "callbackMode": callback_mode,
                });
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-auth/start",
                    body,
                )
                .await;
                Msg::ProviderAuthStarted(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderAuthRespond {
                origin,
                token,
                body,
            } => {
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-auth/respond",
                    body,
                )
                .await;
                Msg::ProviderAuthResponded(result.map_err(|error| format!("{error:#}")))
            }
            Command::ProviderAuthCancel {
                origin,
                token,
                instance_id,
                flow_id,
            } => {
                let body = serde_json::json!({
                    "instanceId": instance_id,
                    "flowId": flow_id,
                });
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/provider-auth/cancel",
                    body,
                )
                .await;
                Msg::ProviderAuthCancelled(result.map_err(|error| format!("{error:#}")))
            }
            Command::Diagnostics { origin, token } => {
                let result = get_diagnostics(&client, &origin, token.as_deref()).await;
                Msg::Diagnostics(result.map_err(|error| format!("{error:#}")))
            }
            Command::LinkedIssues {
                origin,
                token,
                thread_id,
                link,
                unlink,
            } => {
                let route = format!("/threads/{thread_id}/linked-issues");
                let result = if let Some((scope, key, title)) = link {
                    post_json(
                        &client,
                        &origin,
                        token.as_deref(),
                        &route,
                        serde_json::json!({
                            "tracker": "github",
                            "host": "github.com",
                            "scope": scope,
                            "key": key,
                            "title": title,
                        }),
                    )
                    .await
                } else if let Some(link_id) = unlink {
                    post_json(
                        &client,
                        &origin,
                        token.as_deref(),
                        &format!("{route}/unlink"),
                        serde_json::json!({ "linkId": link_id }),
                    )
                    .await
                } else {
                    get_json(&client, &origin, token.as_deref(), &route).await
                };
                Msg::LinkedIssues {
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::LanguageSave {
                origin,
                token,
                language,
            } => {
                let result = ws_rpc_call(
                    &origin,
                    token.as_deref(),
                    "server.updateSettings",
                    serde_json::json!({ "patch": { "language": language } }),
                )
                .await
                .map(|_| ());
                Msg::LanguageSaved(result)
            }
            Command::SideSnapshot {
                origin,
                token,
                thread_id,
            } => {
                let result = get_snapshot(&client, &origin, token.as_deref(), thread_id)
                    .await
                    .map_err(|error| format!("{error:#}"));
                Msg::SideSnapshot { thread_id, result }
            }
            Command::OpenSide {
                origin,
                token,
                thread_id,
            } => {
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    &format!("/threads/{thread_id}/side"),
                    serde_json::json!({}),
                )
                .await
                .map_err(|error| format!("{error:#}"));
                Msg::SideOpened(result)
            }
            Command::AwarenessRegister {
                origin,
                token,
                body,
            } => {
                let result = post_json(
                    &client,
                    &origin,
                    token.as_deref(),
                    "/agent-awareness/devices",
                    body,
                )
                .await;
                Msg::AwarenessRegistered(result.map_err(|error| format!("{error:#}")))
            }
            Command::Awareness { origin, token } => {
                let result = get_awareness_deliveries(&client, &origin, token.as_deref()).await;
                Msg::Awareness(result.map_err(|error| format!("{error:#}")))
            }
            Command::RefreshLists {
                origin,
                token,
                archived,
            } => {
                let result = get_lists(&client, &origin, token.as_deref(), archived).await;
                Msg::Lists(result.map_err(|error| format!("{error:#}")))
            }
            Command::Threads {
                origin,
                token,
                archived,
            } => {
                let result = get_threads(&client, &origin, token.as_deref(), archived).await;
                Msg::Threads(result.map_err(|error| format!("{error:#}")))
            }
            Command::Update { origin, token } => {
                let result = get_update(&client, &origin, token.as_deref()).await;
                Msg::Update(result.map_err(|error| format!("{error:#}")))
            }
            Command::Usage {
                origin,
                token,
                days,
            } => {
                let result = get_usage(&client, &origin, token.as_deref(), days).await;
                Msg::Usage(result.map_err(|error| format!("{error:#}")))
            }
            Command::Snapshot {
                origin,
                token,
                thread_id,
            } => {
                let result = get_snapshot(&client, &origin, token.as_deref(), thread_id).await;
                Msg::Snapshot {
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::Mutate {
                origin,
                token,
                spec,
            } => {
                let kind = spec.kind;
                let thread_id = spec.thread_id;
                let probe = std::env::var_os("GRAVEL_MUTATE_PROBE").is_some();
                if probe {
                    mutate_probe(format!(
                        "mutate {} thread={thread_id:?} start",
                        kind.key()
                    ));
                }
                let outcome = std::panic::AssertUnwindSafe(execute_mutation(
                    &client,
                    &origin,
                    token.as_deref(),
                    *spec,
                ))
                .catch_unwind()
                .await;
                let result = match outcome {
                    Ok(Ok(outcome)) => Ok(outcome),
                    Ok(Err(error)) => Err(format!("{error:#}")),
                    Err(panic) => {
                        let detail = panic
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_owned())
                            .or_else(|| panic.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panic".to_owned());
                        Err(format!("the {} task panicked: {detail}", kind.key()))
                    }
                };
                if probe {
                    mutate_probe(match &result {
                        Ok(outcome) => format!(
                            "mutate {} thread={thread_id:?} ok: {}",
                            kind.key(),
                            outcome.note
                        ),
                        Err(error) => {
                            format!("mutate {} thread={thread_id:?} err: {error}", kind.key())
                        }
                    });
                }
                Msg::Mutation {
                    kind,
                    thread_id,
                    result,
                }
            }
            Command::GitView {
                origin,
                token,
                thread_id,
                ignore_whitespace,
            } => {
                let result = get_git_view(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    ignore_whitespace,
                )
                .await;
                Msg::GitView {
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::FileContent {
                origin,
                token,
                thread_id,
                path,
                file,
            } => {
                // A manual "open path" asks for a directory first; if that
                // listing fails, fall back to reading it as a file so a
                // single field can open either. Directory clicks keep the
                // original listing error when neither works.
                let result = if file {
                    get_file_content(&client, &origin, token.as_deref(), thread_id, &path, true)
                        .await
                } else {
                    match get_file_content(
                        &client,
                        &origin,
                        token.as_deref(),
                        thread_id,
                        &path,
                        false,
                    )
                    .await
                    {
                        Ok(content) => Ok(content),
                        Err(directory_error) => {
                            match get_file_content(
                                &client,
                                &origin,
                                token.as_deref(),
                                thread_id,
                                &path,
                                true,
                            )
                            .await
                            {
                                Ok(loaded @ FileContentData::File { .. }) => Ok(loaded),
                                _ => Err(directory_error),
                            }
                        }
                    }
                };
                Msg::FileContent {
                    thread_id,
                    path,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::TerminalGet {
                origin,
                token,
                thread_id,
            } => {
                let result =
                    get_terminal_session(&client, &origin, token.as_deref(), thread_id).await;
                Msg::TerminalGet {
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::ForgeList {
                origin,
                token,
                thread_id,
            } => {
                let result = get_forge_data(&client, &origin, token.as_deref(), thread_id).await;
                Msg::ForgeList {
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::Schedules { origin, token } => {
                let result = get_schedules(&client, &origin, token.as_deref()).await;
                Msg::Schedules {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::ScheduleRuns {
                origin,
                token,
                schedule_id,
            } => {
                let result =
                    get_schedule_runs(&client, &origin, token.as_deref(), schedule_id).await;
                Msg::ScheduleRuns {
                    schedule_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::ScheduleAction {
                origin,
                token,
                kind,
                thread_id,
                schedule_id,
                prompt,
                delay_seconds,
                interval_seconds,
            } => {
                let result = run_schedule_action(
                    &client,
                    &origin,
                    token.as_deref(),
                    kind,
                    thread_id,
                    schedule_id,
                    &prompt,
                    delay_seconds,
                    interval_seconds,
                )
                .await;
                Msg::ScheduleAction {
                    kind,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::Access { origin, token } => {
                let result = get_access_data(&client, &origin, token.as_deref()).await;
                Msg::Access {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::ConnectRead {
                origin,
                token,
                probe,
            } => {
                let result = read_connect(&client, &origin, token.as_deref(), probe).await;
                Msg::ConnectRead {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::LoadComposerImage { origin, token, workspace_epoch, path, thread_id } => {
                let result = fetch_image_bytes(&client, &origin, token.as_deref(),
                    format!("/threads/{thread_id}/file"), Some(("path", path.clone()))).await;
                Msg::ComposerImage { workspace_epoch, path, result: result.map_err(|error| format!("{error:#}")) }
            }
            Command::MessageImage { origin, token, workspace_epoch, thread_id, message, position } => {
                let result = async {
                    let bytes = fetch_image_bytes(&client, &origin, token.as_deref(),
                        format!("/threads/{thread_id}/messages/{message}/images/{position}"), None).await?;
                    tokio::task::spawn_blocking(move || image_thumb(&bytes)).await?
                }.await;
                Msg::MessageImage { workspace_epoch, message, position, result: result.map_err(|error| format!("{error:#}")) }
            }
            Command::SendFiles {
                connection_generation,
                origin,
                token,
                thread_id,
                prompt,
                files,
                steer,
            } => {
                let result = send_prompt_with_files(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &prompt,
                    &files,
                    steer,
                )
                .await;
                Msg::SendFiles {
                    connection_generation,
                    thread_id,
                    prompt,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::SettingsRead { origin, token } => {
                let result = read_server_settings(&client, &origin, token.as_deref()).await;
                Msg::SettingsRead {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::SettingsWrite {
                origin,
                token,
                key,
                value,
            } => {
                let result =
                    write_server_setting(&client, &origin, token.as_deref(), &key, value).await;
                Msg::SettingsWrite {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::GuestShare {
                origin,
                token,
                thread_id,
            } => {
                let result = create_guest_share_link(&client, &origin, token.as_deref(), thread_id).await;
                Msg::GuestShare {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::ConnectPrefs {
                origin,
                token,
                publish,
                hold,
            } => {
                let result = write_connect_prefs(&client, &origin, token.as_deref(), publish, hold).await;
                Msg::ConnectPrefs {
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::AccessAction {
                origin,
                token,
                kind,
                id,
                label,
                access,
            } => {
                let result = run_access_action(
                    &client,
                    &origin,
                    token.as_deref(),
                    kind,
                    id,
                    &label,
                    &access,
                )
                .await;
                Msg::AccessAction {
                    kind,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::RunDiff {
                origin,
                token,
                thread_id,
                run_id,
            } => {
                let result = match send_request(
                    &client,
                    Method::GET,
                    &origin,
                    token.as_deref(),
                    format!("/threads/{thread_id}/runs/{run_id}/diff"),
                    None,
                    None,
                )
                .await
                {
                    Ok(response) => body_json::<RunDiffData>(response)
                        .await
                        .map_err(|error| format!("{error:#}")),
                    Err(error) => Err(format!("{error:#}")),
                };
                Msg::RunDiff {
                    thread_id,
                    run_id,
                    result,
                }
            }
            Command::PullDiff {
                origin,
                token,
                project_id,
                repository,
                number,
            } => {
                let body = serde_json::json!({
                    "projectId": project_id,
                    "repository": repository,
                    "number": number,
                });
                let result = match send_upstream_request(
                    &client,
                    Method::POST,
                    &origin,
                    token.as_deref(),
                    "/api/pull-requests/diff",
                    Some(body),
                )
                .await
                {
                    Ok(response) => body_json::<serde_json::Value>(response)
                        .await
                        .map_err(|error| format!("{error:#}"))
                        .and_then(|value| {
                            value
                                .get("patch")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                                .ok_or_else(|| "the diff response had no patch".to_string())
                        }),
                    Err(error) => Err(format!("{error:#}")),
                };
                Msg::PullDiff { number, result }
            }
            Command::RestoreRun {
                origin,
                token,
                thread_id,
                run_id,
            } => {
                let result = match send_request(
                    &client,
                    Method::POST,
                    &origin,
                    token.as_deref(),
                    format!("/threads/{thread_id}/runs/{run_id}/restore"),
                    None,
                    Some(serde_json::json!({})),
                )
                .await
                {
                    Ok(response) => body_ok(response)
                        .await
                        .map(|_| format!("Restored workspace to before run #{run_id}."))
                        .map_err(|error| format!("{error:#}")),
                    Err(error) => Err(format!("{error:#}")),
                };
                Msg::RestoreRun {
                    thread_id,
                    run_id,
                    result,
                }
            }
            Command::WorkspaceMutate {
                origin,
                token,
                spec,
            } => {
                let kind = spec.kind;
                let thread_id = spec.thread_id;
                let result =
                    execute_workspace_mutation(&client, &origin, token.as_deref(), *spec).await;
                Msg::WorkspaceMutation {
                    kind,
                    thread_id,
                    result: result.map_err(|error| format!("{error:#}")),
                }
            }
            Command::StartLocal { config } => {
                // Spawning and the readiness wait block; keep them off the
                // async workers. The owned child comes back through the
                // message so the UI thread holds the only other handle.
                let origin = config.origin().clone();
                let joined = tokio::task::spawn_blocking(move || {
                    ManagedLocalServer::start_with_timeout(&config, Duration::from_secs(20))
                })
                .await;
                let outcome = match joined {
                    Ok(result) => result,
                    Err(error) => Err(format!("Local server start task failed: {error}")),
                };
                Msg::LocalStarted { origin, outcome }
            }
        };
        let _ = tx.send(msg);
        ctx.request_repaint();
    });
}

/// The name a server keybinding uses for an egui key (`b`, `f6`, `[`). Only the
/// keys the server's table actually uses are spelled out; anything else is `""`
/// and simply never matches.
fn shortcut_key_name(key: egui::Key) -> &'static str {
    match key {
        egui::Key::A => "a", egui::Key::B => "b", egui::Key::C => "c",
        egui::Key::D => "d", egui::Key::E => "e", egui::Key::F => "f",
        egui::Key::G => "g", egui::Key::H => "h", egui::Key::I => "i",
        egui::Key::J => "j", egui::Key::K => "k", egui::Key::L => "l",
        egui::Key::M => "m", egui::Key::N => "n", egui::Key::O => "o",
        egui::Key::P => "p", egui::Key::Q => "q", egui::Key::R => "r",
        egui::Key::S => "s", egui::Key::T => "t", egui::Key::U => "u",
        egui::Key::V => "v", egui::Key::W => "w", egui::Key::X => "x",
        egui::Key::Y => "y", egui::Key::Z => "z",
        egui::Key::Num0 => "0", egui::Key::Num1 => "1", egui::Key::Num2 => "2",
        egui::Key::Num3 => "3", egui::Key::Num4 => "4", egui::Key::Num5 => "5",
        egui::Key::Num6 => "6", egui::Key::Num7 => "7", egui::Key::Num8 => "8",
        egui::Key::Num9 => "9",
        egui::Key::F1 => "f1", egui::Key::F2 => "f2", egui::Key::F3 => "f3",
        egui::Key::F4 => "f4", egui::Key::F5 => "f5", egui::Key::F6 => "f6",
        egui::Key::F7 => "f7", egui::Key::F8 => "f8", egui::Key::F9 => "f9",
        egui::Key::F10 => "f10", egui::Key::F11 => "f11", egui::Key::F12 => "f12",
        egui::Key::OpenBracket => "[",
        egui::Key::CloseBracket => "]",
        egui::Key::Comma => ",",
        egui::Key::Period => ".",
        egui::Key::Slash => "/",
        egui::Key::Backslash => "\\",
        egui::Key::Escape => "escape",
        egui::Key::Enter => "enter",
        egui::Key::Tab => "tab",
        egui::Key::Space => " ",
        _ => "",
    }
}

/// The `@` or `$` token being typed at the end of the composer: where it starts
/// and what has been typed after the marker. None when the caret is not in such
/// a token, which is what keeps the menus closed while ordinary text is typed.
fn mention_token(text: &str, marker: char) -> Option<(usize, String)> {
    let start = text.rfind(marker)?;
    let after = &text[start + 1..];
    if after.contains(char::is_whitespace) {
        return None;
    }
    if start > 0 {
        let before = text[..start].chars().next_back()?;
        if !before.is_whitespace() {
            return None;
        }
    }
    Some((start, after.to_owned()))
}

fn api_url(origin: &Url, route: &str) -> Url {
    let mut url = origin.clone();
    url.set_path(&format!("/api/v1{route}"));
    url.set_query(None);
    url.set_fragment(None);
    url
}

async fn send_request(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    route: String,
    query: Option<(&str, String)>,
    body: Option<serde_json::Value>,
) -> Result<reqwest::Response> {
    send_request_multi(
        client,
        method,
        origin,
        token,
        route,
        query.map_or_else(Vec::new, |(name, value)| vec![(name.to_owned(), value)]),
        body,
        None,
    )
    .await
}

/// Like [`send_request`] but with several query pairs and an optional
/// per-request timeout. Long-running workspace operations (a push, a
/// one-off terminal command, forge calls) need more than the client's
/// default 30 seconds because the server allows them up to 60-120 seconds.
#[allow(clippy::too_many_arguments)]
async fn send_request_multi(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    route: String,
    query: Vec<(String, String)>,
    body: Option<serde_json::Value>,
    timeout: Option<Duration>,
) -> Result<reqwest::Response> {
    let mut request = client.request(method, api_url(origin, &route));
    for (name, value) in &query {
        request = request.query(&[(name.as_str(), value.as_str())]);
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    request
        .send()
        .await
        .with_context(|| format!("Could not reach the Gravel server at {origin}"))
}

/// Like `send_request`, but for the upstream routes that live outside the
/// `/api/v1` surface this client otherwise speaks, such as
/// `/api/pull-requests/diff`. The path is used exactly as given, so the
/// client calls the route upstream actually serves rather than a second
/// alias of it registered here.
async fn send_upstream_request(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<reqwest::Response> {
    let mut url = origin.clone();
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    let mut request = client.request(method, url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    request
        .send()
        .await
        .with_context(|| format!("Could not reach the Gravel server at {origin}"))
}

/// Human-readable detail for a non-success response: the server's JSON
/// `{"error": …}` when present, else a bounded excerpt, plus a hint for
/// the status codes that mean "fix your connection settings".
fn server_error_detail(status: reqwest::StatusCode, body: &[u8]) -> String {
    let from_json = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    let detail = from_json.unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body);
        let excerpt: String = text.trim().chars().take(300).collect();
        if excerpt.is_empty() {
            "empty response body".to_owned()
        } else {
            excerpt
        }
    });
    let mut message = format!("Server returned {status}: {detail}");
    match status.as_u16() {
        401 => {
            message.push_str(" — check the access token (token file or token field), then Connect")
        }
        421 => message.push_str(" — the server expects a different host for its public origin"),
        403 => message.push_str(" — the server rejected the request origin"),
        _ => {}
    }
    message
}

/// Read a response body with a size cap, turning non-success statuses
/// into errors that carry the server's message.
async fn read_body(response: reqwest::Response) -> Result<(reqwest::StatusCode, Vec<u8>)> {
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .context("Could not read the server response")?;
    ensure!(
        bytes.len() <= MAX_RESPONSE_BYTES,
        "Server response is too large ({} bytes; limit is {MAX_RESPONSE_BYTES})",
        bytes.len()
    );
    Ok((status, bytes.to_vec()))
}

async fn body_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let (status, bytes) = read_body(response).await?;
    if !status.is_success() {
        bail!("{}", server_error_detail(status, &bytes));
    }
    serde_json::from_slice(&bytes)
        .with_context(|| format!("Server returned {status} with a body that is not valid JSON"))
}

async fn body_ok(response: reqwest::Response) -> Result<()> {
    let (status, bytes) = read_body(response).await?;
    if !status.is_success() {
        bail!("{}", server_error_detail(status, &bytes));
    }
    Ok(())
}

async fn get_lists(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    archived: bool,
) -> Result<ListsData> {
    let providers = async {
        body_json::<Vec<ProviderInfo>>(
            send_request(
                client,
                Method::GET,
                origin,
                token,
                "/providers".into(),
                None,
                None,
            )
            .await?,
        )
        .await
    };
    let projects = async {
        body_json::<Vec<Project>>(
            send_request(
                client,
                Method::GET,
                origin,
                token,
                "/projects".into(),
                None,
                None,
            )
            .await?,
        )
        .await
    };
    let threads = get_threads(client, origin, token, archived);
    let settled = async {
        body_json::<SettledState>(
            send_request(
                client,
                Method::GET,
                origin,
                token,
                "/sidebar/settled".into(),
                None,
                None,
            )
            .await?,
        )
        .await
    };
    let environment = async {
        body_json::<EnvironmentInfo>(
            send_request(
                client,
                Method::GET,
                origin,
                token,
                "/environment".into(),
                None,
                None,
            )
            .await?,
        )
        .await
    };
    let (providers, projects, threads, environment, settled) =
        tokio::join!(providers, projects, threads, environment, settled);
    Ok(ListsData {
        environment: environment.unwrap_or_default(),
        providers: providers?,
        projects: projects?,
        threads: threads?,
        settled: settled.unwrap_or_default().settled,
    })
}

async fn get_update(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/update".into(),
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn get_usage(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    days: i64,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/usage/summary".into(),
            Some(("days", days.to_string())),
            None,
        )
        .await?,
    )
    .await
}

async fn post_json(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    route: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value> {
    body_json(
        send_request(client, Method::POST, origin, token, route.to_string(), None, Some(body))
            .await?,
    )
    .await
}

/// The sign-in dialog's own state (T3's `ProviderAuthDialog`): which instance
/// it follows, the methods the server listed, and the phase the server last
/// reported. Nothing here decides the phase - the server does.
#[derive(Clone)]
struct SignInDialog {
    instance_id: String,
    /// What the row called this account, for the title.
    label: String,
    phase: String,
    flow_id: Option<String>,
    authorization_url: Option<String>,
    #[allow(dead_code)]
    expires_at: Option<String>,
    message: Option<String>,
    methods: Vec<Value>,
    interaction: Option<Value>,
    /// The key field, cleared as soon as it is sent.
    credential_value: String,
    error: Option<String>,
}

/// One environment variable or header row in the server form: the lib's own
/// draft, so the form and the server agree on what a redacted row means.
type McpVarDraft = workbench::mcp_config::VariableDraft;

/// The Add/Edit MCP server form (T3's `McpServerDialog`): a name, a transport,
/// the command or URL, and its variables. Nothing is saved until the server
/// accepts it; the row that appears comes from the server's own answer.
#[derive(Clone)]
struct McpForm {
    /// The name being edited; a rename stores the new name, then removes this one.
    editing: Option<String>,
    name: String,
    kind: String,
    command: String,
    /// One argument per line, so an argument can hold a space (T3's rule).
    args: String,
    url: String,
    variables: Vec<McpVarDraft>,
    /// The server's switch, carried over when editing.
    enabled: bool,
    error: Option<String>,
}

fn mcp_variable_drafts(transport: &Value, key: &str) -> Vec<McpVarDraft> {
    workbench::mcp_config::variable_drafts(transport, key)
}

impl McpForm {
    fn new() -> Self {
        Self {
            editing: None,
            name: String::new(),
            kind: "stdio".to_string(),
            command: String::new(),
            args: String::new(),
            url: String::new(),
            variables: Vec::new(),
            enabled: true,
            error: None,
        }
    }

    /// The form filled from a stored server, as T3's `draftOf` does.
    fn editing(server: &Value) -> Self {
        let mut form = Self::new();
        form.editing = server
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        form.name = form.editing.clone().unwrap_or_default();
        form.enabled = server
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let transport = server.get("transport").cloned().unwrap_or(Value::Null);
        form.kind = transport
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("stdio")
            .to_string();
        if form.kind == "http" {
            form.url = transport
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            form.variables = mcp_variable_drafts(&transport, "headers");
        } else {
            form.command = transport
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            form.args = transport
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            form.variables = mcp_variable_drafts(&transport, "env");
        }
        form
    }

    /// The `{enabled, transport}` config to save, in T3's shape.
    fn config(&self) -> Value {
        // A value the environment already keeps goes back as the empty, redacted
        // row the read showed, so the save keeps it instead of clearing it.
        let variables = workbench::mcp_config::variables_json(
            self.editing.as_deref().unwrap_or(self.name.trim()),
            self.name.trim(),
            &self.variables,
        );
        let transport = if self.kind == "http" {
            serde_json::json!({ "type": "http", "url": self.url.trim(), "headers": variables })
        } else {
            let args: Vec<Value> = self
                .args
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::json!(line))
                .collect();
            serde_json::json!({ "type": "stdio", "command": self.command.trim(), "args": args, "env": variables })
        };
        let mut config = serde_json::json!({ "enabled": self.enabled, "transport": transport });
        // A rename travels with this write: the old row's secrets move with it.
        if let Some(old) = self
            .editing
            .as_deref()
            .map(str::trim)
            .filter(|old| !old.is_empty() && *old != self.name.trim())
        {
            config["storedAs"] = serde_json::json!(old);
        }
        config
    }
}

/// The add-provider wizard's own state (T3's `AddProviderInstanceDialog`).
#[derive(Clone)]
struct AddProviderDraft {
    /// 0 Provider, 1 Identity, 2 Account - T3's `ADD_PROVIDER_WIZARD_STEPS`.
    step: u8,
    driver: String,
    label: String,
    /// Empty means "derive it from the label", as T3 does.
    instance_id: String,
    /// The variables this account's CLI runs with. A second Codex account is
    /// a second `CODEX_HOME`, so without these every instance would be the
    /// default account under another name.
    environment: Vec<(String, String)>,
    /// The instance the server created; the Account step shows its sign-in
    /// line instead of closing.
    created: Option<String>,
    error: Option<String>,
}

impl AddProviderDraft {
    /// T3's `deriveInstanceId`: the label slugged onto the driver name.
    fn derived_instance_id(&self) -> String {
        let slug: String = self
            .label
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let slug = slug.trim_matches('-').to_string();
        let squashed = slug
            .split('-')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        if squashed.is_empty() {
            // No label yet: there is no id to derive. Returning the driver
            // name here made step one fail the shadow check and pinned Next
            // disabled before the label could ever be typed.
            String::new()
        } else {
            format!("{}-{}", self.driver, squashed)
        }
    }

    fn resolved_instance_id(&self) -> String {
        let typed = self.instance_id.trim();
        if typed.is_empty() {
            self.derived_instance_id()
        } else {
            typed.to_string()
        }
    }
}

/// The account the edit dialog is open on: what the read path showed, kept
/// apart from what is only ever written.
#[derive(Clone)]
struct EditInstanceDraft {
    id: String,
    label: String,
    /// Every other stored field as the server reported it, minus the ones the
    /// read path computes (`id`, `available`, `auth`, `unreadableEnvironment`).
    /// An upsert replaces the whole instance, so a field this dialog does not
    /// edit has to travel back untouched or the write drops it.
    base: serde_json::Map<String, Value>,
    /// Variable name and the value to write. An empty value means "unchanged":
    /// the server carries the stored value over, which is the only way an edit
    /// can leave alone a value it was never allowed to read.
    environment: Vec<(String, String)>,
    /// Names whose stored value the server did not show, so the row can say so
    /// instead of looking like an empty value nobody set.
    redacted: Vec<String>,
    error: Option<String>,
}

/// T3's `validateInstanceId`, plus the rule that an instance may not shadow a
/// provider's own id: a stored instance under `codex` would silently change
/// what every thread naming `codex` runs.
fn validate_instance_id(id: &str, taken: &[String]) -> Option<String> {
    if id.is_empty() {
        return Some("Instance ID is required.".to_string());
    }
    if id.len() > 64 {
        return Some("Instance ID must be 64 characters or fewer.".to_string());
    }
    let mut chars = id.chars();
    let starts_ok = chars.next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false);
    if !starts_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Some(
            "Instance ID must start with a letter and use only letters, digits, '-', or '_'."
                .to_string(),
        );
    }
    if taken.iter().any(|existing| existing == id) {
        return Some(format!("An instance named '{id}' already exists."));
    }
    None
}

/// What the Identity step's environment rows must satisfy, in the server's own
/// terms: a variable name this layer can pass on, and a value to pass. A row
/// left completely empty is not an error, it is a row nobody filled in.
fn environment_error(rows: &[(String, String)]) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    for (name, value) in rows {
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() && value.is_empty() {
            continue;
        }
        if name.is_empty() {
            return Some("A variable needs a name.".to_string());
        }
        let mut chars = name.chars();
        let starts_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_');
        if !starts_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(format!(
                "`{name}` is not a variable name: letters, digits and '_' only, starting with a letter or '_'."
            ));
        }
        if value.is_empty() {
            return Some(format!("`{name}` needs a value."));
        }
        if seen.contains(&name) {
            return Some(format!("`{name}` is listed twice."));
        }
        seen.push(name);
    }
    None
}

/// "2h 14m ago" for a wall-clock millisecond stamp.
fn ago_since_ms(stamp: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(stamp);
    let secs = now.saturating_sub(stamp) / 1_000;
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h {}m ago", secs / 3_600, (secs % 3_600) / 60),
        _ => format!("{}d ago", secs / 86_400),
    }
}

async fn get_json(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    route: &str,
) -> Result<serde_json::Value> {
    body_json(send_request(client, Method::GET, origin, token, route.to_string(), None, None).await?)
        .await
}

async fn get_diagnostics(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/diagnostics".into(),
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn get_keybindings(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/keybindings".into(),
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn get_threads(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    archived: bool,
) -> Result<Vec<Thread>> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/threads".into(),
            Some(("archived", archived.to_string())),
            None,
        )
        .await?,
    )
    .await
}

async fn get_snapshot(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Snapshot> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            format!("/threads/{thread_id}"),
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn get_git_view(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    ignore_whitespace: bool,
) -> Result<GitView> {
    // The route reads the whitespace choice from its own cookie on every
    // request, so the setting has to travel with the request rather than sit
    // in the server's store for the panel to read later.
    let mut request = client
        .request(Method::GET, api_url(origin, &format!("/threads/{thread_id}/git")))
        .header(
            "Cookie",
            format!(
                "workbench_diff_ignore_ws={}",
                if ignore_whitespace { "1" } else { "0" }
            ),
        )
        .timeout(Duration::from_secs(60));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    body_json(request.send().await?).await
}

async fn get_file_content(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
    file: bool,
) -> Result<FileContentData> {
    body_json(
        send_request_multi(
            client,
            Method::GET,
            origin,
            token,
            format!("/threads/{thread_id}/files"),
            vec![
                ("path".to_owned(), path.to_owned()),
                ("file".to_owned(), file.to_string()),
            ],
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn get_terminal_session(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Option<TerminalSnapshotData>> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            format!("/threads/{thread_id}/terminal/session"),
            None,
            None,
        )
        .await?,
    )
    .await
}

/// The thread's working directory, for the composer's `@` menu. The same route
/// the Files tab reads, asking for a listing rather than a file.
async fn get_file_entries(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
) -> Result<Vec<FileEntryData>> {
    match get_file_content(client, origin, token, thread_id, path, false).await? {
        FileContentData::Directory { entries } => Ok(entries),
        FileContentData::File { .. } => Ok(Vec::new()),
    }
}

/// `GET /api/v1/skills`: the skills the composer's `$` menu offers.
async fn get_skills(client: &Client, origin: &Url, token: Option<&str>) -> Result<Vec<SkillInfo>> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/skills".to_owned(),
            None,
            None,
        )
        .await?,
    )
    .await
}

/// `GET /api/v1/mcp/servers`: the MCP servers the agents' own config files
/// name, merged by the server.
/// `GET /api/v1/mcp/servers`: the servers the agents' own config files name,
/// and the ones this environment defines (T3's settings-owned `mcpServers`).
async fn get_mcp_servers(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>)> {
    let data: serde_json::Value = body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/mcp/servers".to_owned(),
            None,
            None,
        )
        .await?,
    )
    .await?;
    let list = |key: &str| {
        data.get(key)
            .and_then(|servers| servers.as_array())
            .cloned()
            .unwrap_or_default()
    };
    Ok((list("servers"), list("configured")))
}

/// `POST /api/v1/mcp/servers`: one `{name, config}` change - a config sets the
/// server, `None` removes it - answered with the list read back from the store.
async fn save_mcp_server(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    name: &str,
    config: Option<serde_json::Value>,
) -> Result<serde_json::Value> {
    post_json(
        client,
        origin,
        token,
        "/mcp/servers",
        serde_json::json!({ "name": name, "config": config }),
    )
    .await
}

/// `GET /api/v1/agent-awareness/deliveries` (the same persisted inbox the
/// mobile Notifications screen polls).
async fn get_awareness_deliveries(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<AwarenessDelivery>> {
    let data: AwarenessDeliveries = body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/agent-awareness/deliveries".to_string(),
            Some(("limit", "50".to_string())),
            None,
        )
        .await?,
    )
    .await?;
    Ok(data.deliveries)
}

async fn get_schedule_runs(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    schedule_id: i64,
) -> Result<Vec<ScheduleRunRow>> {
    let response = send_request(
        client,
        Method::GET,
        origin,
        token,
        format!("/schedules/{schedule_id}/runs"),
        None,
        None,
    )
    .await?;
    body_json(response).await
}

#[allow(clippy::too_many_arguments)]
async fn run_schedule_action(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: ScheduleActionKind,
    thread_id: i64,
    schedule_id: i64,
    prompt: &str,
    delay_seconds: i64,
    interval_seconds: i64,
) -> Result<String> {
    match kind {
        ScheduleActionKind::Create => {
            let schedule: serde_json::Value = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{thread_id}/schedules"),
                    None,
                    Some(serde_json::json!({
                        "prompt": prompt,
                        "delay_seconds": delay_seconds,
                        "interval_seconds": interval_seconds,
                    })),
                )
                .await?,
            )
            .await?;
            Ok(format!(
                "Scheduled task created for thread {thread_id} (schedule {})",
                schedule
                    .get("id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or_default()
            ))
        }
        ScheduleActionKind::Stop => {
            // The stop route answers 204 with no body.
            let (status, bytes) = read_body(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{thread_id}/schedules/{schedule_id}/stop"),
                    None,
                    Some(serde_json::json!({})),
                )
                .await?,
            )
            .await?;
            if !status.is_success() {
                bail!("{}", server_error_detail(status, &bytes));
            }
            Ok(format!("Schedule {schedule_id} paused"))
        }
    }
}

/// What the Connect page draws: the link state T3 Connect reports, and the
/// last reachability probe when there is one.
#[derive(Clone, Debug, Default)]
struct ConnectData {
    link: serde_json::Value,
    reachability: Option<serde_json::Value>,
}

/// T3's Connect routes sit at `/api/connect/*`, outside the `/api/v1` prefix
/// [`api_url`] adds, so they get their own URL builder.
fn connect_url(origin: &Url, route: &str) -> Url {
    let mut url = origin.clone();
    url.set_path(route);
    url.set_query(None);
    url.set_fragment(None);
    url
}

async fn connect_get(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    route: &str,
) -> Result<serde_json::Value> {
    let mut request = client.get(connect_url(origin, route));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("GET {route} failed"))?;
    body_json(response).await
}

async fn connect_post(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    route: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value> {
    let mut request = client.post(connect_url(origin, route));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {route} failed"))?;
    body_json(response).await
}

async fn read_connect(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    probe: bool,
) -> Result<ConnectData> {
    let link = connect_get(client, origin, token, "/api/connect/link-state").await?;
    let reachability = if probe {
        Some(
            connect_post(
                client,
                origin,
                token,
                "/api/connect/reachability",
                serde_json::json!({}),
            )
            .await?,
        )
    } else {
        link.get("reachability")
            .filter(|value| !value.is_null())
            .cloned()
    };
    Ok(ConnectData { link, reachability })
}

async fn write_connect_prefs(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    publish: bool,
    hold: bool,
) -> Result<()> {
    connect_post(
        client,
        origin,
        token,
        "/api/connect/preferences",
        serde_json::json!({
            "publishAgentActivity": publish,
            "holdWebhooksWhileOffline": hold,
        }),
    )
    .await?;
    Ok(())
}

async fn fetch_image_bytes(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    route: String,
    query: Option<(&str, String)>,
) -> Result<Vec<u8>> {
    let mut response = send_request(client, Method::GET, origin, token, route, query, None).await?;
    ensure!(response.status().is_success(), "Image request failed ({})", response.status());
    let max = workbench::composer_image::MAX_IMAGE_BYTES;
    ensure!(response.content_length().is_none_or(|len| len <= max as u64), "Each image may be at most 1 MiB");
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= max, "Each image may be at most 1 MiB");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// `POST /thread/{id}/send` with a multipart body. reqwest is built without
/// its `multipart` feature here, and the body is small and fixed, so the parts
/// are written by hand: a `prompt` field, then one part per attachment.
async fn send_prompt_with_files(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    prompt: &str,
    files: &[ComposerFile],
    steer: bool,
) -> Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boundary = format!("----gravelboundary{stamp}");
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(prompt.as_bytes());
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"follow_up_behavior\"\r\n\r\n{}\r\n",
            if steer { "steer" } else { "queue" }
        )
        .as_bytes(),
    );
    for file in files {
        let safe: String = file.name
            .chars()
            .map(|c| if c == '"' || c == '\\' || c.is_control() { '_' } else { c })
            .collect();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"{safe}\"\r\nContent-Type: {}\r\n\r\n", file.mime
            )
            .as_bytes(),
        );
        body.extend_from_slice(&file.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let mut url = origin.clone();
    url.set_path(&format!("/thread/{thread_id}/send"));
    url.set_query(None);
    url.set_fragment(None);
    let mut request = client
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("POST /thread/{thread_id}/send failed"))?;
    // The native HTTP client deliberately never follows redirects. The web
    // form acknowledges a committed send with a 303 back to this exact thread,
    // not a 2xx. Do not mistake a redirect to sign-in for a successful send.
    let expected = format!("/?thread={thread_id}");
    if response.status() == reqwest::StatusCode::SEE_OTHER
        && response.headers().get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok()) == Some(expected.as_str())
    {
        return Ok(());
    }
    body_ok(response).await
}

async fn read_server_settings(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/settings".to_string(),
            None,
            None,
        )
        .await?,
    )
    .await
}

async fn write_server_setting(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    key: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::POST,
            origin,
            token,
            "/settings".to_string(),
            None,
            Some(serde_json::json!({ "key": key, "value": value })),
        )
        .await?,
    )
    .await
}

async fn create_guest_share_link(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<serde_json::Value> {
    body_json(
        send_request(
            client,
            Method::POST,
            origin,
            token,
            format!("/threads/{thread_id}/guest-share"),
            None,
            Some(serde_json::json!({})),
        )
        .await?,
    )
    .await
}

async fn get_access_data(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<AccessData> {
    let devices: Vec<DeviceRow> = body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/auth/devices".to_string(),
            None,
            None,
        )
        .await?,
    )
    .await?;
    let pairings: Vec<PairingRow> = body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            "/auth/pairings".to_string(),
            None,
            None,
        )
        .await?,
    )
    .await?;
    Ok(AccessData { devices, pairings })
}

async fn run_access_action(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: AccessActionKind,
    id: i64,
    label: &str,
    access: &str,
) -> Result<(String, Option<String>)> {
    match kind {
        AccessActionKind::RevokeDevice => {
            // The revoke routes answer 204 with no body, so the status is the
            // whole result: parsing it as JSON would turn success into an
            // error.
            let (status, bytes) = read_body(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/auth/devices/{id}/revoke"),
                    None,
                    Some(serde_json::json!({})),
                )
                .await?,
            )
            .await?;
            if !status.is_success() {
                bail!("{}", server_error_detail(status, &bytes));
            }
            Ok((format!("Device {id} revoked"), None))
        }
        AccessActionKind::RevokePairing => {
            let (status, bytes) = read_body(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/auth/pairings/{id}/revoke"),
                    None,
                    Some(serde_json::json!({})),
                )
                .await?,
            )
            .await?;
            if !status.is_success() {
                bail!("{}", server_error_detail(status, &bytes));
            }
            Ok((format!("Pairing link {id} revoked"), None))
        }
        AccessActionKind::IssuePairing => {
            let credential: PairingCredentialRow = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    "/auth/pairings".to_string(),
                    None,
                    Some(serde_json::json!({
                        "label": label,
                        "access": access,
                    })),
                )
                .await?,
            )
            .await?;
            Ok((
                format!("Pairing link for {} created", credential.label),
                Some(credential.code),
            ))
        }
    }
}

async fn get_schedules(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<ScheduleRow>> {
    let response = send_request(
        client,
        Method::GET,
        origin,
        token,
        "/schedules".to_string(),
        None,
        None,
    )
    .await?;
    body_json(response).await
}

async fn get_forge_data(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<ForgeData> {
    let info: ForgeInfo = body_json(
        send_request(
            client,
            Method::GET,
            origin,
            token,
            format!("/threads/{thread_id}/forge"),
            None,
            None,
        )
        .await?,
    )
    .await?;
    let reviews = async {
        body_json::<Vec<ForgeReview>>(
            send_request_multi(
                client,
                Method::GET,
                origin,
                token,
                format!("/threads/{thread_id}/forge/pull-requests"),
                Vec::new(),
                None,
                Some(Duration::from_secs(90)),
            )
            .await?,
        )
        .await
    };
    let issues = async {
        body_json::<Vec<ForgeIssue>>(
            send_request_multi(
                client,
                Method::GET,
                origin,
                token,
                format!("/threads/{thread_id}/forge/issues"),
                Vec::new(),
                None,
                Some(Duration::from_secs(90)),
            )
            .await?,
        )
        .await
    };
    let (reviews, issues) = tokio::join!(reviews, issues);
    Ok(ForgeData {
        info,
        reviews: reviews.map_err(|error| format!("{error:#}")),
        issues: issues.map_err(|error| format!("{error:#}")),
    })
}

async fn execute_workspace_mutation(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    spec: WorkspaceSpec,
) -> Result<WorkspaceOutcome> {
    let id = spec.thread_id;
    let bare = |note: &str| WorkspaceOutcome {
        note: note.to_owned(),
        output: None,
        saved_file: None,
        terminal: None,
        created_url: None,
    };
    let with_output = |note: &str, output: String| {
        let mut outcome = bare(note);
        outcome.output = Some(output);
        outcome
    };
    match spec.kind {
        WorkspaceKind::GitStage => {
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "stage", "value": spec.value })),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(with_output("Path staged", out.output))
        }
        WorkspaceKind::GitUnstage => {
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "unstage", "value": spec.value })),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(with_output("Path unstaged", out.output))
        }
        WorkspaceKind::GitSwitch => {
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "switch", "value": spec.value })),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(with_output("Branch switched", out.output))
        }
        WorkspaceKind::GitBranches => {
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "branches", "value": "" })),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(with_output("Branches listed", out.output))
        }
        WorkspaceKind::GitCommit => {
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "commit", "value": spec.value })),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(with_output("Staged changes committed", out.output))
        }
        WorkspaceKind::GitPush => {
            // The server's push timeout is 120s; wait a little longer here.
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/git"),
                    Vec::new(),
                    Some(serde_json::json!({ "operation": "push" })),
                    Some(Duration::from_secs(150)),
                )
                .await?,
            )
            .await?;
            Ok(with_output("Branch pushed", out.output))
        }
        WorkspaceKind::FileSave => {
            let content: FileContentData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/files"),
                    Vec::new(),
                    Some(serde_json::json!({
                        "path": spec.path,
                        "text": spec.file_text,
                        "revision": spec.file_revision,
                    })),
                    None,
                )
                .await?,
            )
            .await?;
            match content {
                FileContentData::File { text, revision } => Ok(WorkspaceOutcome {
                    note: format!("Saved {}", spec.path),
                    output: None,
                    saved_file: Some(SavedFile {
                        path: spec.path,
                        text,
                        revision,
                    }),
                    terminal: None,
                    created_url: None,
                }),
                FileContentData::Directory { .. } => {
                    bail!("Server returned a directory listing instead of the saved file")
                }
            }
        }
        WorkspaceKind::TerminalResize => {
            let body = serde_json::json!({
                "operation": "resize",
                "rows": spec.terminal_rows,
                "columns": spec.terminal_columns,
            });
            let snapshot: Option<TerminalSnapshotData> = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/terminal/session"),
                    Vec::new(),
                    Some(body),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(WorkspaceOutcome {
                note: "Terminal resized".to_owned(),
                output: None,
                saved_file: None,
                terminal: Some(snapshot),
                created_url: None,
            })
        }
        WorkspaceKind::TerminalOpen
        | WorkspaceKind::TerminalInput
        | WorkspaceKind::TerminalInterrupt
        | WorkspaceKind::TerminalClose => {
            let (operation, note) = match spec.kind {
                WorkspaceKind::TerminalOpen => ("open", "Terminal opened"),
                WorkspaceKind::TerminalInput => ("input", "Input sent to terminal"),
                WorkspaceKind::TerminalInterrupt => ("interrupt", "Interrupt sent"),
                _ => ("close", "Terminal closed"),
            };
            let mut body = serde_json::json!({ "operation": operation });
            if spec.kind == WorkspaceKind::TerminalInput {
                // The server appends the newline if one is missing, unless the
                // input is a keystroke from the terminal surface.
                body["input"] = serde_json::json!(spec.terminal_input);
                if spec.terminal_raw {
                    body["raw"] = serde_json::json!(true);
                }
            }
            let snapshot: Option<TerminalSnapshotData> = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/terminal/session"),
                    Vec::new(),
                    Some(body),
                    None,
                )
                .await?,
            )
            .await?;
            Ok(WorkspaceOutcome {
                note: note.to_owned(),
                output: None,
                saved_file: None,
                terminal: Some(snapshot),
                created_url: None,
            })
        }
        WorkspaceKind::TerminalCommand => {
            // The server's one-off command timeout is 60s.
            let out: OutputData = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/terminal"),
                    Vec::new(),
                    Some(serde_json::json!({ "command": spec.command })),
                    Some(Duration::from_secs(75)),
                )
                .await?,
            )
            .await?;
            Ok(with_output("One-off command finished", out.output))
        }
        WorkspaceKind::ForgeCreateReview => {
            let created: CreatedForgeItem = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/forge/pull-requests"),
                    Vec::new(),
                    Some(serde_json::json!({
                        "title": spec.forge_title,
                        "body": spec.forge_body,
                        "base": spec.forge_base,
                        "draft": spec.forge_draft,
                    })),
                    Some(Duration::from_secs(90)),
                )
                .await?,
            )
            .await?;
            Ok(WorkspaceOutcome {
                note: "Pull/merge request created".to_owned(),
                output: None,
                saved_file: None,
                terminal: None,
                created_url: Some(created.url),
            })
        }
        WorkspaceKind::ForgeCreateIssue => {
            let created: CreatedForgeItem = body_json(
                send_request_multi(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/forge/issues"),
                    Vec::new(),
                    Some(serde_json::json!({
                        "title": spec.forge_title,
                        "body": spec.forge_body,
                    })),
                    Some(Duration::from_secs(90)),
                )
                .await?,
            )
            .await?;
            Ok(WorkspaceOutcome {
                note: "Issue created".to_owned(),
                output: None,
                saved_file: None,
                terminal: None,
                created_url: Some(created.url),
            })
        }
    }
}

async fn execute_mutation(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    spec: MutationSpec,
) -> Result<Outcome> {
    let thread_id = |spec: &MutationSpec| -> Result<i64> {
        spec.thread_id
            .context("Internal error: mutation is missing its thread id")
    };
    match spec.kind {
        MutationKind::AddProject => {
            let body = serde_json::json!({
                "path": spec.project_path,
                "name": spec.project_name,
            });
            let project: Project = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    "/projects".into(),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: format!("Project added: {}", project.name),
                project_id: Some(project.id),
                thread_id: None,
            })
        }
        MutationKind::RemoveProject => {
            // T3's Projects > Danger row deletes with `force: true`: the
            // project entry and its threads go, the files on disk stay.
            let id = spec.project_id;
            send_request(
                client,
                Method::DELETE,
                origin,
                token,
                format!("/projects/{id}"),
                None,
                None,
            )
            .await?;
            let name = spec
                .project_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("project {id}"));
            Ok(Outcome {
                note: format!("Project removed: {name}"),
                project_id: Some(id),
                thread_id: None,
            })
        }
        MutationKind::AddThread => {
            let body = serde_json::json!({
                "project_id": spec.thread_project,
                "title": spec.title,
                "provider": spec.provider,
                "model": spec.model,
                "writable": spec.writable,
                "branch": spec.branch,
            });
            let thread: Thread = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    "/threads".into(),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: format!("Thread created: {}", thread.title),
                project_id: None,
                thread_id: Some(thread.id),
            })
        }
        MutationKind::Send => {
            let id = thread_id(&spec)?;
            let prompt = spec.prompt.context("Internal error: prompt is missing")?;
            let body = serde_json::json!({ "prompt": prompt });
            let accepted: AcceptedRun = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/send"),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            let note = match (accepted.queued_id, accepted.run_id) {
                (Some(queued), _) => format!("Prompt queued (#{queued})"),
                (None, Some(run)) => format!("Prompt sent (run #{run})"),
                (None, None) => "Prompt accepted".to_owned(),
            };
            Ok(Outcome {
                note,
                project_id: None,
                thread_id: Some(accepted.thread_id),
            })
        }
        MutationKind::Cancel => {
            let id = thread_id(&spec)?;
            body_ok(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/cancel"),
                    None,
                    None,
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: "Cancel requested".into(),
                project_id: None,
                thread_id: Some(id),
            })
        }
        MutationKind::Archive | MutationKind::Restore => {
            let id = thread_id(&spec)?;
            let body = serde_json::json!({ "archived": spec.archived });
            let thread: Thread = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/archive"),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: if thread.archived {
                    "Thread archived".into()
                } else {
                    "Thread restored".into()
                },
                project_id: None,
                thread_id: Some(thread.id),
            })
        }
        MutationKind::Pin => {
            let id = thread_id(&spec)?;
            let body = serde_json::json!({ "pinned": spec.pinned });
            let thread: Thread = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/pin"),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: if thread.pinned {
                    "Thread pinned".into()
                } else {
                    "Thread unpinned".into()
                },
                project_id: None,
                thread_id: Some(thread.id),
            })
        }
        MutationKind::Delete => {
            let id = thread_id(&spec)?;
            send_request(
                client,
                Method::POST,
                origin,
                token,
                format!("/threads/{id}/delete"),
                None,
                None,
            )
            .await?;
            Ok(Outcome {
                note: "Thread deleted".into(),
                project_id: None,
                thread_id: Some(id),
            })
        }
        MutationKind::Settings => {
            let id = thread_id(&spec)?;
            let body = serde_json::json!({
                "title": spec.title,
                "provider": spec.provider,
                "model": spec.model,
                "effort": spec.effort,
                "writable": spec.writable,
            });
            let _: Thread = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}"),
                    None,
                    Some(body),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: "Settings saved".into(),
                project_id: None,
                thread_id: Some(id),
            })
        }
        MutationKind::QueueStart => {
            let id = thread_id(&spec)?;
            let accepted: AcceptedRun = body_json(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/queue/start"),
                    None,
                    None,
                )
                .await?,
            )
            .await?;
            let note = match accepted.run_id {
                Some(run) => format!("Queued prompt started (run #{run})"),
                None => "Queued prompt started".into(),
            };
            Ok(Outcome {
                note,
                project_id: None,
                thread_id: Some(accepted.thread_id),
            })
        }
        MutationKind::QueueRemove => {
            let id = thread_id(&spec)?;
            let prompt_id = spec
                .queue_prompt_id
                .context("Internal error: queued prompt id is missing")?;
            body_ok(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/queue/{prompt_id}/remove"),
                    None,
                    None,
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: "Queued prompt removed".into(),
                project_id: None,
                thread_id: Some(id),
            })
        }
        MutationKind::Approval => {
            let id = thread_id(&spec)?;
            let decision = spec.approval.context("Approval decision is missing")?;
            let note = if decision.approved {
                "Approval sent"
            } else {
                "Declined operation"
            };
            body_ok(
                send_request(
                    client,
                    Method::POST,
                    origin,
                    token,
                    format!("/threads/{id}/approval"),
                    None,
                    Some(serde_json::json!(decision)),
                )
                .await?,
            )
            .await?;
            Ok(Outcome {
                note: note.into(),
                project_id: None,
                thread_id: Some(id),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// The egui application
// ---------------------------------------------------------------------------

/// Managed-local-server lifecycle shown in the top bar. `External`
/// means a server was already running at the URL: the desktop adopted
/// it for connecting and will never stop it. Only `Running` holds a
/// child this process spawned (in `DesktopApp::local_server`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalStatus {
    NotStarted,
    Starting,
    External(String),
    Running { pid: u32, origin: String },
    Stopping,
    Stopped(String),
    Failed(String),
}

impl LocalStatus {
    fn describe(&self) -> String {
        match self {
            LocalStatus::NotStarted => {
                "Local server: not started (external/remote server only)".to_owned()
            }
            LocalStatus::Starting => "Local server: starting…".to_owned(),
            LocalStatus::External(origin) => format!(
                "Local server: already running at {origin} (external; not owned, will not be stopped)"
            ),
            LocalStatus::Running { pid, origin } => {
                format!("Local server: running (pid {pid}) at {origin}")
            }
            LocalStatus::Stopping => "Local server: stopping…".to_owned(),
            LocalStatus::Stopped(note) => format!("Local server: stopped ({note})"),
            LocalStatus::Failed(message) => {
                format!(
                    "Local server: failed — {}",
                    first_line_truncated(message, 160)
                )
            }
        }
    }
}

/// First line of `message`, truncated, for one-line status labels.
fn first_line_truncated(message: &str, max_chars: usize) -> String {
    let first = message.lines().next().unwrap_or_default();
    let truncated: String = first.chars().take(max_chars).collect();
    if first.chars().count() > max_chars {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum WorkspacePage {
    #[default]
    Thread,
    Usage,
    Issues,
    Pulls,
    Archived,
    Settings,
}

/// T3's settings sections. Only the ones this build can honour are listed:
/// a nav row that opens an empty page is a control that does nothing, so the
/// rest arrive with the surfaces behind them. Labels and order follow
/// apps/web/src/components/settings/settingsSearch.ts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Chat,
    Diffs,
    Keybindings,
    Providers,
    Mcp,
    Threads,
    Projects,
    Worktrees,
    ScheduledTasks,
    Appearance,
    Connect,
    Access,
    Maintenance,
    Labs,
    Diagnostics,
    Archive,
    About,
}

impl SettingsSection {
    const ALL: [SettingsSection; 18] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Chat,
        SettingsSection::Diffs,
        SettingsSection::Keybindings,
        SettingsSection::Providers,
        SettingsSection::Mcp,
        SettingsSection::Threads,
        SettingsSection::Projects,
        SettingsSection::Worktrees,
        SettingsSection::ScheduledTasks,
        SettingsSection::Connect,
        SettingsSection::Access,
        SettingsSection::Maintenance,
        SettingsSection::Labs,
        SettingsSection::Diagnostics,
        SettingsSection::Archive,
        SettingsSection::About,
    ];

    /// The catalog id for this section. The nav row and the page heading read
    /// from the same id, so they cannot drift apart.
    fn message_id(self) -> &'static str {
        match self {
            SettingsSection::General => "settings_general",
            SettingsSection::Appearance => "settings_appearance",
            SettingsSection::Chat => "settings_chat",
            SettingsSection::Diffs => "f3a2a928169c154f",
            SettingsSection::Keybindings => "settings_keybindings",
            SettingsSection::Providers => "settings_providers",
            SettingsSection::Mcp => "settings_mcp",
            SettingsSection::Threads => "3d57efc5e941cd4b",
            SettingsSection::Projects => "settings_projects",
            SettingsSection::Worktrees => "643ce90b70e3e880",
            SettingsSection::ScheduledTasks => "settings_scheduled_tasks",
            SettingsSection::Connect => "connect",
            SettingsSection::Access => "settings_sharing_access",
            SettingsSection::Maintenance => "bc8eac5a8919c85d",
            SettingsSection::Labs => "settings_labs",
            SettingsSection::Diagnostics => "settings_diagnostics",
            SettingsSection::Archive => "settings_archive",
            SettingsSection::About => "settings_about",
        }
    }

    fn label(self, locale: &str) -> String {
        workbench::i18n::t(locale, self.message_id())
    }
}

struct DesktopApp {
    /// Kept alive for the app's lifetime; dropping it aborts background tasks.
    _runtime: tokio::runtime::Runtime,
    handle: tokio::runtime::Handle,
    client: Client,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    // Connection form and resolved connection state.
    server_url: String,
    token_path: String,
    typed_token: String,
    origin: Option<Url>,
    token: Option<String>,
    token_source: TokenSource,
    connected: bool,
    started: bool,
    fullscreen: bool,
    last_approval_count: Option<usize>,
    pending: HashSet<&'static str>,
    error: Option<String>,
    notice: Option<String>,
    palette_open: bool,
    palette_query: String,
    /// T3-style sidebar keeps its add-project/add-thread forms behind a
    /// disclosure so the default view reads like the reference app.
    forms_open: bool,
    /// Thread metadata, tabs and settings live behind the header's menu so the
    /// transcript view matches T3's clean reading surface.
    thread_menu_open: bool,
    /// T3 opens the model picker from the composer chip; the chip is a real
    /// control here for the same reason.
    model_picker_open: bool,
    fonts_installed: bool,
    /// Set once the provider toast has been dismissed this session.
    toast_dismissed: bool,
    /// User messages the reader has expanded past the collapsed height.
    expanded_messages: std::collections::HashSet<i64>,

    // Managed local server (session-only enable flag; no persisted
    // setting and no relaunch-on-toggle, unlike upstream).
    local_enabled: bool,
    /// Managed starts that had to move off a port another server owned.
    local_port_fallbacks: u8,
    local_status: LocalStatus,
    local_server: Option<ManagedLocalServer>,
    local_server_bin: Option<PathBuf>,
    local_data_dir: PathBuf,
    /// The machine the connected server runs on, resolved once from the
    /// server and read by the toast, the sidebar and the model picker.
    environment_label: String,
    connections: ConnectionCatalog,
    new_profile_label: String,
    /// Device-local language setting (`system` or a supported locale).
    language_setting: String,
    /// Drafts for the Threads settings page's add/edit rows, so a half-typed
    /// preset or model name survives a repaint without writing anything.
    threads_kind_at: bool,
    threads_minutes: String,
    threads_day: String,
    threads_time: String,
    threads_settle_days: String,
    threads_textgen_instance: String,
    threads_textgen_model: String,
    threads_title_instructions: String,
    locale: &'static str,
    /// True when `--language`/env or the `<data-dir>/language` file gave
    /// an explicit choice (server settings do not override it).
    language_explicit: bool,
    language_fetched: bool,

    // Server data.
    providers: Vec<ProviderInfo>,
    /// When the last provider version check finished, from the server's own
    /// `checkedAt` answer, so the Maintenance row can say when it ran.
    providers_checked_at: Option<String>,
    /// The report the server wrote on its last storage cleanup, and the day
    /// drafts the Worktrees cleanup rows edit before they are saved.
    storage_cleanup_report: Option<serde_json::Value>,
    /// Whether Settings > Worktrees has asked for the last stored run yet.
    cleanup_report_fetched: bool,
    /// The database's size and the pages it still holds, and whether the page
    /// has asked for them yet.
    database_storage: Option<serde_json::Value>,
    database_storage_fetched: bool,
    /// Settings > Worktrees drafts: the worktree location and the branch
    /// naming fields. T3 saves these on blur; this page saves them with the
    /// same Save control the cleanup rows use.
    worktrees_directory: String,
    worktree_submodules: String,
    branch_naming_mode: String,
    branch_name_prefix: String,
    branch_name_instructions: String,
    worktree_cleanup_days: String,
    logs_cleanup_days: String,
    artifacts_cleanup_days: String,
    settled_cleanup_days: String,
    /// Provider instances: a second account for one provider CLI, each with
    /// its own environment (`GET /api/v1/provider-instances`). The wizard
    /// writes through the same route.
    provider_instances: Vec<serde_json::Value>,
    provider_instances_fetched: bool,
    /// The add-provider wizard, open while this is `Some`.
    add_provider: Option<AddProviderDraft>,
    /// The account row whose remove confirmation is open.
    remove_instance: Option<String>,
    /// The account the edit dialog is open on.
    edit_instance: Option<EditInstanceDraft>,
    /// The sign-in dialog, open while this is `Some`.
    sign_in: Option<SignInDialog>,
    projects: Vec<Project>,
    threads: Vec<Thread>,
    show_archived: bool,
    selected_thread: Option<i64>,
    snapshot: Option<Snapshot>,
    /// The side chat T3 draws in the right-hand pane: the thread `/side`
    /// opened, shown beside the thread it was split from rather than in the
    /// thread list.
    side_pane: Option<i64>,
    /// That side chat's own snapshot, fetched beside the selected thread's.
    side_snapshot: Option<Snapshot>,
    /// The pane's own composer, separate from the main one.
    side_composer: String,
    /// A file dialog that is still open: its worker sends the chosen paths
    /// back here so the paint loop keeps running while the chooser is up.
    composer_pick: Option<std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>>,

    last_snapshot_at: Option<Instant>,
    last_threads_at: Option<Instant>,
    /// The thread whose event stream is open, if any. Polling is the watchdog
    /// while this is set and the only source when it is not.
    streamed_thread: Option<i64>,
    /// The stream may be retried once this instant has passed.
    stream_retry_at: Option<Instant>,
    /// Bumped on every subscribe so a stream for an abandoned thread stops.
    stream_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The window size last written to the settings file, and when.
    window_size_saved: Option<(u32, u32)>,
    window_saved_at: Option<Instant>,
    /// The skill catalogue behind the composer's `$` menu, and whether it has
    /// been asked for yet.
    skills: Vec<SkillInfo>,
    skills_fetched: bool,
    /// The MCP servers read from the agents' own config files, and whether
    /// Settings > MCP has asked for them yet.
    mcp_servers: Vec<serde_json::Value>,
    /// The servers this environment defines (T3's settings-owned `mcpServers`).
    mcp_configured: Vec<serde_json::Value>,
    /// The Add/Edit form, when it is open.
    mcp_form: Option<McpForm>,
    /// The server whose Remove is waiting on a second click.
    mcp_removing: Option<String>,
    /// A rename's old name: removed once the new one is stored.
    mcp_pending_remove: Option<String>,
    mcp_fetched: bool,
    /// The thread's root listing behind the composer's `@` menu, the thread it
    /// belongs to, and whether it has been asked for yet.
    composer_files_list: Vec<FileEntryData>,
    composer_files_thread: Option<i64>,
    composer_files_fetched: bool,
    /// The listing behind the `@` menu once the typed path walks into a
    /// directory, and which directory that listing is for.
    composer_files_sub: Vec<FileEntryData>,
    composer_files_sub_dir: String,
    /// The thread whose terminal stream is open, if any.
    streamed_terminal: Option<i64>,
    terminal_retry_at: Option<Instant>,
    terminal_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    run_diff: Option<RunDiffData>,
    /// The pull request's patch, once its diff has been opened.
    pull_diff: Option<(i64, String)>,
    pull_diff_error: Option<String>,
    run_diff_for: Option<(i64, i64)>,
    run_diff_error: Option<String>,

    // Agent-awareness inbox (local notifications). Delivery rows are read
    // from the server; "seen" is device-local and only clears the badge.
    awareness: Vec<AwarenessDelivery>,
    awareness_seen_id: i64,
    awareness_initialized: bool,
    /// Whether this session has registered its device and preferences yet.
    awareness_registered: bool,
    awareness_last_at: Option<Instant>,
    awareness_open: bool,
    awareness_error: Option<String>,

    // Desktop-local settings. T3 keeps these in a browser; this build keeps
    // them in a small JSON file beside the data directory so a choice
    // survives a restart the way it does in T3.
    desk: DesktopSettings,

    // Forms.
    new_project_path: String,
    new_project_name: String,
    new_thread_project: Option<i64>,
    new_thread_title: String,
    new_thread_provider: String,
    new_thread_model: String,
    new_thread_writable: bool,
    new_thread_branch: String,
    settings_title: String,
    settings_provider: String,
    settings_model: String,
    /// T3's effort column, kept apart from the model identifier. The server
    /// stores it as a `model#effort` suffix.
    settings_effort: String,
    settings_writable: bool,
    /// Bumped on every Connect attempt; with the selected thread id it
    /// keys the settings-editor seed (ids collide across servers).
    connection_generation: u64,
    settings_seeded_for: Option<(u64, i64)>,
    composer: String,
    pending_send_text: Option<String>,
    composer_focus: bool,

    // Workspace tools (Git / Files / Terminal / Source control). Per-panel
    // data is meaningful only for its `*_thread` marker; responses for a
    // thread that is no longer selected are dropped in `drain_messages`,
    // and `select_thread` clears all of this via `reset_workspace_data`.
    workspace_tab: WorkspaceTab,
    header_details_open: bool,
    header_terminal_open: bool,
    header_workspace_open: bool,
    /// Whether the composer's text edit itself holds focus. The frame's inner
    /// response never reports focus, so the Ctrl+Enter check used to test the
    /// wrong widget and could never fire.
    composer_edit_focused: bool,
    sidebar_visible: bool,
    sidebar_search: String,
    /// The project card currently being dragged, as its index in the ordered
    /// card list. T3 reorders projects by dragging their rows.
    sidebar_drag_project: Option<usize>,
    /// When the thread menu was opened, in egui's own clock. The menu's fade is
    /// computed from this rather than from `animate_bool`, which initialises to
    /// the target and so never showed a ramp.
    thread_menu_opened_at: Option<f64>,
    sidebar_search_index: usize,
    sidebar_search_focused: bool,
    settled_threads: Vec<i64>,
    /// Last usage summary fetched for the usage page, straight from
    /// `/api/v1/usage/summary`.
    usage: Option<serde_json::Value>,
    /// Which page the workspace column is showing. One field, one value, so
    /// opening a page cannot leave another page's flag set: the earlier
    /// booleans did exactly that and the pull request page rendered the issues
    /// page after both were opened.
    page: WorkspacePage,
    settings_section: SettingsSection,
    /// Rows from `/api/v1/schedules`, read when the Scheduled tasks page opens.
    schedules: Vec<ScheduleRow>,
    schedules_error: Option<String>,
    new_schedule_thread: Option<i64>,
    new_schedule_prompt: String,
    /// Zero means a one-off; otherwise the repeat interval in seconds.
    new_schedule_interval: i64,
    /// The schedule whose history is open, and its runs.
    schedule_history: Option<(i64, Vec<ScheduleRunRow>)>,
    /// `/api/v1/auth/devices` and `/api/v1/auth/pairings`.
    devices: Vec<DeviceRow>,
    pairings: Vec<PairingRow>,
    access_error: Option<String>,
    /// The guest link minted for the open thread, with its one-time credential.
    guest_share_link: Option<String>,
    guest_share_error: Option<String>,
    /// Read once; parked per thread while this connection is open.
    composer_files: Vec<ComposerFile>,
    composer_file_drafts: HashMap<i64, Vec<ComposerFile>>,
    composer_image_pending: bool,
    workspace_epoch: u64,
    message_images: HashMap<(i64, i64), ImagePreview>,
    message_images_loading: usize,
    /// The attach picker's open flag, and the file whose text is on its way
    /// back from the server to be staged as an attachment.
    composer_attach_open: bool,
    composer_attach_pending: Option<String>,
    /// False on the frame the picker opens, so the click that opened it is
    /// not also read as a click outside it.
    composer_attach_armed: bool,
    /// A thread this app just sent to. The snapshot polls on its own schedule,
    /// so right after a send the snapshot still says the thread is idle; the
    /// follow-up choice has to be made from what the app knows locally, or a
    /// steer sent moments after a prompt would be queued instead.
    optimistic_running: Option<i64>,
    /// The inline thread-menu actions that are waiting for their second click
    /// because a confirmation setting is on.
    archive_armed: bool,
    unpin_armed: bool,
    /// `GET /api/v1/settings`: the merged server settings, as the server sees them.
    server_settings: Option<serde_json::Value>,
    settings_error: Option<String>,
    /// `GET /api/connect/link-state`: what T3 Connect can see of this host.
    connect_link: Option<serde_json::Value>,
    /// The last reachability probe, either from link-state or a fresh check.
    connect_reachability: Option<serde_json::Value>,
    connect_error: Option<String>,
    pairing_label: String,
    pairing_access: String,
    pairing_code: Option<String>,
    /// Project whose Danger row asked to be removed; the confirm window reads
    /// this and nothing is deleted until it is confirmed.
    project_remove_confirm: Option<i64>,
    /// Effective keybindings for the settings page: command, shortcut, when.
    keybindings: Vec<serde_json::Value>,
    keybindings_fetched: bool,
        keybindings_filter: String,
        /// The OS preference, refreshed while the theme is set to System.
        system_dark: bool,
        system_checked: Option<std::time::Instant>,
    diagnostics: Option<serde_json::Value>,
    diagnostics_fetched: bool,
    /// Issues linked to the selected thread, read from the server's link table.
    linked_issues: Vec<LinkedIssue>,
    linked_issues_loaded: bool,
    /// Thread the cached link list belongs to.
    linked_issues_thread: Option<i64>,
    /// Last answer from `/api/v1/update`: the pill is drawn only when the
    /// server says this build is behind the published release.
    update: Option<serde_json::Value>,
    usage_days: i64,
    settled_shelf_expanded: bool,
    sidebar_form: Option<SidebarForm>,
    thread_history: Vec<i64>,
    thread_history_index: usize,

    // Git
    git_view: Option<GitView>,
    git_thread: Option<i64>,
    git_stage_path: String,
    git_branch: String,
    git_branch_list: String,
    git_commit_message: String,
    git_output: Option<String>,

    // Files
    files_path: String,
    files_entries: Vec<FileEntryData>,
    files_loaded_thread: Option<i64>,
    files_goto: String,
    files_message: Option<String>,
    current_file_path: Option<String>,
    current_file_text: String,
    current_file_loaded_text: String,
    current_file_revision: String,

    // Terminal
    terminal_session: Option<TerminalSnapshotData>,
    terminal_loaded_thread: Option<i64>,
    terminal_grid: Option<TerminalGrid>,
    /// Keys typed into the grid that have not been sent yet. The terminal's
    /// requests are single-flight, so a key pressed while one is in flight is
    /// buffered here rather than dropped.
    terminal_pending_keys: String,
    /// The size the server was last told about, so a resize is sent once.
    terminal_sent_size: Option<(u16, u16)>,
    terminal_input: String,
    terminal_command: String,
    terminal_command_output: Option<String>,
    last_terminal_at: Option<Instant>,

    // Source control (generic `/forge` routes)
    forge_info: Option<ForgeInfo>,
    forge_reviews: Vec<ForgeReview>,
    forge_issues: Vec<ForgeIssue>,
    forge_reviews_error: Option<String>,
    forge_issues_error: Option<String>,
    forge_loaded_thread: Option<i64>,
    forge_review_title: String,
    forge_review_body: String,
    forge_review_base: String,
    forge_review_draft: bool,
    forge_issue_title: String,
    forge_issue_body: String,
    forge_created_url: Option<String>,
}

impl DesktopApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        runtime: tokio::runtime::Runtime,
        handle: tokio::runtime::Handle,
        client: Client,
        server_url: String,
        token_path: String,
        server_bin: Option<PathBuf>,
        data_dir: PathBuf,
        managed_local: bool,
        language_cli: Option<String>,
    ) -> Self {
        let (tx, rx) = channel();
        let file_language = std::fs::read_to_string(data_dir.join("language"))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let language_explicit = language_cli.is_some() || file_language.is_some();
        let language_setting = language_cli
            .or(file_language)
            .unwrap_or_else(|| workbench::i18n::SYSTEM_LANGUAGE.to_string());
        let locale = workbench::i18n::resolve_setting(
            Some(&language_setting),
            &workbench::i18n::host_locales_from_env(),
        );
        let mut connections = ConnectionCatalog::load(&data_dir);
        let mut server_url = server_url;
        let mut token_path = token_path;
        // Preselect the last-used catalog profile only when the CLI did
        // not steer elsewhere (default URL + default token path).
        let token_is_default =
            token_path == data_dir.join("access-token").display().to_string();
        if server_url == DEFAULT_URL && token_is_default {
            if let Some(profile) = connections.active_profile() {
                server_url.clone_from(&profile.url);
                if !profile.token_file.is_empty() {
                    token_path.clone_from(&profile.token_file);
                }
            }
        }
        Self {
            _runtime: runtime,
            handle,
            client,
            tx,
            rx,
            server_url,
            token_path,
            typed_token: String::new(),
            origin: None,
            token: None,
            token_source: TokenSource::Unresolved,
            connected: false,
            started: false,
            fullscreen: false,
            last_approval_count: None,
            pending: HashSet::new(),
            error: None,
            notice: None,
            palette_open: false,
            palette_query: String::new(),
            forms_open: false,
            thread_menu_open: false,
            model_picker_open: false,
            fonts_installed: false,
            toast_dismissed: false,
            desk: DesktopSettings::load(),
            expanded_messages: std::collections::HashSet::new(),
            local_enabled: managed_local,
            local_port_fallbacks: 0,
            local_status: LocalStatus::NotStarted,
            local_server: None,
            local_server_bin: server_bin,
            local_data_dir: data_dir,
            environment_label: String::new(),
            connections,
            new_profile_label: String::new(),
            language_setting,
            threads_kind_at: false,
            threads_minutes: String::new(),
            threads_day: "tomorrow".to_owned(),
            threads_time: "09:00".to_owned(),
            threads_settle_days: String::new(),
            threads_textgen_instance: String::new(),
            threads_textgen_model: String::new(),
            threads_title_instructions: String::new(),
            locale,
            language_explicit,
            language_fetched: false,
            providers: Vec::new(),
            providers_checked_at: None,
            storage_cleanup_report: None,
            cleanup_report_fetched: false,
            database_storage: None,
            database_storage_fetched: false,
            worktrees_directory: String::new(),
            worktree_submodules: String::new(),
            branch_naming_mode: String::new(),
            branch_name_prefix: String::new(),
            branch_name_instructions: String::new(),
            worktree_cleanup_days: String::new(),
            logs_cleanup_days: String::new(),
            artifacts_cleanup_days: String::new(),
            settled_cleanup_days: String::new(),
            provider_instances: Vec::new(),
            provider_instances_fetched: false,
            add_provider: None,
            remove_instance: None,
            edit_instance: None,
            sign_in: None,
            projects: Vec::new(),
            threads: Vec::new(),
            show_archived: false,
            selected_thread: None,
            snapshot: None,
            side_pane: None,
            side_snapshot: None,
            side_composer: String::new(),
            composer_pick: None,

            last_snapshot_at: None,
            last_threads_at: None,
            streamed_thread: None,
            stream_retry_at: None,
            stream_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            window_size_saved: None,
            window_saved_at: None,
            skills: Vec::new(),
            skills_fetched: false,
            mcp_servers: Vec::new(),
            mcp_configured: Vec::new(),
            mcp_form: None,
            mcp_removing: None,
            mcp_pending_remove: None,
            mcp_fetched: false,
            composer_files_list: Vec::new(),
            composer_files_thread: None,
            composer_files_fetched: false,
            composer_files_sub: Vec::new(),
            composer_files_sub_dir: String::new(),
            streamed_terminal: None,
            terminal_retry_at: None,
            terminal_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            run_diff: None,
            pull_diff: None,
            pull_diff_error: None,
            run_diff_for: None,
            run_diff_error: None,
            awareness: Vec::new(),
            awareness_seen_id: 0,
            awareness_initialized: false,
            awareness_registered: false,
            awareness_last_at: None,
            awareness_open: false,
            awareness_error: None,
            new_project_path: String::new(),
            new_project_name: String::new(),
            new_thread_project: None,
            new_thread_title: String::new(),
            new_thread_provider: "codex".into(),
            new_thread_model: String::new(),
            new_thread_writable: false,
            new_thread_branch: String::new(),
            settings_title: String::new(),
            settings_provider: String::new(),
            settings_model: String::new(),
            settings_effort: String::new(),
            settings_writable: false,
            connection_generation: 0,
            settings_seeded_for: None,
            composer: String::new(),
            pending_send_text: None,
            composer_focus: false,
            workspace_tab: WorkspaceTab::Chat,
            header_details_open: false,
            header_terminal_open: false,
            header_workspace_open: false,
            composer_edit_focused: false,
            sidebar_visible: true,
            sidebar_search: String::new(),
            sidebar_drag_project: None,
            thread_menu_opened_at: None,
            sidebar_search_index: 0,
            sidebar_search_focused: false,
            settled_threads: Vec::new(),
            usage: None,
            page: WorkspacePage::Thread,
            settings_section: SettingsSection::General,
            schedules: Vec::new(),
            schedules_error: None,
            new_schedule_thread: None,
            new_schedule_prompt: String::new(),
            new_schedule_interval: 0,
            schedule_history: None,
            devices: Vec::new(),
            pairings: Vec::new(),
            access_error: None,
            guest_share_link: None,
            guest_share_error: None,
            composer_files: Vec::new(),
            composer_file_drafts: HashMap::new(),
            composer_image_pending: false,
            workspace_epoch: 0,
            message_images: HashMap::new(),
            message_images_loading: 0,
            composer_attach_open: false,
            composer_attach_pending: None,
            composer_attach_armed: false,
            optimistic_running: None,
            archive_armed: false,
            unpin_armed: false,
            server_settings: None,
            settings_error: None,
            connect_link: None,
            connect_reachability: None,
            connect_error: None,
            pairing_label: String::new(),
            pairing_access: "operator".to_string(),
            pairing_code: None,
            project_remove_confirm: None,
            keybindings: Vec::new(),
            keybindings_fetched: false,
            keybindings_filter: String::new(),
            system_dark: false,
            system_checked: None,
            diagnostics: None,
            diagnostics_fetched: false,
            linked_issues: Vec::new(),
            linked_issues_loaded: false,
            linked_issues_thread: None,
            update: None,
            usage_days: 7,
            settled_shelf_expanded: false,
            sidebar_form: None,
            thread_history: Vec::new(),
            thread_history_index: 0,
            git_view: None,
            git_thread: None,
            git_stage_path: String::new(),
            git_branch: String::new(),
            git_branch_list: String::new(),
            git_commit_message: String::new(),
            git_output: None,
            files_path: ".".to_owned(),
            files_entries: Vec::new(),
            files_loaded_thread: None,
            files_goto: String::new(),
            files_message: None,
            current_file_path: None,
            current_file_text: String::new(),
            current_file_loaded_text: String::new(),
            current_file_revision: String::new(),
            terminal_session: None,
            terminal_loaded_thread: None,
            terminal_grid: None,
            terminal_pending_keys: String::new(),
            terminal_sent_size: None,
            terminal_input: String::new(),
            terminal_command: String::new(),
            terminal_command_output: None,
            last_terminal_at: None,
            forge_info: None,
            forge_reviews: Vec::new(),
            forge_issues: Vec::new(),
            forge_reviews_error: None,
            forge_issues_error: None,
            forge_loaded_thread: None,
            forge_review_title: String::new(),
            forge_review_body: String::new(),
            forge_review_base: String::new(),
            forge_review_draft: false,
            forge_issue_title: String::new(),
            forge_issue_body: String::new(),
            forge_created_url: None,
        }
    }

    fn busy(&self, key: &'static str) -> bool {
        self.pending.contains(key)
    }

    /// Requests may be issued once a URL has been validated and a token
    /// resolution attempt has completed.
    fn ready(&self) -> bool {
        self.origin.is_some()
            && self.token_source != TokenSource::Unresolved
            && !self.busy("connect")
    }

    /// Sending only needs a resolved server and token. `ready()` also refuses
    /// while a connect attempt is in flight, which left the composer accepting
    /// text and then silently refusing to send whenever the app happened to be
    /// reconnecting.
    fn sendable(&self) -> bool {
        // A server with no token configured hands the client TokenSource::None
        // and no token at all, which is a working connection: the send probe
        // showed origin=true, connected=true, token=false, source=None on a
        // thread the API accepted prompts for. Requiring a token here made the
        // composer refuse to send against exactly those servers.
        self.origin.is_some()
            && self.connected
            && self.token_source != TokenSource::Unresolved
    }

    fn set_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
        self.notice = None;
    }

    fn spawn(&self, ctx: &egui::Context, command: Command) {
        spawn_command(
            &self.handle,
            self.client.clone(),
            self.tx.clone(),
            ctx.clone(),
            command,
        );
    }

    /// Validate the URL shown in the top bar and (re)connect: resolve the
    /// token, then fetch providers, projects, and threads.
    /// Localized message for the active catalog locale.
    fn tr(&self, id: &str) -> String {
        workbench::i18n::t(self.locale, id)
    }

    /// T3's run and thread statuses come from the catalog; a status the
    /// catalog does not know falls back to the server's own word rather than
    /// an empty cell.
    fn status_label(&self, status: &str) -> String {
        match status {
            "completed" => self.tr("3c2aefa4cde218b7"),
            "failed" => self.tr("bfec903268f98568"),
            "running" => self.tr("ee09132fd00f7052"),
            "idle" => self.tr("89052811c1c99cf6"),
            _ => status.to_owned(),
        }
    }

    /// Apply a language choice: switch immediately, persist it in
    /// `<data-dir>/language`, and mirror it to the server settings
    /// (`server.updateSettings`) when connected.
    fn apply_language(&mut self, ctx: &egui::Context, language: String) {
        self.language_setting = language.clone();
        self.language_explicit = true;
        self.locale = workbench::i18n::resolve_setting(
            Some(&language),
            &workbench::i18n::host_locales_from_env(),
        );
        let _ = std::fs::write(
            self.local_data_dir.join("language"),
            format!("{language}\n"),
        );
        if self.connected && !self.busy("language_save") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("language_save");
                self.spawn(
                    ctx,
                    Command::LanguageSave {
                        origin,
                        token: self.token.clone(),
                        language,
                    },
                );
            }
        }
    }

    fn connect(&mut self, ctx: &egui::Context) {
        if self.busy("connect") {
            return;
        }
        match validate_server_url(&self.server_url) {
            Err(message) => {
                self.connected = false;
                self.set_error(message);
            }
            Ok(origin) => {
                self.origin = Some(origin.clone());
                self.token = None;
                self.token_source = TokenSource::Unresolved;
                self.connected = false;
                self.language_fetched = false;
                self.connection_generation = self.connection_generation.wrapping_add(1);
                self.composer_files.clear();
                self.composer_file_drafts.clear();
                self.pending.remove("send");
                self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
                self.message_images.clear();
                self.message_images_loading = 0;
                self.composer_image_pending = false;
                self.thread_history.clear();
                self.thread_history_index = 0;
                self.error = None;
                self.notice = None;
                self.pending.insert("connect");
                self.spawn(
                    ctx,
                    Command::Connect {
                        origin,
                        typed_token: self.typed_token.clone(),
                        token_path: self.token_path.clone(),
                        archived: self.show_archived,
                    },
                );
            }
        }
    }

    fn current_profile_label(&self) -> String {
        if let Some(profile) = self
            .connections
            .find(&self.server_url.trim(), &self.token_path.trim())
        {
            return profile.label.clone();
        }
        match self.connections.active_profile() {
            Some(profile) => profile.label.clone(),
            None => "Custom".to_string(),
        }
    }

    fn save_current_profile(&mut self) {
        if let Err(message) = validate_server_url(&self.server_url) {
            self.set_error(message);
            return;
        }
        let label = {
            let trimmed = self.new_profile_label.trim();
            if trimmed.is_empty() {
                default_profile_label(&self.server_url)
            } else {
                trimmed.to_string()
            }
        };
        let stored = self.connections.upsert(ConnectionProfile {
            label,
            url: self.server_url.trim().to_string(),
            token_file: self.token_path.trim().to_string(),
        });
        self.connections.active = Some(stored.clone());
        match self.connections.save(&self.local_data_dir) {
            Ok(()) => {
                self.new_profile_label.clear();
                self.notice = Some(format!("Saved server profile {stored}"));
            }
            Err(error) => self.set_error(format!("Could not save server profiles: {error}")),
        }
    }

    fn select_profile(&mut self, ctx: &egui::Context, label: &str) {
        let Some(profile) = self
            .connections
            .profiles
            .iter()
            .find(|p| p.label == label)
            .cloned()
        else {
            return;
        };
        self.server_url = profile.url.clone();
        if !profile.token_file.is_empty() {
            self.token_path = profile.token_file.clone();
        }
        self.connections.active = Some(profile.label.clone());
        let _ = self.connections.save(&self.local_data_dir);
        self.connect(ctx);
    }

    fn remove_current_profile(&mut self) {
        let label = self.current_profile_label();
        if label == "Custom" {
            return;
        }
        self.connections.remove(&label);
        match self.connections.save(&self.local_data_dir) {
            Ok(()) => self.notice = Some(format!("Removed server profile {label}")),
            Err(error) => self.set_error(format!("Could not save server profiles: {error}")),
        }
    }

    /// Managed-start configuration from the current URL/bin/data-dir
    /// fields. Fails with the reason remote/HTTPS URLs are not spawned.
    fn local_config(&self) -> std::result::Result<LocalServerConfig, String> {
        let origin = loopback_http_origin(&self.server_url)?;
        LocalServerConfig::new(
            self.local_server_bin.clone(),
            self.local_data_dir.clone(),
            &origin,
        )
    }

    /// A managed-local app that adopted a server it did not spawn has no
    /// way in: the only token it holds belongs to its own data directory,
    /// so Connect can answer nothing but 401 and retrying never clears it.
    /// Move to a port derived from the data directory, where this app can
    /// run (or re-adopt) its own server, instead of leaving the person
    /// stuck. Derived rather than random so a restart reuses the server the
    /// previous session left running.
    fn retry_on_adopted_server(&mut self, message: &str, ctx: &egui::Context) -> bool {
        if !self.local_enabled
            || !matches!(self.local_status, LocalStatus::External(_))
            || self.local_port_fallbacks >= 4
            || !message.contains("401")
        {
            return false;
        }
        let next = format!(
            "http://127.0.0.1:{}",
            local_fallback_port(&self.local_data_dir)
        );
        if self.server_url.trim_end_matches('/') == next {
            return false;
        }
        let adopted = self.server_url.trim_end_matches('/').to_owned();
        self.local_port_fallbacks += 1;
        self.server_url = next.clone();
        self.token_path = self
            .local_data_dir
            .join("access-token")
            .display()
            .to_string();
        self.typed_token.clear();
        self.origin = None;
        self.token = None;
        self.local_status = LocalStatus::NotStarted;
        self.error = None;
        self.notice = Some(format!(
            "Another server was already using {adopted} and it belongs to a different data directory, so this app cannot sign in to it. Running its own server on {next} instead."
        ));
        self.start_local(ctx);
        true
    }

    fn start_local(&mut self, ctx: &egui::Context) {
        if self.busy("local_start") || self.busy("local_stop") || self.local_server.is_some() {
            return;
        }
        match self.local_config() {
            Err(message) => {
                self.local_status = LocalStatus::Failed(message.clone());
                self.set_error(message);
            }
            Ok(config) => {
                self.local_status = LocalStatus::Starting;
                self.error = None;
                self.notice = None;
                self.pending.insert("local_start");
                self.spawn(ctx, Command::StartLocal { config });
            }
        }
    }

    fn stop_local(&mut self, ctx: &egui::Context) {
        if self.busy("local_stop") {
            return;
        }
        let Some(server) = self.local_server.take() else {
            return;
        };
        self.local_status = LocalStatus::Stopping;
        self.pending.insert("local_stop");
        let pid = server.pid();
        let tx = self.tx.clone();
        self.handle.spawn_blocking(move || {
            let mut server = server;
            let result = server.stop();
            let _ = tx.send(Msg::LocalStopped { pid, result });
        });
        ctx.request_repaint();
    }

    /// Notice an unexpected exit of the owned child (crash) between
    /// frames. No automatic restart: report it with the captured log
    /// tail so the user can restart deliberately.
    fn poll_local_exit(&mut self) {
        let exited = self
            .local_server
            .as_mut()
            .and_then(ManagedLocalServer::poll_exit);
        if let Some(exit) = exited {
            let logs = self
                .local_server
                .as_ref()
                .map_or_else(Vec::new, ManagedLocalServer::logs);
            let tail = if logs.is_empty() {
                String::new()
            } else {
                let start = logs.len().saturating_sub(10);
                format!("\nLast server output:\n{}", logs[start..].join("\n"))
            };
            self.local_server = None;
            self.connected = false;
            let message = format!("Managed local server exited unexpectedly: {exit}{tail}");
            self.local_status = LocalStatus::Failed(message.clone());
            self.set_error(message);
        }
    }

    /// Graceful stop on app exit (also the `Drop` backstop's job).
    fn shutdown_local_server(&mut self) {
        if let Some(mut server) = self.local_server.take() {
            let _ = server.stop();
        }
    }

    fn fetch_update(&mut self, ctx: &egui::Context) {
        if self.busy("update") || self.busy("connect") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("update");
        self.spawn(
            ctx,
            Command::Update {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn update_behind(&self) -> Option<(String, Option<String>)> {
        let value = self.update.as_ref()?;
        if !value.get("behind").and_then(|v| v.as_bool()).unwrap_or(false) {
            return None;
        }
        let latest = value
            .get("latest")
            .and_then(|v| v.as_str())
            .unwrap_or("a newer release")
            .to_owned();
        let url = value.get("url").and_then(|v| v.as_str()).map(str::to_owned);
        Some((latest, url))
    }

    fn fetch_linked_issues(&mut self, ctx: &egui::Context) {
        if self.linked_issues_thread != self.selected_thread {
            self.linked_issues_thread = self.selected_thread;
            self.linked_issues.clear();
        }
        if self.busy("linked_issues") {
            return;
        }
        let (Some(origin), Some(thread_id)) = (self.origin.clone(), self.selected_thread) else {
            return;
        };
        self.pending.insert("linked_issues");
        self.spawn(
            ctx,
            Command::LinkedIssues {
                origin,
                token: self.token.clone(),
                thread_id,
                link: None,
                unlink: None,
            },
        );
    }

    fn link_issue_to_thread(
        &mut self,
        ctx: &egui::Context,
        thread_id: i64,
        scope: String,
        key: String,
        title: String,
    ) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("linked_issues");
        self.spawn(
            ctx,
            Command::LinkedIssues {
                origin,
                token: self.token.clone(),
                thread_id,
                link: Some((scope, key, title)),
                unlink: None,
            },
        );
    }

    fn unlink_issue_from_thread(&mut self, ctx: &egui::Context, thread_id: i64, link_id: i64) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("linked_issues");
        self.spawn(
            ctx,
            Command::LinkedIssues {
                origin,
                token: self.token.clone(),
                thread_id,
                link: None,
                unlink: Some(link_id),
            },
        );
    }

    fn fetch_diagnostics(&mut self, ctx: &egui::Context) {
        if self.busy("diagnostics") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("diagnostics");
        self.spawn(
            ctx,
            Command::Diagnostics {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn fetch_keybindings(&mut self, ctx: &egui::Context) {
        if self.busy("keybindings") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("keybindings");
        self.spawn(
            ctx,
            Command::Keybindings {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn fetch_provider_instances(&mut self, ctx: &egui::Context) {
        if self.busy("provider_instances") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("provider_instances");
        self.spawn(
            ctx,
            Command::ProviderInstances {
                origin,
                token: self.token.clone(),
            },
        );
    }

    /// Write the wizard's draft through `POST /api/v1/provider-instances`.
    fn create_provider_instance(&mut self, ctx: &egui::Context) {
        if self.busy("provider_instance_create") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            if let Some(draft) = self.add_provider.as_mut() {
                draft.error = Some("Connect to the server first.".to_string());
            }
            return;
        };
        let Some(draft) = self.add_provider.clone() else {
            return;
        };
        let instance_id = draft.resolved_instance_id();
        if let Some(error) = validate_instance_id(&instance_id, &self.taken_instance_ids()) {
            if let Some(draft) = self.add_provider.as_mut() {
                draft.error = Some(error);
            }
            return;
        }
        let mut instance = serde_json::Map::new();
        instance.insert("driver".into(), Value::String(draft.driver.clone()));
        instance.insert("enabled".into(), Value::Bool(true));
        let label = draft.label.trim();
        if !label.is_empty() {
            instance.insert("displayName".into(), Value::String(label.to_string()));
        }
        let environment: Vec<Value> = draft
            .environment
            .iter()
            .filter_map(|(name, value)| {
                let name = name.trim();
                let value = value.trim();
                if name.is_empty() && value.is_empty() {
                    return None;
                }
                Some(serde_json::json!({ "name": name, "value": value }))
            })
            .collect();
        if !environment.is_empty() {
            instance.insert("environment".into(), Value::Array(environment));
        }
        let body = serde_json::json!({
            "operation": "create",
            "instanceId": instance_id,
            "instance": Value::Object(instance),
        });
        self.pending.insert("provider_instance_create");
        self.spawn(
            ctx,
            Command::ProviderInstanceCreate {
                origin,
                token: self.token.clone(),
                body,
            },
        );
    }

    /// Remove a stored account through the same route the wizard writes to.
    fn remove_provider_instance(&mut self, ctx: &egui::Context, id: &str) {
        if self.busy("provider_instance_mutate") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            self.error = Some("Connect to the server first.".to_string());
            return;
        };
        let body = serde_json::json!({ "operation": "remove", "instanceId": id });
        self.pending.insert("provider_instance_mutate");
        self.spawn(
            ctx,
            Command::ProviderInstanceMutate {
                origin,
                token: self.token.clone(),
                body,
            },
        );
    }

    /// Open the edit dialog on a stored account, from the row the server sent.
    fn open_edit_instance(&mut self, id: &str) {
        let Some(instance) = self
            .provider_instances
            .iter()
            .find(|instance| instance.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
        else {
            return;
        };
        let mut base = instance.as_object().cloned().unwrap_or_default();
        for computed in ["id", "available", "auth", "unreadableEnvironment"] {
            base.remove(computed);
        }
        let mut environment: Vec<(String, String)> = Vec::new();
        let mut redacted: Vec<String> = Vec::new();
        if let Some(entries) = instance.get("environment").and_then(Value::as_array) {
            for entry in entries {
                let Some(name) = entry.get("name").and_then(Value::as_str) else {
                    continue;
                };
                // A value the server redacted comes back as "": the field stays
                // empty here so saving an untouched row writes nothing over it.
                let value = entry.get("value").and_then(Value::as_str).unwrap_or_default();
                if entry.get("valueRedacted").and_then(Value::as_bool) == Some(true) {
                    redacted.push(name.to_string());
                }
                environment.push((name.to_string(), value.to_string()));
            }
        }
        let label = instance
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.edit_instance = Some(EditInstanceDraft {
            id: id.to_string(),
            label,
            base,
            environment,
            redacted,
            error: None,
        });
    }

    /// Write the edit back as an upsert: the stored fields as they came, with
    /// the label and the environment replaced by what the dialog now says.
    fn save_provider_instance(&mut self, ctx: &egui::Context) {
        if self.busy("provider_instance_mutate") {
            return;
        }
        let Some(draft) = self.edit_instance.clone() else {
            return;
        };
        let Some(origin) = self.origin.clone() else {
            if let Some(draft) = self.edit_instance.as_mut() {
                draft.error = Some("Connect to the server first.".to_string());
            }
            return;
        };
        let mut instance = draft.base.clone();
        let label = draft.label.trim();
        if label.is_empty() {
            instance.remove("displayName");
        } else {
            instance.insert("displayName".into(), Value::String(label.to_string()));
        }
        let environment: Vec<Value> = draft
            .environment
            .iter()
            .filter_map(|(name, value)| {
                let name = name.trim();
                if name.is_empty() {
                    return None;
                }
                // Blank is the server's "keep what is stored": a value this
                // dialog never saw must not be written over.
                Some(serde_json::json!({ "name": name, "value": value.trim() }))
            })
            .collect();
        if environment.is_empty() {
            instance.remove("environment");
        } else {
            instance.insert("environment".into(), Value::Array(environment));
        }
        let body = serde_json::json!({
            "operation": "upsert",
            "instanceId": draft.id,
            "instance": Value::Object(instance),
        });
        self.pending.insert("provider_instance_mutate");
        self.spawn(
            ctx,
            Command::ProviderInstanceMutate {
                origin,
                token: self.token.clone(),
                body,
            },
        );
    }

    /// Ids an instance may not take: every provider's own id (a shadowing
    /// instance would change what a thread naming that provider runs) and
    /// every instance already stored.
    fn taken_instance_ids(&self) -> Vec<String> {
        let mut taken: Vec<String> = self.providers.iter().map(|p| p.id.clone()).collect();
        for instance in &self.provider_instances {
            if let Some(id) = instance.get("id").and_then(Value::as_str) {
                taken.push(id.to_string());
            }
        }
        taken
    }

    fn fetch_usage(&mut self, ctx: &egui::Context) {
        if self.busy("usage") || self.busy("connect") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("usage");
        self.spawn(
            ctx,
            Command::Usage {
                origin,
                token: self.token.clone(),
                days: self.usage_days,
            },
        );
    }

    /// T3's `/side`: split a side chat off the thread in view. The server owns
    /// the new thread; the desktop opens it and keeps it out of the thread
    /// list, the way T3 keeps a side chat beside its parent rather than in it.
    fn open_side(&mut self, ctx: &egui::Context) {
        if self.busy("side_open") {
            return;
        }
        let (Some(origin), Some(thread_id)) = (self.origin.clone(), self.selected_thread) else {
            return;
        };
        if std::env::var_os("WB_SIDE_DEBUG").is_some() {
            eprintln!("side: spawning open for thread {thread_id}");
        }
        self.pending.insert("side_open");
        self.spawn(
            ctx,
            Command::OpenSide {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn refresh_lists(&mut self, ctx: &egui::Context) {
        if self.busy("connect") || self.busy("lists") {
            return;
        }
        if self.origin.is_none() {
            self.connect(ctx);
            return;
        }
        if self.token_source == TokenSource::Unresolved {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("lists");
        self.spawn(
            ctx,
            Command::RefreshLists {
                origin,
                token: self.token.clone(),
                archived: self.show_archived,
            },
        );
    }

    fn fetch_threads(&mut self, ctx: &egui::Context) {
        if self.busy("threads") || self.busy("connect") || self.busy("lists") {
            return;
        }
        if !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("threads");
        self.last_threads_at = Some(Instant::now());
        self.spawn(
            ctx,
            Command::Threads {
                origin,
                token: self.token.clone(),
                archived: self.show_archived,
            },
        );
    }

    fn fetch_side_snapshot(&mut self, ctx: &egui::Context, thread_id: i64) {
        if self.busy("side_snapshot") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("side_snapshot");
        self.spawn(
            ctx,
            Command::SideSnapshot {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn fetch_snapshot(&mut self, ctx: &egui::Context, thread_id: i64) {
        if let Some(side) = self.side_pane {
            self.fetch_side_snapshot(ctx, side);
        }
        if self.busy("snapshot") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("snapshot");
        if std::env::var_os("WB_STREAM_DEBUG").is_some() {
            eprintln!("poll: snapshot thread={thread_id}");
        }
        self.last_snapshot_at = Some(Instant::now());
        self.spawn(
            ctx,
            Command::Snapshot {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn fetch_run_diff(&mut self, ctx: &egui::Context, thread_id: i64, run_id: i64) {
        if self.busy("run_diff") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("run_diff");
        self.spawn(
            ctx,
            Command::RunDiff {
                origin,
                token: self.token.clone(),
                thread_id,
                run_id,
            },
        );
    }

    fn fetch_pull_diff(
        &mut self,
        ctx: &egui::Context,
        project_id: i64,
        repository: String,
        number: i64,
    ) {
        if self.busy("pull_diff") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("pull_diff");
        self.spawn(
            ctx,
            Command::PullDiff {
                origin,
                token: self.token.clone(),
                project_id,
                repository,
                number,
            },
        );
    }

    fn restore_run(&mut self, ctx: &egui::Context, thread_id: i64, run_id: i64) {
        if self.busy("restore_run") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("restore_run");
        self.spawn(
            ctx,
            Command::RestoreRun {
                origin,
                token: self.token.clone(),
                thread_id,
                run_id,
            },
        );
    }

    fn mutate(&mut self, ctx: &egui::Context, spec: MutationSpec) {
        let key = spec.kind.key();
        if self.busy(key) {
            return;
        }
        if !self.ready() {
            self.set_error("Not connected. Fix the server URL/token above and click Connect.");
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert(key);
        self.spawn(
            ctx,
            Command::Mutate {
                origin,
                token: self.token.clone(),
                spec: Box::new(spec),
            },
        );
    }

    /// The branch a worktree thread is checked out on.
    ///
    /// A thread is in a worktree when its working directory is not the
    /// project's own path. The branch comes from the git view's status line
    /// (`## <branch>`); a detached HEAD has no branch to name, so it returns
    /// nothing rather than a placeholder.
    fn worktree_branch(&self, thread: &Thread) -> Option<String> {
        let project = self
            .projects
            .iter()
            .find(|project| project.id == thread.project_id)?;
        if project.path == thread.cwd {
            return None;
        }
        let view = self
            .git_view
            .as_ref()
            .filter(|_| self.git_thread == Some(thread.id))?;
        let line = view.status.lines().find(|line| line.starts_with("## "))?;
        let name = line.trim_start_matches("## ").split("...").next()?.trim();
        if name.is_empty() || name == "HEAD" {
            None
        } else {
            Some(name.to_owned())
        }
    }

    fn fetch_git(&mut self, ctx: &egui::Context, thread_id: i64) {
        if self.busy("git_view") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("git_view");
        self.spawn(
            ctx,
            Command::GitView {
                origin,
                token: self.token.clone(),
                thread_id,
                ignore_whitespace: self
                    .server_settings
                    .as_ref()
                    .and_then(|settings| settings.get("diffIgnoreWhitespace"))
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
            },
        );
    }

    /// Stage a composer attachment, with the server's own limits checked here
    /// so a file it would refuse is explained instead of sent and bounced.
    fn stage_composer_attachment(&mut self, name: String, text: String) {
        let items: Vec<_> = self.composer_files.iter().filter(|file| file.thumbnail.is_none()).collect();
        let total: usize = items.iter().map(|file| file.bytes.len()).sum();
        if items.len() >= 10 {
            self.set_error("Attach at most 10 text files.");
        } else if text.len() > 32 * 1024 {
            self.set_error(format!(
                "`{name}` is too large; one attachment may contain at most 32 KiB."
            ));
        } else if total + text.len() > 48 * 1024 {
            self.set_error("Attachments together are too large; 48 KiB in total.".to_string());
        } else {
            self.composer_files.push(ComposerFile { name, bytes: text.into_bytes(), mime: "text/plain; charset=utf-8", thumbnail: None });
        }
    }

    fn stage_composer_image(&mut self, ctx: &egui::Context, name: String, bytes: Vec<u8>) -> Result<()> {
        use workbench::composer_image::{MAX_IMAGE_FILES, MAX_IMAGE_TOTAL_BYTES, image_mime};
        let images: Vec<_> = self.composer_files.iter().filter(|file| file.thumbnail.is_some()).collect();
        ensure!(images.len() < MAX_IMAGE_FILES, "Attach at most {MAX_IMAGE_FILES} images");
        ensure!(images.iter().map(|file| file.bytes.len()).sum::<usize>() + bytes.len() <= MAX_IMAGE_TOTAL_BYTES,
            "Images together may be at most 1.5 MiB");
        let mime = image_mime(&bytes)?;
        let thumb = image_thumb(&bytes)?;
        let thumbnail = Some(ctx.load_texture(&name, thumb, egui::TextureOptions::LINEAR));
        self.composer_files.push(ComposerFile { name, bytes, mime, thumbnail });
        Ok(())
    }

    fn stage_dropped_file(&mut self, ctx: &egui::Context, path: &std::path::Path) -> Result<()> {
        let (name, bytes, image) = read_composer_file(path)?;
        if image {
            self.stage_composer_image(ctx, name, bytes)?;
        } else {
            let text = String::from_utf8(bytes)
                .context("Attach a UTF-8 text file or a PNG or JPEG image")?;
            self.stage_composer_attachment(name, text);
        }
        Ok(())
    }

    /// Open the OS file dialog for the paperclip. The chooser runs on its own
    /// thread: a modal pick on the paint thread freezes the window behind it,
    /// and T3's window stays alive while its chooser is up. The chosen paths
    /// come back through the channel and are staged on a later frame.
    fn pick_composer_files(&mut self, ctx: &egui::Context) {
        if self.composer_pick.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Attach files")
                .pick_files()
                .unwrap_or_default();
            let _ = tx.send(picked);
        });
        self.composer_pick = Some(rx);
        ctx.request_repaint();
    }

    /// Collect a chooser's answer, if it has one, without blocking the frame.
    fn poll_composer_pick(&mut self, ctx: &egui::Context) {
        let Some(received) = self.composer_pick.as_ref().map(|rx| rx.try_recv()) else {
            return;
        };
        match received {
            Ok(paths) => {
                self.composer_pick = None;
                for path in paths {
                    if let Err(error) = self.stage_dropped_file(ctx, &path) {
                        self.set_error(format!("{error:#}"));
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                // The chooser is still up: keep painting behind it.
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.composer_pick = None,
        }
    }

    /// Register (or update) this desktop as an awareness device, so the server
    /// creates a delivery for the phases it asked for and none for the rest.
    fn register_awareness_device(&mut self, ctx: &egui::Context) {
        if !self.ready() || self.busy("awareness_register") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let body = serde_json::json!({
            "deviceId": self.desk.awareness_device_id,
            "label": "Gravel desktop",
            "platform": "web",
            "preferences": {
                "liveActivitiesEnabled": false,
                "notificationsEnabled": self.desk.in_app_notifications,
                "notifyOnApproval": self.desk.notify_on_approval,
                "notifyOnInput": self.desk.notify_on_input,
                "notifyOnCompletion": self.desk.notify_on_completion,
                "notifyOnFailure": self.desk.notify_on_failure,
            },
        });
        self.pending.insert("awareness_register");
        self.spawn(
            ctx,
            Command::AwarenessRegister {
                origin,
                token: self.token.clone(),
                body,
            },
        );
    }

    fn fetch_files(&mut self, ctx: &egui::Context, thread_id: i64, path: String, file: bool) {
        if self.busy("files") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("files");
        self.spawn(
            ctx,
            Command::FileContent {
                origin,
                token: self.token.clone(),
                thread_id,
                path,
                file,
            },
        );
    }

    fn fetch_terminal(&mut self, ctx: &egui::Context, thread_id: i64) {
        if self.busy("terminal_get") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("terminal_get");
        self.spawn(
            ctx,
            Command::TerminalGet {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn fetch_schedule_runs(&mut self, ctx: &egui::Context, schedule_id: i64) {
        if self.busy("schedule_runs") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("schedule_runs");
        self.spawn(
            ctx,
            Command::ScheduleRuns {
                origin,
                token: self.token.clone(),
                schedule_id,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_action(
        &mut self,
        ctx: &egui::Context,
        kind: ScheduleActionKind,
        thread_id: i64,
        schedule_id: i64,
        prompt: &str,
        delay_seconds: i64,
        interval_seconds: i64,
    ) {
        if self.busy(kind.key()) || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert(kind.key());
        self.spawn(
            ctx,
            Command::ScheduleAction {
                origin,
                token: self.token.clone(),
                kind,
                thread_id,
                schedule_id,
                prompt: prompt.to_owned(),
                delay_seconds,
                interval_seconds,
            },
        );
    }

    fn fetch_server_settings(&mut self, ctx: &egui::Context) {
        if self.busy("settings") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("settings");
        self.spawn(
            ctx,
            Command::SettingsRead {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn set_server_setting(
        &mut self,
        ctx: &egui::Context,
        key: &str,
        value: serde_json::Value,
    ) {
        if self.busy("settings") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("settings");
        self.spawn(
            ctx,
            Command::SettingsWrite {
                origin,
                token: self.token.clone(),
                key: key.to_string(),
                value,
            },
        );
    }

    fn create_guest_share(&mut self, ctx: &egui::Context, thread_id: i64) {
        if self.busy("guest_share") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("guest_share");
        self.guest_share_error = None;
        self.spawn(
            ctx,
            Command::GuestShare {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn fetch_connect(&mut self, ctx: &egui::Context, probe: bool) {
        if self.busy("connect") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("connect");
        self.spawn(
            ctx,
            Command::ConnectRead {
                origin,
                token: self.token.clone(),
                probe,
            },
        );
    }

    fn set_connect_prefs(&mut self, ctx: &egui::Context, publish: bool, hold: bool) {
        if self.busy("connect") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("connect");
        self.spawn(
            ctx,
            Command::ConnectPrefs {
                origin,
                token: self.token.clone(),
                publish,
                hold,
            },
        );
    }

    fn fetch_access(&mut self, ctx: &egui::Context) {
        if self.busy("access") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("access");
        self.spawn(
            ctx,
            Command::Access {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn access_action(
        &mut self,
        ctx: &egui::Context,
        kind: AccessActionKind,
        id: i64,
        label: &str,
        access: &str,
    ) {
        if self.busy(kind.key()) || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert(kind.key());
        self.spawn(
            ctx,
            Command::AccessAction {
                origin,
                token: self.token.clone(),
                kind,
                id,
                label: label.to_owned(),
                access: access.to_owned(),
            },
        );
    }

    fn fetch_schedules(&mut self, ctx: &egui::Context) {
        if self.busy("schedules") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("schedules");
        self.spawn(
            ctx,
            Command::Schedules {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn fetch_forge(&mut self, ctx: &egui::Context, thread_id: i64) {
        if self.busy("forge_list") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("forge_list");
        self.spawn(
            ctx,
            Command::ForgeList {
                origin,
                token: self.token.clone(),
                thread_id,
            },
        );
    }

    fn workspace_mutate(&mut self, ctx: &egui::Context, spec: WorkspaceSpec) {
        let key = spec.kind.key();
        if self.busy(key) {
            return;
        }
        if !self.ready() {
            self.set_error("Not connected. Fix the server URL/token above and click Connect.");
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert(key);
        self.spawn(
            ctx,
            Command::WorkspaceMutate {
                origin,
                token: self.token.clone(),
                spec: Box::new(spec),
            },
        );
    }

    fn apply_terminal_snapshot(&mut self, snapshot: Option<TerminalSnapshotData>) {
        match snapshot.as_ref() {
            Some(session) => {
                let grid = self.terminal_grid.get_or_insert_with(|| {
                    TerminalGrid::new(TERMINAL_DEFAULT_ROWS, TERMINAL_DEFAULT_COLS)
                });
                grid.sync(&session.text);
            }
            None => {
                self.terminal_grid = None;
                self.terminal_sent_size = None;
            }
        }
        self.terminal_session = snapshot;
    }

    /// Clear every workspace panel's data and forms (but keep the chosen
    /// tab). Called when the selected thread or the server changes so one
    /// thread's Git/Files/Terminal state can never leak into another's.
    fn reset_workspace_data(&mut self) {
        self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
        self.message_images.clear();
        self.message_images_loading = 0;
        self.composer_image_pending = false;
        self.composer_attach_pending = None;
        self.composer_attach_open = false;
        self.git_view = None;
        self.git_thread = None;
        self.git_stage_path.clear();
        self.git_commit_message.clear();
        self.git_output = None;
        self.git_branch.clear();
        self.git_branch_list.clear();
        self.files_path = ".".to_owned();
        self.files_entries.clear();
        self.files_loaded_thread = None;
        self.files_goto.clear();
        self.files_message = None;
        self.current_file_path = None;
        self.current_file_text.clear();
        self.current_file_loaded_text.clear();
        self.current_file_revision.clear();
        self.terminal_session = None;
        self.terminal_loaded_thread = None;
        self.terminal_grid = None;
        self.terminal_pending_keys.clear();
        self.terminal_sent_size = None;
        self.terminal_input.clear();
        self.terminal_command.clear();
        self.terminal_command_output = None;
        self.last_terminal_at = None;
        self.forge_info = None;
        self.forge_reviews.clear();
        self.forge_issues.clear();
        self.forge_reviews_error = None;
        self.forge_issues_error = None;
        self.forge_loaded_thread = None;
        self.forge_review_title.clear();
        self.forge_review_body.clear();
        self.forge_review_base.clear();
        self.forge_review_draft = false;
        self.forge_issue_title.clear();
        self.forge_issue_body.clear();
        self.forge_created_url = None;
    }

    /// Load the visible workspace tab's data for a thread once. Called on
    /// tab switches and thread selection, never per frame, so a failing
    /// load does not turn into a retry loop (panels have Refresh buttons).
    fn ensure_workspace_loaded(&mut self, ctx: &egui::Context, thread_id: i64) {
        match self.workspace_tab {
            // The Chat header names the worktree's branch, which comes from
            // the git view's status line, so the view is loaded here as well.
            WorkspaceTab::Chat => {
                if self.git_thread != Some(thread_id) {
                    self.fetch_git(ctx, thread_id);
                }
            }
            WorkspaceTab::Git if self.git_thread != Some(thread_id) => {
                self.fetch_git(ctx, thread_id);
            }
            WorkspaceTab::Files if self.files_loaded_thread != Some(thread_id) => {
                let path = self.files_path.clone();
                self.fetch_files(ctx, thread_id, path, false);
            }
            WorkspaceTab::Terminal if self.terminal_loaded_thread != Some(thread_id) => {
                self.fetch_terminal(ctx, thread_id);
            }
            WorkspaceTab::SourceControl if self.forge_loaded_thread != Some(thread_id) => {
                self.fetch_forge(ctx, thread_id);
            }
            // The Pull request tab lists the thread's pull requests, so it
            // needs the same forge read the Source control tab does. It had
            // no arm here, so opening it directly showed "No open pull
            // requests" until Source control had been opened once.
            WorkspaceTab::PullRequest if self.forge_loaded_thread != Some(thread_id) => {
                self.fetch_forge(ctx, thread_id);
            }
            _ => {}
        }
    }

    fn select_thread(&mut self, ctx: &egui::Context, thread_id: i64) {
        // T3's sidebar is the app's navigation: picking a thread leaves
        // whatever page (settings, usage, issues, pulls, archived) was open.
        self.page = WorkspacePage::Thread;
        if self.thread_history.get(self.thread_history_index) != Some(&thread_id) {
            self.thread_history.truncate(self.thread_history_index + 1);
            self.thread_history.push(thread_id);
            self.thread_history_index = self.thread_history.len() - 1;
        }
        self.open_thread(ctx, thread_id);
    }

    /// The thread after `from` in the order the sidebar draws: each project's
    /// threads in the order the server returned them, projects in the order the
    /// sidebar shows them, then the threads whose project is not listed. This is
    /// what `Mod+Enter` with nothing running advances to (upstream's
    /// send-and-advance); the end of the list has no next thread, so the app
    /// stays where it is rather than wrapping around.
    fn next_thread_id(&self, from: i64) -> Option<i64> {
        let mut order: Vec<i64> = Vec::new();
        let ordered = self.ordered_projects();
        for project in &ordered {
            for thread in &self.threads {
                if thread.project_id != project.id || self.settled_threads.contains(&thread.id) {
                    continue;
                }
                order.push(thread.id);
            }
        }
        let listed: Vec<i64> = ordered.iter().map(|project| project.id).collect();
        for thread in &self.threads {
            if listed.contains(&thread.project_id) || self.settled_threads.contains(&thread.id) {
                continue;
            }
            order.push(thread.id);
        }
        let position = order.iter().position(|id| *id == from)?;
        order.get(position + 1).copied()
    }

    fn open_thread(&mut self, ctx: &egui::Context, thread_id: i64) {
        let reseeding = editor_needs_seed(
            self.settings_seeded_for,
            self.connection_generation,
            thread_id,
        );
        if self.selected_thread == Some(thread_id) && !reseeding {
            return;
        }
        // A draft written for one thread must never be sent to another: park
        // it under the thread it was written for and restore that thread's own
        // draft, which is T3's per-thread draft behaviour.
        if let Some(previous) = self.selected_thread {
            let key = previous.to_string();
            if self.composer.trim().is_empty() {
                self.desk.drafts.remove(&key);
            } else {
                self.desk.drafts.insert(key, self.composer.clone());
            }
            self.desk.save();
        }
        if let Some(previous) = self.selected_thread {
            if !self.composer_files.is_empty() {
                self.composer_file_drafts.insert(previous, std::mem::take(&mut self.composer_files));
            }
        }
        self.composer_files = self.composer_file_drafts.remove(&thread_id).unwrap_or_default();
        self.selected_thread = Some(thread_id);
        self.snapshot = None;
        self.last_snapshot_at = None;
        self.composer = self
            .desk
            .drafts
            .get(&thread_id.to_string())
            .cloned()
            .unwrap_or_default();
        self.pending_send_text = None;
        self.composer_focus = true;
        self.reset_workspace_data();
        // Seed the settings form from the list entry when the editor's
        // (connection, thread) identity changes — including the same
        // numeric id on a different server after a reconnect, where the
        // early return above would otherwise keep the previous server's
        // values. Within one connection+thread, snapshot polls
        // deliberately do not overwrite in-progress edits.
        if reseeding {
            if let Some(thread) = self.threads.iter().find(|thread| thread.id == thread_id) {
                self.settings_title = thread.title.clone();
                self.settings_provider = thread.provider.clone();
                let stored = thread.model.clone().unwrap_or_default();
                let (base, effort) = match stored.rsplit_once('#') {
                    Some((base, effort)) => (base.to_owned(), effort.to_owned()),
                    None => (stored, String::new()),
                };
                self.settings_model = base;
                self.settings_effort = effort;
                self.settings_writable = thread.writable;
                self.settings_seeded_for = Some((self.connection_generation, thread_id));
            }
        }
        self.fetch_snapshot(ctx, thread_id);
        self.ensure_workspace_loaded(ctx, thread_id);
    }

    fn apply_lists(&mut self, data: ListsData) {
        self.environment_label = data.environment.name.clone();
        self.providers = data.providers;
        self.projects = data.projects;
        self.threads = data.threads;
        self.settled_threads = data.settled;
        // Keep form defaults pointing at things that still exist.
        if !self
            .providers
            .iter()
            .any(|provider| provider.id == self.new_thread_provider && provider.available)
            && let Some(provider) = self.providers.iter().find(|provider| provider.available)
        {
            self.new_thread_provider = provider.id.clone();
        }
        let project_exists = self
            .new_thread_project
            .is_some_and(|id| self.projects.iter().any(|project| project.id == id));
        if !project_exists {
            self.new_thread_project = self.projects.first().map(|project| project.id);
        }
    }

    fn after_lists_loaded(&mut self, ctx: &egui::Context) {
        self.fetch_update(ctx);
        if self.selected_thread.is_none()
            && let Some(first) = self.threads.first().map(|thread| thread.id)
        {
            self.select_thread(ctx, first);
        }
    }

    fn drain_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Connect {
                    origin,
                    token,
                    source,
                    result,
                } => {
                    self.pending.remove("connect");
                    self.origin = Some(origin.clone());
                    self.token = token;
                    self.token_source = source;
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.error = None;
                            if matches!(
                                self.local_status,
                                LocalStatus::Failed(_) | LocalStatus::Stopped(_)
                            ) {
                                self.local_status = LocalStatus::NotStarted;
                            }
                            self.notice = Some(format!("Connected to {origin}"));
                            // A (re)connect may point at a different server:
                            // workspace panels must not show the old one's data.
                            self.awareness.clear();
                            self.awareness_seen_id = 0;
                            self.awareness_initialized = false;
                            self.awareness_registered = false;
                            self.awareness_last_at = None;
                            self.awareness_error = None;
                            self.reset_workspace_data();
                            self.apply_lists(data);
                            self.after_lists_loaded(ctx);
                            if let Some(thread_id) = self.selected_thread {
                                // Reselect so the generation bump in
                                // connect() reseeds the settings editor
                                // for the new server even when the
                                // numeric thread id is unchanged (the
                                // selected-thread path above only fires
                                // when nothing is selected).
                                self.select_thread(ctx, thread_id);
                            }
                        }
                        Err(message) => {
                            self.connected = false;
                            if self.retry_on_adopted_server(&message, ctx) {
                                continue;
                            }
                            self.set_error(message);
                        }
                    }
                }
                Msg::LinkedIssues { thread_id, result } => {
                    self.pending.remove("linked_issues");
                    if self.selected_thread == Some(thread_id) {
                        match result {
                            Ok(value) => {
                                self.linked_issues = value
                                    .get("issues")
                                    .cloned()
                                    .and_then(|issues| {
                                        serde_json::from_value::<Vec<LinkedIssue>>(issues).ok()
                                    })
                                    .unwrap_or_default();
                            }
                            Err(error) => self.error = Some(error),
                        }
                    }
                }
                Msg::Diagnostics(result) => {
                    self.pending.remove("diagnostics");
                    match result {
                        Ok(value) => self.diagnostics = Some(value),
                        Err(error) => self.error = Some(error),
                    }
                }
                Msg::Keybindings(result) => {
                    self.pending.remove("keybindings");
                    match result {
                        Ok(value) => {
                            self.keybindings = value.as_array().cloned().unwrap_or_default();
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Msg::ProviderInstances(result) => {
                    self.pending.remove("provider_instances");
                    match result {
                        Ok(value) => {
                            self.provider_instances =
                                value.as_array().cloned().unwrap_or_default();
                            self.provider_instances_fetched = true;
                        }
                        // A settings map this build cannot read must not read
                        // as "no accounts": say so and keep the last list.
                        Err(error) => self.error = Some(error),
                    }
                }
                Msg::ProviderInstanceCreated(result) => {
                    self.pending.remove("provider_instance_create");
                    match result {
                        Ok(value) => {
                            let id = value
                                .get("instanceId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            if let Some(draft) = self.add_provider.as_mut() {
                                draft.error = None;
                                draft.created = Some(id);
                                draft.step = 2;
                            }
                            // The account row under the wizard is the server's
                            // own answer, so it is read back rather than
                            // built from the form.
                            self.provider_instances_fetched = false;
                        }
                        Err(error) => {
                            if let Some(draft) = self.add_provider.as_mut() {
                                draft.error = Some(error.clone());
                            }
                            self.error = Some(error);
                        }
                    }
                }
                Msg::ProviderInstanceMutated(result) => {
                    self.pending.remove("provider_instance_mutate");
                    match result {
                        Ok(_) => {
                            self.remove_instance = None;
                            self.edit_instance = None;
                            // The list is the server's answer, not the row the
                            // dialog closed on, so read it back.
                            self.provider_instances_fetched = false;
                        }
                        Err(error) => {
                            // The dialog stays open with the server's reason:
                            // a rejected write must not look like a saved one.
                            if let Some(draft) = self.edit_instance.as_mut() {
                                draft.error = Some(error.clone());
                            }
                            self.error = Some(error);
                        }
                    }
                }
                Msg::Providers(result) => {
                    self.pending.remove("providers");
                    match result {
                        Ok(providers) => self.providers = providers,
                        Err(error) => self.error = Some(error),
                    }
                }
                Msg::ProviderAuthState(result) => {
                    self.pending.remove("provider_auth_state");
                    match result {
                        Ok(state) => self.apply_provider_auth_state(ctx, state),
                        Err(error) => {
                            if let Some(dialog) = self.sign_in.as_mut() {
                                dialog.error = Some(error);
                            }
                        }
                    }
                }
                Msg::ProviderAuthStarted(result) => {
                    self.pending.remove("provider_auth_start");
                    match result {
                        Ok(state) => self.apply_provider_auth_state(ctx, state),
                        Err(error) => {
                            if let Some(dialog) = self.sign_in.as_mut() {
                                dialog.error = Some(error);
                            }
                        }
                    }
                }
                Msg::ProviderAuthResponded(result) => {
                    self.pending.remove("provider_auth_respond");
                    match result {
                        Ok(state) => self.apply_provider_auth_state(ctx, state),
                        Err(error) => {
                            if let Some(dialog) = self.sign_in.as_mut() {
                                dialog.error = Some(error);
                            }
                        }
                    }
                }
                Msg::ProviderAuthCancelled(result) => {
                    self.pending.remove("provider_auth_cancel");
                    match result {
                        Ok(state) => self.apply_provider_auth_state(ctx, state),
                        Err(error) => {
                            if let Some(dialog) = self.sign_in.as_mut() {
                                dialog.error = Some(error);
                            }
                        }
                    }
                }
                Msg::LanguageFetched(result) => {
                    self.pending.remove("language_fetch");
                    if !self.language_explicit
                        && let Ok(language) = result
                        && !language.trim().is_empty()
                    {
                        self.language_setting = language.clone();
                        self.locale = workbench::i18n::resolve_setting(
                            Some(&language),
                            &workbench::i18n::host_locales_from_env(),
                        );
                    }
                }
                Msg::LanguageSaved(result) => {
                    self.pending.remove("language_save");
                    if let Err(error) = result {
                        self.set_error(format!(
                            "Language saved on this device, but not on the server: {error}"
                        ));
                    }
                }
                Msg::SideSnapshot { thread_id, result } => {
                    self.pending.remove("side_snapshot");
                    if self.side_pane != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(snapshot) => self.side_snapshot = Some(snapshot),
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::SideOpened(result) => {
                    if std::env::var_os("WB_SIDE_DEBUG").is_some() {
                        eprintln!("side: result {result:?}");
                    }
                    self.pending.remove("side_open");
                    match result {
                        Ok(value) => {
                            // The route answers with the snapshot it opened;
                            // the new thread is the one to select.
                            let opened = value
                                .get("thread")
                                .and_then(|thread| thread.get("id"))
                                .and_then(|id| id.as_i64())
                                .or_else(|| value.get("id").and_then(|id| id.as_i64()));
                            match opened {
                                Some(id) => {
                                    // T3 opens the side chat in a pane beside
                                    // the thread it came from, so the parent
                                    // stays the thread in view.
                                    self.side_pane = Some(id);
                                    self.side_snapshot = None;
                                    self.refresh_lists(ctx);
                                }
                                None => self.set_error(
                                    "The server opened a side chat but did not say which thread."
                                        .to_owned(),
                                ),
                            }
                        }
                        Err(error) => {
                            self.set_error(format!("Could not open a side chat: {error}"))
                        }
                    }
                }
                Msg::AwarenessRegistered(result) => {
                    self.pending.remove("awareness_register");
                    if let Err(message) = result {
                        self.awareness_error = Some(message);
                    }
                }
                Msg::Awareness(result) => {
                    self.pending.remove("awareness");
                    match result {
                        Ok(mut deliveries) => {
                            // The server creates a delivery per registered
                            // device and phase, so filtering by device is what
                            // makes this desktop's inbox its own.
                            deliveries.retain(|delivery| {
                                delivery.device_id.is_empty()
                                    || delivery.device_id == self.desk.awareness_device_id
                            });
                            deliveries.sort_by(|a, b| b.id.cmp(&a.id));
                            let newest = deliveries.iter().map(|d| d.id).max().unwrap_or(0);
                            if self.awareness_initialized && newest > self.awareness_seen_id {
                                if let Some(delivery) =
                                    deliveries.iter().find(|d| d.id == newest)
                                {
                                    self.notice = Some(format!(
                                        "Notification: {}",
                                        delivery.headline
                                    ));
                                }
                            }
                            if !self.awareness_initialized {
                                self.awareness_initialized = true;
                                self.awareness_seen_id = newest;
                            }
                            self.awareness = deliveries;
                            self.awareness_error = None;
                        }
                        Err(error) => self.awareness_error = Some(error),
                    }
                }
                Msg::Lists(result) => {
                    self.pending.remove("lists");
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.error = None;
                            if matches!(
                                self.local_status,
                                LocalStatus::Failed(_) | LocalStatus::Stopped(_)
                            ) {
                                self.local_status = LocalStatus::NotStarted;
                            }
                            self.notice = Some("Server data refreshed".into());
                            self.apply_lists(data);
                            self.after_lists_loaded(ctx);
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::Update(result) => {
                    self.pending.remove("update");
                    match result {
                        Ok(value) => self.update = Some(value),
                        Err(_) => self.update = None,
                    }
                }
                Msg::Usage(result) => {
                    self.pending.remove("usage");
                    match result {
                        Ok(value) => self.usage = Some(value),
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::StreamClosed { thread_id, reason } => {
                    if std::env::var_os("WB_STREAM_DEBUG").is_some() {
                        eprintln!("stream: thread {thread_id} closed: {reason}");
                    }
                    if self.streamed_thread == Some(thread_id) {
                        self.streamed_thread = None;
                        self.stream_retry_at = Some(Instant::now() + Duration::from_secs(10));
                        ctx.request_repaint();
                    }
                }
                Msg::Files {
                    thread_id,
                    path,
                    result,
                } => {
                    self.pending.remove("files");
                    match result {
                        Ok(entries) if path.is_empty() => {
                            self.composer_files_fetched = true;
                            self.composer_files_thread = Some(thread_id);
                            self.composer_files_list = entries;
                        }
                        Ok(entries) => {
                            self.composer_files_sub_dir = path;
                            self.composer_files_sub = entries;
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::Skills(result) => {
                    self.pending.remove("skills");
                    self.skills_fetched = true;
                    match result {
                        Ok(skills) => self.skills = skills,
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::DatabaseReclaimed(result) => {
                    self.pending.remove("database_reclaim");
                    match result {
                        Ok(_) => self.notice = Some("Database space reclaimed".to_owned()),
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::DatabaseStorageFetched(result) => {
                    self.pending.remove("database_storage");
                    self.database_storage_fetched = true;
                    match result {
                        Ok(value) if !value.is_null() => self.database_storage = Some(value),
                        Ok(_) => {}
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::CleanupReportFetched(result) => {
                    self.pending.remove("cleanup_report");
                    self.cleanup_report_fetched = true;
                    match result {
                        Ok(value) if !value.is_null() => {
                            self.storage_cleanup_report = Some(value)
                        }
                        Ok(_) => {}
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::StorageCleaned(result) => {
                    self.pending.remove("storage_cleanup");
                    match result {
                        Ok(value) => self.storage_cleanup_report = Some(value),
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::ProvidersRefreshed(result) => {
                    self.pending.remove("providers_refresh");
                    match result {
                        Ok(value) => {
                            let checked = value
                                .get("providers")
                                .and_then(|list| list.as_array())
                                .and_then(|list| list.first())
                                .and_then(|provider| provider.get("checkedAt"))
                                .and_then(|at| at.as_str())
                                .or_else(|| {
                                    value
                                        .as_array()
                                        .and_then(|list| list.first())
                                        .and_then(|provider| provider.get("checkedAt"))
                                        .and_then(|at| at.as_str())
                                })
                                .map(|at| at.to_owned());
                            self.providers_checked_at = checked;
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::McpServers(result) => {
                    self.pending.remove("mcp");
                    self.mcp_fetched = true;
                    match result {
                        Ok((servers, configured)) => {
                            self.mcp_servers = servers;
                            self.mcp_configured = configured;
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::McpServerSaved(result) => {
                    self.pending.remove("mcp");
                    match result {
                        Ok(value) => {
                            if let Some(list) = value.get("configured").and_then(Value::as_array) {
                                self.mcp_configured = list.clone();
                            }
                            self.mcp_form = None;
                            self.mcp_removing = None;
                            // A rename is two writes: the new name is stored, now the old one goes.
                            if let Some(old) = self.mcp_pending_remove.take() {
                                self.save_mcp_server(ctx, &old, None);
                            }
                        }
                        Err(message) => match self.mcp_form.as_mut() {
                            Some(form) => form.error = Some(message),
                            None => self.set_error(message),
                        },
                    }
                }
                Msg::TerminalEvent { thread_id, event } => {
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    self.last_terminal_at = Some(Instant::now());
                    match event {
                        TerminalEvent::Snapshot(snapshot) => {
                            self.apply_terminal_snapshot(Some(snapshot));
                            self.terminal_loaded_thread = Some(thread_id);
                        }
                        TerminalEvent::Output(bytes) => {
                            if let Some(grid) = self.terminal_grid.as_mut() {
                                grid.feed(&bytes);
                            }
                        }
                        TerminalEvent::Resync => self.fetch_terminal(ctx, thread_id),
                    }
                    ctx.request_repaint();
                }
                Msg::TerminalStreamClosed { thread_id, reason } => {
                    if std::env::var_os("WB_STREAM_DEBUG").is_some() {
                        eprintln!("stream: terminal thread={thread_id} closed: {reason}");
                    }
                    if self.streamed_terminal == Some(thread_id) {
                        self.streamed_terminal = None;
                        self.terminal_retry_at = Some(Instant::now() + Duration::from_secs(10));
                        ctx.request_repaint();
                    }
                }
                Msg::Threads(result) => {
                    self.pending.remove("threads");
                    self.last_threads_at = Some(Instant::now());
                    match result {
                        Ok(threads) => self.threads = threads,
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::Snapshot { thread_id, result } => {
                    self.pending.remove("snapshot");
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(snapshot) => {
                            if let Some(entry) = self
                                .threads
                                .iter_mut()
                                .find(|thread| thread.id == snapshot.thread.id)
                            {
                                *entry = snapshot.thread.clone();
                            }
                            if snapshot.thread.status != "running" && snapshot.queue.is_empty() {
                                self.optimistic_running = None;
                            }
                            self.snapshot = Some(snapshot);
                            self.last_snapshot_at = Some(Instant::now());
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::GitView { thread_id, result } => {
                    self.pending.remove("git_view");
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(view) => {
                            self.git_view = Some(view);
                            self.git_thread = Some(thread_id);
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::FileContent {
                    thread_id,
                    path,
                    result,
                } => {
                    self.pending.remove("files");
                    if self.selected_thread == Some(thread_id)
                        && self.composer_attach_pending.as_deref() == Some(path.as_str())
                    {
                        self.composer_attach_pending = None;
                        let name = std::path::Path::new(&path)
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.clone());
                        match result {
                            Ok(FileContentData::File { text, .. }) => {
                                self.stage_composer_attachment(name, text);
                            }
                            Ok(_) => self.set_error(format!("`{name}` is not a file.")),
                            Err(message) => self.set_error(message),
                        }
                        continue;
                    }
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(FileContentData::Directory { entries }) => {
                            self.files_path = path;
                            self.files_entries = entries;
                            self.files_loaded_thread = Some(thread_id);
                        }
                        Ok(FileContentData::File { text, revision }) => {
                            self.current_file_path = Some(path);
                            self.current_file_text.clone_from(&text);
                            self.current_file_loaded_text = text;
                            self.current_file_revision = revision;
                            self.files_message = None;
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::TerminalGet { thread_id, result } => {
                    self.pending.remove("terminal_get");
                    self.last_terminal_at = Some(Instant::now());
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(snapshot) => {
                            self.apply_terminal_snapshot(snapshot);
                            self.terminal_loaded_thread = Some(thread_id);
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::ScheduleRuns { schedule_id, result } => {
                    self.pending.remove("schedule_runs");
                    match result {
                        Ok(rows) => {
                            self.schedule_history = Some((schedule_id, rows));
                            self.schedules_error = None;
                        }
                        Err(message) => self.schedules_error = Some(message),
                    }
                }
                Msg::ScheduleAction { kind, result } => {
                    self.pending.remove(kind.key());
                    match result {
                        Ok(note) => {
                            self.schedules_error = None;
                            self.notice = Some(note);
                            if kind == ScheduleActionKind::Create {
                                self.new_schedule_prompt.clear();
                            }
                            self.fetch_schedules(ctx);
                        }
                        Err(message) => self.schedules_error = Some(message),
                    }
                }
                Msg::Access { result } => {
                    self.pending.remove("access");
                    match result {
                        Ok(data) => {
                            self.devices = data.devices;
                            self.pairings = data.pairings;
                            self.access_error = None;
                        }
                        Err(message) => self.access_error = Some(message),
                    }
                }
                Msg::ConnectRead { result } => {
                    self.pending.remove("connect");
                    match result {
                        Ok(data) => {
                            self.connect_link = Some(data.link);
                            self.connect_reachability = data.reachability;
                            self.connect_error = None;
                        }
                        Err(message) => self.connect_error = Some(message),
                    }
                }
                Msg::ConnectPrefs { result } => {
                    self.pending.remove("connect");
                    match result {
                        Ok(()) => {
                            self.connect_error = None;
                            self.fetch_connect(ctx, false);
                        }
                        Err(message) => self.connect_error = Some(message),
                    }
                }
                Msg::ComposerImage { workspace_epoch, path, result } => {
                    if self.workspace_epoch != workspace_epoch { continue; }
                    self.composer_image_pending = false;
                    let name = std::path::Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or(path);
                    if let Err(message) = result.and_then(|bytes| self.stage_composer_image(ctx, name, bytes).map_err(|error| format!("{error:#}"))) {
                        self.set_error(message);
                    }
                }
                Msg::MessageImage { workspace_epoch, message, position, result } => {
                    if self.workspace_epoch != workspace_epoch { continue; }
                    self.message_images_loading = self.message_images_loading.saturating_sub(1);
                    let texture = result.ok().map(|pixels| ctx.load_texture(
                        format!("message-image-{message}-{position}"), pixels, egui::TextureOptions::LINEAR,
                    ));
                    self.message_images.insert((message, position), texture.map_or(ImagePreview::Failed, ImagePreview::Ready));
                }
                Msg::SendFiles { connection_generation, thread_id, prompt, result } => {
                    if self.connection_generation != connection_generation { continue; }
                    self.pending.remove("send");
                    match result {
                        Ok(()) => {
                            if self.selected_thread == Some(thread_id) {
                                self.error = None;
                                if prompt == self.composer {
                                    self.composer.clear();
                                }
                                self.composer_files.clear();
                                self.pending_send_text = None;
                                self.last_snapshot_at = None;
                            } else {
                                self.composer_file_drafts.remove(&thread_id);
                            }
                            let draft_key = thread_id.to_string();
                            if self.desk.drafts.get(&draft_key) == Some(&prompt) {
                                self.desk.drafts.remove(&draft_key);
                            }
                            self.desk.save();
                        }
                        Err(message) => {
                            if self.optimistic_running == Some(thread_id) { self.optimistic_running = None; }
                            self.set_error(message);
                        }
                    }
                }
                Msg::SettingsRead { result } => {
                    self.pending.remove("settings");
                    match result {
                        Ok(value) => {
                            self.server_settings = Some(value);
                            self.settings_error = None;
                        }
                        Err(message) => self.settings_error = Some(message),
                    }
                }
                Msg::SettingsWrite { result } => {
                    self.pending.remove("settings");
                    match result {
                        Ok(value) => {
                            self.server_settings = Some(value);
                            self.settings_error = None;
                        }
                        Err(message) => self.settings_error = Some(message),
                    }
                }
                Msg::GuestShare { result } => {
                    self.pending.remove("guest_share");
                    match result {
                        Ok(value) => {
                            let path = value
                                .get("url")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let base = self
                                .origin
                                .as_ref()
                                .map(|url| url.as_str().trim_end_matches('/').to_string())
                                .unwrap_or_default();
                            self.guest_share_link = Some(format!("{base}{path}"));
                            self.guest_share_error = None;
                        }
                        Err(message) => self.guest_share_error = Some(message),
                    }
                }
                Msg::AccessAction { kind, result } => {
                    self.pending.remove(kind.key());
                    match result {
                        Ok((note, code)) => {
                            self.access_error = None;
                            self.notice = Some(note);
                            if kind == AccessActionKind::IssuePairing {
                                self.pairing_code = code;
                                self.pairing_label.clear();
                            }
                            self.fetch_access(ctx);
                        }
                        Err(message) => self.access_error = Some(message),
                    }
                }
                Msg::Schedules { result } => {
                    self.pending.remove("schedules");
                    match result {
                        Ok(rows) => {
                            self.schedules = rows;
                            self.schedules_error = None;
                        }
                        Err(message) => self.schedules_error = Some(message),
                    }
                }
                Msg::ForgeList { thread_id, result } => {
                    self.pending.remove("forge_list");
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(data) => {
                            self.forge_info = Some(data.info);
                            match data.reviews {
                                Ok(reviews) => {
                                    self.forge_reviews = reviews;
                                    self.forge_reviews_error = None;
                                }
                                Err(message) => self.forge_reviews_error = Some(message),
                            }
                            match data.issues {
                                Ok(issues) => {
                                    self.forge_issues = issues;
                                    self.forge_issues_error = None;
                                }
                                Err(message) => self.forge_issues_error = Some(message),
                            }
                            self.forge_loaded_thread = Some(thread_id);
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::RunDiff {
                    thread_id,
                    run_id,
                    result,
                } => {
                    self.pending.remove("run_diff");
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(diff) => {
                            self.run_diff = Some(diff);
                            self.run_diff_for = Some((thread_id, run_id));
                            self.run_diff_error = None;
                        }
                        Err(message) => {
                            self.run_diff = None;
                            self.run_diff_error = Some(message);
                        }
                    }
                }
                Msg::PullDiff { number, result } => {
                    self.pending.remove("pull_diff");
                    match result {
                        Ok(patch) => {
                            self.pull_diff = Some((number, patch));
                            self.pull_diff_error = None;
                        }
                        Err(message) => {
                            self.pull_diff = None;
                            self.pull_diff_error = Some(message);
                        }
                    }
                }
                Msg::RestoreRun {
                    thread_id,
                    run_id,
                    result,
                } => {
                    self.pending.remove("restore_run");
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(note) => {
                            self.notice = Some(note);
                            self.run_diff = None;
                            self.run_diff_for = None;
                            self.fetch_snapshot(ctx, thread_id);
                        }
                        Err(message) => self.run_diff_error = Some(message),
                    }
                }
                Msg::WorkspaceMutation {
                    kind,
                    thread_id,
                    result,
                } => {
                    self.pending.remove(kind.key());
                    if self.selected_thread != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(outcome) => {
                            self.error = None;
                            self.notice = Some(outcome.note.clone());
                            match kind {
                                WorkspaceKind::GitStage | WorkspaceKind::GitUnstage => {
                                    self.git_stage_path.clear();
                                    self.git_output = Some(
                                        outcome
                                            .output
                                            .clone()
                                            .unwrap_or_else(|| outcome.note.clone()),
                                    );
                                    self.fetch_git(ctx, thread_id);
                                }
                                WorkspaceKind::GitSwitch => {
                                    self.git_branch.clear();
                                    self.git_output = Some(
                                        outcome
                                            .output
                                            .clone()
                                            .unwrap_or_else(|| outcome.note.clone()),
                                    );
                                    self.fetch_git(ctx, thread_id);
                                }
                                WorkspaceKind::GitBranches => {
                                    self.git_branch_list = outcome
                                        .output
                                        .clone()
                                        .unwrap_or_else(|| outcome.note.clone());
                                }
                                WorkspaceKind::GitCommit => {
                                    self.git_commit_message.clear();
                                    self.git_output = Some(
                                        outcome
                                            .output
                                            .clone()
                                            .unwrap_or_else(|| outcome.note.clone()),
                                    );
                                    self.fetch_git(ctx, thread_id);
                                }
                                WorkspaceKind::GitPush => {
                                    self.git_output = Some(
                                        outcome
                                            .output
                                            .clone()
                                            .unwrap_or_else(|| outcome.note.clone()),
                                    );
                                    self.fetch_git(ctx, thread_id);
                                }
                                WorkspaceKind::FileSave => {
                                    if let Some(saved) = outcome.saved_file {
                                        self.current_file_path = Some(saved.path.clone());
                                        self.current_file_text.clone_from(&saved.text);
                                        self.current_file_loaded_text = saved.text;
                                        self.current_file_revision = saved.revision;
                                        self.files_message = Some(format!("Saved {}", saved.path));
                                    }
                                }
                                WorkspaceKind::TerminalOpen
                                | WorkspaceKind::TerminalInput
                                | WorkspaceKind::TerminalInterrupt
                                | WorkspaceKind::TerminalClose
                                | WorkspaceKind::TerminalResize => {
                                    if let Some(snapshot) = outcome.terminal {
                                        self.apply_terminal_snapshot(snapshot);
                                    }
                                    if kind == WorkspaceKind::TerminalInput {
                                        self.terminal_input.clear();
                                    }
                                    self.terminal_loaded_thread = Some(thread_id);
                                    self.last_terminal_at = Some(Instant::now());
                                }
                                WorkspaceKind::TerminalCommand => {
                                    self.terminal_command_output = outcome.output.clone();
                                }
                                WorkspaceKind::ForgeCreateReview => {
                                    self.forge_review_title.clear();
                                    self.forge_review_body.clear();
                                    self.forge_review_base.clear();
                                    self.forge_review_draft = false;
                                    self.forge_created_url = outcome.created_url.clone();
                                    self.fetch_forge(ctx, thread_id);
                                }
                                WorkspaceKind::ForgeCreateIssue => {
                                    self.forge_issue_title.clear();
                                    self.forge_issue_body.clear();
                                    self.forge_created_url = outcome.created_url.clone();
                                    self.fetch_forge(ctx, thread_id);
                                }
                            }
                        }
                        Err(message) => self.set_error(message),
                    }
                }
                Msg::LocalStarted { origin, outcome } => {
                    self.pending.remove("local_start");
                    match outcome {
                        Ok(LocalStartOutcome::External { origin }) => {
                            self.local_status = LocalStatus::External(origin.to_string());
                            self.server_url = origin.to_string();
                            self.connect(ctx);
                            self.notice = Some(format!("Connected to an existing server at {origin}."));
                        }
                        Ok(LocalStartOutcome::Managed(server)) => {
                            let pid = server.pid();
                            self.token_path = server.token_path().display().to_string();
                            self.local_data_dir = server.data_dir().to_path_buf();
                            // The managed server enforces the token in its
                            // data dir; a typed token for some other server
                            // would only earn a 401 here.
                            self.typed_token.clear();
                            self.local_status = LocalStatus::Running {
                                pid,
                                origin: origin.to_string(),
                            };
                            self.local_server = Some(server);
                            self.server_url = origin.to_string();
                            self.connect(ctx);
                            self.notice = Some(format!("Local server started (PID {pid})."));
                        }
                        Err(message) => {
                            self.local_status = LocalStatus::Failed(message.clone());
                            self.set_error(message);
                        }
                    }
                }
                Msg::LocalStopped { pid, result } => {
                    self.pending.remove("local_stop");
                    self.connected = false;
                    match result {
                        Ok(note) => {
                            self.local_status = LocalStatus::Stopped(note.clone());
                            self.notice = Some(note);
                        }
                        Err(message) => {
                            let message =
                                format!("Could not stop local server (pid {pid}): {message}");
                            self.local_status = LocalStatus::Failed(message.clone());
                            self.set_error(message);
                        }
                    }
                }
                Msg::Mutation {
                    kind,
                    thread_id,
                    result,
                } => {
                    self.pending.remove(kind.key());
                    match result {
                        Ok(outcome) => {
                            self.error = None;
                            self.notice = Some(outcome.note.clone());
                            match kind {
                                MutationKind::AddProject => {
                                    self.new_project_path.clear();
                                    self.new_project_name.clear();
                                    if let Some(project_id) = outcome.project_id {
                                        self.new_thread_project = Some(project_id);
                                    }
                                    self.refresh_lists(ctx);
                                }
                                MutationKind::RemoveProject => {
                                    self.project_remove_confirm = None;
                                    // The removal takes the project's threads
                                    // with it, so a selection inside it cannot
                                    // survive: fall back to the first thread
                                    // that is left.
                                    if let Some(removed) = outcome.project_id {
                                        let selected_gone = self
                                            .selected_thread
                                            .and_then(|id| {
                                                self.threads
                                                    .iter()
                                                    .find(|thread| thread.id == id)
                                                    .map(|thread| thread.project_id == removed)
                                            })
                                            .unwrap_or(false);
                                        if selected_gone {
                                            self.selected_thread = self
                                                .threads
                                                .iter()
                                                .find(|thread| thread.project_id != removed)
                                                .map(|thread| thread.id);
                                            self.snapshot = None;
                                        }
                                    }
                                    self.refresh_lists(ctx);
                                }
                                MutationKind::AddThread => {
                                    self.new_thread_title.clear();
                                    self.new_thread_model.clear();
                                    self.new_thread_branch.clear();
                                    self.fetch_threads(ctx);
                                    if let Some(new_id) = outcome.thread_id {
                                        self.select_thread(ctx, new_id);
                                    }
                                }
                                MutationKind::Send => {
                                    if self.pending_send_text.as_deref()
                                        == Some(self.composer.as_str())
                                    {
                                        self.composer.clear();
                                    }
                                    self.pending_send_text = None;
                                    self.refresh_after_mutation(ctx, thread_id);
                                }
                                _ => self.refresh_after_mutation(ctx, thread_id),
                            }
                        }
                        Err(message) => {
                            if kind == MutationKind::Send {
                                // Keep the draft so it can be retried.
                                self.pending_send_text = None;
                            }
                            self.set_error(message);
                        }
                    }
                }
            }
        }
    }

    fn refresh_after_mutation(&mut self, ctx: &egui::Context, thread_id: Option<i64>) {
        if let Some(id) = thread_id.filter(|id| Some(*id) == self.selected_thread) {
            self.fetch_snapshot(ctx, id);
        }
        self.fetch_threads(ctx);
    }

    /// Poll the selected thread's snapshot (fast while running) and the
    /// thread list (slower), single-flighted by the pending set.
    /// Poll the persisted notification inbox even with no thread selected.
    fn poll_awareness(&mut self, ctx: &egui::Context) {
        if !self.desk.in_app_notifications {
            return;
        }
        if !self.ready() || self.busy("awareness") {
            return;
        }
        let due = self
            .awareness_last_at
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(15));
        if !due {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("awareness");
        self.awareness_last_at = Some(Instant::now());
        self.spawn(
            ctx,
            Command::Awareness {
                origin,
                token: self.token.clone(),
            },
        );
    }

    fn maybe_poll(&mut self, ctx: &egui::Context) {
        // A deliberately stopped (or crashed and reported) managed
        // server should not turn polling into a stream of errors;
        // Start/Refresh re-enables it. External servers keep polling.
        if matches!(
            self.local_status,
            LocalStatus::Stopping | LocalStatus::Stopped(_) | LocalStatus::Failed(_)
        ) {
            return;
        }
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        if !self.ready() || self.busy("snapshot") {
            return;
        }
        // The stream is the primary source. Subscribe when the thread changes,
        // and again after a closed stream's pause has passed.
        let retry_ready = self
            .stream_retry_at
            .is_none_or(|at| Instant::now() >= at);
        if self.streamed_thread != Some(thread_id) && retry_ready {
            if let Some(origin) = self.origin.clone() {
                let epoch = self
                    .stream_generation
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                self.streamed_thread = Some(thread_id);
                self.stream_retry_at = None;
                self.spawn(
                    ctx,
                    Command::Subscribe {
                        origin,
                        token: self.token.clone(),
                        thread_id,
                        generation: self.stream_generation.clone(),
                        epoch,
                    },
                );
            }
        }
        let streaming = self.streamed_thread == Some(thread_id);
        let interval = if streaming {
            STREAM_WATCHDOG
        } else {
            self.snapshot
                .as_ref()
                .filter(|snapshot| snapshot.thread.id == thread_id)
                .map_or(Duration::ZERO, |snapshot| {
                    if snapshot.thread.status == "running" || !snapshot.queue.is_empty() {
                        POLL_RUNNING
                    } else {
                        POLL_IDLE
                    }
                })
        };
        let due = self
            .last_snapshot_at
            .is_none_or(|last| last.elapsed() >= interval);
        if due {
            self.fetch_snapshot(ctx, thread_id);
        }
        if self.keybindings.is_empty() && !self.busy("keybindings") && self.ready() {
            self.fetch_keybindings(ctx);
        }
        let threads_due = self
            .last_threads_at
            .is_none_or(|last| last.elapsed() >= POLL_THREADS);
        if threads_due {
            self.fetch_threads(ctx);
        }
        // While the Terminal tab is showing a live session, poll its
        // output. (The server also offers an SSE stream at
        // `/terminal/events`, but polling matches the transcript model and
        // reconnects trivially after errors.)
        let terminal_running = self.workspace_tab == WorkspaceTab::Terminal
            && self
                .terminal_session
                .as_ref()
                .is_some_and(|session| session.running);
        // Keys typed into the grid go out as soon as the terminal is free, so
        // a fast typist never loses a character to a request in flight.
        if terminal_running
            && !self.terminal_pending_keys.is_empty()
            && !self.busy("terminal_session")
        {
            let bytes = std::mem::take(&mut self.terminal_pending_keys);
            let mut spec = WorkspaceSpec::new(WorkspaceKind::TerminalInput, thread_id);
            spec.terminal_input = bytes;
            spec.terminal_raw = true;
            self.workspace_mutate(ctx, spec);
        }
        // The terminal's stream is its primary source and the timer is the
        // watchdog, the same arrangement the transcript has. Leaving the tab
        // bumps the generation, which stops the stream.
        if terminal_running {
            let retry_ready = self
                .terminal_retry_at
                .is_none_or(|at| Instant::now() >= at);
            if self.streamed_terminal != Some(thread_id) && retry_ready {
                if let Some(origin) = self.origin.clone() {
                    let epoch = self
                        .terminal_generation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
                    self.streamed_terminal = Some(thread_id);
                    self.terminal_retry_at = None;
                    self.spawn(
                        ctx,
                        Command::SubscribeTerminal {
                            origin,
                            token: self.token.clone(),
                            thread_id,
                            generation: self.terminal_generation.clone(),
                            epoch,
                        },
                    );
                }
            }
        } else if self.streamed_terminal.take().is_some() {
            self.terminal_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if terminal_running && !self.busy("terminal_get") {
            let interval = if self.streamed_terminal == Some(thread_id) {
                STREAM_WATCHDOG
            } else {
                POLL_TERMINAL
            };
            let due = self
                .last_terminal_at
                .is_none_or(|last| last.elapsed() >= interval);
            if due {
                self.fetch_terminal(ctx, thread_id);
            }
        }
    }

    fn project_name(&self, project_id: i64) -> String {
        self.projects
            .iter()
            .find(|project| project.id == project_id)
            .map_or_else(
                || format!("Project #{project_id}"),
                |project| {
                    if project.name.trim().is_empty() {
                        project.path.clone()
                    } else {
                        project.name.clone()
                    }
                },
            )
    }

    fn provider_available(&self, provider_id: &str) -> bool {
        if let Some(provider) = self
            .providers
            .iter()
            .find(|provider| provider.id == provider_id)
        {
            return provider.available;
        }
        // A thread may name a stored account rather than a driver; the server
        // resolves that name to the account's own environment, so the only
        // question here is whether the account and its CLI can run.
        self.provider_instances.iter().any(|instance| {
            instance.get("id").and_then(Value::as_str) == Some(provider_id)
                && instance.get("available").and_then(Value::as_bool).unwrap_or(false)
                && instance
                    .get("driver")
                    .and_then(Value::as_str)
                    .map(|driver| {
                        self.providers
                            .iter()
                            .any(|provider| provider.id == driver && provider.available)
                    })
                    .unwrap_or(false)
        })
    }

    // -- Form submissions (shared by buttons and Enter keys) --------------

    fn try_add_project(&mut self, ctx: &egui::Context) {
        let entered = self.new_project_path.trim();
        if entered.is_empty() {
            self.set_error("Enter a project directory path first.");
            return;
        }
        let path = if self
            .origin
            .as_ref()
            .is_some_and(workbench::server::local_url)
        {
            match absolutize(entered) {
                Ok(path) => path,
                Err(error) => {
                    self.set_error(error);
                    return;
                }
            }
        } else {
            entered.to_owned()
        };
        let mut spec = MutationSpec::new(MutationKind::AddProject);
        spec.project_path = path;
        spec.project_name = nonempty(&self.new_project_name);
        self.mutate(ctx, spec);
    }

    fn try_create_thread(&mut self, ctx: &egui::Context) {
        let Some(project_id) = self.new_thread_project else {
            self.set_error("Add or select a project before creating a thread.");
            return;
        };
        let title = self.new_thread_title.trim();
        if title.is_empty() || title.len() > 240 || title.chars().any(char::is_control) {
            self.set_error("Thread title must contain 1 to 240 bytes of text on one line.");
            return;
        }
        if !self.provider_available(&self.new_thread_provider) {
            self.set_error("Select an available provider (connect to the server first).");
            return;
        }
        let model = match validated_model(&self.new_thread_model) {
            Ok(model) => model,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        let branch = nonempty(&self.new_thread_branch);
        if branch
            .as_deref()
            .is_some_and(|branch| branch.len() > 240 || branch.chars().any(char::is_control))
        {
            self.set_error("Branch must contain 1 to 240 bytes of text on one line.");
            return;
        }
        let mut spec = MutationSpec::new(MutationKind::AddThread);
        spec.thread_project = project_id;
        spec.title = title.to_owned();
        spec.provider = self.new_thread_provider.clone();
        spec.model = model;
        spec.writable = self.new_thread_writable;
        spec.branch = branch;
        self.mutate(ctx, spec);
    }

    fn try_save_settings(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let title = self.settings_title.trim();
        if title.is_empty() || title.len() > 240 || title.chars().any(char::is_control) {
            self.set_error("Thread title must contain 1 to 240 bytes of text on one line.");
            return;
        }
        if self.settings_provider.trim().is_empty() {
            self.set_error("Select a provider.");
            return;
        }
        let model = match validated_model(&self.settings_model) {
            Ok(model) => model,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        let mut spec = MutationSpec::new(MutationKind::Settings);
        spec.thread_id = Some(thread_id);
        spec.title = title.to_owned();
        spec.provider = self.settings_provider.clone();
        spec.model = model;
        spec.effort = Some(self.settings_effort.clone());
        spec.writable = self.settings_writable;
        self.mutate(ctx, spec);
    }

    /// Send the composer's text. `alternate` is T3's modifier flip: the same
    /// send, with the opposite follow-up behavior for this one message (queue
    /// where the setting steers, steer where it queues).
    fn try_send_composer(&mut self, ctx: &egui::Context, alternate: bool) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let prompt = self.composer.clone();
        if prompt.trim().is_empty() {
            self.set_error("Write a prompt first.");
            return;
        }
        if prompt.len() > MAX_PROMPT_BYTES || prompt.contains('\0') {
            self.set_error(format!(
                "Prompt must contain 1 to {MAX_PROMPT_BYTES} bytes of text without NUL bytes."
            ));
            return;
        }
        if self.composer_image_pending || self.composer_attach_pending.is_some() {
            self.set_error("Wait for the attachment to finish loading.");
            return;
        }
        // T3's `followUpBehavior`: while the agent is running, a send either
        // queues behind the run or steers it. Both, and every send with files,
        // go through the browser-form route because only it carries
        // `follow_up_behavior` and attachments. The flip (`alternate`) asks for
        // the other behavior for this one message; the decision itself is
        // `composer::dispatch_steers`, which is upstream's
        // `resolveComposerDispatchMode` with its tests.
        let running = self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.thread.id == thread_id && snapshot.thread.status == "running"
        });
        let running = running || self.optimistic_running == Some(thread_id);
        let default_steer = self.desk.follow_up_behavior == workbench::composer::FOLLOW_UP_STEER;
        let steer = workbench::composer::dispatch_steers(running, alternate, default_steer, true);
        if std::env::var_os("GRAVEL_SEND_PROBE").is_some() {
            eprintln!(
                "follow-up probe: behavior={} alternate={alternate} running={running} steer={steer} files={}",
                self.desk.follow_up_behavior,
                self.composer_files.len()
            );
        }
        if steer || !self.composer_files.is_empty() {
            if self.busy("send") || !self.ready() {
                return;
            }
            let Some(origin) = self.origin.clone() else {
                return;
            };
            self.pending.insert("send");
            self.optimistic_running = Some(thread_id);
            self.pending_send_text = Some(prompt.clone());
            self.spawn(
                ctx,
                Command::SendFiles {
                    connection_generation: self.connection_generation,
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    prompt,
                    files: self.composer_files.clone(),
                    steer,
                },
            );
            return;
        }
        self.desk.drafts.remove(&thread_id.to_string());
        self.desk.save();
        self.pending_send_text = Some(prompt.clone());
        self.optimistic_running = Some(thread_id);
        let mut spec = MutationSpec::new(MutationKind::Send);
        spec.thread_id = Some(thread_id);
        spec.prompt = Some(prompt);
        self.mutate(ctx, spec);
    }

    /// Upstream `thread.steerQueuedMessage` ("Queue: Send First Queued
    /// Message"): the first queued prompt goes now instead of waiting its turn.
    /// A live run takes it as a steer, through the same multipart route the
    /// composer's own steer uses; an idle thread starts it the way the queue's
    /// "Run next queued prompt" button does. Either way the queued copy is
    /// dropped, so the queue cannot send it a second time.
    fn steer_first_queued(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let Some(snapshot) = self.snapshot.as_ref().filter(|snapshot| snapshot.thread.id == thread_id)
        else {
            return;
        };
        let Some(first) = snapshot.queue.first().cloned() else {
            return;
        };
        let running =
            snapshot.thread.status == "running" || self.optimistic_running == Some(thread_id);
        if running {
            let Some(origin) = self.origin.clone() else {
                return;
            };
            if self.busy("send") || !self.ready() {
                return;
            }
            self.pending.insert("send");
            self.spawn(
                ctx,
                Command::SendFiles {
                    connection_generation: self.connection_generation,
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    prompt: first.prompt.clone(),
                    files: Vec::new(),
                    steer: true,
                },
            );
        } else {
            let mut spec = MutationSpec::new(MutationKind::QueueStart);
            spec.thread_id = Some(thread_id);
            self.mutate(ctx, spec);
            return;
        }
        let mut spec = MutationSpec::new(MutationKind::QueueRemove);
        spec.thread_id = Some(thread_id);
        spec.queue_prompt_id = Some(first.id);
        self.mutate(ctx, spec);
    }

    fn try_git_stage(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let path = self.git_stage_path.trim();
        if path.is_empty() || path.len() > 4096 || path.contains('\0') {
            self.set_error("Enter a workspace-relative path to stage (1 to 4096 bytes, no NUL).");
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::GitStage, thread_id);
        spec.value = path.to_owned();
        self.workspace_mutate(ctx, spec);
    }

    fn try_git_unstage(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let path = self.git_stage_path.trim();
        if path.is_empty() || path.len() > 4096 || path.contains('\0') {
            self.set_error("Enter a workspace-relative path to unstage (1 to 4096 bytes, no NUL).");
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::GitUnstage, thread_id);
        spec.value = path.to_owned();
        self.workspace_mutate(ctx, spec);
    }

    fn try_git_switch(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let branch = self.git_branch.trim().to_owned();
        if branch.is_empty() {
            self.set_error("Enter the branch to switch to.");
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::GitSwitch, thread_id);
        spec.value = branch;
        self.workspace_mutate(ctx, spec);
    }

    fn try_git_branches(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let spec = WorkspaceSpec::new(WorkspaceKind::GitBranches, thread_id);
        self.workspace_mutate(ctx, spec);
    }

    fn try_git_commit(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let message = self.git_commit_message.trim();
        if message.is_empty() || message.len() > 16_384 || message.contains('\0') {
            self.set_error("Enter a commit message for the staged changes (no NUL).");
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::GitCommit, thread_id);
        spec.value = message.to_owned();
        self.workspace_mutate(ctx, spec);
    }

    fn try_git_push(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let spec = WorkspaceSpec::new(WorkspaceKind::GitPush, thread_id);
        self.workspace_mutate(ctx, spec);
    }

    fn try_files_goto(&mut self, ctx: &egui::Context, thread_id: i64) {
        let path = self.files_goto.trim();
        if path.is_empty() || path.len() > 4096 || path.contains('\0') {
            self.set_error("Enter a workspace-relative path to open (1 to 4096 bytes, no NUL).");
            return;
        }
        // Ask for a directory; the background fetch falls back to reading
        // a file when the path turns out to be one.
        self.fetch_files(ctx, thread_id, path.to_owned(), false);
    }

    fn try_save_current_file(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let Some(path) = self.current_file_path.clone() else {
            self.set_error("Open a file before saving.");
            return;
        };
        if self.current_file_text.len() > MAX_FILE_SAVE_BYTES {
            self.set_error(format!(
                "File is {} bytes; the server accepts at most {MAX_FILE_SAVE_BYTES} bytes per save.",
                self.current_file_text.len()
            ));
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::FileSave, thread_id);
        spec.path = path;
        spec.file_text = self.current_file_text.clone();
        spec.file_revision = self.current_file_revision.clone();
        self.workspace_mutate(ctx, spec);
    }

    fn try_terminal_open(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let spec = WorkspaceSpec::new(WorkspaceKind::TerminalOpen, thread_id);
        self.workspace_mutate(ctx, spec);
    }

    fn try_terminal_input(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        if self.terminal_input.len() > MAX_TERMINAL_INPUT_BYTES
            || self.terminal_input.contains('\0')
        {
            self.set_error(format!(
                "Terminal input must contain at most {MAX_TERMINAL_INPUT_BYTES} bytes without NUL bytes."
            ));
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::TerminalInput, thread_id);
        spec.terminal_input.clone_from(&self.terminal_input);
        self.workspace_mutate(ctx, spec);
    }

    fn try_terminal_interrupt(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let spec = WorkspaceSpec::new(WorkspaceKind::TerminalInterrupt, thread_id);
        self.workspace_mutate(ctx, spec);
    }

    fn try_terminal_close(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let spec = WorkspaceSpec::new(WorkspaceKind::TerminalClose, thread_id);
        self.workspace_mutate(ctx, spec);
    }

    fn try_terminal_command(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let command = self.terminal_command.trim();
        if command.is_empty()
            || self.terminal_command.len() > MAX_TERMINAL_INPUT_BYTES
            || self.terminal_command.contains('\0')
        {
            self.set_error(format!(
                "Command must contain 1 to {MAX_TERMINAL_INPUT_BYTES} bytes of text without NUL bytes."
            ));
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::TerminalCommand, thread_id);
        // Send the command as typed (the server runs it through the shell).
        spec.command.clone_from(&self.terminal_command);
        self.workspace_mutate(ctx, spec);
    }

    fn try_forge_create_review(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let title = self.forge_review_title.trim();
        if title.is_empty()
            || title.len() > 1000
            || title.chars().any(|c| c.is_control())
            || self.forge_review_body.len() > 60_000
            || self.forge_review_body.contains('\0')
        {
            self.set_error(
                "Enter a one-line review title (up to 1000 bytes) and a body without NUL bytes.",
            );
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::ForgeCreateReview, thread_id);
        spec.forge_title = title.to_owned();
        spec.forge_body.clone_from(&self.forge_review_body);
        spec.forge_base = nonempty(&self.forge_review_base);
        spec.forge_draft = self.forge_review_draft;
        self.workspace_mutate(ctx, spec);
    }

    fn try_forge_create_issue(&mut self, ctx: &egui::Context) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let title = self.forge_issue_title.trim();
        if title.is_empty()
            || title.len() > 1000
            || title.chars().any(|c| c.is_control())
            || self.forge_issue_body.len() > 60_000
            || self.forge_issue_body.contains('\0')
        {
            self.set_error(
                "Enter a one-line issue title (up to 1000 bytes) and a body without NUL bytes.",
            );
            return;
        }
        let mut spec = WorkspaceSpec::new(WorkspaceKind::ForgeCreateIssue, thread_id);
        spec.forge_title = title.to_owned();
        spec.forge_body.clone_from(&self.forge_issue_body);
        self.workspace_mutate(ctx, spec);
    }

    // -- Panels ------------------------------------------------------------

    /// Managed-local-server row: session-only enable checkbox, status,
    /// Start/Stop for the child this desktop owns, and the reason a
    /// remote/HTTPS URL cannot be spawned for. Snapshots are taken
    /// before rendering so button intents run after borrowing ends.
    fn ui_local_server(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let status_text = self.local_status.describe();
        let eligibility = loopback_http_origin(&self.server_url);
        let managed_info = self.local_server.as_ref().map(|server| {
            (
                server.pid(),
                server.data_dir().display().to_string(),
                server.server_bin().display().to_string(),
                server
                    .logs()
                    .last()
                    .map_or_else(String::new, |line| first_line_truncated(line, 160)),
            )
        });
        let can_start = self.local_enabled
            && eligibility.is_ok()
            && self.local_server.is_none()
            && !self.busy("local_start")
            && !self.busy("local_stop")
            && !matches!(
                self.local_status,
                LocalStatus::Starting | LocalStatus::Stopping
            );
        let can_stop = self.local_server.is_some() && !self.busy("local_stop");

        let mut start_clicked = false;
        let mut stop_clicked = false;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.local_enabled, "Managed local server");
            ui.label(status_text);
            if self.busy("local_start") || self.busy("local_stop") {
                ui.spinner();
            }
            start_clicked = ui
                .add_enabled(can_start, egui::Button::new("Start local server"))
                .clicked();
            stop_clicked = ui
                .add_enabled(can_stop, egui::Button::new("Stop local server"))
                .clicked();
        });
        if let Some((pid, data_dir, bin, last_log)) = managed_info {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Managed pid {pid} · data dir {data_dir} · server {bin}"
                ));
            });
            if !last_log.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Local server log: {last_log}"));
                });
            }
        }
        if self.local_enabled && let Err(reason) = &eligibility {
            ui.horizontal_wrapped(|ui| {
                ui.label(reason);
            });
        }
        if start_clicked {
            self.start_local(ctx);
        }
        if stop_clicked {
            self.stop_local(ctx);
        }
    }

    fn ui_menu_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut quit = false;
        let mut toggle_fullscreen = false;
        let file_label = self.tr("file");
        let view_label = self.tr("view");
        let fullscreen_label = self.tr("local.toggle_fullscreen");
        let quit_label = self.tr("quit");
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(file_label, |ui| {
                if ui.button(fullscreen_label.clone()).clicked() {
                    toggle_fullscreen = true;
                    ui.close_menu();
                }
                if ui.button(quit_label.clone()).clicked() {
                    quit = true;
                    ui.close_menu();
                }
            });
            ui.menu_button(view_label, |ui| {
                if ui.button(fullscreen_label.clone()).clicked() {
                    toggle_fullscreen = true;
                    ui.close_menu();
                }
            });
        });
        if toggle_fullscreen {
            self.fullscreen = !self.fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui_run_diff_window(&mut self, ctx: &egui::Context) {
        let Some(diff) = self.run_diff.clone() else {
            if let Some(error) = &self.run_diff_error {
                let mut open = true;
                egui::Window::new("Run diff")
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.colored_label(Color32::from_rgb(220, 38, 38), error);
                    });
                if !open {
                    self.run_diff_error = None;
                }
            }
            return;
        };
        let (selected_thread, run_id) = match self.run_diff_for {
            Some(pair) => pair,
            None => return,
        };
        let mut open = true;
        let mut restore = false;
        egui::Window::new(format!("Run #{run_id} diff"))
            .open(&mut open)
            .default_width(760.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label("Before this run");
                ui_code_block(
                    ui,
                    "run-diff-before",
                    "Working tree before",
                    diff.before.as_deref().unwrap_or("No changes."),
                    180.0,
                );
                ui.label("After this run");
                ui_code_block(
                    ui,
                    "run-diff-after",
                    "Working tree after",
                    diff.after.as_deref().unwrap_or("No changes."),
                    260.0,
                );
                ui.horizontal(|ui| {
                    restore = ui
                        .add_enabled(diff.after.is_some(), egui::Button::new("Restore workspace"))
                        .clicked();
                    if self.busy("restore_run") {
                        ui.spinner();
                        ui.label("Restoring…");
                    }
                });
                ui.small("Restore is refused if the tree changed after this run.");
                if let Some(error) = &self.run_diff_error {
                    ui.colored_label(Color32::from_rgb(220, 38, 38), error);
                }
            });
        if restore {
            self.restore_run(ctx, selected_thread, run_id);
        }
        if !open {
            self.run_diff = None;
            self.run_diff_for = None;
            self.run_diff_error = None;
        }
    }

    fn ui_palette(&mut self, ctx: &egui::Context) {
        if !self.palette_open {
            return;
        }
        let mut open = true;
        let mut chosen: Option<PaletteAction> = None;
        let commands = palette_commands(&self.threads);
        egui::Window::new("Commands")
            .open(&mut open)
            .default_width(420.0)
            .resizable(false)
            .show(ctx, |ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.palette_query).id_salt("palette_query")
                        .hint_text("Search threads and commands")
                        .desired_width(f32::INFINITY),
                );
                response.request_focus();
                if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.palette_open = false;
                }
                let query = self.palette_query.trim().to_lowercase();
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for (label, action) in &commands {
                            if !query.is_empty() && !label.to_lowercase().contains(&query) {
                                continue;
                            }
                            if ui.button(label).clicked() {
                                chosen = Some(*action);
                            }
                        }
                    });
            });
        if !open {
            self.palette_open = false;
        }
        if let Some(action) = chosen {
            self.palette_open = false;
            match action {
                PaletteAction::Refresh => self.refresh_lists(ctx),
                PaletteAction::Notifications => self.awareness_open = true,
                PaletteAction::Tab(tab) => self.workspace_tab = tab,
                PaletteAction::Thread(thread_id) => self.select_thread(ctx, thread_id),
            }
        }
    }

    fn ui_awareness_window(&mut self, ctx: &egui::Context) {
        if !self.awareness_open {
            return;
        }
        let mut open = true;
        let mut open_thread: Option<i64> = None;
        // Opening the inbox marks everything currently listed as seen.
        self.awareness_seen_id = self
            .awareness
            .iter()
            .map(|delivery| delivery.id)
            .max()
            .unwrap_or(self.awareness_seen_id);
        egui::Window::new("Notifications")
            .open(&mut open)
            .default_width(420.0)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(error) = &self.awareness_error {
                    ui.colored_label(Color32::from_rgb(220, 38, 38), error);
                }
                ui.label(
                    "Local agent-awareness inbox — approval and completion alerts from this server.",
                );
                if self.awareness.is_empty() {
                    ui.label("No notifications yet.");
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt("desktop-awareness")
                    .max_height(420.0)
                    .show(ui, |ui| {
                        for delivery in &self.awareness {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&delivery.headline)
                                        .strong()
                                        .color(status_color(&delivery.phase)),
                                );
                                ui.label(
                                    RichText::new(&delivery.created_at)
                                        .small()
                                        .color(Color32::GRAY),
                                );
                            });
                            if let Some(detail) = &delivery.detail {
                                ui.label(detail);
                            }
                            ui.horizontal(|ui| {
                                ui.small(format!(
                                    "{} · {}",
                                    delivery.channel, delivery.status
                                ));
                                if delivery.thread_id.parse::<i64>().is_ok()
                                    && ui.small_button("Open thread").clicked()
                                {
                                    open_thread = delivery.thread_id.parse().ok();
                                }
                            });
                            ui.separator();
                        }
                    });
            });
        if !open {
            self.awareness_open = false;
        }
        if let Some(thread_id) = open_thread {
            self.awareness_open = false;
            self.select_thread(ctx, thread_id);
        }
    }

    /// T3's main-view header: project / thread breadcrumb on the left,
    /// window and panel actions on the right, hairline underneath.
    fn ui_header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = t3_theme::palette();
        let title = self
            .selected_thread
            .and_then(|id| self.threads.iter().find(|t| t.id == id).cloned());
        let project = title
            .as_ref()
            .and_then(|t| self.projects.iter().find(|pr| pr.id == t.project_id).cloned());
        let header = ui.max_rect();
        if self.sidebar_visible {
            let rail = egui::Rect::from_min_size(header.min, egui::vec2(t3_theme::SIDEBAR_WIDTH, t3_theme::HEADER_HEIGHT));
            ui.painter().rect_filled(rail, 0.0, p.sidebar);
            ui.painter().rect_filled(egui::Rect::from_min_max(egui::pos2(rail.right()-1.0, rail.top()), rail.right_bottom()), 0.0, p.hairline);
        }
        let mut breadcrumb_right = header.left() + 170.0;
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(16, 12))
            .show(ui, |ui| {
                // The sidebar shares the top strip but the breadcrumb is
                // part of the workspace column. Its desktop gutter is 20 px
                // (WorkspacePageHeader.tsx and index.css), less the 16 px frame.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), t3_theme::HEADER_HEIGHT - 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let inset = if self.sidebar_visible { t3_theme::SIDEBAR_WIDTH + 4.0 } else { 168.0 };
                        ui.add_space(inset);
                        let crumbs = ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            ui.set_max_width((ui.available_width() - 220.0).max(0.0));
                            if let Some(project) = &project {
                                ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    project_breadcrumb_mark(ui, project);
                                    ui.label(
                                        RichText::new(&project.name)
                                            .font(t3_theme::medium(14.0))
                                            .color(Color32::from_rgb(123, 113, 113)),
                                    );
                                });
                                ui.label(RichText::new("/").color(Color32::from_rgb(123, 113, 113)).size(type_scale::lead()));
                            }
                            let label = title.as_ref().map_or("Gravel", |thread| thread.title.as_str());
                            ui.add(egui::Label::new(RichText::new(label).font(t3_theme::medium(14.0)).color(p.text)).truncate());
                        });
                        breadcrumb_right = crumbs.response.rect.right();
                    },
                );
            });
        let drag_left = (breadcrumb_right + 8.0).max(header.left() + 168.0);
        let drag_right = header.right() - 222.0;
        if drag_right > drag_left {
            let drag_rect = egui::Rect::from_min_max(
                egui::pos2(drag_left, header.top()),
                egui::pos2(drag_right, header.top() + t3_theme::HEADER_HEIGHT),
            );
            let drag = ui.interact(drag_rect, ui.id().with("titlebar_drag"), egui::Sense::click_and_drag());
            if drag.double_clicked_by(egui::PointerButton::Primary) {
                let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            } else if drag.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
        self.ui_sidebar_titlebar(ui, ctx, header);
        self.ui_header_actions(ui, ctx, header);
        // T3's page header has no bottom border: the token block sets
        // --workspace-topbar-height: 52px and neither WorkspacePageHeader nor
        // its container draws a border-b, and the 1100/1440 T3 captures show no
        // hairline anywhere in the first 75 rows. The stroke that used to sit
        // here was the only chrome line T3 does not have.
    }

    fn ui_sidebar_titlebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, header: egui::Rect) {
        let pal = t3_theme::palette();
        let y = header.top() + t3_theme::HEADER_HEIGHT / 2.0;
        let fg = Color32::from_rgb(123, 113, 113);
        let name = if self.sidebar_visible { "Hide sidebar" } else { "Show sidebar" };
        let controls = [
            (24.0, name, icons::PANEL_LEFT, true),
            (123.0, "Back", icons::ARROW_LEFT, self.thread_history_index > 0),
            (151.0, "Forward", icons::ARROW_RIGHT, self.thread_history_index + 1 < self.thread_history.len()),
        ];
        ui.painter().text(egui::pos2(header.left()+50.0, y), egui::Align2::LEFT_CENTER, "Gravel", t3_theme::medium(14.0), pal.text);
        for (i, (x, label, icon, enabled)) in controls.into_iter().enumerate() {
            let center = egui::pos2(header.left()+x, y);
            let rect = egui::Rect::from_center_size(center, egui::vec2(24.0, 24.0));
            let clicked = {
                let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
                let response = ui.interact(rect, ui.id().with(("workspace_titlebar", i)), sense);
                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
                if response.hovered() || response.has_focus() {
                    ui.painter().rect_filled(rect, 6.0, pal.chip);
                }
                let color = if enabled { fg } else { Color32::from_gray(171) };
                let size = if i == 0 { 16.0 } else { 14.0 };
                icons::paint(ui.painter(), egui::Rect::from_center_size(center, egui::vec2(size, size)), icon, color, 2.0);
                enabled && response.on_hover_text(label).clicked()
            };
            if clicked {
                if i == 0 {
                    self.sidebar_visible = !self.sidebar_visible;
                } else {
                    self.thread_history_index = if i == 1 { self.thread_history_index - 1 } else { self.thread_history_index + 1 };
                    if let Some(&id) = self.thread_history.get(self.thread_history_index) {
                        self.open_thread(ctx, id);
                    }
                }
            }
        }
    }

    fn ui_header_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, header: egui::Rect) {
        let pal = t3_theme::palette();
        let ink = Color32::from_rgb(76, 70, 70);
        let y = header.top() + t3_theme::HEADER_HEIGHT / 2.0;
        let enabled = self.selected_thread.is_some() && self.workspace_tab == WorkspaceTab::Chat;
        for (i, (label, active, icon)) in [
            ("Toggle thread details", self.header_details_open, None),
            ("Toggle terminal drawer", self.header_terminal_open, Some(icons::PANEL_BOTTOM)),
            ("Toggle right panel", self.header_workspace_open, Some(icons::PANEL_RIGHT)),
        ].into_iter().enumerate() {
            let center = egui::pos2(header.right() - 204.0 + 32.0 * i as f32, y);
            let rect = egui::Rect::from_center_size(center, egui::vec2(28.0, 28.0));
            let clicked = {
                // These are positioned within the fixed-height strip. A layout
                // scope here would advance the parent cursor below the strip.
                let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
                let response = ui.interact(rect, ui.id().with(("page_panel", i)), sense);
                probe_hdr(ui, "page_panel", i as u8, rect, header, enabled, &response);

                response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
                if active || response.hovered() || response.has_focus() {
                    ui.painter().rect_filled(rect, 8.0, pal.chip);
                }
                let fg = if enabled { ink } else { pal.text_muted };
                let icon_rect = egui::Rect::from_center_size(center, egui::vec2(16.0, 16.0));
                if let Some(svg) = icon {
                    icons::paint(ui.painter(), icon_rect, svg, fg, 2.0);
                } else {
                    // SquareMenu, same 16px canvas as the neighboring panel icons.
                    ui.painter().rect_stroke(icon_rect.shrink(1.75), 1.4, egui::Stroke::new(1.3, fg), egui::StrokeKind::Middle);
                    for dy in [-3.0, 0.0, 3.0] {
                        ui.painter().line_segment([center + egui::vec2(-3.4, dy), center + egui::vec2(3.4, dy)], egui::Stroke::new(1.15, fg));
                    }
                }
                enabled && response.on_hover_text(label).clicked()
            };
            if clicked {
                match i {
                    0 => self.header_details_open = !self.header_details_open,
                    1 => {
                        self.header_terminal_open = !self.header_terminal_open;
                        if let Some(id) = self.selected_thread.filter(|_| self.header_terminal_open) {
                            self.fetch_terminal(ctx, id);
                        }
                    }
                    2 => {
                        self.header_workspace_open = !self.header_workspace_open;
                        if let Some(id) = self.selected_thread.filter(|_| self.header_workspace_open) {
                            self.fetch_files(ctx, id, self.files_path.clone(), false);
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }

        // Keep window operations separate from the workspace panel toggles.
        let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        for (i, (label, icon, command)) in [
            ("Minimize window", icons::MINUS, egui::ViewportCommand::Minimized(true)),
            (if maximized { "Restore window" } else { "Maximize window" }, icons::SQUARE, egui::ViewportCommand::Maximized(!maximized)),
            ("Close window", icons::X, egui::ViewportCommand::Close),
        ].into_iter().enumerate() {
            let center = egui::pos2(header.right() - 96.0 + 37.0 * i as f32, y);
            let rect = egui::Rect::from_center_size(center, egui::vec2(24.0, 24.0));
            let response = ui.interact(rect, ui.id().with(("page_window", i)), egui::Sense::click());
            probe_hdr(ui, "page_window", i as u8, rect, header, true, &response);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
            let pal = t3_theme::palette();
            let fill = if response.hovered() || response.has_focus() { pal.tab_active_hover } else { pal.tab_active };
            ui.painter().circle_filled(center, 12.0, fill);
            icons::paint(ui.painter(), egui::Rect::from_center_size(center, egui::vec2(12.0, 12.0)), icon, ink, 3.0);
            if response.on_hover_text(label).clicked() {
                ctx.send_viewport_cmd(command);
            }
        }
    }

    fn ui_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.connected {
            self.ui_header(ui, ctx);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.heading("Gravel");
            let unread = self
                .awareness
                .iter()
                .filter(|delivery| delivery.id > self.awareness_seen_id)
                .count();
            let bell = if unread > 0 {
                format!("Notifications ({unread})")
            } else {
                "Notifications".to_string()
            };
            if ui.button(bell).clicked() {
                self.awareness_open = !self.awareness_open;
            }
            if self.busy("connect") {
                ui.spinner();
                ui.label(self.tr("connecting"));
            } else if self.busy("lists") {
                ui.spinner();
                ui.label("refreshing lists…");
            }
            let status = if self.connected {
                match &self.origin {
                    Some(origin) => (format!("Connected to {origin}"), status_color("completed")),
                    None => ("Connected".to_owned(), status_color("completed")),
                }
            } else if self.origin.is_some() && self.token_source != TokenSource::Unresolved {
                (
                    "Not connected — see below".to_owned(),
                    status_color("failed"),
                )
            } else {
                ("Not connected".to_owned(), status_color("failed"))
            };
            ui.colored_label(status.1, status.0);
            if ui
                .add_enabled(
                    !self.busy("connect") && !self.busy("lists"),
                    egui::Button::new(self.tr("refresh")),
                )
                .clicked()
            {
                self.refresh_lists(ctx);
            }
            if ui
                .checkbox(&mut self.show_archived, "Show archived threads")
                .changed()
            {
                self.fetch_threads(ctx);
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.label(self.tr("server"));
            let url_response = ui.add(
                egui::TextEdit::singleline(&mut self.server_url).id_salt("server_url")
                    .hint_text(DEFAULT_URL)
                    .desired_width(300.0),
            );
            if enter_pressed(ui, &url_response) {
                self.connect(ctx);
            }
            ui.label("Token file");
            let path_response = ui.add(
                egui::TextEdit::singleline(&mut self.token_path).id_salt("token_path")
                    .hint_text("/path/to/access-token")
                    .desired_width(250.0),
            );
            if enter_pressed(ui, &path_response) {
                self.connect(ctx);
            }
            ui.label(self.tr("token"));
            let token_response = ui.add(
                egui::TextEdit::singleline(&mut self.typed_token).id_salt("typed_token")
                    .password(true)
                    .hint_text("optional, this session only")
                    .desired_width(200.0),
            );
            if enter_pressed(ui, &token_response) {
                self.connect(ctx);
            }
            if ui
                .add_enabled(!self.busy("connect"), egui::Button::new(self.tr("connect")))
                .clicked()
            {
                self.connect(ctx);
            }
        });

        let mut chosen_profile: Option<String> = None;
        let mut save_profile = false;
        let mut remove_profile = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Server profile");
            let current = self.current_profile_label();
            let profiles = self.connections.profiles.clone();
            t3_select(ui, "connection-profile", current.clone(), None, |ui| {
                    if profiles.is_empty() {
                        ui.label("No saved profiles yet");
                    }
                    for profile in &profiles {
                        if ui
                            .selectable_label(
                                profile.label == current,
                                format!("{} — {}", profile.label, profile.url),
                            )
                            .clicked()
                        {
                            chosen_profile = Some(profile.label.clone());
                        }
                    }
                });
            ui.add(
                egui::TextEdit::singleline(&mut self.new_profile_label).id_salt("new_profile_label")
                    .hint_text("New profile label")
                    .desired_width(160.0),
            );
            if ui.button("Save profile").clicked() {
                save_profile = true;
            }
            let can_remove = profiles.iter().any(|p| p.label == current);
            if ui
                .add_enabled(can_remove, egui::Button::new("Remove profile"))
                .clicked()
            {
                remove_profile = true;
            }
        });
        if save_profile {
            self.save_current_profile();
        }
        if remove_profile {
            self.remove_current_profile();
        }
        if let Some(label) = chosen_profile {
            self.select_profile(ctx, &label);
        }

        if self.connected && !self.language_fetched && !self.busy("language_fetch") {
            self.language_fetched = true;
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("language_fetch");
                self.spawn(
                    ctx,
                    Command::LanguageFetch {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(self.tr("language"));
            let current_text = if workbench::i18n::is_supported(&self.language_setting) {
                workbench::i18n::native_language_name(&self.language_setting)
            } else {
                self.tr("system_default")
            };
            let mut picked: Option<String> = None;
            t3_select(ui, "desktop-language", current_text, None, |ui| {
                    let mut chosen = self.language_setting.clone();
                    if ui
                        .selectable_value(
                            &mut chosen,
                            workbench::i18n::SYSTEM_LANGUAGE.to_string(),
                            self.tr("system_default"),
                        )
                        .clicked()
                    {
                        picked = Some(chosen.clone());
                    }
                    for supported in workbench::i18n::SUPPORTED_LOCALES.iter() {
                        if ui
                            .selectable_value(
                                &mut chosen,
                                (*supported).to_string(),
                                workbench::i18n::native_language_name(supported),
                            )
                            .clicked()
                        {
                            picked = Some(chosen.clone());
                        }
                    }
                });
            if let Some(language) = picked {
                self.apply_language(ctx, language);
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.label(self.token_source.describe());
        });
        self.ui_local_server(ui, ctx);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                "Connect applies the URL and token above. Remote servers must use HTTPS; \
                 credentials in the URL are rejected and redirects are not followed.",
            );
        });

        let error = self.error.clone();
        if let Some(error) = error {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(Color32::from_rgb(220, 38, 38), format!("Error: {error}"));
                if ui.button(self.tr("dismiss")).clicked() {
                    self.error = None;
                }
            });
        } else if let Some(notice) = self.notice.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(Color32::from_rgb(22, 163, 74), notice);
            });
        }
    }

    fn ui_sidebar_search(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let width = ui.available_width();
        let (row, _) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::hover());
        let cy = row.top() + 23.0;
        let fg = Color32::from_rgb(123, 113, 113);
        let magnifier = egui::Rect::from_center_size(egui::pos2(row.left()+24.0, cy), egui::vec2(16.0, 16.0));
        icons::paint(ui.painter(), magnifier, icons::SEARCH, fg, 2.0);
        let search_rect = egui::Rect::from_min_size(egui::pos2(row.left()+38.0, cy-7.0), egui::vec2((width-115.0).max(0.0), 22.0));
        let search_id = ui.id().with("sidebar_search");
        let focused = self.sidebar_search_focused || ui.memory(|m| m.has_focus(search_id));
        let (clear, previous, next, open) = if focused {
            ctx.input_mut(|i| {
                let mods = egui::Modifiers::NONE;
                (
                    i.consume_key(mods, egui::Key::Escape),
                    i.consume_key(mods, egui::Key::ArrowUp),
                    i.consume_key(mods, egui::Key::ArrowDown),
                    i.consume_key(mods, egui::Key::Enter),
                )
            })
        } else {
            (false, false, false, false)
        };
        if clear {
            self.sidebar_search.clear();
            self.sidebar_search_index = 0;
        }
        let input = ui.put(search_rect, egui::TextEdit::singleline(&mut self.sidebar_search).id(search_id).frame(egui::Frame::NONE).margin(egui::Margin::ZERO).font(t3_theme::medium(14.0)).hint_text(egui::RichText::new("Search").font(t3_theme::medium(14.0))));
        if clear {
            ui.memory_mut(|m| m.request_focus(search_id));
        }
        if input.changed() { self.sidebar_search_index = 0; }
        let query = self.sidebar_search.trim().to_lowercase();
        if !query.is_empty() && (previous || next || open) {
            let matches: Vec<_> = self.threads.iter()
                .filter(|thread| self.sidebar_query_matches(thread, &query))
                .map(|thread| thread.id)
                .collect();
            if !matches.is_empty() {
                self.sidebar_search_index = self.sidebar_search_index.min(matches.len()-1);
                if previous {
                    self.sidebar_search_index = (self.sidebar_search_index + matches.len() - 1) % matches.len();
                }
                if next {
                    self.sidebar_search_index = (self.sidebar_search_index + 1) % matches.len();
                }
                if open {
                    let id = matches[self.sidebar_search_index];
                    self.sidebar_search.clear();
                    self.sidebar_search_index = 0;
                    ui.memory_mut(|m| m.surrender_focus(search_id));
                    self.select_thread(ctx, id);
                }
            }
        }
        for (index, (form, icon, label)) in [
            (SidebarForm::Project, icons::FOLDER_OPEN, "Add project"),
            (SidebarForm::Thread, icons::SQUARE_PEN, "New thread"),
        ].into_iter().enumerate() {
            let center = egui::pos2(row.right() - 51.0 + 28.0 * index as f32, cy + 1.0);
            let rect = egui::Rect::from_center_size(center, egui::vec2(26.0, 26.0));
            let response = ui.interact(rect, ui.id().with(("sidebar_form", index)), egui::Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
            if response.hovered() || response.has_focus() {
                ui.painter().rect_filled(rect, 6.0, t3_theme::palette().chip);
            }
            icons::paint(ui.painter(), egui::Rect::from_center_size(center, egui::vec2(16.0, 16.0)), icon, fg, 2.0);
            if response.on_hover_text(label).clicked() {
                self.forms_open = !(self.forms_open && self.sidebar_form == Some(form));
                self.sidebar_form = Some(form);
            }
        }
        self.sidebar_search_focused = ui.memory(|m| m.has_focus(search_id));
    }

    /// T3's project row shows how long ago the project last moved: `6h`,
    /// `3d`, `2w`. Newest thread timestamp in the project is the clock.
    fn project_age(&self, project_id: i64) -> Option<String> {
        let newest = self
            .threads
            .iter()
            .filter(|thread| thread.project_id == project_id)
            .filter_map(|thread| thread.updated_at)
            .max()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as i64;
        let secs = ((now - newest) / 1000).max(0);
        Some(if secs < 60 {
            "now".to_owned()
        } else if secs < 3600 {
            format!("{}m", secs / 60)
        } else if secs < 86_400 {
            format!("{}h", secs / 3600)
        } else if secs < 604_800 {
            format!("{}d", secs / 86_400)
        } else {
            format!("{}w", secs / 604_800)
        })
    }

    fn sidebar_query_matches(&self, thread: &Thread, query: &str) -> bool {
        thread.title.to_lowercase().contains(query)
            || self.project_name(thread.project_id).to_lowercase().contains(query)
    }

    /// Sidebar footer: settled count row plus the utility icon row. Geometry
    /// comes from t3w8-1100x780: settled label ink x18..57 on y707..715, count
    /// right-aligned to x216, chevron x228..232, and the icon row centred on
    /// y756 with icons at x17, 52, 88, 126 (16px each). The circled up-arrow at
    /// x223..238 is T3's update pill; Gravel has no update channel, so it is
    /// not drawn rather than drawn inert.
    fn ui_sidebar_footer(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let pal = t3_theme::palette();
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 80.0),
            egui::Sense::hover(),
        );
        let fg = Color32::from_rgb(123, 113, 113);
        let settled = self.settled_threads.len();
        let row = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 8.0, rect.top() + 1.0),
            egui::pos2(rect.right() - 8.0, rect.top() + 23.0),
        );
        let response = ui.interact(row, ui.id().with("sidebar_settled_row"), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Settled threads")
        });
        if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(row, 6.0, pal.chip);
        }
        let text_y = rect.top() + 11.0;
        let settled_label = self.tr("settled");
        ui.painter().text(
            egui::pos2(rect.left() + 18.0, text_y),
            egui::Align2::LEFT_CENTER,
            settled_label,
            t3_theme::medium(12.0),
            pal.text_muted,
        );
        ui.painter().text(
            egui::pos2(rect.left() + 216.0, text_y),
            egui::Align2::RIGHT_CENTER,
            settled.to_string(),
            t3_theme::medium(12.0),
            pal.text_muted,
        );
        icons::paint(
            ui.painter(),
            egui::Rect::from_center_size(egui::pos2(rect.left() + 230.0, text_y), egui::vec2(10.0, 10.0)),
            icons::CHEVRON_RIGHT,
            fg,
            2.0,
        );
        if response.clicked() {
            self.settled_shelf_expanded = !self.settled_shelf_expanded;
        }
        let icons_y = rect.top() + 56.0;
        // T3's update pill sits at 131.5 with a circled up arrow and only shows
        // when there is a release to move to; the server decides that from its
        // configured feed, so an unpublished repo simply never draws it.
        if let Some((latest, url)) = self.update_behind() {
            let center = egui::pos2(rect.left() + 131.5, icons_y);
            let hit = egui::Rect::from_center_size(center, egui::vec2(26.0, 26.0));
            let response = ui.interact(hit, ui.id().with("update_pill"), egui::Sense::click());
            if response.hovered() {
                ui.painter().rect_filled(hit, 6.0, pal.chip);
            }
            let circle = egui::Rect::from_center_size(center, egui::vec2(16.0, 16.0));
            ui.painter()
                .circle_stroke(circle.center(), 8.0, egui::Stroke::new(1.2, fg));
            let glyph = egui::Rect::from_center_size(center, egui::vec2(9.0, 9.0));
            icons::paint(ui.painter(), glyph, icons::ARROW_UP, fg, 1.8);
            let tip = match &url {
                Some(url) => format!("Update available: {latest}\n{url}"),
                None => format!("Update available: {latest}"),
            };
            if response.on_hover_text(tip).clicked()
                && let Some(url) = url
            {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
        }
        // T3 hides utility entries whose feature the environment does not
        // support, and hides the ones the user turned off in Settings (its
        // `hiddenNavigationEntries`); Settings itself is never hideable. All
        // four surfaces exist in Gravel now - Pull requests and Issues through
        // the forge pages, Usage through WorkspacePage::Usage - so the row
        // draws them and `hidden_nav_entries` is what removes one. The update
        // pill at 131.5 stays conditional on there being a release to move to.
        // Slots are explicit: T3's row is pull requests, issues, usage at
        // 23.5 / 59.5 / 95.5 and the update pill at 131.5. Only the entries
        // whose surface exists are drawn, each in its own measured slot.
        for (slot, icon, label, live) in [
            (23.5, icons::GIT_PULL_REQUEST, "Pull requests", true),
            (59.5, icons::CIRCLE_DOT, "Issues", true),
            (95.5, icons::CHART, "Usage", true),
            // Settings is ours, not one of T3's four row entries; it takes the
            // pill slot until the update pill exists, then moves to the top
            // cluster where T3 keeps it.
            // Settings is not a property of the open thread - a person who has
            // just installed the app has no thread and still needs it - so it
            // is live whenever the row is drawn.
            (
                if self.update_behind().is_some() { 167.5 } else { 131.5 },
                icons::SETTINGS,
                "Settings",
                true,
            ),
        ] {
            if label != "Settings"
                && self
                    .desk
                    .hidden_nav_entries
                    .iter()
                    .any(|hidden| hidden == label)
            {
                continue;
            }
            let center = egui::pos2(rect.left() + slot, icons_y);
            let hit = egui::Rect::from_center_size(center, egui::vec2(26.0, 26.0));
            // T3 draws every utility glyph in the same muted grey at rest; only
            // hover adds a chip, so a control we cannot honour looks the same
            // as one we can until the pointer is on it.
            let ink = fg;
            if std::env::var_os("GRAVEL_RECT_LOG").is_some() {
                eprintln!(
                    "RECT icon-{label} x={:.1} y={:.1} w={:.1} h={:.1} ppp={:.3}",
                    hit.left(),
                    hit.top(),
                    hit.width(),
                    hit.height(),
                    ui.ctx().pixels_per_point()
                );
            }
            let response = ui.interact(
                hit,
                ui.id().with(("sidebar_utility", slot as u32)),
                if live { egui::Sense::click() } else { egui::Sense::hover() },
            );
            if std::env::var_os("GRAVEL_RECT_LOG").is_some() {
                let pos = ui.ctx().pointer_interact_pos();
                eprintln!(
                    "RECT-UTIL {label} slot={slot:.1} rect=({:.1},{:.1})-({:.1},{:.1}) clip=({:.1},{:.1})-({:.1},{:.1}) vis={} pos={:?} hover={} click={} layer={:?}",
                    hit.left(), hit.top(), hit.right(), hit.bottom(),
                    ui.clip_rect().left(), ui.clip_rect().top(), ui.clip_rect().right(), ui.clip_rect().bottom(),
                    ui.is_rect_visible(hit), pos, response.hovered(), response.clicked(),
                    pos.map(|q| ui.ctx().layer_id_at(q))
                );
            }
            if live && (response.hovered() || response.has_focus()) {
                ui.painter().rect_filled(hit, 6.0, pal.chip);
            }
            let glyph = egui::Rect::from_center_size(center, egui::vec2(16.0, 16.0));
            icons::paint(ui.painter(), glyph, icon, ink, 2.0);
            if live {
                if response.on_hover_text(label).clicked() {
                    if label == "Usage" {
                        self.page = WorkspacePage::Usage;
                        self.fetch_usage(ui.ctx());
                    } else if label == "Issues" {
                        self.page = WorkspacePage::Issues;
                        if let Some(thread_id) = self.selected_thread {
                            self.fetch_forge(ui.ctx(), thread_id);
                        }
                    } else if label == "Pull requests" {
                        self.page = WorkspacePage::Pulls;
                        if let Some(thread_id) = self.selected_thread {
                            self.fetch_forge(ui.ctx(), thread_id);
                        }
                    } else {
                        self.page = WorkspacePage::Settings;
                    }
                }
            } else {
                response.on_hover_text(format!("{label}: not available in this build"));
            }
        }
    }

    /// Move a project card to another card's place and keep the result, the way
    /// T3's `reorderProjects` writes its `projectOrder` list.
    fn move_project(&mut self, from: usize, to: usize) {
        let mut ordered = self.projects.clone();
        ordered.sort_by_key(|project| {
            let key = project.id.to_string();
            self.desk
                .project_order
                .iter()
                .position(|saved| *saved == key)
                .unwrap_or(usize::MAX)
        });
        if from >= ordered.len() || to >= ordered.len() {
            return;
        }
        let moved = ordered.remove(from);
        ordered.insert(to, moved);
        self.desk.project_order = ordered
            .iter()
            .map(|project| project.id.to_string())
            .collect();
        // A drag is a manual arrangement: if a timestamp order is in force the
        // cards would spring back, so the row switches to Manual and the drag
        // does what it looks like it does.
        self.desk.sidebar_project_sort = "manual".to_owned();
        self.desk.save();
    }

    /// The sidebar's project order, T3's `sidebarProjectSortOrder` (its
    /// `sortProjectsByActivity`): Manual keeps the order the cards were dragged
    /// into, and the two timestamp orders put the newest project first and break
    /// ties by name. `Last user message` reads each project's newest thread,
    /// skipping archived ones, the way T3's list does.
    fn ordered_projects(&self) -> Vec<Project> {
        let mut ordered = self.projects.clone();
        let by_name = |a: &Project, b: &Project| {
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
        };
        match self.desk.sidebar_project_sort.as_str() {
            "created_at" => {
                ordered.sort_by(|a, b| {
                    b.created_at
                        .unwrap_or(0)
                        .cmp(&a.created_at.unwrap_or(0))
                        .then_with(|| by_name(a, b))
                });
            }
            "updated_at" => {
                let stamp = |project: &Project| -> i64 {
                    self.threads
                        .iter()
                        .filter(|thread| thread.project_id == project.id && !thread.archived)
                        .filter_map(|thread| thread.updated_at)
                        .max()
                        .unwrap_or_else(|| project.updated_at.unwrap_or(0))
                };
                ordered.sort_by(|a, b| stamp(b).cmp(&stamp(a)).then_with(|| by_name(a, b)));
            }
            _ => {
                ordered.sort_by_key(|project| {
                    let key = project.id.to_string();
                    self.desk
                        .project_order
                        .iter()
                        .position(|saved| *saved == key)
                        .unwrap_or(usize::MAX)
                });
            }
        }
        ordered
    }

    fn ui_sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.connected {
            self.ui_sidebar_search(ui, ctx);
        }
        if self.connected {
            // T3 pins the footer to the bottom of the column: the settled row
            // and the utility icon row. Measured on t3w8-1100x780.
            egui::TopBottomPanel::bottom("sidebar_footer")
                .exact_height(80.0)
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(t3_theme::palette().page))
                .show_inside(ui, |ui| self.ui_sidebar_footer(ui, ctx));
        }
        let query = self.sidebar_search.trim().to_lowercase();
        egui::ScrollArea::vertical()
            .id_salt("sidebar_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // -- Project row, as T3's sidebar head ----------------------
                // T3 puts the project row inside the same white card as the
                // thread rows: a 24 px avatar tile with the project initials,
                // the name at 14 px, and the project's age right-aligned. The
                // add-project control replaces the age while the row is
                // hovered, so nothing sits there that T3 does not draw.
                let pal = t3_theme::palette();
                // T3 leaves 20 px between the search row and the card head.
                ui.add_space(10.0);
                let card_left = ui.max_rect().left();
                let card_right = ui.max_rect().right();
                // T3's sidebar is one card per project: the project's head,
                // then that project's own threads. One card wrapped around
                // every project's threads made the app read as a viewer of a
                // single project - the second project never appeared at all,
                // and its threads sat loose under the first project's name.
                // T3 keeps the sidebar's project order in its UI state store as
                // `projectOrder` and sets it by dragging a project row, so the
                // order lives in the saved state rather than behind a toggle.
                let ordered = self.ordered_projects();
                let listed: Vec<_> = ordered.iter().map(|p| p.id).collect();
                let mut groups: Vec<(Option<usize>, Vec<Thread>)> = Vec::new();
                for (index, project) in ordered.iter().enumerate() {
                    let mine: Vec<Thread> = self
                        .threads
                        .iter()
                        .filter(|thread| thread.project_id == project.id && !thread.side_chat)
                        .cloned()
                        .collect();
                    groups.push((Some(index), mine));
                }
                // A thread whose project is no longer listed still has to be
                // reachable: it gets a headless card of its own at the end
                // rather than disappearing from the sidebar.
                let loose: Vec<Thread> = self
                    .threads
                    .iter()
                    .filter(|thread| !listed.contains(&thread.project_id) && !thread.side_chat)
                    .cloned()
                    .collect();
                if !loose.is_empty() {
                    groups.push((None, loose));
                }
                let group_count = groups.len();
                let mut clicked_thread: Option<i64> = None;
                let mut found = 0usize;
                let mut card_rects: Vec<(usize, egui::Rect)> = Vec::new();
                for (group_index, (project_index, group_threads)) in groups.into_iter().enumerate() {
                if group_index > 0 {
                    ui.add_space(8.0);
                }
                let rows_top = ui.cursor().top();
                let card_fill = ui.painter().add(egui::Shape::Noop);
                let card_edge = ui.painter().add(egui::Shape::Noop);
                let group_project = project_index.and_then(|index| ordered.get(index).cloned());
                if let Some(project) = group_project {
                    let (proj_rect, proj_response) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 32.0),
                        egui::Sense::click_and_drag(),
                    );
                    // T3 avatar tile measures 16x16 at x18, y112 in the
                    // 1100 frame, five px below the row top.
                    let avatar = egui::Rect::from_min_size(
                        egui::pos2(proj_rect.min.x + 18.0, proj_rect.min.y + 5.0),
                        egui::vec2(16.0, 16.0),
                    );
                    ui.painter().rect_filled(
                        avatar,
                        egui::CornerRadius::same(6),
                        Color32::from_rgb(0xfd, 0xec, 0xe4),
                    );
                    let initials: String = project
                        .name
                        .chars()
                        .filter(|c| c.is_alphanumeric())
                        .take(2)
                        .collect::<String>()
                        .to_uppercase();
                    ui.painter().text(
                        avatar.center(),
                        egui::Align2::CENTER_CENTER,
                        &initials,
                        egui::FontId::proportional(8.0),
                        pal.accent,
                    );
                    ui.painter().text(
                        egui::pos2(avatar.right() + 6.0, proj_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        &project.name,
                        t3_theme::medium(14.0),
                        pal.text,
                    );
                    if proj_response.hovered() {
                        let plus_rect = egui::Rect::from_center_size(
                            egui::pos2(proj_rect.right() - 16.0, proj_rect.center().y),
                            egui::vec2(20.0, 20.0),
                        );
                        let plus = ui.interact(
                            plus_rect,
                            ui.id().with("sidebar_add_project"),
                            egui::Sense::click(),
                        );
                        let ink = if plus.hovered() { pal.text } else { pal.text_muted };
                        ui.painter().text(
                            plus_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "+",
                            egui::FontId::proportional(15.0),
                            ink,
                        );
                        if plus.on_hover_text("Add project or thread").clicked() {
                            self.forms_open = !self.forms_open;
                            self.sidebar_form = None;
                        }
                    } else if let Some(age) = self.project_age(project.id) {
                        ui.painter().text(
                            egui::pos2(proj_rect.right() - 8.0, proj_rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            &age,
                            egui::FontId::proportional(12.0),
                            pal.text_muted,
                        );
                    }
                    if proj_response.drag_started() {
                        if let Some(index) = project_index {
                            self.sidebar_drag_project = Some(index);
                        }
                    }
                    if self.sidebar_drag_project == project_index {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                }
                if group_index == 0 && self.forms_open && self.sidebar_form != Some(SidebarForm::Thread) {
                ui.label("Add project");
                let path_response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_project_path).id_salt("new_project_path")
                        .hint_text("/absolute/path/to/project")
                        .desired_width(f32::INFINITY),
                );
                let path_entered = enter_pressed(ui, &path_response);
                let name_response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_project_name).id_salt("new_project_name")
                        .hint_text("Name (optional)")
                        .desired_width(f32::INFINITY),
                );
                let name_entered = enter_pressed(ui, &name_response);
                let can_add = !self.new_project_path.trim().is_empty()
                    && !self.busy("add_project")
                    && self.ready();
                if ui
                    .add_enabled(can_add, egui::Button::new("Add project"))
                    .clicked()
                    || path_entered
                    || name_entered
                {
                    self.try_add_project(ctx);
                }
                }

                // -- Threads ----------------------------------------------
                // T3 goes straight from the project row to thread rows: no
                // section heading and no active counter above the list.
                if self.threads.is_empty() {
                    ui.label("No threads to show. Create one below.");
                } else {
                    for thread in &group_threads {
                        if self.settled_threads.contains(&thread.id) { continue; }
                        if !self.sidebar_query_matches(thread, &query) { continue; }
                        let selected = if query.is_empty() {
                            self.selected_thread == Some(thread.id)
                        } else {
                            found == self.sidebar_search_index
                        };
                        found += 1;
                        let title = if thread.title.trim().is_empty() {
                            "Untitled thread".to_owned()
                        } else {
                            thread.title.clone()
                        };
                        let subtitle = if self.environment_label.trim().is_empty() {
                            self.project_name(thread.project_id)
                        } else {
                            self.environment_label.clone()
                        };
                        // T3 draws each thread as one rounded row: the title on
                        // the first line, the cloud mark and environment label on
                        // the second, the model mark at the right edge, and a
                        // soft fill on the row of the open thread.
                        let row_width = ui.available_width();
                        let compact_rows = self.desk.sidebar_row_layout == "compact";
                        let (row_rect, row_response) = ui.allocate_exact_size(
                            egui::vec2(row_width, if compact_rows { 28.0 } else { 40.0 }),
                            egui::Sense::click(),
                        );
                        if thread.pinned && !compact_rows {
                            let pin_rect = egui::Rect::from_center_size(
                                egui::pos2(row_rect.right() - 92.0, row_rect.top() + 20.0),
                                egui::vec2(12.0, 12.0),
                            );
                            icons::paint(
                                ui.painter(),
                                pin_rect,
                                icons::CIRCLE_DOT,
                                t3_theme::palette().text_muted,
                                1.4,
                            );
                        }
                        // T3's open row is not a grey pill: it is the row
                        // fill `--sidebar-row-active` (white in the light
                        // theme) plus a 1px inset ring at 70% of the sidebar
                        // border, rounded-md (SidebarThreadRow.tsx:1185-1190).
                        // Hover on an unselected row is `--sidebar-row-hover`,
                        // zinc-25.
                        let row_radius = egui::CornerRadius::same(6);
                        let fill = row_rect.shrink(1.0);
                        if selected {
                            ui.painter().rect_filled(fill, row_radius, t3_theme::palette().row_active);
                            ui.painter().rect_stroke(
                                fill,
                                row_radius,
                                egui::Stroke::new(1.0, t3_theme::palette().row_active_ring),
                                egui::StrokeKind::Inside,
                            );
                        } else if row_response.hovered() {
                            ui.painter().rect_filled(
                                fill,
                                row_radius,
                                Color32::from_rgb(250, 250, 250),
                            );
                        }
                        let title_y = if compact_rows {
                            row_rect.center().y - 9.0
                        } else {
                            row_rect.min.y + 4.0
                        };
                        ui.painter().text(
                            egui::pos2(row_rect.min.x + 8.0, title_y),
                            egui::Align2::LEFT_TOP,
                            &title,
                            t3_theme::medium(14.0),
                            t3_theme::palette().text,
                        );
                        if !compact_rows {
                        let sub_origin =
                            egui::pos2(row_rect.min.x + 8.0, row_rect.min.y + 23.0);
                        let icon_rect =
                            egui::Rect::from_min_size(sub_origin, egui::vec2(13.0, 13.0));
                        icons::paint(
                            ui.painter(),
                            icon_rect,
                            icons::CLOUD,
                            t3_theme::palette().text_muted,
                            1.4,
                        );
                        ui.painter().text(
                            egui::pos2(icon_rect.right() + 5.0, sub_origin.y + 1.0),
                            egui::Align2::LEFT_TOP,
                            &subtitle,
                            egui::FontId::proportional(11.0),
                            t3_theme::palette().text_muted,
                        );
                        if let Some(texture) =
                            provider_mark(ui.ctx(), &self.local_data_dir, &thread.provider)
                        {
                            let mark_rect = egui::Rect::from_center_size(
                                egui::pos2(row_rect.right() - 16.0, row_rect.center().y),
                                egui::vec2(16.0, 16.0),
                            );
                            ui.painter().image(
                                texture,
                                mark_rect,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                t3_theme::palette().text_muted,
                            );
                        }
                        }
                        if row_response.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if row_response.clicked() {
                            clicked_thread = Some(thread.id);
                        }
                    }
                    let rows_bottom = ui.cursor().top();
                    if rows_bottom > rows_top + 4.0 {
                        let card_rect = egui::Rect::from_min_max(
                            egui::pos2(card_left, rows_top - 4.0),
                            egui::pos2(card_right, rows_bottom + 4.0),
                        );
                        if let Some(index) = project_index {
                            card_rects.push((index, card_rect));
                        }
                        let pal = t3_theme::palette();
                        ui.painter().set(
                            card_fill,
                            egui::Shape::rect_filled(
                                card_rect,
                                egui::CornerRadius::same(10),
                                pal.card,
                            ),
                        );
                        ui.painter().set(
                            card_edge,
                            egui::Shape::rect_stroke(
                                card_rect,
                                egui::CornerRadius::same(10),
                                t3_theme::hairline(&pal),
                                egui::StrokeKind::Inside,
                            ),
                        );
                    }
                    if group_index + 1 == group_count && found == 0 && !query.is_empty() {
                        ui.label("No matching threads");
                    }
                    if group_index + 1 == group_count && self.settled_shelf_expanded {
                        let settled: Vec<(i64, String)> = self
                            .threads
                            .iter()
                            .filter(|thread| self.settled_threads.contains(&thread.id))
                            .map(|thread| (thread.id, thread.title.clone()))
                            .collect();
                        if !settled.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("Settled")
                                    .size(type_scale::caption())
                                    .color(t3_theme::palette().text_muted),
                            );
                            for (id, title) in settled {
                                let label = if title.trim().is_empty() {
                                    "Untitled thread".to_owned()
                                } else {
                                    title
                                };
                                if ui
                                    .selectable_label(
                                        self.selected_thread == Some(id),
                                        RichText::new(label).font(t3_theme::medium(14.0)),
                                    )
                                    .clicked()
                                {
                                    clicked_thread = Some(id);
                                }
                            }
                        }
                    }
                }
                if let Some(dragged) = self.sidebar_drag_project {
                    if ctx.input(|input| input.pointer.any_released()) {
                        let target = ctx
                            .input(|input| input.pointer.interact_pos())
                            .and_then(|pos| {
                                card_rects
                                    .iter()
                                    .find(|(_, rect)| rect.contains(pos))
                                    .map(|(index, _)| *index)
                            });
                        if let Some(target) = target {
                            if target != dragged {
                                self.move_project(dragged, target);
                            }
                        }
                        self.sidebar_drag_project = None;
                    }
                }
                if let Some(thread_id) = clicked_thread {
                    self.select_thread(ctx, thread_id);
                }
                }

                if self.projects.is_empty()
                    && self.forms_open
                    && self.sidebar_form != Some(SidebarForm::Thread)
                {
                ui.label("Add project");
                let path_response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_project_path).id_salt("new_project_path")
                        .hint_text("/absolute/path/to/project")
                        .desired_width(f32::INFINITY),
                );
                let path_entered = enter_pressed(ui, &path_response);
                let name_response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_project_name).id_salt("new_project_name")
                        .hint_text("Name (optional)")
                        .desired_width(f32::INFINITY),
                );
                let name_entered = enter_pressed(ui, &name_response);
                let can_add = !self.new_project_path.trim().is_empty()
                    && !self.busy("add_project")
                    && self.ready();
                if ui
                    .add_enabled(can_add, egui::Button::new("Add project"))
                    .clicked()
                    || path_entered
                    || name_entered
                {
                    self.try_add_project(ctx);
                }
                }

                if self.forms_open && self.sidebar_form != Some(SidebarForm::Project) {
                ui.separator();

                // -- New thread --------------------------------------------
                ui.label(RichText::new(self.tr("new_thread")).strong());
                ui.label(self.tr("project"));
                if self.projects.is_empty() {
                    ui.label("Add a project first: the folder button at the top of the sidebar opens the form.");
                } else {
                    let mut clicked_project = None;
                    for project in &self.projects {
                        let selected = self.new_thread_project == Some(project.id);
                        if ui
                            .selectable_label(selected, project.name.clone())
                            .clicked()
                        {
                            clicked_project = Some(project.id);
                        }
                    }
                    if let Some(project_id) = clicked_project {
                        self.new_thread_project = Some(project_id);
                    }
                }

                // With no project there is nothing a thread could belong to,
                // so the form stops at the sentence that says what to do
                // instead of drawing fields and a Create button that cannot
                // be used.
                if !self.projects.is_empty() {
                ui.label(self.tr("title"));
                let title_response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_thread_title).id_salt("new_thread_title")
                        .hint_text("Thread title")
                        .desired_width(f32::INFINITY),
                );
                let title_entered = enter_pressed(ui, &title_response);

                ui.label(self.tr("provider"));
                if !self.provider_instances_fetched
                    && !self.busy("provider_instances")
                    && self.origin.is_some()
                {
                    // The list below names each driver's accounts, so it needs
                    // them as soon as the form is on screen rather than only
                    // after Settings > Providers has been visited.
                    self.fetch_provider_instances(ctx);
                }
                if self.providers.is_empty() {
                    ui.label("Loading providers… (connect to the server first)");
                } else {
                    let providers = self.providers.clone();
                    let instances = self.provider_instances.clone();
                    let mut clicked_provider = None;
                    // Eleven providers as plain rows pushed the branch field and
                    // the Create button off the bottom of the sidebar with no
                    // way to reach them, so the list scrolls inside a fixed
                    // height and the fields below it stay visible. The box is
                    // three whole rows: the old 84 px cut the fourth row through
                    // its middle, which read as a broken list and left the Model
                    // label jammed against the cut text.
                    let row_h = ui.text_style_height(&egui::TextStyle::Body)
                        + ui.spacing().button_padding.y * 2.0;
                    let pad_y = ui.spacing().button_padding.y;
                    // No box around the list: the sidebar's own scroll
                    // reaches every row, and a fixed height always ended by
                    // cutting a row through its middle - which is what left the
                    // Model label jammed against half a row of text.
                    {
                            // One row is one full-width target that elides
                            // instead of overflowing. The sidebar is narrower
                            // than a long account name, and these rows used to
                            // run past its edge and be cut mid-word with no sign
                            // that anything was missing.
                            let row = |ui: &mut egui::Ui,
                                       indent: f32,
                                       name: &str,
                                       trailing: Option<&str>,
                                       selected: bool,
                                       enabled: bool|
                             -> egui::Response {
                                let font = egui::TextStyle::Body.resolve(ui.style());
                                let visuals = ui.visuals().clone();
                                let sense = if enabled {
                                    egui::Sense::click()
                                } else {
                                    egui::Sense::hover()
                                };
                                let (rect, response) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), row_h),
                                    sense,
                                );
                                if selected {
                                    ui.painter()
                                        .rect_filled(rect, 4.0, visuals.selection.bg_fill);
                                } else if enabled && response.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        4.0,
                                        visuals.widgets.hovered.weak_bg_fill,
                                    );
                                }
                                let color = if selected {
                                    visuals.selection.stroke.color
                                } else if enabled {
                                    visuals.text_color()
                                } else {
                                    visuals.weak_text_color()
                                };
                                let inner = rect.shrink2(egui::vec2(indent + 4.0, pad_y));
                                let mut name_w = inner.width();
                                if let Some(trailing) = trailing {
                                    // The id is what the thread stores and it is
                                    // short, so it keeps its width at the far
                                    // end of the row and the name gives way.
                                    let trailing_w = ui
                                        .painter()
                                        .layout_no_wrap(
                                            trailing.to_owned(),
                                            font.clone(),
                                            visuals.weak_text_color(),
                                        )
                                        .size()
                                        .x
                                        .min(inner.width() * 0.6);
                                    name_w = (inner.width() - trailing_w - 8.0).max(0.0);
                                    ui.put(
                                        egui::Rect::from_min_size(
                                            egui::pos2(inner.max.x - trailing_w, inner.min.y),
                                            egui::vec2(trailing_w, inner.height()),
                                        ),
                                        egui::Label::new(
                                            egui::RichText::new(trailing)
                                                .color(visuals.weak_text_color()),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                }
                                let full_w = ui
                                    .painter()
                                    .layout_no_wrap(name.to_owned(), font.clone(), color)
                                    .size()
                                    .x;
                                let elided = full_w > name_w + 0.5;
                                ui.put(
                                    egui::Rect::from_min_size(
                                        inner.min,
                                        egui::vec2(name_w, inner.height()),
                                    ),
                                    egui::Label::new(egui::RichText::new(name).color(color))
                                        .truncate()
                                        .selectable(false),
                                );
                                if elided {
                                    response.on_hover_text(match trailing {
                                        Some(trailing) => format!("{name} ({trailing})"),
                                        None => name.to_owned(),
                                    })
                                } else {
                                    response
                                }
                            };
                            for provider in &providers {
                                let selected = self.new_thread_provider == provider.id;
                                let name = if provider.available {
                                    provider.label.clone()
                                } else {
                                    format!("{} (unavailable)", provider.label)
                                };
                                let response = row(
                                    ui,
                                    0.0,
                                    &name,
                                    Some(&provider.command),
                                    selected,
                                    provider.available,
                                );
                                if response.clicked() && provider.available {
                                    clicked_provider = Some(provider.id.clone());
                                }
                                // The accounts stored under this driver, one
                                // row each, indented under it. A thread's
                                // provider string names an account when one is
                                // stored under that id, so picking a row here is
                                // the whole of "run this thread on that
                                // account". Without these rows a second
                                // signed-in account could not be chosen and
                                // every thread silently ran on the driver's
                                // default.
                                for instance in &instances {
                                    if instance.get("driver").and_then(Value::as_str)
                                        != Some(provider.id.as_str())
                                    {
                                        continue;
                                    }
                                    let Some(id) = instance.get("id").and_then(Value::as_str)
                                    else {
                                        continue;
                                    };
                                    let label = instance
                                        .get("displayName")
                                        .and_then(Value::as_str)
                                        .filter(|name| !name.trim().is_empty())
                                        .unwrap_or(id);
                                    let available = provider.available
                                        && instance
                                            .get("available")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                    let selected = self.new_thread_provider == id;
                                    let response =
                                        row(ui, 14.0, label, Some(id), selected, available);
                                    if response.clicked() && available {
                                        clicked_provider = Some(id.to_string());
                                    }
                                }
                            }
                    }
                    if let Some(provider_id) = clicked_provider {
                        self.new_thread_provider = provider_id;
                    }
                }

                ui.label(self.tr("local.model_optional"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_thread_model).id_salt("new_thread_model")
                        .hint_text(workbench::i18n::t(self.locale, "provider_default"))
                        .desired_width(f32::INFINITY),
                );
                ui.checkbox(&mut self.new_thread_writable, "Writable workspace");
                ui.label(self.tr("local.branch_optional"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_thread_branch).id_salt("new_thread_branch")
                        .hint_text(workbench::i18n::t(self.locale, "local.new_worktree_branch"))
                        .desired_width(f32::INFINITY),
                );
                ui.label(
                    "Leave branch blank to work in the project directory; \
                     a branch creates a separate worktree.",
                );
                let can_create = self.new_thread_project.is_some()
                    && !self.new_thread_title.trim().is_empty()
                    && self.provider_available(&self.new_thread_provider)
                    && !self.busy("add_thread")
                    && self.ready();
                if ui
                    .add_enabled(can_create, egui::Button::new("Create thread"))
                    .clicked()
                    || title_entered
                {
                    self.try_create_thread(ctx);
                }
                }
                }
            });
    }

    fn ui_settings_editor(&mut self, ui: &mut egui::Ui, running: bool) -> bool {
        ui.label(RichText::new("Thread settings").strong());
        ui.horizontal_wrapped(|ui| {
            ui.label(self.tr("title"));
            ui.add(egui::TextEdit::singleline(&mut self.settings_title).id_salt("settings_title").desired_width(280.0));
            ui.label(self.tr("model"));
            ui.add(
                egui::TextEdit::singleline(&mut self.settings_model).id_salt("settings_model")
                    .hint_text(workbench::i18n::t(self.locale, "provider_default"))
                    .desired_width(220.0),
            );
            ui.checkbox(&mut self.settings_writable, "Writable workspace");
        });
        ui.label(self.tr("provider"));
        ui.horizontal_wrapped(|ui| {
            let providers = self.providers.clone();
            let mut clicked_provider = None;
            for provider in &providers {
                let selected = self.settings_provider == provider.id;
                let text = if provider.available {
                    provider.label.clone()
                } else {
                    format!("{} (unavailable)", provider.label)
                };
                let response = if provider.available {
                    ui.selectable_label(selected, text)
                } else {
                    ui.add_enabled(false, egui::Button::selectable(selected, text))
                };
                if response.clicked() && provider.available {
                    clicked_provider = Some(provider.id.clone());
                }
            }
            // Preserve a provider the server no longer lists, instead of
            // silently switching when saving unrelated settings.
            if !providers
                .iter()
                .any(|provider| provider.id == self.settings_provider)
                && !self.settings_provider.trim().is_empty()
            {
                ui.label(format!("Current: {}", self.settings_provider));
            }
            if let Some(provider_id) = clicked_provider {
                self.settings_provider = provider_id;
            }
        });
        if running {
            ui.label("Wait for the run to finish before saving settings.");
        }
        ui.add_enabled(
            !running
                && !self.settings_title.trim().is_empty()
                && !self.busy("settings")
                && self.ready(),
            egui::Button::new("Save settings"),
        )
        .clicked()
    }


/// Minimal markdown rendering for the transcript: the constructs T3's own
/// renderer shows in a message - headings, bullets, ordered items, quotes,
/// tables and plain paragraphs. Deliberately small and readable rather than a
/// full CommonMark pass; the web UI keeps the complete renderer.
fn t3_markdown(ui: &mut egui::Ui, text: &str, table_surface: Color32, line_breaks: bool) {
    use egui::text::{LayoutJob, TextFormat};
    use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
    // ChatMarkdown.tsx:2390-2393 uses leading-relaxed. index.css:2460-2467
    // fixes the cell size to 14px, so its inherited line box is 22.75px.
    const TABLE_LINE_HEIGHT: f32 = 14.0 * 1.625;
    let modality_key = egui::Id::new("markdown_table_keyboard_modality");
    let modality_event = ui.input(|i| i.events.iter().rev().find_map(|event| match event {
        egui::Event::Key { pressed: true, .. } => Some(true),
        egui::Event::PointerButton { pressed: true, .. } | egui::Event::Touch { phase: egui::TouchPhase::Start, .. } => Some(false),
        _ => None,
    }));
    let keyboard_modality = ui.data_mut(|data| {
        if let Some(keyboard) = modality_event {
            data.insert_temp(modality_key, keyboard);
        }
        data.get_temp::<bool>(modality_key).unwrap_or(false)
    });
    fn with_fractional_table_pitch(galley: &mut std::sync::Arc<egui::Galley>) {
        if galley.rows.is_empty() {
            return;
        }
        // egui 0.34 rounds each row before accumulating. Keep the font
        // rasterization but position the existing meshes at the exact pitch.
        let galley = std::sync::Arc::make_mut(galley);
        let mut mesh_bounds = egui::Rect::NOTHING;
        for (index, row) in galley.rows.iter_mut().enumerate() {
            row.pos.y = index as f32 * TABLE_LINE_HEIGHT;
            mesh_bounds = mesh_bounds.union(row.row.visuals.mesh_bounds.translate(row.pos.to_vec2()));
        }
        galley.rect.max.y = galley.rows.len() as f32 * TABLE_LINE_HEIGHT;
        galley.mesh_bounds = mesh_bounds;
    }
    let pal = t3_theme::palette();
    let body = egui::FontId::proportional(14.0);
    let mono = egui::FontId::monospace(12.0);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    let fmt = |size: f32, bold: bool, italic: bool, code: bool, link: bool| {
        let mut f = TextFormat {
            font_id: if code { mono.clone() } else { egui::FontId::proportional(size) },
            color: if link { pal.accent } else { pal.text },
            italics: italic,
            ..Default::default()
        };
        if bold && !code {
            f.font_id = t3_theme::bold(size);
        }
        // Body line pitch stays T3's measured 22 px at the new 14 px type;
        // only the headings take the 1.45 multiplier.
        f.line_height = Some(if code { 20.0 } else if size > 15.0 { size * 1.45 } else { 22.0 });
        if code {
            f.background = Color32::from_rgb(0xf0, 0xee, 0xee);
        }
        f
    };
    let mut job = LayoutJob::default();
    job.wrap.max_width = ui.available_width();
    let (mut bold, mut italic, mut link) = (false, false, false);
    let mut size = 14.0_f32;
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut quote = 0usize;
    let mut in_code: Option<String> = None;
    let mut code_buf = String::new();
    let mut rows: Vec<Vec<LayoutJob>> = Vec::new();
    let mut cur_row: Vec<LayoutJob> = Vec::new();
    let mut in_table = false;
    let _ = &body;

    macro_rules! flush {
        () => {
            if !job.text.is_empty() {
                let j = std::mem::take(&mut job);
                let mut j = j;
                j.wrap.max_width = ui.available_width();
                if quote > 0 {
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(3.0, 18.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, egui::CornerRadius::same(1), pal.hairline);
                        ui.label(j);
                    });
                } else {
                    ui.label(j);
                }
                ui.add_space(6.0);
            }
        };
    }

    for ev in Parser::new_ext(text, opts) {
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                flush!();
                // Measured against T3 on the eight-column fixture: body ink
                // to heading ink is 42 px there and 41 here, so the heading
                // takes one more pixel above it.
                ui.add_space(9.0);
                // T3's H3 measures 76 px of ink where ours measured 69, so
                // the heading is 16 px against the 14.5 we ran; H1 and H2
                // scale with it.
                size = match level {
                    HeadingLevel::H1 => 20.5,
                    HeadingLevel::H2 => 17.5,
                    _ => 16.0,
                };
                bold = true;
            }
            Event::End(TagEnd::Heading(_)) => {
                flush!();
                // Heading ink to the first bullet is 32 px in T3 and 33 here,
                // so one more pixel comes back below the heading.
                ui.add_space(-4.0);
                bold = false;
                size = 14.0;
            }
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                if !in_table {
                    flush!();
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush!();
                quote += 1;
                italic = true;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush!();
                quote = quote.saturating_sub(1);
                italic = false;
            }
            Event::Start(Tag::List(start)) => {
                flush!();
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                flush!();
                lists.pop();
                // T3 leaves 21 px of ink between the last bullet and the
                // paragraph after it; the block gap alone gives 13.
                ui.add_space(8.0);
            }
            Event::Start(Tag::Item) => {
                flush!();
                let depth = lists.len().saturating_sub(1) as f32;
                // Measured as a pair off T3: its bullet glyph ink sits at
                // x=318..322 with the item text starting at 335, so the glyph
                // is 4 px left of where an 8 px leading space puts ours while
                // the text start already matched. The bullet therefore takes a
                // 4 px leading space and gets the 4 px back as one more space
                // after the glyph, so the text does not move with it. Ordered
                // markers were not measured and keep the 8 px they had.
                let (marker, lead) = match lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        (m, 8.0)
                    }
                    _ => ("\u{2022}  ".to_string(), 4.0),
                };
                job.append(&marker, lead + depth * 16.0, fmt(size, false, false, false, false));
            }
            Event::End(TagEnd::Item) => {
                if !job.text.is_empty() {
                    let j = std::mem::take(&mut job);
                    ui.label(j);
                    ui.add_space(-2.0);
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush!();
                in_code = Some(match kind {
                    pulldown_cmark::CodeBlockKind::Fenced(l) => l.to_string(),
                    _ => String::new(),
                });
                code_buf.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                let code = std::mem::take(&mut code_buf);
                let lang = in_code.take().unwrap_or_default();
                DesktopApp::t3_code_block(ui, &code, &lang, &pal);
                ui.add_space(8.0);
            }
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = quote > 0,
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = size > 14.0,
            Event::Start(Tag::Link { .. }) => link = true,
            Event::End(TagEnd::Link) => link = false,
            Event::Start(Tag::Table(_)) => {
                flush!();
                in_table = true;
                rows.clear();
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => {
                cur_row = Vec::new();
            }
            Event::End(TagEnd::TableHead) | Event::End(TagEnd::TableRow) => {
                rows.push(std::mem::take(&mut cur_row));
            }
            Event::Start(Tag::TableCell) => {
                job = LayoutJob::default();
            }
            Event::End(TagEnd::TableCell) => {
                cur_row.push(std::mem::take(&mut job));
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                let mut table = std::mem::take(&mut rows);
                for (ri, row) in table.iter_mut().enumerate() {
                    for job in row {
                        for section in &mut job.sections {
                            let format = &mut section.format;
                            format.line_height = Some(TABLE_LINE_HEIGHT);
                            if ri == 0 && format.font_id.family == egui::FontFamily::Proportional {
                                // T3's th uses weight 600 (index.css:2487-2491).
                                format.font_id.family = egui::FontFamily::Name(t3_theme::TABLE_SEMIBOLD.into());
                            }
                            // T3's foreground and its table ink are the same
                            // token value, so this comparison now resolves to a
                            // no-op assignment; it stays because a future theme
                            // may separate the two inks again.
                            if format.color == pal.text {
                                format.color = t3_theme::palette().text;
                            }
                        }
                    }
                }
                // T3 scrolls a wide table inside the message card instead of
                // widening it: horizontal scroll, no auto-shrink, bounded by
                // the column the markdown was given.
                let tbl_avail = ui.available_width();
                let bar_debug = std::env::var_os("WB_TABLE_BAR_DEBUG").is_some();
                let rect_before = ui.min_rect();
                // The transcript lives inside a vertical ScrollArea, whose
                // content ui is bounded by the viewport height. Once the card
                // is taller than that bound, ui.available_height() here is
                // negative, and a horizontal ScrollArea subtracts the bar width
                // from that negative height, so its inner rect comes back
                // inverted ([[488,148]-[1038,134]]) and every hit test inside
                // the table lies. Hand the table an unbounded height: its
                // vertical axis is content driven (auto_shrink y, no vertical
                // direction), so the rect it finally allocates is the table's
                // own height, never this bound.
                // Height is the table's own measured content, never available
                // space and never infinity: the transcript's ScrollArea bounds
                // this ui by the viewport, so available height here goes
                // negative once the card is tall, and a horizontal ScrollArea
                // turns a negative height into an inverted inner rect. Last
                // frame's content height is the only honest number available
                // before the grid is laid out, and one frame later it is exact.
                let tbl_h_key = egui::Id::new(("t3_tbl_h", table.len(), ui.id()));
                let tbl_h: f32 = ui.data(|d| d.get_temp(tbl_h_key)).unwrap_or(0.0);
                let tbl_bound = if tbl_h > 0.0 { tbl_h + 20.0 } else { 420.0 };
                if std::env::var_os("WB_TABLE_COL_DEBUG").is_some() {
                    eprintln!(
                        "table bound probe: rows={} tbl_h={:.1} bound={:.1}",
                        table.len(),
                        tbl_h,
                        tbl_bound
                    );
                }
                let tbl_top = ui.cursor().min;
                let tbl_out = ui
                    .scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(egui::Rect::from_min_size(
                                tbl_top,
                                egui::vec2(tbl_avail.max(1.0), tbl_bound),
                            ))
                            .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        |ui| {
                        // WB_NO_RESET disables the one-shot reset so a probe
                        // run can observe the raw offset the expansion leaves
                        // behind (see HANDOVER: the jump's cause is unnamed).
                        let reset_offset = std::env::var_os("WB_NO_RESET").is_none()
                            && ui
                                .data(|d| d.get_temp::<bool>(egui::Id::new("t3_tbl_reset")))
                                .unwrap_or(false);
                        if reset_offset {
                            ui.data_mut(|d| {
                                d.insert_temp(egui::Id::new("t3_tbl_reset"), false)
                            });
                        }
                        let mut tbl_sa = egui::ScrollArea::horizontal()
                            .id_salt(("t3_tbl_scroll", table.len()))
                            .auto_shrink([false, true])
                            .max_width(tbl_avail)
                            // A web table does not drag its content to scroll,
                            // and leaving drag on made the table jump to its
                            // far edge whenever a press that started on the
                            // collapsed card was still held when the card
                            // expanded under the pointer: the scroll area
                            // claimed that press and turned the relayout into
                            // a drag. drag: false leaves the bar and the wheel
                            // working (ScrollSource::default() is ALL).
                            .scroll_source(egui::scroll_area::ScrollSource {
                                drag: false,
                                ..Default::default()
                            })
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            );
                        if reset_offset {
                            tbl_sa = tbl_sa.scroll_offset(egui::Vec2::ZERO);
                        }
                        tbl_sa
                            .show(ui, |ui| {
                    // T3's table, from its own CSS (apps/web/src/index.css:2460-2501):
                    // width 100%, border-collapse, auto layout, 14 px cells, no
                    // outer border at all (only row bottom borders), cell padding
                    // 0.45rem 0.75rem with the first cell's inline-start and the
                    // last cell's inline-end padding dropped, thead th
                    // padding-block 0.55rem, max-width 24rem per cell.
                    //
                    // Browser auto layout gives every column its natural
                    // (single-line) width, then, when the natural sum exceeds the
                    // lane, shrinks the columns in proportion to their slack
                    // (natural - longest-word floor) and stops at the floor. That
                    // reproduces T3 exactly, including the case where its table
                    // still comes out wider than the lane and is clipped: the
                    // floor sum is then what decides the width.
                    // ScrollArea expands its paint clip by the egui widget
                    // margin. T3 clips content at the viewport itself, before
                    // the sibling overlay thumb is painted.
                    let mut table_clip = ui.clip_rect();
                    table_clip.min.x = table_clip.min.x.max(tbl_top.x);
                    table_clip.max.x = table_clip.max.x.min(tbl_top.x + tbl_avail);
                    ui.set_clip_rect(table_clip);
                    let ncol = table.iter().map(|r| r.len()).max().unwrap_or(0);
                    let rem = 16.0_f32;
                    let pad_x = 0.75 * rem;
                    let pad_y = 0.45 * rem;
                    let pad_head_y = 0.55 * rem;
                    let cell_max = 24.0 * rem;
                    let pad_l = |ci: usize| if ci == 0 { 0.0 } else { pad_x };
                    let pad_r = |ci: usize| if ci + 1 >= ncol { 0.0 } else { pad_x };
                    // Use the font's shaped advances for intrinsic widths;
                    // egui deliberately does not run OpenType GPOS shaping.
                    let jobs: Vec<Vec<_>> = table.iter().map(|row| row.iter().map(|job| {
                        markdown_measure::MeasuredJob::new(job, t3_theme::table_font_bytes)
                    }).collect()).collect();
                    let mut nat = vec![0.0_f32; ncol];
                    let mut flo = vec![0.0_f32; ncol];
                    for row in &jobs {
                        for (ci, job) in row.iter().enumerate() {
                            let (natural, floor) = job.intrinsic_widths();
                            nat[ci] = nat[ci].max(natural);
                            flo[ci] = flo[ci].max(floor);
                        }
                    }
                    for ci in 0..ncol {
                        nat[ci] = (nat[ci] + pad_l(ci) + pad_r(ci)).min(cell_max);
                        flo[ci] = (flo[ci] + pad_l(ci) + pad_r(ci)).min(nat[ci]);
                    }
                    let lane = tbl_avail;
                    let sum_nat: f32 = nat.iter().sum();
                    let widths: Vec<f32> = if sum_nat <= lane + 0.5 {
                        nat.clone()
                    } else {
                        let slack: Vec<f32> =
                            nat.iter().zip(&flo).map(|(n, f)| (n - f).max(0.0)).collect();
                        let total: f32 = slack.iter().sum();
                        let deficit = sum_nat - lane;
                        if total <= 0.01 || deficit >= total {
                            flo.clone()
                        } else {
                            nat.iter()
                                .zip(&slack)
                                .map(|(n, s)| n - deficit * s / total)
                                .collect()
                        }
                    };
                    let table_w: f32 = widths.iter().sum();
                    let col_debug = std::env::var_os("WB_TABLE_COL_DEBUG").is_some();
                    if col_debug {
                        eprintln!(
                            "table cols: lane={:.1} table_w={:.1} nat={:?} floor={:?} w={:?}",
                            lane, table_w, nat, flo, widths
                        );
                    }
                    let mut row_tops: Vec<f32> = Vec::new();
                    let mut cell_rects: Vec<(usize, usize, egui::Rect)> = Vec::new();
                    let tbl_left = ui.cursor().min.x;
                    for (ri, row) in jobs.iter().enumerate() {
                        let pad_v = if ri == 0 { pad_head_y } else { pad_y };
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                            ui.horizontal_top(|ui| {
                            for (ci, cell) in row.iter().enumerate() {
                                let w = widths.get(ci).copied().unwrap_or(0.0);
                                let (pl, pr) = (pad_l(ci), pad_r(ci));
                                let inner = (w - pl - pr).max(1.0);
                                let job = cell.lines(inner);
                                if col_debug {
                                    eprintln!("wrap probe: row={} col={} inner={:.2} {:?}",ri,ci,inner,job.text);
                                }
                                let mut galley = ui.painter().layout_job(job);
                                with_fractional_table_pitch(&mut galley);
                                let cell_h = galley.size().y.max(TABLE_LINE_HEIGHT) + pad_v * 2.0;
                                if col_debug {
                                    eprintln!("fractional pitch: row={ri} col={ci} height={:.2} positions={:?}",
                                        galley.size().y, galley.rows.iter().map(|r| r.pos.y).collect::<Vec<_>>());
                                }
                                let galley_h = galley.size().y;
                                let galley_lines = galley.rows.len();
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(w, cell_h),
                                    egui::Sense::hover(),
                                );
                                let gpos = rect.min + egui::vec2(pl, pad_v);
                                let gsz = galley.size();
                                ui.painter().galley(gpos, galley, pal.text);
                                if std::env::var_os("WB_TABLE_COL_DEBUG").is_some() {
                                    eprintln!(
                                        "cell probe: row={} col={} rect={:?} cell_h={:.1} galley_h={:.1} lines={} galley_rect={:?} clip={:?} max_rect={:?}",
                                        ri,
                                        ci,
                                        rect,
                                        cell_h,
                                        galley_h,
                                        galley_lines,
                                        egui::Rect::from_min_size(gpos, gsz),
                                        ui.clip_rect(),
                                        ui.max_rect()
                                    );
                                }
                                cell_rects.push((ri, ci, rect));
                            }
                            });
                        });
                        row_tops.push(ui.min_rect().bottom() + 0.5);
                        // The 1px collapsed row separator is a layout border;
                        // egui already advances the parent by its item spacing.
                        ui.add_space(1.0 - ui.spacing().item_spacing.y);

                    }
                    // T3 puts a bottom border on every tbody td (index.css:2493-2495).
                    let xr = egui::Rangef::new(tbl_left, tbl_left + table_w);
                    // T3 index.css:2487-2495 uses 60% of the contrast border.
                    // The light theme's composited table separator is measured
                    // separately from the generic chrome hairline.
                    let table_border = egui::Stroke::new(1.0,
                        Color32::from_rgba_unmultiplied(232, 229, 229, 153));
                    for y in row_tops {
                        ui.painter().hline(xr, y, table_border);
                    }
                    if col_debug {
                        for (ri, ci, r) in &cell_rects {
                            eprintln!(
                                "  cell r{}c{} x {:.1}..{:.1} y {:.1}..{:.1}",
                                ri, ci, r.min.x, r.max.x, r.min.y, r.max.y
                            );
                        }
                    }
                    })
                    })
                    .inner;
                ui.data_mut(|d| d.insert_temp(tbl_h_key, tbl_out.content_size.y));
                // T3 overlays a 6px thumb at the table's true content bottom,
                // inset 4px horizontally and 1px vertically (scroll-area.tsx
                // :101-118). The table override keeps it visible at rest and
                // never paints a track (index.css:2517-2524). Do not use
                // egui's floating bar: it moves itself up to the ancestor
                // clip edge, where it can cover masked text on a folded card.
                let width = tbl_out.inner_rect.width();
                let max_offset = (tbl_out.content_size.x - width).max(0.0);
                // T3 uses a mask up to 1.5rem in each overflown direction, with
                // the scrollbar a sibling outside the masked viewport
                // (scroll-area.tsx:71-74,89-95; MarkdownTable.tsx:75).
                // Recreate the visible result on this table's flat surface.
                let offset = tbl_out.state.offset.x.clamp(0.0, max_offset);
                let surface = table_surface;
                let table_content = egui::Rect::from_min_size(
                    tbl_out.inner_rect.min,
                    egui::vec2(width, tbl_out.content_size.y),
                );
                let visible = table_content.intersect(ui.clip_rect());
                // T3 focuses the overflowing viewport, not its pointer-only thumb.
                // scroll-area.tsx:60-74; radius is none in MarkdownTable.tsx:75.
                let mut focus_visible = false;
                if max_offset > 0.5 && visible.is_positive() {
                    let focus_id = tbl_out.id.with("table_viewport");
                    let focus = ui.interact(visible, focus_id, egui::Sense::click());
                    focus.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Scrollable table"));
                    if focus.clicked() {
                        focus.request_focus();
                    }
                    if focus.has_focus() {
                        ui.memory_mut(|m| m.set_focus_lock_filter(focus_id, egui::EventFilter {
                            horizontal_arrows: true, ..Default::default()
                        }));
                        let keys = ui.input_mut(|i| {
                            i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) as f32
                                - i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) as f32
                        });
                        if keys != 0.0 {
                            let mut state = tbl_out.state;
                            state.offset.x = (offset + 40.0 * keys).clamp(0.0, max_offset);
                            state.store(ui.ctx(), tbl_out.id);
                            ui.ctx().request_repaint();
                        }
                        focus_visible = keyboard_modality;
                    }
                    if bar_debug {
                        eprintln!("table focus probe: tab={} ring={} offset={:.1} rect={:?}", focus.has_focus(), focus_visible, offset, table_content);
                    }
                }
                if visible.is_positive() && !focus_visible {
                    for (edge, inward, hidden) in [
                        (table_content.left(), 1.0, offset),
                        (table_content.right(), -1.0, max_offset - offset),
                    ] {
                        let fade = hidden.min(24.0);
                        if fade < 0.25 { continue; }
                        // A single quad gives continuous alpha interpolation.
                        // Scissor rounding can retain a boundary pixel, so keep
                        // full coverage for half a device pixel outside the edge.
                        let guard = 0.5 / ui.ctx().pixels_per_point();
                        let mut mesh = egui::Mesh::default();
                        for (x, color) in [
                            (edge - inward * guard, surface),
                            (edge, surface),
                            (edge + inward * fade, Color32::TRANSPARENT),
                        ] {
                            mesh.colored_vertex(egui::pos2(x, visible.top()), color);
                            mesh.colored_vertex(egui::pos2(x, visible.bottom()), color);
                        }
                        mesh.add_triangle(0, 1, 2);
                        mesh.add_triangle(2, 1, 3);
                        mesh.add_triangle(2, 3, 4);
                        mesh.add_triangle(4, 3, 5);
                        ui.painter().add(egui::Shape::mesh(mesh));
                    }
                }
                if focus_visible {
                    // CSS uses a 1px background inset over the outer edge of
                    // an inset 3px spread, leaving a visible 2px accent.
                    let painter = ui.painter().with_clip_rect(visible);
                    painter.rect_stroke(table_content.shrink(1.0), 0.0,
                        egui::Stroke::new(2.0, pal.accent), egui::StrokeKind::Inside);
                    painter.rect_stroke(table_content, 0.0,
                        egui::Stroke::new(1.0, pal.page), egui::StrokeKind::Inside);
                }
                if max_offset > 0.5 && width > 8.0 {
                    let y = tbl_out.inner_rect.top() + tbl_out.content_size.y - 1.0;
                    let track = egui::Rect::from_min_max(
                        egui::pos2(tbl_out.inner_rect.left() + 4.0, y - 6.0),
                        egui::pos2(tbl_out.inner_rect.right() - 4.0, y),
                    );
                    // Clip the interaction as well as the paint; an invisible
                    // bar outside the card clamp must not intercept a press.
                    if ui.is_rect_visible(track) {
                        let thumb_w = (track.width() * width / tbl_out.content_size.x)
                            .clamp(6.0_f32.min(track.width()), track.width());
                        let travel = track.width() - thumb_w;
                        let offset = tbl_out.state.offset.x;
                        if travel > 0.0 {
                            let x = track.left() + travel * (offset / max_offset);
                            let thumb = egui::Rect::from_min_size(
                                egui::pos2(x, track.top()), egui::vec2(thumb_w, 6.0),
                            );
                            let id = tbl_out.id.with("t3_overlay_thumb");
                            let hit = ui.interact(track.intersect(ui.clip_rect()), id,
                                egui::Sense::CLICK | egui::Sense::DRAG);
                            let drag_key = id.with("pointer_grab");
                            let mut painted_thumb = thumb;
                            if let Some(pos) = hit.interact_pointer_pos() {
                                let grab = ui.data_mut(|memory| {
                                    if let Some(grab) = memory.get_temp::<f32>(drag_key) {
                                        grab
                                    } else {
                                        let grab = if thumb.contains(pos) {
                                            pos.x - thumb.left()
                                        } else {
                                            thumb_w * 0.5
                                        };
                                        memory.insert_temp(drag_key, grab);
                                        grab
                                    }
                                });
                                let next = ((pos.x - grab - track.left()) / travel)
                                    .clamp(0.0, 1.0);
                                let mut state = tbl_out.state;
                                state.offset.x = max_offset * next;
                                state.store(ui.ctx(), tbl_out.id);
                                painted_thumb = thumb.translate(egui::vec2(
                                    track.left() + travel * next - thumb.left(), 0.0,
                                ));
                                if (state.offset.x - offset).abs() > 0.01 {
                                    ui.ctx().request_repaint();
                                }
                            }
                            if !hit.is_pointer_button_down_on() && !hit.dragged() {
                                ui.data_mut(|memory| memory.remove::<f32>(drag_key));
                            }
                            let hovered = hit.hover_pos().is_some_and(|p| painted_thumb.contains(p));
                            // Light muted-foreground is zinc-500 (index.css:1240).
                            let alpha = if hovered || hit.dragged() { 204 } else { 153 };
                            ui.painter().rect_filled(painted_thumb, 3.0,
                                Color32::from_rgba_unmultiplied(113, 113, 123, alpha));
                            if bar_debug {
                                eprintln!("table overlay probe: track={:?} thumb={:?} offset={:.1} hover={} drag={}",
                                    track, painted_thumb, offset, hovered, hit.dragged());
                            }
                        }
                    }
                }

                // Invariant: the height this table actually takes must be
                // finite and inside the window. An inverted or unbounded rect
                // makes hit testing lie and cost two runs already, so it can
                // never pass silently.
                {
                    let after = ui.min_rect();
                    let used_h = after.bottom() - rect_before.bottom();
                    let win = ui.ctx().content_rect();
                    let bad = !used_h.is_finite()
                        || used_h <= 0.0
                        || used_h > win.height() + 1.0
                        || !tbl_out.inner_rect.min.x.is_finite()
                        || !tbl_out.inner_rect.min.y.is_finite();
                    if bad {
                        eprintln!(
                            "RECT-INVARIANT-FAIL used_h={} inner={:?} content={:?} window={:?}",
                            used_h, tbl_out.inner_rect, tbl_out.content_size, win
                        );
                    }
                }
                if bar_debug {
                    let after = ui.min_rect();
                    let strip = egui::Rect::from_min_max(
                        egui::pos2(tbl_out.inner_rect.left(), tbl_out.inner_rect.bottom()),
                        egui::pos2(tbl_out.inner_rect.right(), after.bottom()),
                    );
                    eprintln!(
                        "table bar probe: vx0={:.1} vy0={:.1} vx1={:.1} vy1={:.1} content={:.1}x{:.1} off={:.1},{:.1} outer_h={:.1} strip_h={:.1}",
                        tbl_out.inner_rect.left(),
                        tbl_out.inner_rect.top(),
                        tbl_out.inner_rect.right(),
                        tbl_out.inner_rect.bottom(),
                        tbl_out.content_size.x,
                        tbl_out.content_size.y,
                        tbl_out.state.offset.x,
                        tbl_out.state.offset.y,
                        after.bottom() - rect_before.bottom(),
                        strip.height()
                    );
                }
                ui.add_space(8.0);
            }
            Event::Text(t) => {
                if in_code.is_some() {
                    code_buf.push_str(&t);
                } else {
                    job.append(&t, 0.0, fmt(size, bold, italic, false, link));
                }
            }
            Event::Code(t) => job.append(&t, 0.0, fmt(size, bold, italic, true, link)),
            // T3 renders markdown with `lineBreaks` off unless a surface asks
            // for it (`ChatMarkdown.tsx:2380` `breaks: lineBreaks`), so an
            // ordinary paragraph's soft break is a space. A user message and
            // an insight opt in (`TimelineUserMessageRow.tsx:1449`,
            // `TimelineAssistantRows.tsx:85`), and for those the line the
            // author typed stays a line.
            Event::SoftBreak => job.append(
                if line_breaks { "\n" } else { " " },
                0.0,
                fmt(size, bold, italic, false, link),
            ),
            Event::HardBreak => job.append("\n", 0.0, fmt(size, bold, italic, false, link)),
            Event::Rule => {
                flush!();
                let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 0.0, pal.hairline);
                ui.add_space(8.0);
            }
            _ => {}
        }
    }
    flush!();
}

/// One transcript entry, styled the way T3 draws it: the user's message is a
/// filled card pushed to the right, the assistant's is plain text on the page.
/// T3 clamps a long user message to a fixed height, fades its last lines into
/// the bubble and offers "Show full message". Returns true when the reader
/// asked to expand or collapse it.
    /// Pull the server's inline attachment blocks out of a user message.
    /// Returns the prompt and one (name, byte count) per attached file.
    fn split_attached_files(text: &str) -> (String, Vec<(String, usize)>) {
        let mut prompt = String::new();
        let mut files: Vec<(String, usize)> = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("--- attached text file ") {
            prompt.push_str(&rest[..start]);
            let Some(header_end) = rest[start..].find(" ---\n").map(|i| start + i) else {
                prompt.push_str(&rest[start..]);
                return (prompt.trim_end().to_string(), files);
            };
            let header = &rest[start..header_end];
            let name = header
                .rsplit_once(": ")
                .map(|(_, name)| name.trim().to_string())
                .unwrap_or_else(|| "attachment".to_string());
            let body = &rest[header_end + 5..];
            let Some(end_pos) = body.find("--- end attached text file") else {
                prompt.push_str(&rest[start..]);
                return (prompt.trim_end().to_string(), files);
            };
            files.push((name, body[..end_pos].len()));
            let after = &body[end_pos..];
            rest = after.find('\n').map(|i| &after[i + 1..]).unwrap_or("");
        }
        prompt.push_str(rest);
        (prompt.trim_end().to_string(), files)
    }

    /// One chip per attachment, the way T3 marks a file on the message.
    fn attached_file_chips(
        ui: &mut egui::Ui,
        files: &[(String, usize)],
        fill: egui::Color32,
        text: egui::Color32,
    ) {
        if files.is_empty() {
            return;
        }
        ui.add_space(6.0);
        for (name, bytes) in files {
            egui::Frame::NONE
                .fill(fill)
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{name} · {bytes} B"))
                            .size(type_scale::small())
                            .color(text),
                    );
                });
        }
    }

/// A single image with text sits above the right-aligned bubble; its
/// natural aspect ratio is preserved at T3's 12rem image height.
fn transcript_images(
    ui: &mut egui::Ui,
    message: i64,
    images: &[MessageImage],
    thumbnails: &HashMap<(i64, i64), ImagePreview>,
    reads: &mut Vec<(i64, i64)>,
) {
    if images.is_empty() { return; }
    let single = images.len() == 1;
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min).with_main_wrap(true), |ui| {
        for image in images.iter().rev() {
            let key = (message, image.position);
            let width = ui.available_width().max(32.0);
            let max = if single { egui::vec2(width, 192.0) } else { egui::vec2(width.min(156.0), 112.0) };
            match thumbnails.get(&key) {
                Some(ImagePreview::Ready(texture)) => {
                    let size = fit_image(texture.size_vec2(), max);
                    ui.add(egui::Image::new((texture.id(), size))
                        .corner_radius(egui::CornerRadius { nw: 16, ne: 16, sw: 16, se: 6 }))
                        .on_hover_text(&image.filename);
                }
                Some(ImagePreview::Failed) => {
                    ui.label(&image.filename).on_hover_text("Image preview unavailable");
                }
                state => {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(max.x.min(116.0), 62.0), egui::Sense::hover());
                    if state.is_none() && ui.is_rect_visible(rect) { reads.push(key); }
                }
            }
        }
    });
    ui.add_space(4.0);
}

/// Whether a status row is a status word ("cancelled", "turn started") that
/// T3 would draw as a badge, rather than the run's own notice sentence
/// ("Run cancelled."), which reads as caption text.
fn status_is_badge(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && text.len() <= 24
        && !text.ends_with('.')
        && text.split_whitespace().count() <= 2
}

/// T3's `AssistantStatusBadge`: `rounded-full border border-border/70 px-1.5
/// py-0.5 font-mono text-3xs text-muted-foreground`.
fn t3_status_badge(ui: &mut egui::Ui, label: &str, pal: &t3_theme::Palette) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::monospace(type_scale::micro()),
        pal.text_muted,
    );
    let pad_x = 6.0; // px-1.5
    let pad_y = 2.0; // py-0.5
    let size = egui::vec2(galley.size().x + pad_x * 2.0, galley.size().y + pad_y * 2.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same((size.y / 2.0).round() as u8),
        egui::Stroke::new(1.0, pal.hairline),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(rect.left() + pad_x, rect.top() + pad_y),
        galley,
        pal.text_muted,
    );
}

fn t3_message(
    ui: &mut egui::Ui,
    images: &[MessageImage],
    thumbnails: &HashMap<(i64, i64), ImagePreview>,
    image_reads: &mut Vec<(i64, i64)>,
    role: &str,
    text: &str,
    id: i64,
    expanded: bool,
    created_at: i64,
) -> bool {
    let pal = t3_theme::palette();
    // Per-message "this card has been expanded before" flag, cleared whenever
    // the card is collapsed so every collapsed -> expanded transition counts.
    let expanded_seen = egui::Id::new(("t3_expanded_seen", id));
    if !expanded {
        ui.data_mut(|d| d.insert_temp(expanded_seen, false));
    }
    match role {
        "user" => {
            // The server embeds an attachment's whole text inside the message:
            // `--- attached text file 1 of 1: README.md ---` then the file then
            // `--- end attached text file ... ---`. That is the wire format, not
            // conversation, and T3 shows an attachment as a chip on the message
            // instead of pasting its contents into the bubble.
            let (prompt_text, attached) = Self::split_attached_files(text);
            let text: &str = &prompt_text;
            let mut toggle = false;
            let mut bubble_rect: Option<egui::Rect> = None;
            let available = ui.available_width();
            // T3's bubble is `max-w-[80%]` of the content lane
            // (TimelineUserMessageRow.tsx:435), so it shrinks with the lane
            // instead of sitting at a fixed 589: at a 620 px lane T3 measures
            // 502, at 736 it measures 589.
            let bubble_w = (available * 0.8).min(available);
            let pad = (available - bubble_w).max(0.0);
            Self::transcript_images(ui, id, images, thumbnails, image_reads);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                // The bubble frame used to be created straight on this
                // horizontal row's ui, so its content ui inherited a horizontal
                // layout and the frame's height came from the row rather than
                // from the clamp: with WB_CARD_DEBUG the collapsed content
                // measured full_h=411 against a 160 px clamp and the card still
                // rendered 129 px, with set_min_height and allocate_rect both
                // ignored. Give the frame a vertical parent of its own inside
                // the row, the way the expanded path gives its content one, so
                // the clamp lands on a top-down ui.
                let mut shown: Option<egui::InnerResponse<bool>> = None;
                ui.vertical(|ui| {
                // The user surface uses p-3; both expanded and collapsed
                // share this same 12px content padding (TimelineUserMessageRow.tsx).
                let inner_margin = egui::Margin::same(12);
                let frame = egui::Frame::NONE
                    .fill(pal.bubble)
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(inner_margin)
                    .show(ui, |ui| {
                        ui.set_width(bubble_w - 24.0);
                        if expanded {
                            // The bubble frame is created inside a horizontal
                            // layout, so its content ui lays children out
                            // horizontally unless it is given a vertical one.
                            // The collapsed path below builds an explicit
                            // top-down child for the same reason; the expanded
                            // path has to do it too.
                            let w = bubble_w - 24.0;
                            // T3 puts "Show less" bottom-right inside the card,
                            // muted and body-size, on the card padding. It has
                            // to live inside the same vertical child as the
                            // markdown: the frame ui itself is horizontal, so a
                            // row allocated there lands beside the column and
                            // widens the card.
                            let mut clicked = false;
                            let just_expanded =
                                !ui.data(|d| d.get_temp::<bool>(expanded_seen).unwrap_or(false));
                            ui.data_mut(|d| d.insert_temp(expanded_seen, true));
                            if just_expanded {
                                // T3 always opens the card at the left edge.
                                // Arm a one-shot reset that the wide table's
                                // scroll area consumes on this frame, so the
                                // offset cannot carry over from wherever a
                                // stray scroll left it.
                                ui.data_mut(|d| {
                                    d.insert_temp(egui::Id::new("t3_tbl_reset"), true)
                                });
                            }
                            ui.vertical(|ui| {
                                ui.set_max_width(w);
                                Self::t3_markdown(ui, text, pal.bubble, true);
                                Self::attached_file_chips(ui, &attached, pal.chip, pal.text);
                                // A hand-allocated rect paints in the right place
                                // but never reports a click here, so this is a
                                // real widget with its own id: right-aligned
                                // label with a click sense.
                                // Same shape as the collapsed card control:
                                // paint the text, then interact on its rect with
                                // an explicit id. A widget added inside this
                                // nested layout never reported a click.
                                let galley = ui.painter().layout_no_wrap(
                                    "Show less".to_owned(),
                                    t3_theme::medium(12.0),
                                    pal.text_muted,
                                );
                                let (row, _) = ui.allocate_exact_size(
                                    egui::vec2(w, galley.size().y + 8.0),
                                    egui::Sense::hover(),
                                );
                                let pos = egui::pos2(
                                    row.right() - galley.size().x,
                                    row.top() + 4.0,
                                );
                                ui.painter().galley(pos, galley.clone(), pal.text_muted);
                                let hit = egui::Rect::from_min_size(pos, galley.size());
                                let resp = ui.interact(
                                    hit,
                                    ui.id().with("show_less"),
                                    egui::Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.ctx()
                                        .set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                clicked = resp.clicked();
                                if std::env::var_os("WB_SHOWLESS_DEBUG").is_some() {
                                    let (pressed, down, ipp) = ui.ctx().input(|i| {
                                        (
                                            i.pointer.any_pressed(),
                                            i.pointer.any_down(),
                                            i.pointer.interact_pos(),
                                        )
                                    });
                                    let drag_id = ui.ctx().dragged_id();
                                    let down_on = resp.is_pointer_button_down_on();
                                    let released = ui.ctx().input(|i| i.pointer.any_released());
                                    let drag_rects = drag_id
                                        .and_then(|d| ui.ctx().read_response(d))
                                        .map(|r| (r.rect, r.interact_rect));
                                    if pressed || down || clicked || resp.hovered() || released {
                                        eprintln!(
                                            "show less: hovered={} clicked={} down_on={} pressed={} down={} released={} ptr={:?} contains={} dragged_id={:?} drag_rects={:?} my_id={:?} using_ptr={}",
                                            resp.hovered(),
                                            clicked,
                                            down_on,
                                            pressed,
                                            down,
                                            released,
                                            ipp,
                                            ui.rect_contains_pointer(hit),
                                            drag_id.map(|d| d.short_debug_format()),
                                            drag_rects,
                                            ui.id().with("show_less").short_debug_format(),
                                            ui.ctx().is_using_pointer()
                                        );
                                    }
                                }
                            });
                            // `frame.inner` means "this card still needs to be
                            // expanded": returning the click through it made the
                            // collapsed overlay (fade + "Show full message") paint
                            // on top of the expanded card and swallowed the toggle.
                            // Report it here instead, and report false.
                            if clicked {
                                toggle = true;
                            }
                            false
                        } else {
                            // Draw into a clipped child so the bubble keeps a
                            // fixed height, then ask the child how tall the
                            // whole message wanted to be.
                            let top = ui.cursor().min;
                            // T3's numbers, read from its own source with the
                            // root font size its settings actually set (the
                            // fixture's client-settings carry
                            // fontSizeInterface: 16, so rem = 16 px):
                            //  - the collapsed body is `max-h-44` =
                            //    11rem = 176 px with overflow-hidden
                            //    (TimelineUserMessageRow.tsx:1375);
                            //  - the fade is a CSS mask over the last
                            //    1.75rem = 28 px of that clipped box,
                            //    linear-gradient to transparent (1348-1350,
                            //    applied 1385) - so it is a mask on the
                            //    content, not a painted band;
                            //  - the card only folds when the unclipped
                            //    content is at least 2 x 11rem = 352 px
                            //    (useTallEnoughToFold.ts).
                            // Card = 12 + 176 + 6 + 24 + 12 = 230 px.
                            const CLAMP_CONTENT: f32 = 176.0;
                            const FOLD_MIN_CONTENT: f32 = 352.0;
                            // mt-1.5 (6 px) plus the 24 px control row.
                            const LABEL_BAND: f32 = 30.0;
                            // The fold decision needs the unclipped height,
                            // which is only known after the content is laid
                            // out. Cache it per message (keyed with the text
                            // length so an edited message re-measures) and
                            // clip on the cached decision; the first frame a
                            // message is seen draws it open, which is never a
                            // lie about its content.
                            let hkey = egui::Id::new(("t3_card_h", id));
                            let cached: Option<(usize, f32)> =
                                ui.data(|d| d.get_temp(hkey));
                            let known = cached
                                .filter(|(len, _)| *len == text.len())
                                .map(|(_, h)| h);
                            let fold_now = known.map_or(false, |h| h >= FOLD_MIN_CONTENT);
                            let measure_h = CLAMP_CONTENT * 8.0;
                            let clip_h = if fold_now { CLAMP_CONTENT } else { measure_h };
                            let region = egui::Rect::from_min_size(
                                top,
                                egui::vec2(bubble_w - 24.0, clip_h),
                            );
                            let measure = egui::Rect::from_min_size(
                                top,
                                egui::vec2(bubble_w - 24.0, measure_h),
                            );
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(measure)
                                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
                            );
                            let no_clamp = std::env::var_os("WB_NO_CLAMP_CLIP").is_some();
                            // A card scrolled above the viewport kept a clip
                            // rect of its own body, which reaches into the top
                            // bar: the widgets it creates then take the pointer
                            // there and swallow clicks meant for the header
                            // controls (the right-panel toggle at 946..974 was
                            // dead because a card body owned that point). Clip
                            // to the card AND the scroll viewport.
                            let card_clip = region.intersect(ui.clip_rect());
                            child.set_clip_rect(if no_clamp { measure } else { card_clip });
                            Self::t3_markdown(&mut child, text, pal.bubble, true);
                            Self::attached_file_chips(&mut child, &attached, pal.chip, pal.text);
                            let full_height = child.min_rect().height();
                            if std::env::var_os("WB_CARD_DEBUG").is_some() {
                                eprintln!(
                                    "clip probe: id={} top={:?} region={:?} measure={:?} child_clip={:?} no_clamp={} fold={} full_h={:.1}",
                                    id,
                                    top,
                                    region,
                                    measure,
                                    child.clip_rect(),
                                    no_clamp,
                                    fold_now,
                                    full_height
                                );
                            }
                            ui.data_mut(|d| d.insert_temp(hkey, (text.len(), full_height)));
                            if std::env::var_os("WB_CARD_DEBUG").is_some() {
                                eprintln!(
                                    "card probe: id={} full_h={:.1} clamp={:.1} fold={} known={:?} min_rect={:?}",
                                    id,
                                    full_height,
                                    CLAMP_CONTENT,
                                    fold_now,
                                    known,
                                    child.min_rect()
                                );
                            }
                            // T3 clamps the body to 176 px and puts the control
                            // row below it inside the same card: 176 + 30.
                            let used_h = if fold_now {
                                CLAMP_CONTENT + LABEL_BAND
                            } else {
                                full_height
                            };
                            ui.set_min_height(used_h);
                            ui.allocate_rect(
                                egui::Rect::from_min_size(
                                    top,
                                    egui::vec2(bubble_w - 24.0, used_h),
                                ),
                                egui::Sense::hover(),
                            );
                            fold_now
                        }
                    });
                shown = Some(frame);
                });
                let frame = shown.expect("bubble frame");
                if std::env::var_os("WB_CARD_DEBUG").is_some() {
                    eprintln!(
                        "card frame rect: id={} rect={:?}",
                        id,
                        frame.response.rect
                    );
                }
                if frame.inner {
                    let bubble = frame.response.rect;
                    let galley = ui.painter().layout_no_wrap(
                        "Show full message".to_owned(),
                        t3_theme::medium(12.0),
                        pal.text_muted,
                    );
                    // f01: label ink 919..1025 in a card ending at 1045, so its
                    // ink right edge is 20 px inside the card and its ink bottom
                    // 18 px above the card's bottom edge. The galley box runs
                    // about 1 px past its ink on both, so 19 and 17.
                    let label_pos = egui::pos2(
                        bubble.right() - 19.0 - galley.size().x,
                        bubble.bottom() - 17.0 - galley.size().y,
                    );
                    // T3 masks the content, it does not paint a band: the
                    // mask is `linear-gradient(to bottom, black
                    // calc(100% - 1.75rem), transparent)` on the box that is
                    // clipped at 11rem, so the content's own alpha ramps
                    // linearly from 1 at clip-28 to 0 at the clip edge. The
                    // equivalent here is card colour painted over the content
                    // with the inverse alpha: 0 at clip-28 rising to 1 at the
                    // clip. The clip edge is the card's bottom less the 12 px
                    // padding, the 24 px control row and its 6 px gap.
                    let fade_end = bubble.bottom() - 42.0;
                    let fade_h = 28.0f32.min((fade_end - bubble.top()).max(1.0));
                    let steps = 28;
                    if std::env::var_os("WB_CARD_DEBUG").is_some() {
                        eprintln!(
                            "fade probe: bubble={:?} fade_end={:.1} fade_h={:.1} band={:?}",
                            bubble,
                            fade_end,
                            fade_h,
                            egui::Rect::from_min_max(
                                egui::pos2(bubble.left() + 1.0, fade_end - fade_h),
                                egui::pos2(bubble.right() - 1.0, fade_end),
                            )
                        );
                    }
                    let skip_fade = std::env::var_os("WB_NO_FADE").is_some();
                    let steps = if skip_fade { 0 } else { steps };
                    for step in 0..steps {
                        let t = (step + 1) as f32 / steps as f32;
                        // The CSS gradient is sampled at pixel centers.
                        let alpha = ((step as f32 + 0.5) / steps as f32 * 255.0).round() as u8;
                        let y0 = fade_end - fade_h + fade_h * (step as f32 / steps as f32);
                        let y1 = fade_end - fade_h + fade_h * t;
                        ui.painter().rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(bubble.left() + 1.0, y0),
                                egui::pos2(bubble.right() - 1.0, y1),
                            ),
                            0,
                            Color32::from_rgba_unmultiplied(
                                pal.bubble.r(),
                                pal.bubble.g(),
                                pal.bubble.b(),
                                alpha,
                            ),
                        );
                    }
                    ui.painter().galley(label_pos, galley.clone(), pal.text_muted);
                    let hit = egui::Rect::from_min_size(label_pos, galley.size());
                    if ui
                        .interact(
                            hit,
                            egui::Id::new(("show_full_message", id)),
                            egui::Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        toggle = true;
                    }
                }
                bubble_rect = Some(frame.response.rect);
            });
            // T3's user footer hangs off the bubble's right edge and only
            // shows while the pointer is over the message or its footer; the
            // 24 px band below the bubble is where the row lands, so hovering
            // an icon keeps the row up instead of dismissing it.
            if let Some(bubble) = bubble_rect {
                let zone = egui::Rect::from_min_max(
                    bubble.min,
                    egui::pos2(bubble.right(), bubble.bottom() + 24.0),
                );
                let show = ui.rect_contains_pointer(zone);
                ui.add_space(5.0);
                Self::t3_footer(ui, "user", text, id, created_at, bubble.right(), show);
            }
            toggle
        }
        // T3 draws a row's own status as `AssistantStatusBadge`
        // (TimelineAssistantRows.tsx:326): a rounded-full pill in the mono
        // face at the smallest size with a hairline border and muted ink,
        // sitting `mt-1.5` under the row it describes. A status row that is a
        // sentence rather than a status word is the run's notice, and it
        // reads as muted caption text, so neither looks like another line of
        // the message body.
        "status" => {
            if Self::status_is_badge(text) {
                Self::t3_status_badge(ui, text.trim(), &pal);
            } else {
                ui.label(RichText::new(text).size(type_scale::small()).color(pal.text_muted));
            }
            false
        }
        "tool" => {
            ui.label(RichText::new(text).monospace().size(type_scale::small()).color(pal.text_muted));
            false
        }
        "assistant" => {
            let body_top = ui.cursor().min;
            Self::t3_markdown(
                ui,
                text,
                pal.page,
                workbench::assistant_text::preserves_line_breaks(text),
            );
            // The cursor is a point on the column left edge, so the rect has to
            // take its right edge from the column: from_min_max of two cursor
            // points gives a zero-width strip, and the hover zone built from it
            // never contains the pointer, which kept this footer invisible.
            let body = egui::Rect::from_min_max(
                body_top,
                egui::pos2(ui.max_rect().right(), ui.cursor().min.y),
            );
            // T3's assistant footer is `opacity-0` unless the assistant group
            // is hovered or focused (TimelineAssistantRows.tsx:244:
            // "opacity-0 ... focus-within:opacity-100
            // group-hover/assistant:opacity-100"), so it is hover-revealed
            // with its space always reserved - the same rule as the user row.
            let zone = egui::Rect::from_min_max(
                body.min,
                egui::pos2(body.right(), body.bottom() + 24.0),
            );
            let show = ui.rect_contains_pointer(zone);
            // Body ink to footer ink is 17 px in T3; the label's trailing
            // space and egui's item spacing already add up to 18, so the row
            // pulls back one pixel to land on the measured gap.
            ui.add_space(-1.0);
            Self::t3_footer(ui, "assistant", text, id, created_at, 0.0, show);
            false
        }
        _ => {
            Self::t3_markdown(ui, text, pal.page, false);
            false
        }
    }
}

/// Message time the way T3 prints it: 12-hour clock, no leading zero, e.g.
/// `5:33 PM`. T3 renders in the browser's zone, which is UTC on the reference
/// box, so this stays UTC like the rest of the app's timestamps.
/// Token figures the way T3's usage page prints them: one decimal and a
/// magnitude suffix, tabular.
fn format_tokens(value: i64) -> String {
    let v = value.max(0) as f64;
    if v >= 1_000_000_000.0 {
        format!("{:.1}B", v / 1_000_000_000.0)
    } else if v >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if v >= 1_000.0 {
        format!("{:.1}K", v / 1_000.0)
    } else {
        format!("{value}")
    }
}

fn format_clock(ts: i64) -> String {
    // T3 formats in the host's own timezone: `formatTime` ends at
    // `Intl.DateTimeFormat` with no `timeZone` override
    // (apps/web/src/timestampFormat.ts:236-269), so the stamp follows the
    // machine. libc's `localtime_r` gives the same answer here without a
    // calendar crate. The old code took `ts.rem_euclid(86_400)`, which is UTC
    // time-of-day and only agreed with T3 because this VM runs on Etc/UTC.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(ts);
    let (_, _, _, hour24, minute) = Self::local_parts(ts).unwrap_or_else(|| {
        let secs = ts.rem_euclid(86_400);
        (1970, 1, 1, secs / 3600, (secs % 3600) / 60)
    });
    let hour = match hour24 % 12 {
        0 => 12,
        other => other,
    };
    let suffix = if hour24 < 12 { "AM" } else { "PM" };
    let time = match TIMESTAMP_FORMAT.load(std::sync::atomic::Ordering::Relaxed) {
        2 => format!("{hour24:02}:{minute:02}"),
        _ => format!("{hour}:{minute:02} {suffix}"),
    };
    // T3's day-aware stamp (apps/web/src/timestampFormat.ts:271-291,
    // `formatDayAwareTimestamp`): the bare time for today and for anything not
    // in the past, `yesterday at 5:33 PM` for the previous calendar day, and
    // the numeric date plus the time for anything older, carrying the year
    // only when it differs from today's (numericDateOptions at :222-226).
    let day_index = |v: i64| {
        Self::local_parts(v)
            .map(|(y, m, d, _, _)| Self::days_from_civil(y, m, d))
            .unwrap_or(v.div_euclid(86_400))
    };
    let today = day_index(now);
    let day = day_index(ts);
    let day_diff = today - day;
    if day_diff <= 0 {
        return time;
    }
    if day_diff == 1 {
        return format!("yesterday at {time}");
    }
    let (year, month, mday) = Self::civil_from_days(day);
    let (today_year, _, _) = Self::civil_from_days(today);
    if year == today_year {
        format!("{month}/{mday} {time}")
    } else {
        format!("{month}/{mday}/{year} {time}")
    }
}

/// The host's local (year, month, day, hour, minute) for an epoch stamp.
fn local_parts(ts: i64) -> Option<(i64, u32, u32, i64, i64)> {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return None;
        }
        Some((
            tm.tm_year as i64 + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32,
            tm.tm_hour as i64,
            tm.tm_min as i64,
        ))
    }
}

/// Civil (year, month, day) to days since 1970-01-01, Hinnant's algorithm.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days since 1970-01-01 to a civil (year, month, day), Howard Hinnant's
/// algorithm, so the day-aware stamp needs no calendar crate.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// One footer icon: paints the glyph and reports a click. Resting colour is
/// T3's footer grey, darkening to the muted text grey while hovered.
/// T3's fenced code block, from MarkdownCodeBlock.tsx:68-100 and the code
/// tokens in index.css:1633-1652. The block is `rounded-lg` with a border at
/// 70% of the border colour over `--code-background` (card 90% over the page,
/// which lands on 254), a header row holding the language at `text-2xs`
/// monospace on the left and the copy control on the right, and the body in
/// monospace. Colours come from syntect, which is the renderer he chose; T3
/// itself highlights with Shiki, so the exact palette still wants a capture.
fn syntax_set() -> &'static syntect::parsing::SyntaxSet {
    static SS: std::sync::OnceLock<syntect::parsing::SyntaxSet> = std::sync::OnceLock::new();
    SS.get_or_init(syntect::parsing::SyntaxSet::load_defaults_newlines)
}

fn code_theme() -> &'static syntect::highlighting::Theme {
    static TH: std::sync::OnceLock<syntect::highlighting::Theme> = std::sync::OnceLock::new();
    TH.get_or_init(|| {
        // T3 highlights with Shiki and its light code theme is `pierre-light`.
        // The theme file here is that theme converted from the client bundle
        // (assets/pierre-light-D3X6mB5a.js, 248 token colours, editor
        // background #ffffff, foreground #0a0a0a) into a TextMate plist, so
        // syntect paints T3s own token colours rather than a lookalike theme.
        let mut cursor =
            std::io::Cursor::new(include_str!("../../assets/themes/pierre-light.tmTheme"));
        syntect::highlighting::ThemeSet::load_from_reader(&mut cursor).unwrap_or_else(|_| {
            let set = syntect::highlighting::ThemeSet::load_defaults();
            set.themes
                .get("InspiredGitHub")
                .or_else(|| set.themes.values().next())
                .cloned()
                .unwrap_or_default()
        })
    })
}

fn t3_code_block(ui: &mut egui::Ui, code: &str, lang: &str, pal: &t3_theme::Palette) {
    let block_fill = Color32::from_rgb(254, 254, 254);
    let block_edge = Color32::from_rgb(233, 230, 230);
    // color-mix(foreground 72%, transparent) over the block fill.
    let header_ink = Color32::from_rgb(78, 78, 78);
    egui::Frame::NONE
        .fill(block_fill)
        .stroke(egui::Stroke::new(1.0, block_edge))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 6,
            bottom: 10,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let label = if lang.trim().is_empty() {
                    "text".to_owned()
                } else {
                    lang.trim().to_lowercase()
                };
                ui.label(
                    RichText::new(label)
                        .monospace()
                        .size(type_scale::micro())
                        .color(header_ink),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon_rect, resp) = ui.allocate_exact_size(
                        egui::vec2(12.0, 12.0),
                        egui::Sense::click(),
                    );
                    let ink = if resp.hovered() { pal.text } else { header_ink };
                    icons::paint(ui.painter(), icon_rect, icons::COPY, ink, 2.0);
                    if resp.on_hover_text("Copy code").clicked() {
                        ui.ctx().copy_text(code.trim_end().to_owned());
                    }
                });
            });
            ui.add_space(2.0);
            let ss = DesktopApp::syntax_set();
            let theme = DesktopApp::code_theme();
            let syntax = ss
                .find_syntax_by_token(lang.trim())
                .unwrap_or_else(|| ss.find_syntax_plain_text());
            let mut highlighter = syntect::easy::HighlightLines::new(syntax, theme);
            let mut job = egui::text::LayoutJob::default();
            for line in syntect::util::LinesWithEndings::from(code) {
                let ranges = highlighter.highlight_line(line, ss).unwrap_or_default();
                for (style, text) in ranges {
                    let c = style.foreground;
                    job.append(
                        text,
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::monospace(12.0),
                            color: Color32::from_rgb(c.r, c.g, c.b),
                            ..Default::default()
                        },
                    );
                }
            }
            ui.label(job);
        });
}

fn t3_footer_icon(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    svg: &str,
    id: egui::Id,
    idle: egui::Color32,
    hot: egui::Color32,
) -> bool {
    let resp = ui
        .interact(rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let color = if resp.hovered() { hot } else { idle };
    icons::paint(ui.painter(), rect, svg, color, 2.0);
    resp.clicked()
}

/// A menu button with T3's chevron-down. egui's bundled font carries no glyph
/// for the text chevron, so the button drew a hollow box where T3 draws a Lucide
/// chevron-down - the one visible defect on three settings rows. The trailing
/// spaces in the label keep the room, and the chevron is painted into it: 8 px
/// wide, 4 px tall, 1.4 px stroke, the same shape as the triangle egui's own
/// combo box draws beside it.
fn chevron_menu_button(
    ui: &mut egui::Ui,
    label: &str,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let inner = ui.menu_button(format!("{label}   "), add);
    let rect = inner.response.rect;
    let ink = t3_theme::palette().text_muted;
    let cx = rect.right() - 10.0;
    let cy = rect.center().y + 0.5;
    let stroke = egui::Stroke::new(1.4, ink);
    let painter = ui.painter();
    painter.line_segment(
        [egui::pos2(cx - 4.0, cy - 2.0), egui::pos2(cx, cy + 2.0)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(cx, cy + 2.0), egui::pos2(cx + 4.0, cy - 2.0)],
        stroke,
    );
    inner.response
}

/// T3's message footer row, measured off its frames in
/// `scripts/parity/FOOTERS.md`. The assistant row is left-aligned to the
/// transcript column and reads copy, branch, time; the user row hangs off the
/// bubble's right edge and reads time, copy, link. Lucide's ink starts 2 units
/// into its 24-unit box, so at T3's 14.4 px icon the glyph sits 1.2 px inside
/// the box: boxes are placed 1.2 px above the 12 px ink row and the ink lands
/// on the measured pixels.
fn t3_footer(
    ui: &mut egui::Ui,
    role: &str,
    text: &str,
    id: i64,
    created_at: i64,
    anchor_right: f32,
    show: bool,
) {
    const BOX: f32 = 13.1;
    const ROW: f32 = 12.0;
    const TEXT_DY: f32 = -3.4;
    let idle = egui::Color32::from_rgb(196, 191, 191);
    let hot = egui::Color32::from_rgb(123, 113, 113);
    let galley =
        ui.painter()
            .layout_no_wrap(Self::format_clock(created_at), egui::FontId::proportional(12.0), hot);
    let left = ui.cursor().min.x;
    let (row, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW), egui::Sense::hover());
    if !show {
        return;
    }
    let top = row.top() - 0.55;
    let at = |x: f32| egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(BOX, BOX));
    let text_y = row.top() + TEXT_DY;
    if role == "user" {
        ui.painter()
            .galley(egui::pos2(anchor_right - 61.5 - galley.size().x, text_y), galley, hot);
        if Self::t3_footer_icon(
            ui,
            at(anchor_right - 48.5),
            icons::COPY,
            egui::Id::new(("t3_footer_copy", id)),
            idle,
            hot,
        ) {
            ui.ctx().copy_text(text.to_owned());
        }
        Self::t3_footer_icon(
            ui,
            at(anchor_right - 22.8),
            icons::LINK,
            egui::Id::new(("t3_footer_link", id)),
            idle,
            hot,
        );
    } else {
        if Self::t3_footer_icon(
            ui,
            at(left + 6.45),
            icons::COPY,
            egui::Id::new(("t3_footer_copy", id)),
            idle,
            hot,
        ) {
            ui.ctx().copy_text(text.to_owned());
        }
        Self::t3_footer_icon(
            ui,
            at(left + 38.35),
            // T3 draws lucide GitForkIcon here (TimelineAssistantRows.tsx:196,
            // size-3), not the reply arrow.
            icons::GIT_FORK,
            egui::Id::new(("t3_footer_branch", id)),
            idle,
            hot,
        );
        ui.painter()
            .galley(egui::pos2(left + 65.0, text_y), galley, hot);
    }
}

    /// Usage page, following T3's shape (UsagePage.tsx): a breadcrumb head
    /// reading Usage, the window figure as one large tabular number with a
    /// caption under it, a By provider section of share bars, and a Totals
    /// grid. Every number comes from `/api/v1/usage/summary`, which sums the
    /// provider-reported rows in `usage_records`; nothing here is estimated.
    /// Issues page for the open thread: T3 lists forge issues as rows of
    /// number, title and state (IssueRow.tsx). The list comes from the same
    /// `/threads/{id}/forge/issues` call the details panel uses, so this page
    /// shows exactly what the forge reports, and says so when the forge cannot
    /// be reached instead of showing an empty list that looks like no issues.
    /// Pull request page for the open thread, the same shape as the issues
    /// page: rows of number, title, then state, draft marker and head → base,
    /// straight from the forge reviews the details panel already loads.
    fn ui_pulls_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("\u{2190}").size(type_scale::lead())).frame(false))
                .on_hover_text("Back to the thread")
                .clicked()
            {
                self.page = WorkspacePage::Thread;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Pull requests")
                    .font(t3_theme::medium(14.0))
                    .color(pal.text),
            );
            // A page that names the thread cannot offer to refresh one when no
            // thread is open: the button would look live and do nothing.
            if self.selected_thread.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new(RichText::new("Refresh").size(type_scale::small())).frame(false))
                        .clicked()
                        && let Some(thread_id) = self.selected_thread
                    {
                        self.fetch_forge(ctx, thread_id);
                    }
                });
            }
        });
        ui.add_space(14.0);
        if self.selected_thread.is_none() {
            ui.label(
                RichText::new("Select a thread to see its pull requests.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
            return;
        }
        if let Some(error) = self.forge_reviews_error.clone() {
            ui.label(
                RichText::new("This thread's forge could not be read.")
                    .size(type_scale::body())
                    .color(pal.text),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(error).size(type_scale::caption()).color(pal.text_muted));
            return;
        }
        if self.forge_reviews.is_empty() {
            ui.label(
                RichText::new("No open pull requests for this thread.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("pulls_page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for review in self.forge_reviews.clone() {
                    let (row, response) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 44.0),
                        egui::Sense::click(),
                    );
                    if response.hovered() {
                        ui.painter().rect_filled(
                            row,
                            egui::CornerRadius::same(6),
                            Color32::from_rgb(250, 250, 250),
                        );
                    }
                    let glyph = egui::Rect::from_min_size(
                        egui::pos2(row.left() + 4.0, row.min.y + 7.0),
                        egui::vec2(14.0, 14.0),
                    );
                    icons::paint(
                        ui.painter(),
                        glyph,
                        icons::GIT_PULL_REQUEST,
                        pal.text_muted,
                        1.6,
                    );
                    ui.painter().text(
                        egui::pos2(glyph.right() + 8.0, row.min.y + 5.0),
                        egui::Align2::LEFT_TOP,
                        format!("#{} {}", review.number, review.title),
                        t3_theme::medium(13.0),
                        pal.text,
                    );
                    let mut parts: Vec<String> = Vec::new();
                    if !review.state.trim().is_empty() {
                        parts.push(review.state.clone());
                    }
                    if review.is_draft {
                        parts.push("draft".to_owned());
                    }
                    if let (Some(head), Some(base)) = (&review.head_ref_name, &review.base_ref_name)
                    {
                        parts.push(format!("{head} \u{2192} {base}"));
                    }
                    if !parts.is_empty() {
                        ui.painter().text(
                            egui::pos2(glyph.right() + 8.0, row.min.y + 24.0),
                            egui::Align2::LEFT_TOP,
                            parts.join(" \u{00b7} "),
                            egui::FontId::proportional(11.0),
                            pal.text_muted,
                        );
                    }
                }
            });
    }

    fn ui_issues_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("\u{2190}").size(type_scale::lead())).frame(false))
                .on_hover_text("Back to the thread")
                .clicked()
            {
                self.page = WorkspacePage::Thread;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Issues")
                    .font(t3_theme::medium(14.0))
                    .color(pal.text),
            );
            if self.selected_thread.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new(RichText::new("Refresh").size(type_scale::small())).frame(false))
                        .clicked()
                        && let Some(thread_id) = self.selected_thread
                    {
                        self.fetch_forge(ctx, thread_id);
                    }
                });
            }
        });
        ui.add_space(14.0);
        if self.selected_thread.is_none() {
            ui.label(
                RichText::new("Select a thread to see its issues.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
            return;
        }
        if let Some(error) = self.forge_issues_error.clone() {
            ui.label(
                RichText::new("This thread's forge could not be read.")
                    .size(type_scale::body())
                    .color(pal.text),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(error).size(type_scale::caption()).color(pal.text_muted));
            return;
        }
        if self.forge_issues.is_empty() {
            ui.label(
                RichText::new("No issues linked to this thread.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("issues_page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for issue in self.forge_issues.clone() {
                    // Scroll content can be wider than the panel, and a row
                    // measured against that width paints its title and its
                    // action past the window edge. Measure what is visible.
                    let row_width = (ui.available_width()
                        .min(ui.clip_rect().width())
                        - 16.0)
                        .max(240.0);
                    let (row, response) = ui.allocate_exact_size(
                        egui::vec2(row_width, 40.0),
                        egui::Sense::click(),
                    );
                    if response.hovered() {
                        ui.painter().rect_filled(
                            row,
                            egui::CornerRadius::same(6),
                            Color32::from_rgb(250, 250, 250),
                        );
                    }
                    let glyph = egui::Rect::from_min_size(
                        egui::pos2(row.left() + 4.0, row.center().y - 7.0),
                        egui::vec2(14.0, 14.0),
                    );
                    icons::paint(ui.painter(), glyph, icons::CIRCLE_DOT, pal.text_muted, 1.6);
                    // Painted text does not clip itself, so a long issue title
                    // ran off the right edge of the lane. Lay it out to the row
                    // width and cut it with an ellipsis the way T3 does.
                    let mut job = egui::text::LayoutJob::single_section(
                        format!("#{} {}", issue.number, issue.title),
                        egui::TextFormat {
                            font_id: t3_theme::medium(13.0),
                            color: pal.text,
                            ..Default::default()
                        },
                    );
                    job.wrap.max_width =
                        (row.right() - ISSUE_ACTION_WIDTH - 8.0) - (glyph.right() + 8.0);
                    job.wrap.max_rows = 1;
                    job.wrap.overflow_character = Some('\u{2026}');
                    let galley = ui.painter().layout_job(job);
                    ui.painter().galley(
                        egui::pos2(glyph.right() + 8.0, row.min.y + 5.0),
                        galley,
                        pal.text,
                    );
                    if !issue.state.is_empty() {
                        ui.painter().text(
                            egui::pos2(glyph.right() + 8.0, row.min.y + 22.0),
                            egui::Align2::LEFT_TOP,
                            issue.state.clone(),
                            egui::FontId::proportional(11.0),
                            pal.text_muted,
                        );
                    }
                    // Linking is the action T3 offers from this list: it records
                    // the issue against the thread, and Linked items reads it.
                    let link_rect = egui::Rect::from_min_max(
                        egui::pos2(row.right() - ISSUE_ACTION_WIDTH, row.center().y - 11.0),
                        egui::pos2(row.right() - 4.0, row.center().y + 11.0),
                    );
                    if ui
                        .put(
                            link_rect,
                            egui::Button::new(RichText::new("Link").size(type_scale::caption())).frame(false),
                        )
                        .clicked()
                        && let Some(thread_id) = self.selected_thread
                    {
                        let scope = issue
                            .url
                            .split("github.com/")
                            .nth(1)
                            .map(|rest| {
                                let mut parts = rest.split('/');
                                let owner = parts.next().unwrap_or_default();
                                let repo = parts.next().unwrap_or_default();
                                format!("{owner}/{repo}")
                            })
                            .unwrap_or_default();
                        self.link_issue_to_thread(
                            ctx,
                            thread_id,
                            scope,
                            issue.number.to_string(),
                            issue.title.clone(),
                        );
                        self.linked_issues_loaded = false;
                    }
                }
            });
    }

    /// T3 keeps archived threads on a settings page (`/settings/archived`,
    /// ArchivedThreadsPanel.tsx): a title, one row per thread with a two-part
    /// description, and Unarchive plus Delete on each row. This is that page.
    fn ui_settings_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("\u{2190}").size(type_scale::lead())).frame(false))
                .on_hover_text("Back to the thread")
                .clicked()
            {
                self.page = WorkspacePage::Thread;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(workbench::i18n::t(self.locale, "settings"))
                    .font(t3_theme::medium(14.0))
                    .color(pal.text),
            );
        });
        ui.add_space(6.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(210.0, ui.available_height()),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.add_space(18.0);
                    ui.label(
                        RichText::new(workbench::i18n::t(self.locale, "settings"))
                            .font(t3_theme::medium(15.0))
                            .color(pal.text),
                    );
                    ui.add_space(10.0);
                    // T3's own nav groups, in its order: Preferences and More
                    // hide their headings (space alone sets them apart) and
                    // Code shows its own. A group with no page in this build
                    // draws nothing, so the list never shows an empty heading.
                    let groups: [(&str, bool, &[SettingsSection]); 5] = [
                        (
                            "nav_preferences",
                            false,
                            &[
                                SettingsSection::General,
                                SettingsSection::Appearance,
                                SettingsSection::Chat,
                                SettingsSection::Diffs,
                                SettingsSection::Keybindings,
                            ],
                        ),
                        (
                            "nav_agents",
                            true,
                            &[
                                SettingsSection::Providers,
                                SettingsSection::Mcp,
                                SettingsSection::Threads,
                                SettingsSection::ScheduledTasks,
                            ],
                        ),
                        (
                            "nav_code",
                            true,
                            &[SettingsSection::Projects, SettingsSection::Worktrees],
                        ),
                        (
                            "nav_connections",
                            true,
                            &[SettingsSection::Connect, SettingsSection::Access],
                        ),
                        (
                            "nav_more",
                            false,
                            &[
                                SettingsSection::Maintenance,
                                SettingsSection::Labs,
                                SettingsSection::About,
                                SettingsSection::Archive,
                                SettingsSection::Diagnostics,
                            ],
                        ),
                    ];
                    let mut first_group = true;
                    for (heading, heading_visible, sections) in groups {
                        if sections.is_empty() {
                            continue;
                        }
                        if !first_group {
                            ui.add_space(12.0);
                        }
                        first_group = false;
                        if heading_visible {
                            ui.label(
                                RichText::new(workbench::i18n::t(self.locale, heading))
                                    .font(t3_theme::medium(11.0))
                                    .color(pal.text_muted),
                            );
                            ui.add_space(4.0);
                        }
                        for section in sections.iter().copied() {
                            let selected = self.settings_section == section;
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(186.0, 28.0),
                                egui::Sense::click(),
                            );
                            if selected || response.hovered() {
                                ui.painter().rect_filled(rect, 6.0, pal.chip);
                            }
                            ui.painter().text(
                                egui::pos2(rect.left() + 8.0, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                section.label(self.locale),
                                egui::FontId::proportional(13.0),
                                if selected { pal.text } else { pal.text_muted },
                            );
                            if response.clicked() {
                                self.settings_section = section;
                                if matches!(section, SettingsSection::ScheduledTasks) {
                                    self.fetch_schedules(ctx);
                                }
                                if matches!(section, SettingsSection::Access) {
                                    self.fetch_access(ctx);
                                }
                                if matches!(section, SettingsSection::Connect) {
                                    self.fetch_connect(ctx, false);
                                }
                                if matches!(section, SettingsSection::Worktrees) {
                                    self.fetch_server_settings(ctx);
                                }
                                if matches!(section, SettingsSection::Threads) {
                                    self.fetch_server_settings(ctx);
                                }
                                if matches!(section, SettingsSection::Maintenance) {
                                    self.fetch_server_settings(ctx);
                                }
                                if matches!(section, SettingsSection::Labs) {
                                    self.fetch_server_settings(ctx);
                                }
                                if matches!(section, SettingsSection::Archive) {
                                    // The thread list omits archived threads
                                    // unless it is asked for them, so the page
                                    // read as empty however many there were.
                                    self.show_archived = true;
                                    self.fetch_threads(ctx);
                                }
                            }
                        }
                    }
                },
            );
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("settings_page")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // The page sits inside a horizontal row, so the pane needs
                    // its own vertical layout or every label lands on one line.
                    ui.vertical(|ui| {
                        ui.add_space(18.0);
                        match self.settings_section {
                            SettingsSection::General => self.ui_settings_general(ui, ctx),
                        SettingsSection::Appearance => self.ui_settings_appearance(ui, ctx),
                        SettingsSection::Chat => self.ui_settings_chat(ui, ctx),
                        SettingsSection::Diffs => self.ui_settings_diffs(ui, ctx),
                        SettingsSection::Keybindings => self.ui_settings_keybindings(ui, ctx),
                            SettingsSection::Providers => self.ui_settings_providers(ui, ctx),
                        SettingsSection::Projects => self.ui_settings_projects(ui, ctx),
                        SettingsSection::Worktrees => self.ui_settings_worktrees(ui, ctx),
                        SettingsSection::ScheduledTasks => self.ui_settings_scheduled_tasks(ui, ctx),
                        SettingsSection::Access => self.ui_settings_access(ui, ctx),
                        SettingsSection::Connect => self.ui_settings_connect(ui, ctx),
                        SettingsSection::Mcp => self.ui_settings_mcp(ui, ctx),
                        SettingsSection::Threads => self.ui_settings_threads(ui, ctx),
                        SettingsSection::Maintenance => self.ui_settings_maintenance(ui, ctx),
                        SettingsSection::Labs => self.ui_settings_labs(ui, ctx),
                        SettingsSection::Diagnostics => self.ui_settings_diagnostics(ui, ctx),
                            SettingsSection::Archive => self.ui_archived_page_body(ui, ctx, false),
                        SettingsSection::About => self.ui_settings_about(ui, ctx),
                        }
                    });
                });
        });
    }

    /// T3's About page, in the part this build can answer honestly: what is
    /// running, and what this build does not do. T3's About also drives the
    /// desktop updater and the update channel, neither of which exists here,
    /// so no control for them is drawn.
    fn ui_settings_about(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        let version = env!("CARGO_PKG_VERSION");
        ui.add_space(18.0);
        ui.label(RichText::new("Gravel").size(type_scale::title()));
        ui.add_space(2.0);
        ui.label(
            RichText::new(format!("{} {version}", self.tr("about_version")))
                .size(type_scale::body())
                .color(pal.text_muted),
        );
        ui.add_space(10.0);
        if ui.button(self.tr("about_copy_version")).clicked() {
            ctx.copy_text(version.to_string());
        }
        ui.add_space(18.0);
        ui.label(RichText::new(self.tr("about_updates")).strong());
        ui.add_space(6.0);
        ui.label(
            RichText::new(self.tr("about_updates_body"))
            .size(type_scale::body())
            .color(pal.text_muted),
        );
        ui.add_space(18.0);
        ui.label(RichText::new(self.tr("about_build")).strong());
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("{} on {}", std::env::consts::ARCH, std::env::consts::OS))
                .size(type_scale::body())
                .color(pal.text_muted),
        );
        ui.add_space(18.0);
        ui.label(RichText::new(self.tr("about_licences")).strong());
        ui.add_space(6.0);
        ui.label(
            RichText::new(self.tr("about_licences_body"))
            .size(type_scale::body())
            .color(pal.text_muted),
        );
        ui.add_space(18.0);
    }

    fn ui_settings_general(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_general"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        // Which server, and how old the binary behind it. Fetched here rather
        // than only in the Diagnostics section because this is where a person
        // checks what they are connected to.
        if !self.diagnostics_fetched && self.ready() {
            self.diagnostics_fetched = true;
            self.fetch_diagnostics(ctx);
        }
        if let Some(info) = self.diagnostics.as_ref() {
            let version = info
                .get("serverVersion")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            let binary = info
                .get("serverBinary")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            let pid = info.get("serverPid").and_then(|value| value.as_u64());
            let built = info.get("serverBuiltMs").and_then(|value| value.as_u64());
            let client_built = std::env::current_exe()
                .ok()
                .and_then(|path| std::fs::metadata(path).ok())
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as u64);
            let mut line = format!("Server workbench {version}");
            if let Some(pid) = pid {
                line.push_str(&format!(" · pid {pid}"));
            }
            if let Some(built) = built {
                line.push_str(&format!(" · built {}", ago_since_ms(built)));
            }
            let older = matches!(
                (built, client_built),
                (Some(server), Some(client)) if server + 1_000 < client
            );
            ui.horizontal_wrapped(|ui| {
                if older {
                    let client = client_built.unwrap_or_default();
                    ui.label(
                        RichText::new(format!(
                            "{line} · older than this app (built {})",
                            ago_since_ms(client)
                        ))
                        .color(egui::Color32::from_rgb(0xB4, 0x54, 0x09)),
                    );
                } else {
                    ui.label(RichText::new(line));
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Server binary {binary}"));
            });
        }
        // T3's General opens with Notifications (upstream General ->
        // Notifications, `inAppNotificationsEnabled`). This toggle gates the
        // inbox poll and its badge, so it changes what the app does rather
        // than only what it stores.
        let inapp_desc = self.tr("gen_inapp_desc");
        ui.label(RichText::new(self.tr("settings_general_notifications")).strong());
        ui.add_space(6.0);
        let mut in_app = self.desk.in_app_notifications;
        if ui
            .checkbox(
                &mut in_app,
                RichText::new(self.tr("gen_inapp_notifications")).size(type_scale::body()),
            )
            .changed()
        {
            if std::env::var("WB_NAVROW_DEBUG").is_ok() {
                eprintln!("probe: notifications checkbox changed -> {in_app}");
            }
            self.desk.in_app_notifications = in_app;
            self.desk.save();
            if !in_app {
                self.awareness.clear();
                self.awareness_initialized = false;
            }
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(inapp_desc.as_str())
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(8.0);
        // T3's per-event rows. Not display filters: the server keeps a delivery
        // row per registered device and phase, so switching one off means that
        // phase stops arriving for this desktop at all.
        let mut changed = false;
        // The labels come from the catalogue; read them before the array takes
        // its mutable borrows of the settings they toggle.
        let approval_desc = self.tr("gen_approval_desc");
        let input_desc = self.tr("gen_input_desc");
        let finished_desc = self.tr("gen_finished_desc");
        let failed_desc = self.tr("gen_failed_desc");
        let approval_label = self.tr("gen_approval_needed");
        let input_label = self.tr("gen_waiting_input");
        let finished_label = self.tr("gen_agent_finished");
        let failed_label = self.tr("gen_agent_failed");
        for (label, description, value) in [
            (
                approval_label.as_str(),
                approval_desc.as_str(),
                &mut self.desk.notify_on_approval,
            ),
            (
                input_label.as_str(),
                input_desc.as_str(),
                &mut self.desk.notify_on_input,
            ),
            (
                finished_label.as_str(),
                finished_desc.as_str(),
                &mut self.desk.notify_on_completion,
            ),
            (
                failed_label.as_str(),
                failed_desc.as_str(),
                &mut self.desk.notify_on_failure,
            ),
        ] {
            if ui
                .checkbox(value, RichText::new(label).size(type_scale::body()))
                .changed()
            {
                changed = true;
            }
            ui.add_space(1.0);
            ui.label(
                RichText::new(description)
                    .size(type_scale::caption())
                    .color(pal.text_muted),
            );
            ui.add_space(4.0);
        }
        if changed {
            self.desk.save();
            self.register_awareness_device(ctx);
        }
        ui.add_space(14.0);
        // T3's General > Sidebar: `sidebarProjectSortOrder`, "Order of projects
        // in the sidebar project picker and command palette". Manual is the
        // order the cards are dragged into; the other two sort the cards by a
        // timestamp, so the row changes the sidebar rather than a stored value.
        ui.label(RichText::new(self.tr("settings_general_sidebar")).strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.tr("gen_project_order")).size(type_scale::body()).color(pal.text));
            ui.add_space(12.0);
            let current = match self.desk.sidebar_project_sort.as_str() {
                "created_at" => self.tr("a5c1aee697204304"),
                "updated_at" => self.tr("83690272e2be1308"),
                _ => self.tr("503855211a14e0ae"),
            };
            Self::chevron_menu_button(ui, &current, |ui| {
                for (value, label) in [
                    ("manual", self.tr("503855211a14e0ae")),
                    ("created_at", self.tr("a5c1aee697204304")),
                    ("updated_at", self.tr("83690272e2be1308")),
                ] {
                    if ui
                        .selectable_label(self.desk.sidebar_project_sort == value, label)
                        .clicked()
                    {
                        self.desk.sidebar_project_sort = value.to_owned();
                        self.desk.save();
                        ui.close_menu();
                    }
                }
            });
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(self.tr("609da998ca13521e"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // T3's General > Confirmations: both switches gate a real second click
        // on the inline thread actions, not just a stored flag.
        ui.label(RichText::new(self.tr("settings_general_confirmations")).strong());
        ui.add_space(6.0);
        let mut confirm_unpin = self.desk.confirm_unpin;
        if ui
            .checkbox(
                &mut confirm_unpin,
                RichText::new(self.tr("gen_confirm_unpin")).size(type_scale::meta()),
            )
            .changed()
        {
            self.desk.confirm_unpin = confirm_unpin;
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("e815f49e5abedcfd"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(8.0);
        let mut confirm_archive = self.desk.confirm_archive;
        if ui
            .checkbox(
                &mut confirm_archive,
                RichText::new(self.tr("gen_archive_confirmation")).size(type_scale::meta()),
            )
            .changed()
        {
            self.desk.confirm_archive = confirm_archive;
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("41210f99adeeba78"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // T3 keeps the language row inside General > Display.
        ui.label(RichText::new(self.tr("settings_general_display")).strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.tr("gen_language")).size(type_scale::body()).color(pal.text));
            ui.add_space(12.0);
            let current_text = if workbench::i18n::is_supported(&self.language_setting) {
                workbench::i18n::native_language_name(&self.language_setting)
            } else {
                self.tr("system_default")
            };
            let mut picked: Option<String> = None;
            // A chevron menu button like the rows beside it. This build's
            // ComboBox popups do not open on a click (the note below the
            // Navigation row says as much), and its filled triangle sat next to
            // three stroked chevrons on the same page.
            Self::chevron_menu_button(ui, &current_text, |ui| {
                    let mut chosen = self.language_setting.clone();
                    if ui
                        .selectable_value(
                            &mut chosen,
                            workbench::i18n::SYSTEM_LANGUAGE.to_string(),
                            self.tr("system_default"),
                        )
                        .clicked()
                    {
                        picked = Some(chosen.clone());
                    }
                    for supported in workbench::i18n::SUPPORTED_LOCALES.iter() {
                        if ui
                            .selectable_value(
                                &mut chosen,
                                (*supported).to_string(),
                                workbench::i18n::native_language_name(supported),
                            )
                            .clicked()
                        {
                            picked = Some(chosen.clone());
                        }
                    }
                });
            if let Some(language) = picked {
                self.apply_language(ctx, language);
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new("System default follows your OS language.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(12.0);
        // T3's `timestampFormat`, under General > Display beside the language.
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.tr("gen_time_format")).size(type_scale::body()).color(pal.text));
            ui.add_space(12.0);
            let current = match self.desk.timestamp_format.as_str() {
                "12-hour" => "12-hour",
                "24-hour" => "24-hour",
                _ => "System default",
            };
            Self::chevron_menu_button(ui, current, |ui| {
                for (value, label) in [
                    ("locale", "System default"),
                    ("12-hour", "12-hour"),
                    ("24-hour", "24-hour"),
                ] {
                    if ui
                        .selectable_label(self.desk.timestamp_format == value, label)
                        .clicked()
                    {
                        self.desk.timestamp_format = value.to_owned();
                        self.desk.save();
                        ui.close_menu();
                    }
                }
            });
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(self.tr("b9ebecdb8db71466"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // T3's General > Navigation entries (`navigation-entries`): one row
        // whose control is a menu of the sidebar's optional links, with a reset
        // once anything is hidden. Settings is never in the list, and the
        // choice is saved on this device - which is the list the footer reads
        // to skip a link.
        ui.label(RichText::new(self.tr("settings_general_navigation")).strong());
        ui.add_space(6.0);
        let entries = ["Pull requests", "Issues", "Usage"];
        let visible = entries
            .iter()
            .filter(|entry| !self.desk.hidden_nav_entries.iter().any(|hidden| hidden == *entry))
            .count();
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.tr("gen_navigation_entries")).size(type_scale::body()).color(pal.text));
            ui.add_space(12.0);
            // A menu button, not a ComboBox: this build's ComboBox popups do
            // not open on a click (the Language row and every other ComboBox in
            // Settings behaves the same), and T3's control is a button that
            // opens a menu of checkbox items anyway.
            let nav_menu = Self::chevron_menu_button(ui, &format!("{visible} of {} on", entries.len()), |ui| {
                    for entry in entries {
                        let mut shown = !self
                            .desk
                            .hidden_nav_entries
                            .iter()
                            .any(|hidden| hidden == entry);
                        if ui.checkbox(&mut shown, entry).changed() {
                            if shown {
                                self.desk.hidden_nav_entries.retain(|hidden| hidden != entry);
                            } else if !self
                                .desk
                                .hidden_nav_entries
                                .iter()
                                .any(|hidden| hidden == entry)
                            {
                                self.desk.hidden_nav_entries.push(entry.to_owned());
                            }
                            self.desk.save();
                        }
                    }
                });
            if std::env::var("WB_NAVROW_DEBUG").is_ok() {
                eprintln!(
                    "probe: nav menu clicked={} hovered={}",
                    nav_menu.clicked(),
                    nav_menu.hovered()
                );
            }
            if !self.desk.hidden_nav_entries.is_empty()
                && ui
                    .add(
                        egui::Button::new(RichText::new(self.tr("74f2a3cac928b01b")).size(type_scale::small()))
                            .fill(Color32::TRANSPARENT)
                            .stroke(egui::Stroke::NONE),
                    )
                    .clicked()
            {
                self.desk.hidden_nav_entries.clear();
                self.desk.save();
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Choose which links appear in the sidebar. Settings always stays visible. Saved on this device.",
            )
            .size(type_scale::small())
            .color(pal.text_muted),
        );
    }

    /// T3's Worktrees page (`WorktreesSettingsPanel`): how new worktrees are
    /// created. The Creation group's start-from-remote row is here; the
    /// directory, submodules, branch naming and cleanup rows are listed in
    /// PARITY-CHECKLIST until their labels and fields are wired.
    fn ui_settings_worktrees(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        // T3 shows the last cleanup run as soon as the page opens, not only
        // after a Delete now in this session.
        if !self.database_storage_fetched && !self.busy("database_storage") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("database_storage");
                self.spawn(
                    ctx,
                    Command::FetchDatabaseStorage {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        if !self.cleanup_report_fetched && !self.busy("cleanup_report") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("cleanup_report");
                self.spawn(
                    ctx,
                    Command::FetchCleanupReport {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        let creation_heading = workbench::i18n::t(self.locale, "f679a90b37c71003");
        let from_remote_label = workbench::i18n::t(self.locale, "d013fecdabd3c75f");
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "643ce90b70e3e880"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        if let Some(error) = &self.settings_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read the server settings: {error}"),
            );
            ui.add_space(8.0);
        }
        let settings = self.server_settings.clone().unwrap_or(serde_json::Value::Null);
        let enabled = !self.busy("settings") && self.server_settings.is_some();
        let mut writes: Vec<(&'static str, serde_json::Value)> = Vec::new();

        ui.label(
            RichText::new(creation_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        // A draft is seeded from the server's settings only once those have
        // arrived. Seeding on the first frame would read a null settings
        // object and freeze the fallback: the submodule row showed Recursive
        // while the server held top-level.
        // T3's WorktreesDirectoryRow: where new worktrees are created.
        let location_label = workbench::i18n::t(self.locale, "06488e13efb35ebc");
        let location_hint = workbench::i18n::t(self.locale, "a075d846d0c9faef");
        let location_placeholder = workbench::i18n::t(self.locale, "32cf7644d9c2ba41");
        if self.server_settings.is_some() && self.worktrees_directory.is_empty() {
            self.worktrees_directory = settings
                .get("worktreesDirectory")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
        }
        ui.label(RichText::new(&location_label).size(type_scale::body()));
        ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(&mut self.worktrees_directory)
                .desired_width(320.0)
                .hint_text(&location_placeholder),
        );
        ui.label(
            RichText::new(&location_hint)
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(12.0);
        let mut from_remote = settings
            .get("newWorktreesStartFromOrigin")
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &from_remote_label, &mut from_remote) {
                writes.push(("newWorktreesStartFromOrigin", serde_json::json!(from_remote)));
            }
        });
        ui.add_space(12.0);
        // T3's WorktreeSubmodulesRow. Null inherits the project's t3.json and
        // then recursive, which is what this row shows until it is set.
        let submodules_label = workbench::i18n::t(self.locale, "bc2c491bd598d957");
        let submodules_hint = workbench::i18n::t(self.locale, "f57d3bd76279358a");
        if self.server_settings.is_some() && self.worktree_submodules.is_empty() {
            self.worktree_submodules = settings
                .get("worktreeSubmodules")
                .and_then(|value| value.as_str())
                .unwrap_or("recursive")
                .to_owned();
        }
        let submodule_label = |locale, value: &str| -> String {
            match value {
                "top-level" => workbench::i18n::t(locale, "6da640c1bb806b85").to_owned(),
                "none" => workbench::i18n::t(locale, "c9b52596d9e065c0").to_owned(),
                _ => workbench::i18n::t(locale, "a54a9f0d562e75b2").to_owned(),
            }
        };
        let mut clicked_submodule: Option<String> = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&submodules_label).size(type_scale::body()));
            let current = submodule_label(self.locale, &self.worktree_submodules);
            let chosen = self.worktree_submodules.clone();
            ui.add_enabled_ui(enabled, |ui| {
                t3_select(ui, "settings_worktree_submodules", current, Some(200.0), |ui| {
                    for value in ["recursive", "top-level", "none"] {
                        let label = submodule_label(self.locale, value);
                        if ui.selectable_label(chosen == value, label).clicked() {
                            clicked_submodule = Some(value.to_string());
                        }
                    }
                });
            });
        });
        if let Some(value) = clicked_submodule {
            self.worktree_submodules = value.clone();
            writes.push(("worktreeSubmodules", serde_json::json!(value)));
        }
        ui.label(
            RichText::new(&submodules_hint)
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);

        // Branches: T3's BranchNamingSettings, its own section on this page.
        // The mode picks which naming field is shown, and the prefix or the
        // instructions are saved with the page's Save control.
        let branches_heading = workbench::i18n::t(self.locale, "c7dc5fc7033b8b8f");
        let naming_hint = workbench::i18n::t(self.locale, "79c878a421ba4f25");
        let semantic_status = workbench::i18n::t(self.locale, "72d96966cdca1181");
        if self.server_settings.is_some() && self.branch_naming_mode.is_empty() {
            self.branch_naming_mode = settings
                .get("branchNamingMode")
                .and_then(|value| value.as_str())
                .unwrap_or("static")
                .to_owned();
        }
        if self.server_settings.is_some() && self.branch_name_prefix.is_empty() {
            self.branch_name_prefix = settings
                .get("branchNamePrefix")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
        }
        if self.server_settings.is_some() && self.branch_name_instructions.is_empty() {
            self.branch_name_instructions = settings
                .get("branchNameInstructions")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
        }
        let mode_label = |locale, value: &str| -> String {
            match value {
                "semantic" => workbench::i18n::t(locale, "902116e86a4329e5").to_owned(),
                "custom" => workbench::i18n::t(locale, "696d4f99ef8a6902").to_owned(),
                _ => workbench::i18n::t(locale, "f9808ed6776e5b04").to_owned(),
            }
        };
        ui.label(
            RichText::new(branches_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut clicked_mode: Option<String> = None;
        ui.horizontal(|ui| {
            let current = mode_label(self.locale, &self.branch_naming_mode);
            let chosen = self.branch_naming_mode.clone();
            ui.add_enabled_ui(enabled, |ui| {
                t3_select(ui, "settings_branch_naming_mode", current, Some(200.0), |ui| {
                    for value in ["static", "semantic", "custom"] {
                        let label = mode_label(self.locale, value);
                        if ui.selectable_label(chosen == value, label).clicked() {
                            clicked_mode = Some(value.to_string());
                        }
                    }
                });
            });
        });
        if let Some(value) = clicked_mode {
            self.branch_naming_mode = value;
        }
        ui.label(
            RichText::new(&naming_hint)
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        if self.branch_naming_mode == "semantic" {
            ui.label(
                RichText::new(&semantic_status)
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
        }
        if self.branch_naming_mode == "static" {
            let prefix_label = workbench::i18n::t(self.locale, "74676ac4a7cd9524");
            let prefix_hint = workbench::i18n::t(self.locale, "19d337d9daa26d6c");
            let prefix_placeholder = workbench::i18n::t(self.locale, "b61b6fd318d4cd4c");
            ui.add_space(6.0);
            ui.label(RichText::new(&prefix_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.branch_name_prefix)
                    .desired_width(320.0)
                    .hint_text(&prefix_placeholder),
            );
            ui.label(
                RichText::new(&prefix_hint)
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
        }
        if self.branch_naming_mode == "custom" {
            let instructions_label = workbench::i18n::t(self.locale, "ea59a37d51ad7dd7");
            let instructions_hint = workbench::i18n::t(self.locale, "a8df2967c0a42400");
            let instructions_placeholder = workbench::i18n::t(self.locale, "dbbca9164c6ebe4b");
            ui.add_space(6.0);
            ui.label(RichText::new(&instructions_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::multiline(&mut self.branch_name_instructions)
                    .desired_rows(4)
                    .desired_width(480.0)
                    .hint_text(&instructions_placeholder),
            );
            ui.label(
                RichText::new(&instructions_hint)
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
        }
        ui.add_space(14.0);

        // Cleanup: T3's StorageSettings rows, which is where the worktree, log
        // and artifact retention lives. Each row is a day count the server
        // already stores under `storageCleanup`; Delete now runs the server's
        // own cleanup and prints the report it writes.
        let cleanup_heading = workbench::i18n::t(self.locale, "9672487a555c8e95");
        let worktree_days_label = workbench::i18n::t(self.locale, "643ce90b70e3e880");
        let logs_days_label = workbench::i18n::t(self.locale, "6b24800eb19dce6d");
        let artifacts_days_label = workbench::i18n::t(self.locale, "d2ec244eb75fd586");
        let delete_label = workbench::i18n::t(self.locale, "13d078f8b571281a");
        let last_run_label = workbench::i18n::t(self.locale, "658e08b27c9e0eeb");
        let never_label = workbench::i18n::t(self.locale, "6614c00a9291c96a");
        ui.label(
            RichText::new(cleanup_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let cleanup = settings
            .get("storageCleanup")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let days_of = |key: &str| {
            cleanup
                .get(key)
                .and_then(|value| value.as_i64())
                .map(|days| days.to_string())
                .unwrap_or_default()
        };
        if self.server_settings.is_some() && self.worktree_cleanup_days.is_empty() {
            self.worktree_cleanup_days = days_of("worktreeAfterDays");
        }
        if self.server_settings.is_some() && self.logs_cleanup_days.is_empty() {
            self.logs_cleanup_days = days_of("logsAfterDays");
        }
        if self.server_settings.is_some() && self.artifacts_cleanup_days.is_empty() {
            self.artifacts_cleanup_days = days_of("browserArtifactsAfterDays");
        }
        let settled_days_label = workbench::i18n::t(self.locale, "7050cd507ede0fab");
        if self.server_settings.is_some() && self.settled_cleanup_days.is_empty() {
            self.settled_cleanup_days = days_of("worktreeSettledAfterDays");
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(&worktree_days_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.worktree_cleanup_days)
                    .desired_width(60.0)
                    .hint_text("off"),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new(&logs_days_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.logs_cleanup_days)
                    .desired_width(60.0)
                    .hint_text("off"),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new(&artifacts_days_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.artifacts_cleanup_days)
                    .desired_width(60.0)
                    .hint_text("off"),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new(&settled_days_label).size(type_scale::body()));
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.settled_cleanup_days)
                    .desired_width(60.0)
                    .hint_text("off"),
            );
        });
        let parse_days = |draft: &str| -> serde_json::Value {
            match draft.trim().parse::<i64>() {
                Ok(days) if days > 0 => serde_json::json!(days),
                _ => serde_json::Value::Null,
            }
        };
        let mut save_cleanup = false;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(RichText::new(delete_label).size(type_scale::small())),
                )
                .on_hover_text("Run the server's cleanup now")
                .clicked()
            {
                self.pending.insert("storage_cleanup");
                if let Some(origin) = self.origin.clone() {
                    self.spawn(
                        ctx,
                        Command::RunStorageCleanup {
                            origin,
                            token: self.token.clone(),
                        },
                    );
                }
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(
                        RichText::new(workbench::i18n::t(self.locale, "6e7fa052106bdfa7"))
                            .size(type_scale::small()),
                    ),
                )
                .clicked()
            {
                save_cleanup = true;
            }
        });
        if save_cleanup {
            let mut next = cleanup.clone();
            if !next.is_object() {
                next = serde_json::json!({});
            }
            if let Some(map) = next.as_object_mut() {
                map.insert(
                    "worktreeAfterDays".into(),
                    parse_days(&self.worktree_cleanup_days),
                );
                map.insert("logsAfterDays".into(), parse_days(&self.logs_cleanup_days));
                map.insert(
                    "browserArtifactsAfterDays".into(),
                    parse_days(&self.artifacts_cleanup_days),
                );
                map.insert(
                    "worktreeSettledAfterDays".into(),
                    parse_days(&self.settled_cleanup_days),
                );
            }
            writes.push(("storageCleanup", next));
            writes.push((
                "worktreesDirectory",
                serde_json::json!(self.worktrees_directory.trim()),
            ));
            writes.push((
                "branchNamingMode",
                serde_json::json!(self.branch_naming_mode),
            ));
            writes.push((
                "branchNamePrefix",
                serde_json::json!(self.branch_name_prefix.trim()),
            ));
            writes.push((
                "branchNameInstructions",
                serde_json::json!(self.branch_name_instructions.trim()),
            ));
        }
        if let Some(report) = self.storage_cleanup_report.clone() {
            // T3 lists what the run did: a count line, then the entries the
            // server recorded - what happened to each path, why, and its size.
            let count_of = |key: &str| {
                report
                    .get("counts")
                    .and_then(|counts| counts.get(key))
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0)
            };
            let freed = report
                .get("bytesFreed")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            ui.label(
                RichText::new(format!(
                    "{last_run_label} · {} · {} · {} · {}",
                    count_of("removed"),
                    count_of("kept"),
                    count_of("failed"),
                    Self::cleanup_bytes(freed),
                ))
                .size(type_scale::small())
                .color(pal.text_muted),
            );
            if let Some(entries) = report.get("entries").and_then(|value| value.as_array()) {
                for entry in entries.iter().take(20) {
                    let outcome = entry
                        .get("outcome")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let path = entry
                        .get("path")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let reason = entry
                        .get("reason")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let bytes = entry
                        .get("bytes")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    ui.label(
                        RichText::new(format!(
                            "{outcome} · {path} · {reason} · {}",
                            Self::cleanup_bytes(bytes),
                        ))
                        .size(type_scale::small())
                        .color(pal.text_muted),
                    );
                }
            }
        } else {
            ui.label(RichText::new(never_label).size(type_scale::small()).color(pal.text_muted));
        }
        // T3's Database section: a notice, drawn only while the database still
        // holds at least a gibibyte of pages that history cleanup freed.
        if let Some(storage) = self.database_storage.clone() {
            let reclaimable = storage
                .get("reclaimableBytes")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            if reclaimable >= 1024 * 1024 * 1024 {
                let database_heading = workbench::i18n::t(self.locale, "4a01165f8b389d92");
                let reclaim_title = workbench::i18n::t(self.locale, "42753134eeeb6c33");
                let reclaim_hint = workbench::i18n::t(self.locale, "28a7fc63df8afd24");
                let reclaim_label = workbench::i18n::t(self.locale, "2b083cdcf213ce2f");
                let amount = format!("{:.1} GiB", reclaimable as f64 / (1024.0 * 1024.0 * 1024.0));
                let environment = settings
                    .get("environmentName")
                    .and_then(|value| value.as_str())
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_owned)
                    .or_else(|| std::env::var("HOSTNAME").ok())
                    .unwrap_or_default();
                let row_title = workbench::i18n::t(self.locale, "63e94f9165c2d8be")
                    .replace("{amount}", &amount)
                    .replace("{environment}", &environment);
                ui.add_space(14.0);
                ui.label(
                    RichText::new(database_heading)
                        .font(t3_theme::medium(12.0))
                        .color(pal.text),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(reclaim_title).size(type_scale::body()));
                ui.label(
                    RichText::new(reclaim_hint)
                        .size(type_scale::small())
                        .color(pal.text_muted),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(row_title).size(type_scale::body()));
                    if ui
                        .add_enabled(
                            enabled && !self.busy("database_reclaim"),
                            egui::Button::new(
                                RichText::new(reclaim_label).size(type_scale::small()),
                            ),
                        )
                        .clicked()
                    {
                        self.pending.insert("database_reclaim");
                        if let Some(origin) = self.origin.clone() {
                            self.spawn(
                                ctx,
                                Command::ReclaimDatabaseSpace {
                                    origin,
                                    token: self.token.clone(),
                                },
                            );
                        }
                    }
                });
            }
        }
        if self.busy("settings") || self.busy("storage_cleanup") {
            ui.add_space(6.0);
            ui.spinner();
        }
        for (key, value) in writes {
            self.set_server_setting(ctx, key, value);
        }
    }

    fn ui_settings_projects(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_projects"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(self.tr("8e312c92e9aaa529"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        if self.projects.is_empty() {
            ui.label(
                RichText::new("No projects yet. Add one from the sidebar.")
                    .size(type_scale::meta())
                    .color(pal.text_muted),
            );
            return;
        }
        let projects = self.projects.clone();
        for project in projects {
            ui.label(RichText::new(&project.name).strong());
            ui.label(
                RichText::new(&project.path)
                    .size(type_scale::label())
                    .color(pal.text_muted),
            );
            ui.add_space(8.0);
            // T3's Danger section, same wording, same destructive-outline
            // shape: the button never deletes on its own, it opens the confirm.
            ui.label(RichText::new(self.tr("49acdb7e15af8e7b")).strong());
            ui.add_space(2.0);
            ui.label(
                RichText::new(self.tr("d179fae673996bf1"))
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
            ui.add_space(6.0);
            let busy = self.busy("remove_project");
            let remove = ui.add_enabled(
                !busy,
                egui::Button::new(
                    RichText::new(self.tr("006696ad3b4cd3fd"))
                        .size(type_scale::meta())
                        .color(Color32::from_rgb(185, 28, 28)),
                )
                .fill(Color32::TRANSPARENT)
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(220, 38, 38))),
            );
            if remove.clicked() {
                self.project_remove_confirm = Some(project.id);
            }
            if remove.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let _ = ctx;
            ui.add_space(16.0);
            ui.separator();
            ui.add_space(12.0);
        }
    }

    /// T3's composer model picker: the thread's provider and model, chosen
    /// from the chip in the composer footer. It writes through the same
    /// `/api/v1/threads/{id}` settings call the header menu uses, so the next
    /// run starts under the model picked here.
    fn ui_model_picker_window(&mut self, ctx: &egui::Context) {
        if !self.model_picker_open {
            return;
        }
        if self.selected_thread.is_none() {
            self.model_picker_open = false;
            return;
        }
        // The provider list names the accounts stored under each driver, so the
        // list has to be on hand before the window draws. Settings > Providers
        // and the new-thread form both fetch it; opening this window from a
        // cold start otherwise drew drivers only.
        if !self.provider_instances_fetched {
            self.fetch_provider_instances(ctx);
        }
        let pal = t3_theme::palette();
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        egui::Window::new("Model")
            .id(egui::Id::new("composer_model_picker"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-24.0, -96.0))
            .default_width(300.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(RichText::new(self.tr("f6ee86dff72ea9ff")).size(type_scale::small()).color(pal.text_muted));
                // T3 lists providers in a menu. Drawn as a column here the
                // eleven rows pushed the window past the top of the screen, so
                // the list is a dropdown and the window keeps its height.
                let providers = self.providers.clone();
                let instances = self.provider_instances.clone();
                // A thread's provider string names either a driver or one of
                // the accounts stored under it, so both are listed here - the
                // same list the new-thread dialog draws. Without the account
                // rows a thread could not be pointed at a second signed-in
                // account, and every thread silently ran on the driver's
                // default.
                let current = providers
                    .iter()
                    .find(|provider| provider.id == self.settings_provider)
                    .map(|provider| provider.label.clone())
                    .or_else(|| {
                        instances.iter().find_map(|instance| {
                            let id = instance.get("id").and_then(Value::as_str)?;
                            (id == self.settings_provider).then(|| {
                                instance
                                    .get("displayName")
                                    .and_then(Value::as_str)
                                    .filter(|name| !name.trim().is_empty())
                                    .unwrap_or(id)
                                    .to_string()
                            })
                        })
                    })
                    .unwrap_or_else(|| self.settings_provider.clone());
                let mut clicked_provider = None;
                t3_select(ui, "picker_provider", current, Some(260.0), |ui| {
                        for provider in &providers {
                            let label = if provider.available {
                                provider.label.clone()
                            } else {
                                format!("{} (unavailable)", provider.label)
                            };
                            if ui
                                .selectable_label(self.settings_provider == provider.id, label)
                                .on_hover_text(&provider.command)
                                .clicked()
                            {
                                clicked_provider = Some(provider.id.clone());
                            }
                            for instance in &instances {
                                if instance.get("driver").and_then(Value::as_str)
                                    != Some(provider.id.as_str())
                                {
                                    continue;
                                }
                                let Some(id) = instance.get("id").and_then(Value::as_str) else {
                                    continue;
                                };
                                let name = instance
                                    .get("displayName")
                                    .and_then(Value::as_str)
                                    .filter(|name| !name.trim().is_empty())
                                    .unwrap_or(id);
                                let available = provider.available
                                    && instance
                                        .get("available")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                let label = if available {
                                    format!("\u{2003}{name}")
                                } else {
                                    format!("\u{2003}{name} (unavailable)")
                                };
                                if ui
                                    .selectable_label(self.settings_provider == id, label)
                                    .on_hover_text(id)
                                    .clicked()
                                    && available
                                {
                                    clicked_provider = Some(id.to_string());
                                }
                            }
                        }
                    });
                if let Some(provider_id) = clicked_provider {
                    if self.settings_provider != provider_id {
                        // T3 drops the model when the provider changes: the
                        // old identifier means nothing to the new provider.
                        self.settings_model.clear();
                    }
                    self.settings_provider = provider_id;
                }
                ui.add_space(6.0);
                ui.label(RichText::new(self.tr("8257030da7a4ad4e")).size(type_scale::small()).color(pal.text_muted));
                // An account runs its driver's models, so the list comes from
                // the driver the chosen account belongs to.
                let driver_id = self
                    .providers
                    .iter()
                    .find(|provider| provider.id == self.settings_provider)
                    .map(|provider| provider.id.clone())
                    .or_else(|| {
                        self.provider_instances.iter().find_map(|instance| {
                            let id = instance.get("id").and_then(Value::as_str)?;
                            if id != self.settings_provider {
                                return None;
                            }
                            instance.get("driver").and_then(Value::as_str).map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| self.settings_provider.clone());
                let models = self
                    .providers
                    .iter()
                    .find(|provider| provider.id == driver_id)
                    .map(|provider| provider.models.clone())
                    .unwrap_or_default();
                if models.is_empty() {
                    ui.label(
                        RichText::new("This provider lists no models; enter an identifier.")
                            .size(type_scale::small())
                            .color(pal.text_muted),
                    );
                }
                for model in &models {
                    let selected = self.settings_model == model.slug;
                    let label = if model.is_default {
                        format!("{}  (default)", model.name)
                    } else {
                        model.name.clone()
                    };
                    if ui.selectable_label(selected, label).clicked() {
                        self.settings_model = model.slug.clone();
                    }
                }
                ui.add_space(4.0);
                let provider_default_hint = self.tr("1327f20ad8a52cb1");
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings_model)
                        .id_salt("picker_model")
                        .hint_text(provider_default_hint)
                        .desired_width(f32::INFINITY),
                );
                // T3 puts the model's reasoning levels in a column under the
                // header that names it; the server accepts exactly these four.
                ui.add_space(6.0);
                ui.label(RichText::new(self.tr("3fbd7249c987df12")).size(type_scale::small()).color(pal.text_muted));
                ui.horizontal_wrapped(|ui| {
                    for (value, label) in [
                        ("", "Default"),
                        ("low", "Low"),
                        ("medium", "Medium"),
                        ("high", "High"),
                        ("xhigh", "Extra high"),
                    ] {
                        if ui
                            .selectable_label(self.settings_effort == value, label)
                            .clicked()
                        {
                            self.settings_effort = value.to_owned();
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if apply {
            self.try_save_settings(ctx);
            self.model_picker_open = false;
        }
        if cancel || !open {
            self.model_picker_open = false;
        }
    }

    fn ui_project_remove_window(&mut self, ctx: &egui::Context) {
        let Some(project_id) = self.project_remove_confirm else {
            return;
        };
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned()
        else {
            self.project_remove_confirm = None;
            return;
        };
        let thread_count = self
            .threads
            .iter()
            .filter(|thread| thread.project_id == project_id)
            .count();
        let mut open = true;
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new("Remove project")
            .id(egui::Id::new("project_remove_confirm"))
            .collapsible(false)
            .resizable(false)
            // T3 centres its confirm dialog over the page; an unanchored
            // egui window opens top-left and covers the settings nav.
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(460.0)
            .open(&mut open)
            .show(ctx, |ui| {
                // T3's confirmation message, single-checkout shape.
                ui.label(if thread_count == 0 {
                    format!("Remove project \"{}\"?", project.name)
                } else {
                    format!(
                        "Remove project \"{}\" and delete its {} thread{}?",
                        project.name,
                        thread_count,
                        if thread_count == 1 { "" } else { "s" }
                    )
                });
                ui.label(format!("Path: {}", project.path));
                ui.add_space(6.0);
                ui.label(if thread_count > 0 {
                    "Those threads and any archived threads are deleted from Gravel. Provider sessions are kept."
                } else {
                    "Any archived threads are deleted from Gravel. Provider sessions are kept."
                });
                ui.label("This removes only the project entries, not the files on disk.");
                ui.label("This action cannot be undone.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                    let busy = self.busy("remove_project");
                    let remove = ui.add_enabled(
                        !busy,
                        egui::Button::new(
                            RichText::new(self.tr("006696ad3b4cd3fd"))
                                .size(type_scale::meta())
                                .color(Color32::from_rgb(185, 28, 28)),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(220, 38, 38))),
                    );
                    if remove.clicked() {
                        confirmed = true;
                    }
                });
            });
        if cancelled || !open {
            self.project_remove_confirm = None;
            return;
        }
        if confirmed {
            let mut spec = MutationSpec::new(MutationKind::RemoveProject);
            spec.project_id = project_id;
            spec.project_name = Some(project.name.clone());
            self.mutate(ctx, spec);
        }
    }

    fn ui_settings_scheduled_tasks(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_scheduled_tasks"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("A task runs a prompt on a schedule, in a project checkout or a new worktree, and shows up in the sidebar as a thread when it runs.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(10.0);
        if ui
            .add_enabled(
                !self.busy("schedules"),
                egui::Button::new(RichText::new(self.tr("893bb44a7b9c9094")).size(type_scale::meta())),
            )
            .clicked()
        {
            self.fetch_schedules(ctx);
        }
        ui.add_space(10.0);
        if let Some(error) = &self.schedules_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not load scheduled tasks: {error}"),
            );
            ui.add_space(8.0);
        }
        // Creating one, from the app rather than from curl.
        ui.label(RichText::new(self.tr("0bb229440fb631b5")).strong());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let selected = self
                .new_schedule_thread
                .and_then(|id| self.threads.iter().find(|thread| thread.id == id))
                .map(|thread| thread.title.clone())
                .unwrap_or_else(|| "Choose a thread".to_string());
            t3_select(ui, "schedule_thread", selected, None, |ui| {
                    for thread in self.threads.clone() {
                        ui.selectable_value(
                            &mut self.new_schedule_thread,
                            Some(thread.id),
                            thread.title,
                        );
                    }
                });
            t3_select(ui, "schedule_interval", schedule_interval_label(self.new_schedule_interval), None, |ui| {
                    for seconds in [0_i64, 900, 3600, 86_400] {
                        ui.selectable_value(
                            &mut self.new_schedule_interval,
                            seconds,
                            schedule_interval_label(seconds),
                        );
                    }
                });
        });
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.new_schedule_prompt)
                .desired_width(420.0)
                .hint_text("What should the task ask for?"),
        );
        ui.add_space(6.0);
        let thread_id = self.new_schedule_thread;
        let prompt = self.new_schedule_prompt.trim().to_string();
        let interval = self.new_schedule_interval;
        if ui
            .add_enabled(
                thread_id.is_some() && !prompt.is_empty() && !self.busy("schedule_create"),
                egui::Button::new(RichText::new(self.tr("732147fca729ea83")).size(type_scale::meta())),
            )
            .clicked()
        {
            if let Some(thread_id) = thread_id {
                // A repeating task starts one interval from now; a one-off
                // starts now.
                let delay = if interval > 0 { interval } else { 0 };
                self.schedule_action(
                    ctx,
                    ScheduleActionKind::Create,
                    thread_id,
                    0,
                    &prompt,
                    delay,
                    interval,
                );
            }
        }
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(12.0);
        if self.schedules.is_empty() {
            ui.label(RichText::new("No scheduled tasks yet").strong());
            ui.add_space(2.0);
            ui.label(
                RichText::new("A task runs a prompt on a schedule, in a project checkout or a new worktree, and shows up in the sidebar as a thread when it runs.")
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
            return;
        }
        let rows = self.schedules.clone();
        for row in rows {
            let title = if row.thread_title.trim().is_empty() {
                row.title.clone()
            } else {
                row.thread_title.clone()
            };
            ui.label(RichText::new(title).strong());
            if !row.project_name.trim().is_empty() {
                ui.label(
                    RichText::new(&row.project_name)
                        .size(type_scale::label())
                        .color(pal.text_muted),
                );
            }
            // The cadence, in the words the row actually carries: an interval,
            // a one-off, a webhook or a wall-clock schedule.
            let cadence = match (row.interval_seconds, row.schedule_type.as_str()) {
                (Some(seconds), _) if seconds >= 3600 && seconds % 3600 == 0 => {
                    format!("every {}h", seconds / 3600)
                }
                (Some(seconds), _) if seconds >= 60 => format!("every {}m", seconds / 60),
                (Some(seconds), _) => format!("every {seconds}s"),
                (None, "fixed_time") => "fixed time".to_string(),
                (None, "") => "once".to_string(),
                (None, other) => other.replace('_', " "),
            };
            let next = if row.next_at > 0 {
                format!(" · next run {}", format_timestamp(row.next_at))
            } else {
                String::new()
            };
            let runs = if row.run_count == 1 {
                " · 1 run".to_string()
            } else {
                format!(" · {} runs", row.run_count)
            };
            let state = if row.enabled { "" } else { " · paused" };
            ui.label(
                RichText::new(format!("{cadence}{next}{runs}{state}"))
                    .size(type_scale::small())
                    .color(pal.text),
            );
            if !row.prompt.trim().is_empty() {
                let prompt = row.prompt.lines().next().unwrap_or_default().trim();
                ui.label(
                    RichText::new(prompt)
                        .size(type_scale::label())
                        .color(pal.text_muted),
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if row.enabled
                    && ui
                        .add_enabled(
                            !self.busy("schedule_stop"),
                            egui::Button::new(RichText::new("Pause").size(type_scale::small())),
                        )
                        .clicked()
                {
                    self.schedule_action(
                        ctx,
                        ScheduleActionKind::Stop,
                        row.thread_id,
                        row.id,
                        "",
                        0,
                        0,
                    );
                }
                if ui
                    .add_enabled(
                        !self.busy("schedule_runs"),
                        egui::Button::new(RichText::new("Show runs").size(type_scale::small())),
                    )
                    .clicked()
                {
                    self.fetch_schedule_runs(ctx, row.id);
                }
            });
            if let Some((open_id, runs)) = self.schedule_history.clone() {
                if open_id == row.id {
                    ui.add_space(4.0);
                    if runs.is_empty() {
                        ui.label(
                            RichText::new("This task has not run yet.")
                                .size(type_scale::label())
                                .color(pal.text_muted),
                        );
                    }
                    for run in runs {
                        let when = if run.dispatched_at > 0 {
                            format_timestamp(run.dispatched_at)
                        } else {
                            "time unknown".to_string()
                        };
                        ui.label(
                            RichText::new(format!("queued prompt {} · {when}", run.prompt_id))
                                .size(type_scale::label())
                                .color(pal.text_muted),
                        );
                    }
                }
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);
        }
    }

    /// T3 keeps Connect on its own settings page: the link state of this
    /// environment, whether the relay can reach it, and the two preferences
    /// that decide what leaves the host. Linking itself needs a hosted account
    /// this build does not have, so the page says that instead of drawing a
    /// Link button that could not work.
    /// T3's Labs page (`LabsSettingsPanel.tsx`). This build has one beta
    /// switch: guest links, which the server already gates every guest route
    /// on. The row keeps T3's own words and says what is different here - T3
    /// sends guests through T3 Connect, this build serves the guest page from
    /// this host.
    /// T3's Maintenance page (`MaintenanceSettingsPanel`): whether provider
    /// CLIs are checked for newer versions, whether interrupted threads pick up
    /// again after a restart, and whether the machine stays awake while agents
    /// work. Each row is one setting the server already stores.
    fn ui_settings_maintenance(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        let updates_heading = workbench::i18n::t(self.locale, "474db3fce8eb73f9");
        let continue_label = workbench::i18n::t(self.locale, "57f49234792f5ab8");
        let background_heading = workbench::i18n::t(self.locale, "786cf46a0c226dc5");
        let awake_label = workbench::i18n::t(self.locale, "ed2b58aa84b4ca1c");
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "bc8eac5a8919c85d"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        if let Some(error) = &self.settings_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read the server settings: {error}"),
            );
            ui.add_space(8.0);
        }
        let settings = self.server_settings.clone().unwrap_or(serde_json::Value::Null);
        let read_bool = |key: &str, default: bool| {
            settings
                .get(key)
                .and_then(|value| value.as_bool())
                .unwrap_or(default)
        };
        let enabled = !self.busy("settings") && self.server_settings.is_some();
        let mut writes: Vec<(&'static str, bool)> = Vec::new();

        ui.label(
            RichText::new(updates_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut continue_threads = read_bool("continueThreadsAfterServerUpdate", true);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &continue_label, &mut continue_threads) {
                writes.push(("continueThreadsAfterServerUpdate", continue_threads));
            }
        });
        // T3 offers this as a switch for automatic checks. The server exposes
        // the check itself (`server.refreshProviders`) and no setting to turn
        // automatic checking on or off, so the row runs the check and shows
        // the server's own checkedAt answer rather than faking a toggle.
        ui.add_space(6.0);
        let check_label = workbench::i18n::t(self.locale, "be59e72e2dd9153b");
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    enabled && !self.busy("providers_refresh"),
                    egui::Button::new(RichText::new(check_label).size(type_scale::small())),
                )
                .clicked()
            {
                self.pending.insert("providers_refresh");
                if let Some(origin) = self.origin.clone() {
                    self.spawn(
                        ctx,
                        Command::RefreshProviders {
                            origin,
                            token: self.token.clone(),
                        },
                    );
                }
            }
            if let Some(at) = self.providers_checked_at.clone() {
                ui.label(RichText::new(at).size(type_scale::small()).color(pal.text_muted));
            }
        });
        ui.add_space(14.0);

        ui.label(
            RichText::new(background_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut awake = read_bool("keepAwakeWhileAgentsWork", true);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &awake_label, &mut awake) {
                writes.push(("keepAwakeWhileAgentsWork", awake));
            }
        });
        if self.busy("settings") {
            ui.add_space(6.0);
            ui.spinner();
        }
        for (key, value) in writes {
            self.set_server_setting(ctx, key, serde_json::json!(value));
        }
    }

    fn ui_settings_labs(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_labs"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Features still in beta on this server.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(10.0);
        if let Some(error) = &self.settings_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read the server settings: {error}"),
            );
            ui.add_space(8.0);
        }
        let mut guest_links = self
            .server_settings
            .as_ref()
            .and_then(|settings| settings.get("guestSharingEnabled"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let before = guest_links;
        ui.add_enabled_ui(!self.busy("settings") && self.server_settings.is_some(), |ui| {
            ui.checkbox(&mut guest_links, RichText::new(self.tr("8d64869059ad6f90")).size(type_scale::body()));
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("Share a thread with a guest who watches it live in a browser and sends messages you approve.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.label(
            RichText::new("T3 sends guests through T3 Connect. This build serves the guest page from this host directly.")
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        if guest_links != before {
            self.set_server_setting(ctx, "guestSharingEnabled", serde_json::json!(guest_links));
        }
        if self.busy("settings") {
            ui.add_space(6.0);
            ui.spinner();
        }
    }

/// A byte count the way the cleanup rows show it: whole units, one decimal.
fn cleanup_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

    /// T3's `Switch`: a rounded track with a round thumb, the accent fill when
    /// on and the input fill when off. Settings rows use this instead of a
    /// checkbox, which is what T3 draws.
    fn settings_switch(ui: &mut egui::Ui, on: &mut bool) -> bool {
        let pal = t3_theme::palette();
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(30.0, 18.0), egui::Sense::click());
        let radius = rect.height() / 2.0;
        let track = if *on { pal.accent } else { pal.chip };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(radius as u8), track);
        let knob_x = if *on {
            rect.right() - radius
        } else {
            rect.left() + radius
        };
        ui.painter()
            .circle_filled(egui::pos2(knob_x, rect.center().y), radius - 2.0, pal.card);
        if response.clicked() {
            *on = !*on;
            return true;
        }
        false
    }

    /// One settings row: the label on the left, T3's switch on the right.
    /// T3's `.settings-slider` control: an output box carrying the value and
    /// its unit, then a range whose track is six pixels and fully rounded,
    /// filled with the primary colour up to the thumb and muted at 22% after
    /// it, under a sixteen-pixel thumb ringed in the primary colour. egui's
    /// own Slider draws a bare handle with no rail, which reads as a broken
    /// control rather than a style.
    fn t3_slider(
        ui: &mut egui::Ui,
        value: &mut f32,
        range: std::ops::RangeInclusive<f32>,
        step: f32,
        unit: &str,
        decimals: usize,
    ) -> bool {
        let pal = t3_theme::palette();
        let mut changed = false;
        ui.horizontal(|ui| {
            let text = format!("{:.*}{}", decimals, *value, unit);
            let galley = ui.painter().layout_no_wrap(
                text,
                egui::FontId::monospace(11.0),
                pal.text,
            );
            let box_size = egui::vec2(galley.size().x + 16.0, 22.0);
            let (rect, _) = ui.allocate_exact_size(box_size, egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(6), pal.card);
            ui.painter().galley(
                rect.center() - galley.size() / 2.0,
                galley,
                pal.text,
            );
            ui.add_space(8.0);
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width().clamp(120.0, 220.0), 24.0),
                egui::Sense::click_and_drag(),
            );
            if (response.dragged() || response.clicked())
                && let Some(pos) = response.interact_pointer_pos()
            {
                let fraction = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                let raw = *range.start() + fraction * (range.end() - range.start());
                let snapped =
                    ((raw / step).round() * step).clamp(*range.start(), *range.end());
                if (snapped - *value).abs() > f32::EPSILON {
                    *value = snapped;
                    changed = true;
                }
            }
            let fraction = ((*value - range.start()) / (range.end() - range.start()))
                .clamp(0.0, 1.0);
            let track = egui::Rect::from_center_size(
                rect.center(),
                egui::vec2(rect.width(), 6.0),
            );
            let radius = egui::CornerRadius::same(3);
            ui.painter()
                .rect_filled(track, radius, pal.text_muted.gamma_multiply(0.22));
            let filled = egui::Rect::from_min_max(
                track.min,
                egui::pos2(track.left() + track.width() * fraction, track.bottom()),
            );
            ui.painter().rect_filled(filled, radius, pal.accent);
            ui.painter().rect_stroke(
                track,
                radius,
                egui::Stroke::new(1.0, pal.hairline.gamma_multiply(0.55)),
                egui::StrokeKind::Inside,
            );
            let thumb = egui::pos2(track.left() + track.width() * fraction, track.center().y);
            ui.painter().circle_filled(thumb, 8.0, pal.page);
            ui.painter()
                .circle_stroke(thumb, 8.0, egui::Stroke::new(2.0, pal.accent));
        });
        changed
    }

    fn settings_switch_row(ui: &mut egui::Ui, label: &str, on: &mut bool) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::vec2((width - 40.0).max(120.0), 22.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(RichText::new(label).size(type_scale::body()));
                },
            );
            changed = Self::settings_switch(ui, on);
        });
        changed
    }

    /// How T3 writes a snooze preset: a duration as a count and a unit, and a
    /// day-and-time preset as the day it lands on plus the time. T3 composes
    /// "In 3 hours" from a plural template its catalog carries and ours does
    /// not, so the count and unit are drawn without the preposition.
    fn snooze_preset_label(&self, preset: &serde_json::Value) -> String {
        let kind = preset
            .get("kind")
            .and_then(|value| value.as_str())
            .unwrap_or("after");
        if kind == "at" {
            let day = preset.get("day").and_then(|value| value.as_str()).unwrap_or("");
            let time = preset.get("time").and_then(|value| value.as_str()).unwrap_or("");
            let hour = time.get(0..2).and_then(|part| part.parse::<u32>().ok());
            let today = self.local_weekday();
            let day_label = match day {
                "today" => match hour {
                    Some(hour) if hour < 12 => self.tr("8cd74f9ea1fb9909"),
                    Some(hour) if hour < 17 => self.tr("07bd953b903252a7"),
                    _ => self.tr("b5943dd2cffc2eaa"),
                },
                "tomorrow" => self.tr("e1196451c6b504c9"),
                other => {
                    let (weekday_key, next_key, index) = match other {
                        "sunday" => ("6a19ec67db3fa549", "8721fa7a02392088", 0),
                        "monday" => ("469ccff3173ec636", "7baec0e91cb4ca72", 1),
                        "tuesday" => ("f3076e7057c87fa6", "11effed73c753917", 2),
                        "wednesday" => ("b02b6e9e7a51aa97", "d0a666fc240c218c", 3),
                        "thursday" => ("0dada1421f88967c", "385c8e2059f2f19d", 4),
                        "friday" => ("4c20bbeb65e064d1", "74e399545dcd6c39", 5),
                        "saturday" => ("32a5200d4ae4d47d", "32f47785ff4bbcbc", 6),
                        _ => return String::new(),
                    };
                    if today == Some(index) {
                        self.tr(next_key)
                    } else {
                        self.tr(weekday_key)
                    }
                }
            };
            if time.is_empty() {
                return day_label;
            }
            return format!("{day_label} {time}");
        }
        let minutes = preset
            .get("minutes")
            .and_then(|value| value.as_i64())
            .unwrap_or_default();
        // T3's own plural messages, one and other, so the wording carries its
        // preposition and each locale's plural form.
        let (count, id) = if minutes > 0 && minutes % (24 * 60) == 0 {
            (
                minutes / (24 * 60),
                if minutes == 24 * 60 {
                    "1c7d050a23500052_one"
                } else {
                    "1c7d050a23500052"
                },
            )
        } else if minutes > 0 && minutes % 60 == 0 {
            (
                minutes / 60,
                if minutes == 60 {
                    "f228c092eb51cc3b_one"
                } else {
                    "f228c092eb51cc3b"
                },
            )
        } else {
            (
                minutes,
                if minutes == 1 {
                    "7df4770ed2f899a2_one"
                } else {
                    "7df4770ed2f899a2"
                },
            )
        };
        workbench::i18n::t_with(self.locale, id, &[("count", &count.to_string())])
    }

    /// The weekday now, 0 = Sunday. Only decides whether a weekday preset reads
    /// as "Next <day>", so a few hours either side of midnight can name the
    /// neighbouring weekday.
    fn local_weekday(&self) -> Option<u32> {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let days = (secs / 86_400) as i64;
        Some((((days + 4) % 7 + 7) % 7) as u32)
    }

    /// T3's Threads page (`ThreadsSettingsPanel`): what new projects start
    /// with, how a thread behaves when its usage limits run out, when idle
    /// threads settle, and which model writes generated text. Every control
    /// writes through `server.updateSettings` and the page re-reads the record,
    /// so a row that shows a value is a value the server holds.
    /// T3's day unit is a plural message (`day`/`days`). The catalogue keeps
    /// both forms joined by `|`, because this renderer has no plural selector.
    fn day_unit(&self, count: i64) -> String {
        let raw = workbench::i18n::t(self.locale, "10a85bb6ce4c7947");
        let mut parts = raw.split('|');
        let one = parts.next().unwrap_or("day");
        let other = parts.next().unwrap_or(one);
        if count == 1 { one.to_owned() } else { other.to_owned() }
    }

    fn ui_settings_threads(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        let new_projects = workbench::i18n::t(self.locale, "e4ca6af30278cfd4");
        let ghq_label = workbench::i18n::t(self.locale, "0515115a707117e7");
        let limits_heading = workbench::i18n::t(self.locale, "053874d81eaeaa89");
        let snooze_label = workbench::i18n::t(self.locale, "f969738f6417c716");
        let resume_label = workbench::i18n::t(self.locale, "0b9bf3c26e587da8");
        let settle_heading = workbench::i18n::t(self.locale, "c3f360650bc87130");
        let snooze_heading = workbench::i18n::t(self.locale, "8637f52504a3e1d3");
        let settle_label = workbench::i18n::t(self.locale, "b30df6c651944a20");
        let settle_idle_label = workbench::i18n::t(self.locale, "2cbe9321e5d8acd4");
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "3d57efc5e941cd4b"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        if let Some(error) = &self.settings_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read the server settings: {error}"),
            );
            ui.add_space(8.0);
        }
        let settings = self.server_settings.clone().unwrap_or(serde_json::Value::Null);
        let read_bool = |key: &str, default: bool| {
            settings
                .get(key)
                .and_then(|value| value.as_bool())
                .unwrap_or(default)
        };
        let enabled = !self.busy("settings") && self.server_settings.is_some();
        let mut writes: Vec<(&'static str, serde_json::Value)> = Vec::new();

        // New projects.
        ui.label(
            RichText::new(new_projects)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut ghq = read_bool("ghqCloneLayout", false);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &ghq_label, &mut ghq) {
                writes.push(("ghqCloneLayout", serde_json::json!(ghq)));
            }
        });
        ui.add_space(14.0);

        // Usage limits.
        ui.label(
            RichText::new(limits_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut snooze = read_bool("snoozeLimitedThreads", false);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &snooze_label, &mut snooze) {
                writes.push(("snoozeLimitedThreads", serde_json::json!(snooze)));
            }
        });
        let mut resume = read_bool("autoResumeLimitedThreads", false);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &resume_label, &mut resume) {
                writes.push(("autoResumeLimitedThreads", serde_json::json!(resume)));
            }
        });
        ui.add_space(14.0);

        // Snooze: T3's own section, with its description above the presets.
        ui.label(
            RichText::new(&snooze_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "e5ff1b8fe8ba62ee"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(6.0);
        // Snooze presets: the durations the thread menu offers.
        let presets = settings
            .get("snoozePresets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        // T3's SnoozePresetsRow: each row is the preset's own preview line and
        // an icon-sm ghost-muted X whose aria-label names the option, not a
        // text "Remove" button. The row's group label carries the same number.
        let mut remove: Option<usize> = None;
        for (index, preset) in presets.iter().enumerate() {
            let text = self.snooze_preset_label(preset);
            let number = (index + 1).to_string();
            let group_label = self.tr("82d83c6a4bb63a77").replace("{number}", &number);
            let remove_label = self.tr("278d44d3935722d1").replace("{number}", &number);
            ui.push_id(("snooze-option", index), |ui| {
                ui.horizontal(|ui| {
                    let width = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2((width - 34.0).max(120.0), 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(RichText::new(text).size(type_scale::body()))
                                .on_hover_text(&group_label);
                        },
                    );
                    let response = ui
                        .add_enabled(
                            enabled && presets.len() > 1,
                            egui::Button::new(
                                RichText::new("\u{00d7}")
                                    .size(type_scale::lead())
                                    .color(pal.text_muted),
                            )
                            .frame(false)
                            .min_size(egui::vec2(24.0, 24.0)),
                        )
                        .on_hover_text(&remove_label);
                    if response.clicked() {
                        remove = Some(index);
                    }
                });
            });
        }
        ui.add_space(4.0);
        if ui
            .add_enabled(
                enabled && presets.len() < 8,
                egui::Button::new(
                    RichText::new(workbench::i18n::t(self.locale, "61c679fe5bf0e3ee"))
                        .size(type_scale::small()),
                ),
            )
            .clicked()
        {
            // T3 appends the next unused option from its own defaults.
            let used: Vec<i64> = presets
                .iter()
                .filter_map(|preset| preset.get("minutes").and_then(|value| value.as_i64()))
                .collect();
            let minutes = [30i64, 60, 180, 480, 1440, 2880, 10_080]
                .into_iter()
                .find(|candidate| !used.contains(candidate))
                .unwrap_or(1440);
            let mut next = presets.clone();
            next.push(serde_json::json!({ "kind": "after", "minutes": minutes }));
            writes.push(("snoozePresets", serde_json::Value::Array(next)));
        }
        if let Some(index) = remove {
            let mut next = presets.clone();
            next.remove(index);
            writes.push(("snoozePresets", serde_json::Value::Array(next)));
        }
        ui.add_space(14.0);

        // The drafts below are seeded from the server's settings, so they wait
        // for those to arrive: seeding on the first frame froze the fallback
        // and the row kept showing a default the server had overridden.
        // Auto-settle.
        ui.label(
            RichText::new(settle_heading)
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        let mut on_merge = read_bool("sidebarAutoSettleOnMerge", true);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(ui, &settle_label, &mut on_merge) {
                writes.push(("sidebarAutoSettleOnMerge", serde_json::json!(on_merge)));
            }
        });
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "228fbe1ed8abbc08"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        let idle_days = settings
            .get("sidebarAutoSettleAfterDays")
            .and_then(|value| value.as_i64())
            .unwrap_or_default();
        if self.server_settings.is_some() && self.threads_settle_days.is_empty() && idle_days > 0 {
            self.threads_settle_days = idle_days.to_string();
        }
        ui.label(RichText::new(settle_idle_label).size(type_scale::body()));
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "b15891e39aabdcdc"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.horizontal(|ui| {
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.threads_settle_days)
                    .desired_width(60.0)
                    .hint_text("days"),
            );
            let days = self.threads_settle_days.trim().parse::<i64>().unwrap_or(0);
            ui.label(RichText::new(self.day_unit(days)).size(type_scale::small()));
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(
                        RichText::new(workbench::i18n::t(self.locale, "6e7fa052106bdfa7"))
                            .size(type_scale::small()),
                    ),
                )
                .clicked()
            {
                if let Ok(days) = self.threads_settle_days.trim().parse::<i64>() {
                    if (1..=365).contains(&days) {
                        writes.push(("sidebarAutoSettleAfterDays", serde_json::json!(days)));
                    }
                }
            }
        });
        ui.add_space(14.0);

        // Text generation: the model that writes thread titles and other text,
        // and the instructions it follows.
        let selection = settings
            .get("textGenerationModelSelection")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if self.server_settings.is_some() && self.threads_textgen_instance.is_empty() {
            if let Some(instance) = selection.get("instanceId").and_then(|value| value.as_str()) {
                self.threads_textgen_instance = instance.to_owned();
            }
        }
        if self.server_settings.is_some() && self.threads_textgen_model.is_empty() {
            if let Some(model) = selection.get("model").and_then(|value| value.as_str()) {
                self.threads_textgen_model = model.to_owned();
            }
        }
        if self.server_settings.is_some() && self.threads_title_instructions.is_empty() {
            if let Some(text) = settings
                .get("threadTitleInstructions")
                .and_then(|value| value.as_str())
            {
                self.threads_title_instructions = text.to_owned();
            }
        }
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "2817cd8f9d90912d"))
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.threads_textgen_instance)
                    .desired_width(110.0)
                    .hint_text(workbench::i18n::t(self.locale, "f6ee86dff72ea9ff")),
            );
            ui.add_enabled(
                enabled,
                egui::TextEdit::singleline(&mut self.threads_textgen_model)
                    .desired_width(150.0)
                    .hint_text(workbench::i18n::t(self.locale, "8257030da7a4ad4e")),
            );
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(
                        RichText::new(workbench::i18n::t(self.locale, "6e7fa052106bdfa7"))
                            .size(type_scale::small()),
                    ),
                )
                .clicked()
            {
                let instance = self.threads_textgen_instance.trim().to_owned();
                let model = self.threads_textgen_model.trim().to_owned();
                if !instance.is_empty() && !model.is_empty() {
                    let mut next = selection.clone();
                    if !next.is_object() {
                        next = serde_json::json!({});
                    }
                    if let Some(map) = next.as_object_mut() {
                        map.insert("instanceId".into(), serde_json::json!(instance));
                        map.insert("model".into(), serde_json::json!(model));
                    }
                    writes.push(("textGenerationModelSelection", next));
                }
            }
        });
        ui.add_enabled_ui(enabled, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut self.threads_title_instructions)
                    .desired_rows(3)
                    .desired_width(360.0)
                    .hint_text(workbench::i18n::t(self.locale, "4a1a459e284d0d3e")),
            );
        });
        if ui
            .add_enabled(
                enabled,
                egui::Button::new(
                    RichText::new(workbench::i18n::t(self.locale, "6e7fa052106bdfa7"))
                        .size(type_scale::small()),
                ),
            )
            .clicked()
        {
            writes.push((
                "threadTitleInstructions",
                serde_json::json!(self.threads_title_instructions.clone()),
            ));
        }
        if self.busy("settings") {
            ui.add_space(6.0);
            ui.spinner();
        }
        for (key, value) in writes {
            self.set_server_setting(ctx, key, value);
        }
    }

    /// Settings > MCP: the tool servers the agents on this host are already
    /// configured with, and the skill catalogue the composer's `$` menu reads.
    ///
    /// T3 keeps both behind settings pages; this build reads the servers out of
    /// the agents' own config files (`agent_mcp::list_servers`, served at
    /// `GET /api/v1/mcp/servers`) and toggles skills through the server's own
    /// `disabledSkills` setting, which `/api/v1/skills` already honours - so a
    /// skill turned off here is not offered in the composer and not sent to the
    /// agent. Nothing on this page invents a server: a row is a file that
    /// exists, and the file is named on the row.
    fn ui_settings_mcp(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        if !self.mcp_fetched && !self.busy("mcp") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("mcp");
                self.spawn(
                    ctx,
                    Command::McpServers {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        if !self.skills_fetched && !self.busy("skills") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("skills");
                self.spawn(
                    ctx,
                    Command::Skills {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_mcp"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Tool servers and skills the agents on this host can use.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(12.0);

        ui.label(
            RichText::new(self.tr("66029954dc3532cb"))
                .size(type_scale::body())
                .color(pal.text),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new(
                "Servers this environment gives every agent. T3 keeps them in its \
                 settings, and this build stores them in the same record.",
            )
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(6.0);
        if ui
            .add_enabled(
                self.mcp_fetched && !self.busy("mcp"),
                egui::Button::new("Add server"),
            )
            .clicked()
        {
            self.mcp_form = Some(McpForm::new());
            self.mcp_removing = None;
        }
        ui.add_space(6.0);
        if self.mcp_configured.is_empty() {
            ui.label(
                RichText::new(if self.mcp_fetched {
                    "No servers are configured for this environment."
                } else {
                    "Reading this environment's servers..."
                })
                .size(type_scale::small())
                .color(pal.text_muted),
            );
        } else {
            for server in self.mcp_configured.clone() {
                let name = server
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("server")
                    .to_string();
                let summary = server
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let kind = server
                    .get("transport")
                    .and_then(|transport| transport.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("stdio");
                let enabled = server.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&name).size(type_scale::body()).color(pal.text));
                    ui.label(
                        RichText::new(kind)
                            .size(type_scale::label())
                            .color(pal.text_muted),
                    );
                    if !enabled {
                        ui.label(
                            RichText::new("off")
                                .size(type_scale::label())
                                .color(pal.text_muted),
                        );
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if self.mcp_removing.as_deref() == Some(name.as_str()) {
                                if ui
                                    .add_enabled(!self.busy("mcp"), egui::Button::new("Remove"))
                                    .clicked()
                                {
                                    self.save_mcp_server(ctx, &name, None);
                                    self.mcp_removing = None;
                                }
                                if ui.button("Cancel").clicked() {
                                    self.mcp_removing = None;
                                }
                                ui.label(
                                    RichText::new(format!("Remove {name}?"))
                                        .size(type_scale::small())
                                        .color(pal.text_muted),
                                );
                            } else {
                                if ui
                                    .add_enabled(!self.busy("mcp"), egui::Button::new("Remove"))
                                    .clicked()
                                {
                                    self.mcp_removing = Some(name.clone());
                                }
                                if ui
                                    .add_enabled(!self.busy("mcp"), egui::Button::new("Edit"))
                                    .clicked()
                                {
                                    self.mcp_form = Some(McpForm::editing(&server));
                                    self.mcp_removing = None;
                                }
                            }
                        },
                    );
                });
                if !summary.is_empty() {
                    ui.label(
                        RichText::new(summary)
                            .size(type_scale::label())
                            .color(pal.text_muted),
                    );
                }
                ui.add_space(6.0);
            }
        }

        ui.add_space(12.0);
        ui.label(
            RichText::new("From the agents' own config files")
                .size(type_scale::body())
                .color(pal.text),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new("Read from each agent's own configuration files. This build does not write them; a server added above belongs to this environment instead.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(6.0);
        if self.mcp_servers.is_empty() {
            ui.label(
                RichText::new(if self.mcp_fetched {
                    "No MCP servers are configured for the agents on this host."
                } else {
                    "Reading the agents' configuration..."
                })
                .size(type_scale::small())
                .color(pal.text_muted),
            );
        } else {
            for server in self.mcp_servers.clone() {
                let name = server
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("server");
                let transport = server
                    .get("transport")
                    .and_then(|value| value.get("type"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("stdio");
                let mut sources: Vec<String> = Vec::new();
                if let Some(list) = server.get("sources").and_then(|value| value.as_array()) {
                    for source in list {
                        let file = source
                            .get("file")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        let agent = source
                            .get("agent")
                            .and_then(|value| value.as_str())
                            .unwrap_or("agent");
                        sources.push(format!("{agent} · {file}"));
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(name).size(type_scale::body()).color(pal.text));
                    ui.label(
                        RichText::new(transport)
                            .size(type_scale::label())
                            .color(pal.text_muted),
                    );
                });
                if !sources.is_empty() {
                    ui.label(
                        RichText::new(sources.join(", "))
                            .size(type_scale::label())
                            .color(pal.text_muted),
                    );
                }
                ui.add_space(6.0);
            }
        }

        ui.add_space(12.0);
        ui.label(
            RichText::new(self.tr("3625049ca3119da9"))
                .size(type_scale::body())
                .color(pal.text),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new("What the composer's $ menu offers. A skill turned off here is not offered and is not sent to the agent.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(6.0);
        if self.skills.is_empty() {
            ui.label(
                RichText::new(if self.skills_fetched {
                    "No skills are installed for the agents on this host."
                } else {
                    "Reading the skill catalogue..."
                })
                .size(type_scale::small())
                .color(pal.text_muted),
            );
        } else {
            for skill in self.skills.clone() {
                let mut on = skill.enabled;
                let before = on;
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!self.busy("settings") && self.server_settings.is_some(), |ui| {
                        ui.checkbox(&mut on, RichText::new(&skill.name).size(type_scale::body()));
                    });
                    if !skill.providers.is_empty() {
                        ui.label(
                            RichText::new(skill.providers.join(", "))
                                .size(type_scale::label())
                                .color(pal.text_muted),
                        );
                    }
                });
                if !skill.description.is_empty() {
                    ui.label(
                        RichText::new(skill.description.as_str())
                            .size(type_scale::small())
                            .color(pal.text_muted),
                    );
                }
                ui.add_space(6.0);
                if on != before {
                    let mut disabled: Vec<String> = self
                        .server_settings
                        .as_ref()
                        .and_then(|settings| settings.get("disabledSkills"))
                        .and_then(|value| value.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|value| value.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    if on {
                        disabled.retain(|name| name != &skill.name);
                    } else if !disabled.contains(&skill.name) {
                        disabled.push(skill.name.clone());
                    }
                    self.set_server_setting(ctx, "disabledSkills", serde_json::json!(disabled));
                    // The catalogue's own `enabled` flags come from the server, so
                    // read it again after the write instead of trusting the click.
                    self.skills_fetched = false;
                }
            }
        }
        if self.busy("settings") || self.busy("mcp") || self.busy("skills") {
            ui.add_space(6.0);
            ui.spinner();
        }
        self.ui_mcp_form(ctx);
    }

    /// `POST /api/v1/mcp/servers` for one server: `Some(config)` sets it,
    /// `None` removes it. The list the page draws comes from the answer, not
    /// from the click.
    fn save_mcp_server(&mut self, ctx: &egui::Context, name: &str, config: Option<Value>) {
        if self.busy("mcp") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("mcp");
        self.spawn(
            ctx,
            Command::McpServerSave {
                origin,
                token: self.token.clone(),
                name: name.to_string(),
                config,
            },
        );
    }

    /// T3's `McpServerDialog`, on the page's own Foreground layer.
    fn ui_mcp_form(&mut self, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        let Some(mut form) = self.mcp_form.clone() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let mut remove_row = None;
        let editing = form.editing.is_some();
        egui::Window::new(if editing {
            "Edit MCP server"
        } else {
            "Add MCP server"
        })
        .id(egui::Id::new("mcp_server_form"))
        .collapsible(false)
        .resizable(false)
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .default_width(520.0)
        .frame(egui::Frame::window(&ctx.style()).fill(pal.card))
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(
                RichText::new(self.tr("4614a422f1430cd7"))
                    .font(t3_theme::medium(13.0))
                    .color(pal.text),
            );
            ui.label(
                RichText::new(
                    "Lowercase letters, digits, - and _; it starts with a letter.",
                )
                .size(type_scale::caption())
                .color(pal.text_muted),
            );
            ui.add(
                egui::TextEdit::singleline(&mut form.name)
                    .hint_text("files")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Transport")
                    .font(t3_theme::medium(13.0))
                    .color(pal.text),
            );
            ui.horizontal(|ui| {
                ui.selectable_value(&mut form.kind, "stdio".to_string(), "stdio");
                ui.selectable_value(&mut form.kind, "http".to_string(), "http");
            });
            ui.add_space(8.0);
            if form.kind == "http" {
                ui.label(
                    RichText::new(self.tr("6e7f53f8debf9323"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut form.url)
                        .hint_text("https://mcp.example.com/mcp")
                        .desired_width(f32::INFINITY),
                );
            } else {
                ui.label(
                    RichText::new(self.tr("812f4df4864ba0f4"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut form.command)
                        .hint_text("npx")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(self.tr("f01602eaa3509e7f"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.label(
                    RichText::new("One per line, so an argument can hold a space.")
                        .size(type_scale::caption())
                        .color(pal.text_muted),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut form.args)
                        .hint_text("-y\n@modelcontextprotocol/server-filesystem\n/tmp")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
            }
            ui.add_space(8.0);
            let label = if form.kind == "http" { "Headers" } else { "Environment" };
            ui.label(
                RichText::new(label)
                    .font(t3_theme::medium(13.0))
                    .color(pal.text),
            );
            ui.label(
                RichText::new(if form.kind == "http" {
                    "Sent with every request. A sensitive value is stored in this environment's settings."
                } else {
                    "Passed to the command. A sensitive value is stored in this environment's settings."
                })
                .size(type_scale::caption())
                .color(pal.text_muted),
            );
            egui::ScrollArea::vertical()
                .id_salt("mcp_server_variables")
                .max_height(140.0)
                .show(ui, |ui| {
                    for (index, variable) in form.variables.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            let value_width = (ui.available_width() - 200.0).clamp(100.0, 300.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut variable.name)
                                    .hint_text(if form.kind == "http" { "X-Api-Key" } else { "API_KEY" })
                                    .desired_width(140.0),
                            );
                            // A value the environment keeps comes back empty: say it
                            // is stored rather than showing a blank field, and mask it
                            // (T3's `keepsSavedValue` and its `type="password"` field).
                            let saved = variable.keeps_saved_value();
                            let mut field = egui::TextEdit::singleline(&mut variable.value)
                                .hint_text(if saved {
                                    "Saved. Type to replace it."
                                } else {
                                    "value"
                                })
                                .desired_width(value_width);
                            if variable.sensitive || saved {
                                field = field.password(true);
                            }
                            ui.add(field);
                            ui.add_enabled_ui(!saved, |ui| {
                                ui.checkbox(&mut variable.sensitive, "secret");
                            });
                            if ui.small_button("x").clicked() {
                                remove_row = Some(index);
                            }
                        });
                    }
                });
            if let Some(index) = remove_row {
                form.variables.remove(index);
            }
            if ui.button(if form.kind == "http" { "Add header" } else { "Add variable" }).clicked() {
                form.variables.push(McpVarDraft {
                    name: String::new(),
                    value: String::new(),
                    // T3's `newVariableDraft`: a new value is treated as a secret.
                    sensitive: true,
                    saved_as: None,
                });
            }
            if let Some(error) = &form.error {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(error)
                        .size(type_scale::small())
                        .color(egui::Color32::from_rgb(220, 38, 38)),
                );
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.busy("mcp"),
                        egui::Button::new(if editing { "Save changes" } else { "Add server" }),
                    )
                    .clicked()
                {
                    // The name is checked here, with the server's own rule, so a
                    // nameless server never leaves the dialog: upstream refuses
                    // it in the form, and a raw 400 at the bottom of the dialog
                    // says less than the field's own rule does.
                    match workbench::mcp_config::name_problem(form.name.trim())
                        .or_else(|| workbench::mcp_config::variable_problem(&form.variables, &form.kind))
                    {
                        Some(problem) => form.error = Some(problem),
                        None => save = true,
                    }
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if cancel || !open {
            self.mcp_form = None;
            self.mcp_pending_remove = None;
            return;
        }
        if save {
            let name = form.name.trim().to_string();
            // A rename travels with the config (`storedAs`), which moves the old
            // row's secrets and drops the old row in the same write.
            self.mcp_pending_remove = None;
            self.mcp_form = Some(form.clone());
            // The body itself, under an opt-in: a 400 from the server is only
            // readable next to what the client actually sent.
            if std::env::var_os("GRAVEL_MCP_PROBE").is_some() {
                eprintln!("mcp probe: name={name:?} body={}", form.config());
            }
            self.save_mcp_server(ctx, &name, Some(form.config()));
        } else {
            self.mcp_form = Some(form);
        }
    }

    fn ui_settings_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.connect_link.is_none() && self.connect_error.is_none() && !self.busy("connect") {
            self.fetch_connect(ctx, false);
        }
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "connect"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "What this environment shows T3 Connect, and what T3 Connect can see of it.",
            )
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy("connect"),
                    egui::Button::new(RichText::new(self.tr("893bb44a7b9c9094")).size(type_scale::meta())),
                )
                .clicked()
            {
                self.fetch_connect(ctx, false);
            }
            if ui
                .add_enabled(
                    !self.busy("connect"),
                    egui::Button::new(RichText::new("Check reachability").size(type_scale::meta())),
                )
                .clicked()
            {
                self.fetch_connect(ctx, true);
            }
        });
        ui.add_space(10.0);
        if let Some(error) = &self.connect_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read Connect: {error}"),
            );
            ui.add_space(8.0);
        }

        let link = self.connect_link.clone().unwrap_or(serde_json::Value::Null);
        let linked = link.get("linked").and_then(|v| v.as_bool()).unwrap_or(false);
        let linkable = link
            .get("linkableHere")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let relay = link
            .get("relayUrl")
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        ui.label(RichText::new("Link state").strong());
        ui.add_space(4.0);
        if linked {
            let who = link
                .get("cloudUserId")
                .and_then(|v| v.as_str())
                .unwrap_or("this account");
            ui.label(RichText::new(format!("Linked as {who}.")).size(type_scale::meta()).color(pal.text));
        } else if linkable {
            ui.label(
                RichText::new("Not linked. This host can link, and linking is not done here yet.")
                    .size(type_scale::meta())
                    .color(pal.text),
            );
        } else {
            ui.label(
                RichText::new("Not linked. Linking is not available on this host: there is no hosted account to link to, so this page does not offer a Link button.")
                    .size(type_scale::meta())
                    .color(pal.text),
            );
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(match &relay {
                Some(url) => format!("Relay: {url}"),
                None => "Relay: none configured on this host.".to_string(),
            })
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(12.0);

        ui.label(RichText::new("Reachability").strong());
        ui.add_space(4.0);
        match &self.connect_reachability {
            Some(reach) => {
                let status = reach
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let checked = reach.get("checkedAt").and_then(|v| v.as_str()).unwrap_or("");
                let mut head = format!("{status}");
                if !checked.is_empty() {
                    head.push_str(&format!(" · checked {checked}"));
                }
                ui.label(RichText::new(head).size(type_scale::meta()).color(pal.text));
                for (key, label) in [
                    ("cause", "Cause"),
                    ("reason", "Reason"),
                    ("hint", "Hint"),
                    ("fix", "Fix"),
                ] {
                    if let Some(value) = reach.get(key).and_then(|v| v.as_str()) {
                        ui.label(
                            RichText::new(format!("{label}: {value}"))
                                .size(type_scale::label())
                                .color(pal.text_muted),
                        );
                    }
                }
            }
            None => {
                ui.label(
                    RichText::new("Not checked yet. Check reachability asks this host whether T3 Connect can reach it.")
                        .size(type_scale::small())
                        .color(pal.text_muted),
                );
            }
        }
        ui.add_space(12.0);

        ui.label(RichText::new(self.tr("aba29d437ae25c42")).strong());
        ui.add_space(4.0);
        let mut publish = link
            .get("publishAgentActivity")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut hold = link
            .get("holdWebhooksWhileOffline")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let (was_publish, was_hold) = (publish, hold);
        ui.add_enabled_ui(!self.busy("connect") && self.connect_link.is_some(), |ui| {
            ui.checkbox(
                &mut publish,
                RichText::new(self.tr("33a5b339776a29de")).size(type_scale::meta()),
            );
            ui.checkbox(
                &mut hold,
                RichText::new(self.tr("8ff171e5aaff7018")).size(type_scale::meta()),
            );
        });
        if (publish, hold) != (was_publish, was_hold) {
            self.set_connect_prefs(ctx, publish, hold);
        }
        ui.add_space(12.0);

        ui.label(RichText::new("Live updates").strong());
        ui.add_space(4.0);
        let origin = self
            .origin
            .as_ref()
            .map(|url| url.as_str().trim_end_matches('/').to_string())
            .unwrap_or_else(|| "no server".to_string());
        if self.connected {
            ui.label(
                RichText::new(format!("Connected to {origin}."))
                    .size(type_scale::meta())
                    .color(pal.text),
            );
        } else {
            ui.label(
                RichText::new(format!("Not connected to {origin}."))
                    .size(type_scale::meta())
                    .color(pal.text),
            );
        }
        let last = self
            .last_snapshot_at
            .map(|at| at.elapsed().as_secs())
            .map(|secs| format!("last thread update {secs}s ago"))
            .unwrap_or_else(|| "no thread update yet".to_string());
        ui.label(RichText::new(last).size(type_scale::label()).color(pal.text_muted));
        // The truth about how the transcript arrives, which changed when the
        // client started subscribing to the thread's SSE route. Polling is no
        // longer the transport: it is the watchdog after 12s of silence and the
        // fallback while a stream is being retried, so the page says which of
        // the two the open thread is actually on.
        let stream = match (self.selected_thread, self.streamed_thread) {
            (None, _) => "No thread is open, so no thread stream is held.".to_string(),
            (Some(thread_id), Some(streamed)) if streamed == thread_id => {
                "Live event stream attached to the open thread, as T3 holds one; the snapshot poll is the watchdog after 12s of silence."
                    .to_string()
            }
            _ => {
                let retry = self
                    .stream_retry_at
                    .map(|at| at.saturating_duration_since(Instant::now()).as_secs());
                match retry {
                    Some(secs) if secs > 0 => format!(
                        "Live event stream reconnecting in {secs}s; the snapshot poll covers the gap."
                    ),
                    _ => "Live event stream attaching; the snapshot poll covers the gap."
                        .to_string(),
                }
            }
        };
        ui.label(RichText::new(stream).size(type_scale::label()).color(pal.text_muted));
    }

    fn ui_settings_access(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_sharing_access"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Devices signed in to this server, and the pairing links that let another device sign in.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy("access"),
                    egui::Button::new(RichText::new(self.tr("893bb44a7b9c9094")).size(type_scale::meta())),
                )
                .clicked()
            {
                self.fetch_access(ctx);
            }
        });
        ui.add_space(10.0);
        if let Some(error) = &self.access_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not load access: {error}"),
            );
            ui.add_space(8.0);
        }

        ui.label(RichText::new(self.tr("dd52aea15db9ef48")).strong());
        ui.add_space(4.0);
        if self.devices.is_empty() {
            ui.label(
                RichText::new("No devices are signed in.")
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
        }
        let devices = self.devices.clone();
        for device in devices {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&device.label).size(type_scale::body()).color(pal.text));
                ui.label(
                    RichText::new(format!(
                        "{} · last seen {}",
                        access_label(&device.access),
                        format_timestamp(device.last_seen_at)
                    ))
                    .size(type_scale::label())
                    .color(pal.text_muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.busy("revoke_device"),
                            egui::Button::new(RichText::new(self.tr("224e9839195b63b2")).size(type_scale::small())),
                        )
                        .clicked()
                    {
                        self.access_action(
                            ctx,
                            AccessActionKind::RevokeDevice,
                            device.id,
                            &device.label,
                            &device.access,
                        );
                    }
                });
            });
            ui.add_space(6.0);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        ui.label(RichText::new("Pairing links").strong());
        ui.add_space(4.0);
        if self.pairings.is_empty() {
            ui.label(
                RichText::new("No pairing links are open.")
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
        }
        let pairings = self.pairings.clone();
        for pairing in pairings {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&pairing.label).size(type_scale::body()).color(pal.text));
                ui.label(
                    RichText::new(format!(
                        "{} · expires {}",
                        access_label(&pairing.access),
                        format_timestamp(pairing.expires_at)
                    ))
                    .size(type_scale::label())
                    .color(pal.text_muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.busy("revoke_pairing"),
                            egui::Button::new(RichText::new(self.tr("224e9839195b63b2")).size(type_scale::small())),
                        )
                        .clicked()
                    {
                        self.access_action(
                            ctx,
                            AccessActionKind::RevokePairing,
                            pairing.id,
                            &pairing.label,
                            &pairing.access,
                        );
                    }
                });
            });
            ui.add_space(6.0);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        ui.label(RichText::new("Create a pairing link").strong());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.tr("b4f559305d53abfa")).size(type_scale::meta()).color(pal.text));
            ui.add(
                egui::TextEdit::singleline(&mut self.pairing_label)
                    .desired_width(180.0)
                    .hint_text("Device name"),
            );
            ui.add_space(8.0);
            t3_select(ui, "pairing_access", access_label(&self.pairing_access), None, |ui| {
                    for value in ["operator", "read-only"] {
                        ui.selectable_value(
                            &mut self.pairing_access,
                            value.to_string(),
                            access_label(value),
                        );
                    }
                });
            ui.add_space(8.0);
            let label = self.pairing_label.trim().to_string();
            let access = self.pairing_access.clone();
            if ui
                .add_enabled(
                    !label.is_empty() && !self.busy("issue_pairing"),
                    egui::Button::new(RichText::new(self.tr("ec5e89ce54bc1048")).size(type_scale::meta())),
                )
                .clicked()
            {
                self.access_action(ctx, AccessActionKind::IssuePairing, 0, &label, &access);
            }
        });
        if let Some(code) = &self.pairing_code {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Pairing code: {code}"))
                    .size(type_scale::small())
                    .color(pal.text),
            );
        }
    }

    /// T3's Appearance page. Only what this build can honour is drawn: the
    /// theme is light, stated rather than offered as a picker that would do
    /// nothing, and the chat width changes the transcript lane for real.
    fn ui_settings_appearance(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_appearance"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        // T3's own sections on this page: "Colors & themes" first, then
        // "Interface". The theme family and the light/dark choice live in the
        // first; every control that changes layout or ink lives in the second.
        ui.label(
            RichText::new(self.tr("a995ac8a302b6845"))
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(6.0);
        ui.label(RichText::new("Theme family").strong());
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            for (index, label) in t3_theme::THEME_FAMILY_LABELS.iter().enumerate() {
                let name = t3_theme::THEME_FAMILIES[index];
                let selected = self.desk.theme_family == name;
                if ui.selectable_label(selected, *label).clicked() {
                    self.desk.theme_family = name.to_owned();
                    t3_theme::set_theme_family(name);
                    t3_theme::apply(ui.ctx(), &t3_theme::palette());
                    self.desk.save();
                }
            }
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("T3's five built-in families, each with its light and dark variant.")
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("660d62a2c17be79f")).strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (label, mode) in [("Light", "light"), ("Dark", "dark"), ("System", "system")] {
                let selected = self.desk.theme_mode == mode;
                let response = ui.selectable_label(selected, label);
                if response.clicked() {
                    if std::env::var("WB_THEME_DEBUG").as_deref() == Ok("1") {
                        eprintln!("theme: clicked {} at {:?}", mode, response.rect);
                    }
                    self.desk.theme_mode = mode.to_owned();
                    // Re-read the desktop's preference straight away rather
                    // than showing the previous answer for a frame or two.
                    self.system_checked = None;
                    if mode != "system" {
                        t3_theme::set_dark_mode(mode == "dark");
                        t3_theme::apply(ui.ctx(), &t3_theme::palette());
                    }
                    self.desk.save();
                }
            }
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("System follows the desktop's own light or dark setting.")
                .size(type_scale::body())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.add_space(14.0);
        ui.label(
            RichText::new(self.tr("ae718f151c87307e"))
                .font(t3_theme::medium(12.0))
                .color(pal.text),
        );
        ui.add_space(6.0);
        // T3's first Appearance row: contrast, 0..100, neutral at 50. It moves
        // the palette itself, so borders and muted ink change everywhere.
        ui.label(RichText::new(self.tr("8f3d078ad0b3d58a")).strong());
        ui.add_space(6.0);
        let mut contrast = self.desk.contrast;
        if Self::t3_slider(ui, &mut contrast, 0.0..=100.0, 5.0, "%", 0) {
            self.desk.contrast = contrast;
            t3_theme::set_contrast(contrast / 100.0);
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("409e93ab18470e6c"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new("Type size").strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (label, percent) in [("Small", 90u32), ("Default", 100u32), ("Large", 110u32)] {
                let selected = self.desk.type_scale_percent == percent;
                if ui.selectable_label(selected, label).clicked() {
                    self.desk.type_scale_percent = percent;
                    t3_theme::set_type_scale_percent(percent);
                    self.desk.save();
                }
            }
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("Scales every label, heading and line of text in the app together.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("0652b727552bc684")).strong());
        ui.add_space(6.0);
        let mut glass = self.desk.glass_opacity;
        if Self::t3_slider(ui, &mut glass, 40.0..=100.0, 5.0, "%", 0) {
            self.desk.glass_opacity = glass;
            t3_theme::set_glass_opacity(glass);
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("1ec7e7bb272d81c4"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // T3's row pairs the slider with a "N ms" readout and a live preview;
        // the preview here is the readout, and the effect is egui's own
        // animation time, so menus and panels open at the speed it sets.
        ui.label(RichText::new(self.tr("a7bf434e6b31c8fd")).strong());
        ui.add_space(6.0);
        let mut ms = self.desk.panel_animation_ms as f32;
        if Self::t3_slider(ui, &mut ms, 0.0..=400.0, 25.0, " ms", 0) {
            self.desk.panel_animation_ms = ms.round() as u32;
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("d63c0bde4186681f"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("32c32aa9d218981f")).strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (value, label) in [("comfortable", "Comfortable"), ("wide", "Wide")] {
                if ui
                    .selectable_label(self.desk.chat_width == value, label)
                    .clicked()
                    && self.desk.chat_width != value
                {
                    self.desk.chat_width = value.to_string();
                    self.desk.save();
                }
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Comfortable reads in T3's 733 px lane. Wide lets the transcript use the \
                 panel, up to 980 px.",
            )
            .size(type_scale::body())
            .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // Upstream Appearance > `sidebar-row-layout`.
        ui.label(RichText::new("Sidebar row layout").strong());
        ui.add_space(6.0);
        let compact = self.desk.sidebar_row_layout == "compact";
        ui.horizontal(|ui| {
            if ui
                .selectable_label(!compact, RichText::new(self.tr("fa19d6dfe885a810")).size(type_scale::meta()))
                .clicked()
                && compact
            {
                self.desk.sidebar_row_layout = "comfortable".to_string();
                self.desk.save();
            }
            if ui
                .selectable_label(compact, RichText::new(self.tr("5f99025eb98f010d")).size(type_scale::meta()))
                .clicked()
                && !compact
            {
                self.desk.sidebar_row_layout = "compact".to_string();
                self.desk.save();
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new("Comfortable shows the environment line under each thread. Compact keeps the title alone.")
                .size(type_scale::body())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // Upstream Appearance > `effort-display`.
        ui.label(RichText::new(self.tr("ed11c79aa6b8865d")).strong());
        ui.add_space(6.0);
        let bars = self.desk.effort_display == "bars";
        ui.horizontal(|ui| {
            if ui
                .selectable_label(!bars, RichText::new(self.tr("b4f559305d53abfa")).size(type_scale::meta()))
                .clicked()
                && bars
            {
                self.desk.effort_display = "label".to_string();
                self.desk.save();
            }
            if ui
                .selectable_label(bars, RichText::new(self.tr("355a2fee28a2a337")).size(type_scale::meta()))
                .clicked()
                && !bars
            {
                self.desk.effort_display = "bars".to_string();
                self.desk.save();
            }
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new("The reasoning effort a thread runs at, written on the model chip as its name or as bars.")
                .size(type_scale::body())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // Upstream Appearance > `thread-details-items`.
        ui.label(RichText::new(self.tr("18c4c0ec6803e392")).strong());
        ui.add_space(6.0);
        let mut strip = self.desk.persist_composer_context_strip;
        if ui
            .checkbox(
                &mut strip,
                RichText::new(self.tr("b5b841f1f227da08")).size(type_scale::meta()),
            )
            .changed()
        {
            self.desk.persist_composer_context_strip = strip;
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("505798f02721ab9f"))
                .size(type_scale::label())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("3ed9c97f8d57c3ee")).strong());
        ui.add_space(6.0);
        for (item, label) in [
            ("project", "Project"),
            ("provider", "Provider and model"),
            ("access", "Read-only or writable"),
        ] {
            let enabled = self
                .desk
                .thread_details
                .split(',')
                .any(|part| part.trim() == item);
            let mut next = enabled;
            if ui.checkbox(&mut next, RichText::new(label).size(type_scale::meta())).changed() {
                let mut items: Vec<String> = self
                    .desk
                    .thread_details
                    .split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty() && part != item)
                    .collect();
                if next {
                    items.push(item.to_string());
                }
                self.desk.thread_details = items.join(",");
                self.desk.save();
            }
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new("The facts written under a thread's title.")
                .size(type_scale::body())
                .color(pal.text_muted),
        );
    }

    /// T3's Diffs page. Its "Hide whitespace changes" row is real: the setting
    /// travels with every diff request as the cookie the route reads, so
    /// turning it off changes what the panel shows. The other three rows are
    /// named gaps in the checklist, not drawn here: this build draws one
    /// stacked layout, one colour scheme, and no per-file list to collapse.
    fn ui_settings_diffs(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        if self.server_settings.is_none() && self.settings_error.is_none() && !self.busy("settings")
        {
            self.fetch_server_settings(ctx);
        }
        let settings = self.server_settings.clone().unwrap_or(serde_json::Value::Null);
        let enabled = !self.busy("settings") && self.server_settings.is_some();
        let mut writes: Vec<(&'static str, serde_json::Value)> = Vec::new();
        ui.label(
            RichText::new(self.tr("f3a2a928169c154f"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        if let Some(error) = &self.settings_error {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not read the server settings: {error}"),
            );
            ui.add_space(8.0);
        }
        let mut ignore_whitespace = settings
            .get("diffIgnoreWhitespace")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        ui.add_enabled_ui(enabled, |ui| {
            if Self::settings_switch_row(
                ui,
                &self.tr("952373cdc545df22"),
                &mut ignore_whitespace,
            ) {
                writes.push((
                    "diffIgnoreWhitespace",
                    serde_json::json!(ignore_whitespace),
                ));
            }
        });
        ui.label(
            RichText::new(self.tr("4bc8c3519ef58ed0"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        for (key, value) in writes {
            self.set_server_setting(ctx, key, value);
        }
    }

    fn ui_settings_chat(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_chat"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(10.0);
        // Upstream `sendShortcut` lives on the Chat page.
        ui.label(RichText::new(self.tr("707775b217e0ff0b")).strong());
        ui.add_space(6.0);
        let current = send_shortcut_label(&self.desk.send_shortcut).to_string();
        ui.horizontal(|ui| {
            t3_select(ui, "settings_send_shortcut", current, None, |ui| {
                    for value in ["enter", "mod-enter", "mod-enter-multiline"] {
                        let mut chosen = self.desk.send_shortcut.clone();
                        if ui
                            .selectable_value(
                                &mut chosen,
                                value.to_string(),
                                send_shortcut_label(value),
                            )
                            .clicked()
                        {
                            self.desk.send_shortcut = value.to_string();
                            self.desk.save();
                        }
                    }
                });
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(self.tr("eeaf7e17a6924e98"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        // Upstream `followUpBehavior`, its own Follow-ups section on the Chat
        // page: what a send does while the agent is still running.
        ui.label(RichText::new(self.tr("35e215c75ee4d42c")).strong());
        ui.add_space(6.0);
        let follow_up_label = if self.desk.follow_up_behavior == "queue" {
            "Queue"
        } else {
            "Steer"
        };
        ui.horizontal(|ui| {
            t3_select(ui, "settings_follow_up", follow_up_label, None, |ui| {
                    for (value, label) in [("queue", "Queue"), ("steer", "Steer")] {
                        let mut chosen = self.desk.follow_up_behavior.clone();
                        if ui
                            .selectable_value(&mut chosen, value.to_string(), label)
                            .clicked()
                        {
                            self.desk.follow_up_behavior = value.to_string();
                            self.desk.save();
                        }
                    }
                });
        });
        ui.add_space(4.0);
        // T3's own sentence, which names the flip chord the current send
        // shortcut leaves over.
        ui.label(
            RichText::new(workbench::composer::follow_up_description(
                &self.desk.send_shortcut,
            ))
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("f5293dc1049d47c1")).strong());
        ui.add_space(6.0);
        let mut skills_in_slash = self.desk.skills_in_slash_menu;
        if ui
            .checkbox(
                &mut skills_in_slash,
                RichText::new("Skills in the / menu").size(type_scale::body()),
            )
            .changed()
        {
            self.desk.skills_in_slash_menu = skills_in_slash;
            self.desk.save();
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(self.tr("67684646fd3d0740"))
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(14.0);
        ui.label(RichText::new(self.tr("3a02a2fef4bc8115")).strong());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for (label, value) in [("Show all", "show_all"), ("Hide all", "hide_all")] {
                let selected = self.desk.tool_call_visibility == value;
                if ui.selectable_label(selected, label).clicked() {
                    self.desk.tool_call_visibility = value.to_owned();
                    self.desk.save();
                }
            }
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new("Hide the commands, edits, and searches agents run. T3's Hide successful and Zen modes are not built here.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        let _ = ctx;
    }

/// T3 groups its keybindings page the same way; the order is upstream's.
const KEYBINDING_GROUPS: [&str; 8] = [
    "Navigation",
    "Threads",
    "Composer",
    "Terminal",
    "Preview & diff",
    "Appearance",
    "Project scripts",
    "Other",
];

fn keybinding_group(command: &str) -> &'static str {
    let head = command.split('.').next().unwrap_or("");
    match head {
        "navigation" | "sidebar" | "workspace" => "Navigation",
        "chat" | "thread" | "threads" => "Threads",
        "composer" => "Composer",
        "terminal" => "Terminal",
        "rightPanel" | "preview" | "diff" => "Preview & diff",
        "view" | "theme" | "appearance" => "Appearance",
        "script" => "Project scripts",
        _ => "Other",
    }
}

/// T3 shows a human label per command, not the id. The ids this build serves
/// are named here; anything else falls back to its last segment, split out of
/// camelCase, so a new server command still reads as words.
fn keybinding_label(command: &str) -> String {
    let named = match command {
        "sidebar.toggle" => "Toggle sidebar",
        "workspace.focusNext" => "Focus next workspace",
        "workspace.focusPrevious" => "Focus previous workspace",
        "navigation.back" => "Go back",
        "navigation.forward" => "Go forward",
        "terminal.toggle" => "Toggle terminal",
        "terminal.split" => "Split terminal",
        "terminal.splitVertical" => "Split terminal vertically",
        "terminal.new" => "New terminal",
        "terminal.close" => "Close terminal",
        "terminal.previous" => "Previous terminal",
        "terminal.next" => "Next terminal",
        "rightPanel.toggle" => "Toggle right panel",
        "rightPanel.toggleMaximized" => "Maximise right panel",
        "rightPanel.new" => "New right panel",
        "rightPanel.close" => "Close right panel",
        "threadPanel.toggle" => "Toggle thread panel",
        "composer.dictation" => "Start dictation",
        "view.reopenClosed" => "Reopen closed view",
        "diff.toggle" => "Toggle diff",
        "chat.new" => "New thread",
        "chat.newLocal" => "New local thread",
        "chat.newWithoutProject" => "New thread without a project",
        "commandPalette.toggle" => "Toggle command palette",
        _ => "",
    };
    if !named.is_empty() {
        return named.to_owned();
    }
    let tail = command.rsplit('.').next().unwrap_or(command);
    let mut words = String::new();
    for (index, ch) in tail.chars().enumerate() {
        if ch.is_uppercase() && index > 0 {
            words.push(' ');
            words.push(ch);
        } else if index == 0 {
            words.extend(ch.to_uppercase());
        } else {
            words.push(ch);
        }
    }
    words
}

/// Which commands this client actually acts on. A row that is not listed is
/// shown with that stated, rather than looking like a binding that works.
fn shortcut_is_wired(command: &str) -> bool {
    matches!(
        command,
        "sidebar.toggle"
            | "terminal.toggle"
            | "diff.toggle"
            | "workspace.focusNext"
            | "workspace.focusPrevious"
            | "navigation.back"
            | "navigation.forward"
    )
}

    /// Settings > Providers: what each provider is, and whether its CLI is
    /// there. T3 probes a provider for its connection state after a sign-in;
    /// this build runs the vendor's own CLI, which signs itself in, so the
    /// honest thing to report is whether that CLI resolves on PATH.
    fn ui_settings_providers(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        let mut remove_requested: Option<String> = None;
        let mut edit_requested: Option<String> = None;
        let mut sign_in_requested: Option<(String, String)> = None;
        if !self.provider_instances_fetched
            && !self.busy("provider_instances")
            && self.origin.is_some()
        {
            self.fetch_provider_instances(ctx);
        }
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_providers"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Each provider is the vendor's own CLI, run in the thread's working directory. \
                 It signs in itself, so there is no key to paste here. The line under each \
                 provider is what that CLI's own status command says right now.",
            )
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            // T3 opens `AddProviderInstanceDialog` from this button; the
            // wizard is the only way to a second account without the API.
            if ui.button("Add provider").clicked() {
                let driver = self
                    .providers
                    .iter()
                    .find(|provider| provider.available)
                    .map(|provider| provider.id.clone())
                    .unwrap_or_else(|| "codex".to_string());
                self.add_provider = Some(AddProviderDraft {
                    step: 0,
                    driver,
                    label: String::new(),
                    instance_id: String::new(),
                    environment: Vec::new(),
                    created: None,
                    error: None,
                });
            }
            if self.busy("provider_instances") {
                ui.spinner();
            }
        });
        ui.add_space(12.0);
        if self.providers.is_empty() {
            ui.label(
                RichText::new("Loading providers… (connect to the server first)")
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
            return;
        }
        let providers = self.providers.clone();
        for provider in providers {
            egui::Frame::NONE
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.hairline))
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin {
                    left: 12,
                    right: 12,
                    top: 10,
                    bottom: 10,
                })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&provider.label)
                                .font(t3_theme::medium(13.0))
                                .color(pal.text),
                        );
                        ui.label(
                            RichText::new(&provider.id)
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                // The palette has no "positive" colour, and the
                                // accent reads as a warning next to the muted
                                // rows, so available is plain ink.
                                let (text, color) = if provider.available {
                                    ("Installed", pal.text)
                                } else {
                                    ("Not installed", pal.text_muted)
                                };
                                ui.label(
                                    RichText::new(text)
                                        .size(type_scale::caption())
                                        .color(color),
                                );
                            },
                        );
                    });
                    ui.add_space(2.0);
                    ui.label(
                        // Some providers are found through a variable rather
                        // than a binary name (ACP agent), so this says what the
                        // server looks for instead of promising a PATH lookup.
                        RichText::new(format!("command: `{}`", provider.command))
                            .size(type_scale::caption())
                            .color(pal.text_muted),
                    );
                    if !provider.models.is_empty() {
                        let names: Vec<String> = provider
                            .models
                            .iter()
                            .map(|model| model.name.clone())
                            .collect();
                        ui.label(
                            RichText::new(names.join(" · "))
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                    }
                    // Read from the CLI on this fetch, so it says what is true
                    // now rather than what a stored flag remembered.
                    if let Some(auth) = &provider.auth {
                        let line = match auth.state.as_str() {
                            "signed_in" => Some(("Signed in", true)),
                            "signed_out" => Some(("Not signed in", false)),
                            _ => None,
                        };
                        if let Some((label, signed_in)) = line {
                            let text = if auth.detail.is_empty() {
                                label.to_string()
                            } else {
                                format!("{label} · {}", auth.detail)
                            };
                            ui.label(
                                RichText::new(text)
                                    .size(type_scale::caption())
                                    .color(if signed_in { pal.text } else { pal.text_muted }),
                            );
                        }
                    }
                    // The control appears only where this build runs a flow for
                    // the driver, so it never promises what cannot work.
                    if !provider.sign_in_methods.is_empty() {
                        ui.add_space(4.0);
                        if ui.button("Sign in").clicked() {
                            sign_in_requested =
                                Some((provider.id.clone(), provider.label.clone()));
                        }
                    }
                });
            ui.add_space(6.0);
        }

        // Accounts: one row per stored instance, each with the sign-in line
        // its own CLI reported under that instance's environment.
        if !self.provider_instances.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Accounts")
                    .font(t3_theme::medium(13.0))
                    .color(pal.text),
            );
            ui.add_space(6.0);
            let instances = self.provider_instances.clone();
            for instance in &instances {
                let id = instance
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let driver = instance
                    .get("driver")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let label = instance
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(&id)
                    .to_string();
                let sign_in_supported = self.provider_sign_in_supported(&driver);
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.hairline))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin {
                        left: 12,
                        right: 12,
                        top: 10,
                        bottom: 10,
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&label)
                                    .font(t3_theme::medium(13.0))
                                    .color(pal.text),
                            );
                            ui.label(
                                RichText::new(&id)
                                    .size(type_scale::caption())
                                    .color(pal.text_muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(&driver)
                                            .size(type_scale::caption())
                                            .color(pal.text_muted),
                                    );
                                },
                            );
                        });
                        ui.add_space(2.0);
                        let auth = instance.get("auth");
                        let state = auth
                            .and_then(|auth| auth.get("state"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let detail = auth
                            .and_then(|auth| auth.get("detail"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let (text, signed_in) = match state {
                            "signed_in" => ("Signed in".to_string(), true),
                            "signed_out" => ("Not signed in".to_string(), false),
                            other => (format!("Sign-in unknown ({other})"), false),
                        };
                        let line = if detail.is_empty() {
                            text
                        } else {
                            format!("{text} · {detail}")
                        };
                        ui.label(
                            RichText::new(line)
                                .size(type_scale::caption())
                                .color(if signed_in { pal.text } else { pal.text_muted }),
                        );
                        let unreadable: Vec<String> = instance
                            .get("unreadableEnvironment")
                            .and_then(Value::as_array)
                            .map(|names| {
                                names
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !unreadable.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "{} set from a secret this server cannot read",
                                    unreadable.join(", ")
                                ))
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button("Edit").clicked() {
                                edit_requested = Some(id.clone());
                            }
                            if ui.button("Remove").clicked() {
                                remove_requested = Some(id.clone());
                            }
                            if sign_in_supported && ui.button("Sign in").clicked() {
                                sign_in_requested = Some((id.clone(), label.clone()));
                            }
                        });
                    });
                ui.add_space(6.0);
            }
        }

        if let Some(id) = remove_requested {
            self.remove_instance = Some(id);
        }
        if let Some(id) = edit_requested {
            self.open_edit_instance(&id);
        }
        if let Some((id, label)) = sign_in_requested {
            self.open_sign_in(ctx, &id, &label);
        }
        self.ui_remove_instance_dialog(ctx);
        self.ui_edit_instance_dialog(ctx);
        self.ui_add_provider_wizard(ctx);
        self.ui_sign_in_dialog(ctx);
    }

    /// Whether this build runs a sign-in flow for a driver, so an account row
    /// only offers a control that can work.
    fn provider_sign_in_supported(&self, driver: &str) -> bool {
        self.providers
            .iter()
            .find(|provider| provider.id == driver)
            .map(|provider| !provider.sign_in_methods.is_empty())
            .unwrap_or(false)
    }

    /// `GET /api/v1/providers`: the catalogue and each provider's own sign-in
    /// line, without re-reading threads and projects.
    fn fetch_providers(&mut self, ctx: &egui::Context) {
        if self.busy("providers") {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("providers");
        self.spawn(
            ctx,
            Command::Providers {
                origin,
                token: self.token.clone(),
            },
        );
    }

    /// Open the sign-in dialog on one instance and read the flow it is in.
    fn open_sign_in(&mut self, ctx: &egui::Context, instance_id: &str, label: &str) {
        self.sign_in = Some(SignInDialog {
            instance_id: instance_id.to_string(),
            label: label.to_string(),
            phase: "idle".to_string(),
            flow_id: None,
            authorization_url: None,
            expires_at: None,
            message: None,
            methods: Vec::new(),
            interaction: None,
            credential_value: String::new(),
            error: None,
        });
        self.fetch_provider_auth_state(ctx);
    }

    fn fetch_provider_auth_state(&mut self, ctx: &egui::Context) {
        if self.busy("provider_auth_state") {
            return;
        }
        let Some(instance_id) = self
            .sign_in
            .as_ref()
            .map(|dialog| dialog.instance_id.clone())
        else {
            return;
        };
        let Some(origin) = self.origin.clone() else {
            if let Some(dialog) = self.sign_in.as_mut() {
                dialog.error = Some("Connect to the server first.".to_string());
            }
            return;
        };
        self.pending.insert("provider_auth_state");
        self.spawn(
            ctx,
            Command::ProviderAuthState {
                origin,
                token: self.token.clone(),
                instance_id,
            },
        );
    }

    fn start_provider_auth(&mut self, ctx: &egui::Context, method_id: &str, callback_mode: &str) {
        if self.busy("provider_auth_start") {
            return;
        }
        let Some(instance_id) = self
            .sign_in
            .as_ref()
            .map(|dialog| dialog.instance_id.clone())
        else {
            return;
        };
        let Some(origin) = self.origin.clone() else {
            if let Some(dialog) = self.sign_in.as_mut() {
                dialog.error = Some("Connect to the server first.".to_string());
            }
            return;
        };
        self.pending.insert("provider_auth_start");
        self.spawn(
            ctx,
            Command::ProviderAuthStart {
                origin,
                token: self.token.clone(),
                instance_id,
                method_id: method_id.to_string(),
                callback_mode: callback_mode.to_string(),
            },
        );
    }

    /// Send the key the person typed. The field is cleared first: a key does
    /// not sit in a widget after it has been handed over.
    fn respond_provider_auth_key(&mut self, ctx: &egui::Context) {
        if self.busy("provider_auth_respond") {
            return;
        }
        let Some(dialog) = self.sign_in.as_mut() else {
            return;
        };
        let key = dialog.credential_value.trim().to_string();
        if key.is_empty() {
            dialog.error = Some("Enter an OpenAI API key.".to_string());
            return;
        }
        let Some(flow_id) = dialog.flow_id.clone() else {
            dialog.error = Some("The sign-in flow is no longer running.".to_string());
            return;
        };
        let interaction_id = dialog
            .interaction
            .as_ref()
            .and_then(|interaction| interaction.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("apiKey")
            .to_string();
        let instance_id = dialog.instance_id.clone();
        dialog.credential_value.clear();
        dialog.error = None;
        let Some(origin) = self.origin.clone() else {
            if let Some(dialog) = self.sign_in.as_mut() {
                dialog.error = Some("Connect to the server first.".to_string());
            }
            return;
        };
        let body = serde_json::json!({
            "instanceId": instance_id,
            "flowId": flow_id,
            "interactionId": interaction_id,
            "response": {
                "type": "credentials",
                "values": { "apiKey": key },
            },
        });
        self.pending.insert("provider_auth_respond");
        self.spawn(
            ctx,
            Command::ProviderAuthRespond {
                origin,
                token: self.token.clone(),
                body,
            },
        );
    }

    fn cancel_provider_auth(&mut self, ctx: &egui::Context) {
        if self.busy("provider_auth_cancel") {
            return;
        }
        let Some(dialog) = self.sign_in.as_ref() else {
            return;
        };
        let Some(flow_id) = dialog.flow_id.clone() else {
            return;
        };
        let instance_id = dialog.instance_id.clone();
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.pending.insert("provider_auth_cancel");
        self.spawn(
            ctx,
            Command::ProviderAuthCancel {
                origin,
                token: self.token.clone(),
                instance_id,
                flow_id,
            },
        );
    }

    /// Fold the server's answer into the open dialog. When a flow ends, the
    /// rows behind it are re-read rather than patched: they are the server's
    /// answer about the account, not this dialog's memory of it.
    fn apply_provider_auth_state(&mut self, ctx: &egui::Context, state: serde_json::Value) {
        let Some(dialog) = self.sign_in.as_mut() else {
            return;
        };
        if state.get("instanceId").and_then(Value::as_str) != Some(dialog.instance_id.as_str()) {
            return;
        }
        let phase = state
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("idle")
            .to_string();
        let was_running = matches!(dialog.phase.as_str(), "starting" | "waiting" | "verifying");
        let ended = matches!(phase.as_str(), "succeeded" | "failed" | "cancelled");
        dialog.phase = phase;
        dialog.flow_id = state
            .get("flowId")
            .and_then(Value::as_str)
            .map(str::to_string);
        dialog.authorization_url = state
            .get("authorizationUrl")
            .and_then(Value::as_str)
            .map(str::to_string);
        dialog.expires_at = state
            .get("expiresAt")
            .and_then(Value::as_str)
            .map(str::to_string);
        dialog.message = state
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string);
        dialog.interaction = state
            .get("interaction")
            .filter(|value| !value.is_null())
            .cloned();
        if let Some(methods) = state.get("methods").and_then(Value::as_array) {
            dialog.methods = methods.clone();
        }
        dialog.error = None;
        if ended && was_running {
            self.provider_instances_fetched = false;
            self.fetch_providers(ctx);
        }
    }

    /// T3's `ProviderAuthDialog`: the method list, then whatever the flow needs
    /// from the person, then the server's own verdict. While a flow runs the
    /// dialog follows the server on a short tick.
    fn ui_sign_in_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.sign_in.take() else {
            return;
        };
        let pal = t3_theme::palette();
        let mut open = true;
        let mut start: Option<(String, String)> = None;
        let mut submit_key = false;
        let mut cancel_flow = false;
        let mut close = false;
        let phase = dialog.phase.clone();
        let running = matches!(phase.as_str(), "starting" | "waiting" | "verifying");
        egui::Window::new("Sign in")
            .id(egui::Id::new("provider_sign_in"))
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(520.0)
            .frame(egui::Frame::window(&ctx.style()).fill(pal.card))
            .open(&mut open)
            .show(ctx, |ui| {
                // A fixed body width keeps the longer lines wrapping inside
                // the frame instead of running past its edge.
                ui.set_max_width(480.0);
                ui.label(
                    RichText::new(format!("Sign in to {}", dialog.label))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                // A cancelled flow keeps the last thing it said; on the idle
                // dialog that line is stale ("...cancel"), so it is dropped
                // and the account's own status line is what remains.
                if phase != "cancelled" {
                    if let Some(message) = dialog.message.clone() {
                        ui.label(
                            RichText::new(message)
                                .size(type_scale::small())
                                .color(pal.text_muted),
                        );
                    }
                }
                ui.add_space(8.0);
                match phase.as_str() {
                    "starting" => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Starting the provider's own sign-in…")
                                    .size(type_scale::small())
                                    .color(pal.text_muted),
                            );
                        });
                    }
                    "verifying" => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Checking the account…")
                                    .size(type_scale::small())
                                    .color(pal.text_muted),
                            );
                        });
                    }
                    "waiting" => {
                        let kind = dialog
                            .interaction
                            .as_ref()
                            .and_then(|interaction| interaction.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if kind == "credentials" {
                            ui.label(
                                RichText::new("OpenAI API key")
                                    .font(t3_theme::medium(13.0))
                                    .color(pal.text),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut dialog.credential_value)
                                    .password(true)
                                    .hint_text("sk-…")
                                    .desired_width(f32::INFINITY),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let busy = self.busy("provider_auth_respond");
                                if ui
                                    .add_enabled(!busy, egui::Button::new("Save key"))
                                    .clicked()
                                {
                                    submit_key = true;
                                }
                                if ui.button("Cancel").clicked() {
                                    cancel_flow = true;
                                }
                            });
                        } else if !kind.is_empty() {
                            let url = dialog
                                .interaction
                                .as_ref()
                                .and_then(|interaction| interaction.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let code = dialog
                                .interaction
                                .as_ref()
                                .and_then(|interaction| interaction.get("userCode"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            // The server's own message above already says
                            // what to do with the link and the code; a second
                            // instruction here read as a duplicate line.
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(url.clone()).monospace().color(pal.text));
                                if ui.small_button("Copy").clicked() {
                                    ui.ctx().copy_text(url.clone());
                                }
                            });
                            if let Some(code) = code {
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(code.clone())
                                            .monospace()
                                            .size(20.0)
                                            .color(pal.text),
                                    );
                                    if ui.small_button("Copy").clicked() {
                                        ui.ctx().copy_text(code.clone());
                                    }
                                });
                            }
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "This page follows along; it flips to signed in when the provider finishes.",
                                )
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                            );
                            if ui.button("Cancel").clicked() {
                                cancel_flow = true;
                            }
                        }
                    }
                    "succeeded" => {}
                    _ => {
                        // idle, failed or cancelled: the methods again.
                        if dialog.methods.is_empty() {
                            ui.label(
                                RichText::new(
                                    "This build does not run sign-in for this provider; its own CLI holds the credential on this host.",
                                )
                                .size(type_scale::small())
                                .color(pal.text_muted),
                            );
                        }
                        for method in &dialog.methods {
                            let id = method
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = method
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or(&id)
                                .to_string();
                            let kind = method
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            ui.add_space(10.0);
                            // A method is a heading with its own controls
                            // under it. Two long labels sharing one row wrapped
                            // into the frame edge and read as a broken row.
                            ui.label(
                                RichText::new(name)
                                    .font(t3_theme::medium(13.0))
                                    .color(pal.text),
                            );
                            ui.add_space(4.0);
                            if kind == "credentials" {
                                if ui.button("Enter a key").clicked() {
                                    start = Some((id, "server".to_string()));
                                }
                            } else {
                                ui.horizontal(|ui| {
                                    if ui.button("Browser link").clicked() {
                                        start = Some((id.clone(), "server".to_string()));
                                    }
                                    if ui.button("Device code").clicked() {
                                        start = Some((id, "client".to_string()));
                                    }
                                });
                            }
                        }
                    }
                }
                if let Some(error) = dialog.error.clone() {
                    ui.add_space(6.0);
                    ui.colored_label(egui::Color32::from_rgb(220, 38, 38), error);
                }
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                if !running && ui.button("Close").clicked() {
                    close = true;
                }
            });
        let closing = close || !open;
        self.sign_in = Some(dialog);
        if let Some((method, mode)) = start {
            self.start_provider_auth(ctx, &method, &mode);
        } else if submit_key {
            self.respond_provider_auth_key(ctx);
        } else if cancel_flow {
            self.cancel_provider_auth(ctx);
        } else if closing {
            self.sign_in = None;
        } else if running {
            ctx.request_repaint_after(std::time::Duration::from_millis(700));
            self.fetch_provider_auth_state(ctx);
        }
    }

    /// The confirmation T3 puts in front of deleting an account: the row goes
    /// only after a second click, and the dialog says what the threads that
    /// name it will do instead.
    fn ui_remove_instance_dialog(&mut self, ctx: &egui::Context) {
        let Some(id) = self.remove_instance.clone() else {
            return;
        };
        let pal = t3_theme::palette();
        let mut open = true;
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new("Remove account")
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(
                    RichText::new(format!("Remove the account \"{id}\"?"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "Threads that name it fall back to the provider's default account. \
                         The account's own sign-in files are left where they are.",
                    )
                    .size(type_scale::small())
                    .color(pal.text_muted),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let busy = self.busy("provider_instance_mutate");
                    if ui
                        .add_enabled(!busy, egui::Button::new("Remove account"))
                        .clicked()
                    {
                        confirmed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancelled = true;
                    }
                });
            });
        if confirmed {
            self.remove_provider_instance(ctx, &id);
        } else if cancelled || !open {
            self.remove_instance = None;
        }
    }

    /// Edit a stored account: its label and its environment. A value the
    /// server redacted shows as a hint rather than as text, and leaving it
    /// alone leaves the stored value alone.
    fn ui_edit_instance_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.edit_instance.take() else {
            return;
        };
        let pal = t3_theme::palette();
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let mut remove_row: Option<usize> = None;
        let mut add_row = false;
        egui::Window::new("Edit account")
            .id(egui::Id::new("edit_provider_instance"))
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(520.0)
            .frame(egui::Frame::window(&ctx.style()).fill(pal.card))
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("Edit the account \"{}\"", draft.id))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.label(
                    RichText::new(
                        "Threads that name this account keep running on it. Its sign-in \
                         files are not touched.",
                    )
                    .size(type_scale::small())
                    .color(pal.text_muted),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(self.tr("b4f559305d53abfa"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut draft.label)
                        .hint_text("e.g. Work")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(
                    RichText::new(self.tr("276c164b589875ce"))
                        .font(t3_theme::medium(13.0))
                        .color(pal.text),
                );
                ui.label(
                    RichText::new(
                        "A value this server cannot show stays as it is unless you type \
                         over it. Deleting a row unsets that variable.",
                    )
                    .size(type_scale::caption())
                    .color(pal.text_muted),
                );
                egui::ScrollArea::vertical()
                    .id_salt("edit_provider_environment")
                    .max_height(140.0)
                    .show(ui, |ui| {
                        for (index, (name, value)) in draft.environment.iter_mut().enumerate() {
                            let stored = draft
                                .redacted
                                .iter()
                                .any(|redacted| redacted.as_str() == name.as_str());
                            ui.horizontal(|ui| {
                                // Same width rule as the wizard's rows: never
                                // ask for infinity inside a horizontal layout,
                                // or the dialog widens past the screen.
                                let value_width = (ui.available_width() - 172.0)
                                    .clamp(120.0, 320.0);
                                ui.add(
                                    egui::TextEdit::singleline(name)
                                        .hint_text("CODEX_HOME")
                                        .desired_width(140.0),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(value)
                                        .hint_text(if stored {
                                            "stored, unchanged"
                                        } else {
                                            "value"
                                        })
                                        .desired_width(value_width),
                                );
                                if ui.small_button("x").clicked() {
                                    remove_row = Some(index);
                                }
                            });
                        }
                    });
                if let Some(index) = remove_row {
                    draft.environment.remove(index);
                }
                if ui.button("Add variable").clicked() {
                    add_row = true;
                }
                if let Some(error) = &draft.error {
                    ui.add_space(4.0);
                    ui.colored_label(egui::Color32::from_rgb(220, 38, 38), error);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let busy = self.busy("provider_instance_mutate");
                    if ui
                        .add_enabled(!busy, egui::Button::new("Save"))
                        .clicked()
                    {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if add_row {
            draft.environment.push((String::new(), String::new()));
        }
        let closing = cancel || !open;
        self.edit_instance = Some(draft);
        if save {
            self.save_provider_instance(ctx);
        } else if closing {
            self.edit_instance = None;
        }
    }

    /// T3's `AddProviderInstanceDialog`: Provider, then Identity, then the
    /// new instance's own sign-in line. Nothing is written until Add instance.
    fn ui_add_provider_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.add_provider.take() else {
            return;
        };
        let pal = t3_theme::palette();
        let mut open = true;
        let mut close = false;
        let mut advance = false;
        let mut back = false;
        let mut create = false;
        let taken = self.taken_instance_ids();
        let providers = self.providers.clone();
        let resolved = draft.resolved_instance_id();
        let id_error = validate_instance_id(&resolved, &taken);
        let env_error = environment_error(&draft.environment);
        egui::Window::new("Add provider")
            .id(egui::Id::new("add_provider_wizard"))
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(520.0)
            // The window fill is the theme glass surface (T3 glassOpacity), and
            // at 80% the page behind a form reads through it line for line.
            // A dialog that gets filled in needs its own solid card.
            .frame(egui::Frame::window(&ctx.style()).fill(pal.card))
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Add an account or configure a provider on {}.",
                        self.environment_label
                    ))
                    .size(type_scale::small())
                    .color(pal.text_muted),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for (index, name) in ["Provider", "Identity", "Account"].iter().enumerate() {
                        let index = index as u8;
                        let selected = draft.step == index;
                        let text = RichText::new(format!("{}. {name}", index + 1))
                            .size(type_scale::caption())
                            .color(if selected { pal.text } else { pal.text_muted });
                        if ui.selectable_label(selected, text).clicked() && index < draft.step {
                            back = true;
                            draft.step = index;
                        }
                        ui.add_space(6.0);
                    }
                });
                ui.add_space(8.0);
                match draft.step {
                    0 => {
                        ui.label(
                            RichText::new(self.tr("f6ee86dff72ea9ff"))
                                .font(t3_theme::medium(13.0))
                                .color(pal.text),
                        );
                        ui.add_space(6.0);
                        for provider in &providers {
                            let selected = draft.driver == provider.id;
                            let label = if provider.available {
                                provider.label.clone()
                            } else {
                                format!("{} (not installed)", provider.label)
                            };
                            let mark = if selected { "● " } else { "○ " };
                            if ui
                                .add_enabled(
                                    provider.available,
                                    egui::Button::new(format!("{mark}{label}")),
                                )
                                .clicked()
                            {
                                draft.driver = provider.id.clone();
                            }
                        }
                    }
                    1 => {
                        ui.label(
                            RichText::new(self.tr("b4f559305d53abfa"))
                                .font(t3_theme::medium(13.0))
                                .color(pal.text),
                        );
                        ui.label(
                            RichText::new(self.tr("100e99f08fd3ab4b"))
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.label)
                                .hint_text("e.g. Work")
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(self.tr("e628a0c1626b11b1"))
                                .font(t3_theme::medium(13.0))
                                .color(pal.text),
                        );
                        ui.label(
                            RichText::new("Letters, digits, '-', or '_'. Not a provider's own id.")
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                        let mut typed = draft.instance_id.clone();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut typed)
                                    .hint_text(draft.derived_instance_id())
                                    .desired_width(f32::INFINITY),
                            )
                            .changed()
                        {
                            draft.instance_id = typed;
                        }
                        let shown = draft.resolved_instance_id();
                        ui.label(
                            RichText::new(format!("Threads name this account '{shown}'."))
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(self.tr("276c164b589875ce"))
                                .font(t3_theme::medium(13.0))
                                .color(pal.text),
                        );
                        ui.label(
                            RichText::new(
                                "Variables this account's CLI runs with. A second Codex \
                                 account is a second CODEX_HOME.",
                            )
                            .size(type_scale::caption())
                            .color(pal.text_muted),
                        );
                        let mut remove_row: Option<usize> = None;
                        egui::ScrollArea::vertical()
                            .id_salt("add_provider_environment")
                            .max_height(120.0)
                            .show(ui, |ui| {
                                for (index, (name, value)) in
                                    draft.environment.iter_mut().enumerate()
                                {
                                    ui.horizontal(|ui| {
                                        // The value field must not ask for
                                        // f32::INFINITY here: inside a
                                        // horizontal layout that is a real
                                        // width request, and a Window sizes
                                        // itself to content, so one added row
                                        // widened this dialog past the screen
                                        // edge and dragged it off centre
                                        // (found by driving run 24). Take the
                                        // row's own width instead, capped so a
                                        // narrow window cannot overflow it.
                                        let value_width = (ui.available_width() - 172.0)
                                            .clamp(120.0, 320.0);
                                        ui.add(
                                            egui::TextEdit::singleline(name)
                                                .hint_text("CODEX_HOME")
                                                .desired_width(140.0),
                                        );
                                        ui.add(
                                            egui::TextEdit::singleline(value)
                                                .hint_text("/home/you/.codex-work")
                                                .desired_width(value_width),
                                        );
                                        if ui.small_button("x").clicked() {
                                            remove_row = Some(index);
                                        }
                                    });
                                }
                            });
                        if let Some(index) = remove_row {
                            draft.environment.remove(index);
                        }
                        if ui.button("Add variable").clicked() {
                            draft.environment.push((String::new(), String::new()));
                        }
                    }
                    _ => {
                        let created = draft.created.clone();
                        match created {
                            Some(id) => {
                                ui.label(
                                    RichText::new(self.tr("fc4d22d805be5987"))
                                        .font(t3_theme::medium(13.0))
                                        .color(pal.text),
                                );
                                ui.add_space(4.0);
                                let auth = self
                                    .provider_instances
                                    .iter()
                                    .find(|instance| {
                                        instance.get("id").and_then(Value::as_str) == Some(&id)
                                    })
                                    .and_then(|instance| instance.get("auth").cloned());
                                let state = auth
                                    .as_ref()
                                    .and_then(|auth| auth.get("state"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown");
                                let detail = auth
                                    .as_ref()
                                    .and_then(|auth| auth.get("detail"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                // Same wording as the provider cards above: the
                                // raw state token is an API value, not a sentence.
                                let label = match state {
                                    "signed_in" => "Signed in",
                                    "signed_out" => "Not signed in",
                                    _ => "Unknown",
                                };
                                let line = if detail.is_empty() {
                                    label.to_string()
                                } else {
                                    format!("{label} · {detail}")
                                };
                                ui.label(
                                    RichText::new(format!("{id}: {line}"))
                                        .size(type_scale::small())
                                        .color(pal.text),
                                );
                                if self.busy("provider_instances") {
                                    ui.spinner();
                                }
                            }
                            None => {
                                ui.label(
                                    RichText::new(
                                        "No further configuration is needed. Add the instance when the details above are right.",
                                    )
                                    .size(type_scale::small())
                                    .color(pal.text_muted),
                                );
                            }
                        }
                    }
                }
                if let Some(error) = &draft.error {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(error)
                            .size(type_scale::caption())
                            .color(Color32::from_rgb(185, 28, 28)),
                    );
                }
                if draft.step == 1 {
                    for error in [id_error.as_ref(), env_error.as_ref()].into_iter().flatten() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(error)
                                .size(type_scale::caption())
                                .color(Color32::from_rgb(185, 28, 28)),
                        );
                    }
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let busy = self.busy("provider_instance_create");
                    if draft.created.is_some() {
                        if ui.add_enabled(!busy, egui::Button::new("Done")).clicked() {
                            close = true;
                        }
                        return;
                    }
                    if ui.button(if draft.step == 0 { "Cancel" } else { "Back" }).clicked() {
                        if draft.step == 0 {
                            close = true;
                        } else {
                            back = true;
                            draft.step -= 1;
                        }
                    }
                    if draft.step < 2 {
                        // Identity is only a question on step two; step one
                        // has nothing to validate yet.
                        let can_advance = draft.step != 1
                            || (id_error.is_none() && env_error.is_none());
                        if ui
                            .add_enabled(!busy && can_advance, egui::Button::new("Next"))
                            .clicked()
                        {
                            advance = true;
                            draft.step += 1;
                        }
                    } else if ui
                        .add_enabled(!busy && id_error.is_none(), egui::Button::new("Add instance"))
                        .clicked()
                    {
                        create = true;
                    }
                });
            });
        if !open || close {
            self.add_provider = None;
            return;
        }
        let _ = (advance, back);
        self.add_provider = Some(draft);
        if create {
            self.create_provider_instance(ctx);
        }
    }

    fn ui_settings_keybindings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_keybindings"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Every shortcut the app resolves, defaults merged with your overrides.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(10.0);
        if !self.keybindings_fetched {
            self.keybindings_fetched = true;
            self.fetch_keybindings(ctx);
        }
        if self.keybindings.is_empty() {
            if self.busy("keybindings") {
                ui.spinner();
            } else {
                ui.label(
                    RichText::new("No keybindings reported by the server.")
                        .size(type_scale::body())
                        .color(pal.text_muted),
                );
            }
            return;
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.keybindings_filter)
                .hint_text("Search shortcuts")
                .desired_width(260.0),
        );
        ui.add_space(10.0);
        let query = self.keybindings_filter.trim().to_lowercase();
        let rows = self.keybindings.clone();
        let mut grouped: Vec<Vec<(String, String, String, String, bool)>> =
            Self::KEYBINDING_GROUPS.iter().map(|_| Vec::new()).collect();
        for entry in rows {
            let command = entry.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if command.is_empty() {
                continue;
            }
            // `shortcut` is an object, not a string: key plus one flag per
            // modifier (resolved_keybindings in src/ws.rs).
            let shortcut = entry
                .get("shortcut")
                .map(|shortcut| {
                    let flag = |name: &str| {
                        shortcut
                            .get(name)
                            .and_then(|value| value.as_bool())
                            .unwrap_or(false)
                    };
                    let mut parts: Vec<&str> = Vec::new();
                    if flag("ctrlKey") {
                        parts.push("Ctrl");
                    }
                    if flag("metaKey") {
                        parts.push("Cmd");
                    }
                    if flag("altKey") {
                        parts.push("Alt");
                    }
                    if flag("shiftKey") {
                        parts.push("Shift");
                    }
                    // The server spells the platform modifier `modKey`; older
                    // payloads used `modifierKey`.
                    if flag("modKey") || flag("modifierKey") {
                        parts.push("Mod");
                    }
                    let key = shortcut.get("key").and_then(|v| v.as_str()).unwrap_or("");
                    let mut text = parts.join("+");
                    if !key.is_empty() {
                        if !text.is_empty() {
                            text.push('+');
                        }
                        text.push_str(key);
                    }
                    text
                })
                .unwrap_or_default();
            let when = entry.get("when").and_then(|v| v.as_str()).unwrap_or("");
            let label = Self::keybinding_label(command);
            if !query.is_empty()
                && !label.to_lowercase().contains(&query)
                && !command.to_lowercase().contains(&query)
            {
                continue;
            }
            let group = Self::keybinding_group(command);
            let slot = Self::KEYBINDING_GROUPS
                .iter()
                .position(|name| *name == group)
                .unwrap_or(Self::KEYBINDING_GROUPS.len() - 1);
            grouped[slot].push((
                label,
                shortcut,
                when.to_owned(),
                command.to_owned(),
                Self::shortcut_is_wired(command),
            ));
        }
        let mut shown = 0usize;
        for (index, mut entries) in grouped.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            ui.add_space(6.0);
            ui.label(
                RichText::new(Self::KEYBINDING_GROUPS[index])
                    .size(type_scale::small())
                    .color(pal.text_muted),
            );
            ui.add_space(2.0);
            for (label, shortcut, when, command, wired) in entries {
                shown += 1;
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(240.0, 18.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(RichText::new(label).size(type_scale::body()).color(pal.text));
                        },
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(150.0, 18.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(RichText::new(shortcut).size(type_scale::small()).monospace().color(pal.text));
                        },
                    );
                    if !when.is_empty() {
                        ui.label(RichText::new(when).size(type_scale::caption()).color(pal.text_muted));
                    }
                    if !wired {
                        ui.label(
                            RichText::new("not wired in this build")
                                .size(type_scale::caption())
                                .color(pal.text_muted),
                        );
                    }
                    let _ = &command;
                });
            }
        }
        if shown == 0 {
            ui.add_space(6.0);
            ui.label(
                RichText::new("No shortcut matches that search.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
        }
    }

    fn ui_settings_diagnostics(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.label(
            RichText::new(workbench::i18n::t(self.locale, "settings_diagnostics"))
                .font(t3_theme::medium(15.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("The server, its host and its live descendant processes, sampled on demand.")
                .size(type_scale::small())
                .color(pal.text_muted),
        );
        ui.add_space(8.0);
        if !self.diagnostics_fetched {
            self.diagnostics_fetched = true;
            self.fetch_diagnostics(ctx);
        }
        if ui
            .add(egui::Button::new(RichText::new("Refresh").size(type_scale::small())))
            .clicked()
        {
            self.fetch_diagnostics(ctx);
        }
        ui.add_space(10.0);
        let Some(value) = self.diagnostics.clone() else {
            if self.busy("diagnostics") {
                ui.spinner();
            } else {
                ui.label(
                    RichText::new("No diagnostics yet.").size(type_scale::body()).color(pal.text_muted),
                );
            }
            return;
        };
        let number = |key: &str| value.get(key).and_then(|v| v.as_f64());
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let mut facts: Vec<(String, String)> = Vec::new();
        if let Some(pid) = value.get("serverPid").and_then(|v| v.as_u64()) {
            facts.push(("Server PID".into(), pid.to_string()));
        }
        let read_at = text("readAt");
        if !read_at.is_empty() {
            facts.push(("Sampled".into(), read_at));
        }
        if let Some(count) = value.get("processCount").and_then(|v| v.as_u64()) {
            facts.push(("Descendant processes".into(), count.to_string()));
        }
        if let Some(cpu) = number("serverCpuPercent") {
            facts.push(("Server CPU".into(), format!("{cpu:.1}%")));
        }
        if let Some(rss) = number("serverRssBytes") {
            facts.push(("Server memory".into(), format!("{:.0} MB", rss / 1_048_576.0)));
        }
        if let Some(cpu) = number("hostCpuUtilization") {
            let count = value
                .get("hostCpuCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            facts.push(("Host CPU".into(), format!("{cpu:.1}% of {count} cores")));
        }
        if let (Some(available), Some(total)) = (
            number("hostAvailableMemoryBytes"),
            number("hostTotalMemoryBytes"),
        ) {
            facts.push((
                "Host memory".into(),
                format!(
                    "{:.1} GB free of {:.1} GB",
                    available / 1_073_741_824.0,
                    total / 1_073_741_824.0
                ),
            ));
        }
        for (label, value) in facts {
            ui.horizontal(|ui| {
                // add_sized centres its child; T3 left-aligns the label column.
                ui.allocate_ui_with_layout(
                    egui::vec2(200.0, 18.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new(label).size(type_scale::body()).color(pal.text_muted));
                    },
                );
                ui.label(RichText::new(value).size(type_scale::body()).color(pal.text));
            });
        }
        let processes = value
            .get("processes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if processes.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("No descendant processes are running.")
                    .size(type_scale::body())
                    .color(pal.text_muted),
            );
            return;
        }
        ui.add_space(12.0);
        ui.label(RichText::new("Processes").strong());
        ui.add_space(6.0);
        for process in processes {
            let pid = process.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
            let cpu = process
                .get("cpuPercent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let rss = process
                .get("rssBytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let status = process
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let command = process
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            ui.horizontal(|ui| {
                for (width, text) in [
                    (
                        70.0,
                        RichText::new(pid.to_string())
                            .size(type_scale::small())
                            .monospace()
                            .color(pal.text_muted),
                    ),
                    (
                        70.0,
                        RichText::new(format!("{cpu:.1}%"))
                            .size(type_scale::small())
                            .monospace()
                            .color(pal.text),
                    ),
                    (
                        80.0,
                        RichText::new(format!("{:.0} MB", rss as f64 / 1_048_576.0))
                            .size(type_scale::small())
                            .monospace()
                            .color(pal.text),
                    ),
                    (
                        70.0,
                        RichText::new(status).size(type_scale::small()).color(pal.text_muted),
                    ),
                ] {
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 18.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(text);
                        },
                    );
                }
                ui.label(RichText::new(command).size(type_scale::small()).monospace().color(pal.text));
            });
        }
    }

    fn ui_archived_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical()
            .id_salt("archived_page")
            .auto_shrink([false, false])
            .show(ui, |ui| self.ui_archived_page_body(ui, ctx, true));
    }

    fn ui_archived_page_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, header: bool) {
        let pal = t3_theme::palette();
        if header {
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(RichText::new("\u{2190}").size(type_scale::lead())).frame(false))
                    .on_hover_text("Back to the thread")
                    .clicked()
                {
                    self.page = WorkspacePage::Thread;
                }
                ui.add_space(4.0);
                ui.label(RichText::new("Archived").font(t3_theme::medium(15.0)).color(pal.text));
            });
            ui.add_space(10.0);
        }

        let rows: Vec<Thread> = self
            .threads
            .iter()
            .filter(|thread| thread.archived)
            .cloned()
            .collect();
        if rows.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No archived threads").font(t3_theme::medium(14.0)).color(pal.text));
                ui.label(
                    RichText::new("Threads you archive stay here and can be restored at any time.")
                        .size(type_scale::small())
                        .color(pal.text_muted),
                );
            });
            return;
        }

        let mut restore: Option<i64> = None;
        let mut delete: Option<i64> = None;
        for thread in rows {
            let (row_rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 56.0), egui::Sense::hover());
            ui.painter().line_segment(
                [
                    egui::pos2(row_rect.left(), row_rect.bottom()),
                    egui::pos2(row_rect.right(), row_rect.bottom()),
                ],
                egui::Stroke::new(1.0, Color32::from_rgb(240, 238, 238)),
            );
            ui.painter().text(
                egui::pos2(row_rect.left() + 4.0, row_rect.top() + 16.0),
                egui::Align2::LEFT_CENTER,
                &thread.title,
                t3_theme::medium(13.0),
                pal.text,
            );
            // T3's ArchivedThreadsPanel prints "Archived <relative> ·
            // Created <relative>", using archivedAt with createdAt as its
            // fallback. Both are stored now, so the string is T3's.
            // T3's ArchivedThreadsPanel prints "Archived <relative> \
            // u{00b7} Created <relative>". A thread that predates the
            // created_at column has no creation time, and a guess is worse than
            // saying less, so that half is omitted rather than filled.
            let description = match (thread.archived_at, thread.created_at) {
                (archived, Some(created)) => format!(
                    "Archived {} \u{00b7} Created {}",
                    relative_age(archived.unwrap_or(created)),
                    relative_age(created)
                ),
                (Some(archived), None) => format!("Archived {}", relative_age(archived)),
                (None, Some(created)) => format!("Created {}", relative_age(created)),
                (None, None) => "Archived".to_owned(),
            };
            ui.painter().text(
                egui::pos2(row_rect.left() + 4.0, row_rect.top() + 34.0),
                egui::Align2::LEFT_CENTER,
                description,
                egui::FontId::proportional(11.0),
                pal.text_muted,
            );
            let restore_rect = egui::Rect::from_center_size(
                egui::pos2(row_rect.right() - 58.0, row_rect.center().y),
                egui::vec2(24.0, 24.0),
            );
            let delete_rect = egui::Rect::from_center_size(
                egui::pos2(row_rect.right() - 26.0, row_rect.center().y),
                egui::vec2(24.0, 24.0),
            );
            let restore_response = ui
                .interact(restore_rect, ui.id().with(("archived_restore", thread.id)), egui::Sense::click())
                .on_hover_text(format!("Unarchive {}", thread.title));
            let delete_response = ui
                .interact(delete_rect, ui.id().with(("archived_delete", thread.id)), egui::Sense::click())
                .on_hover_text(format!("Delete {}", thread.title));
            icons::paint(ui.painter(), restore_rect.shrink(5.0), icons::CHECK, pal.text_muted, 1.6);
            icons::paint(ui.painter(), delete_rect.shrink(5.0), icons::X, pal.text_muted, 1.6);
            if restore_response.clicked() {
                restore = Some(thread.id);
            }
            if delete_response.clicked() {
                delete = Some(thread.id);
            }
        }
        if let Some(id) = restore {
            let mut spec = MutationSpec::new(MutationKind::Restore);
            spec.thread_id = Some(id);
            spec.archived = false;
            self.mutate(ctx, spec);
        }
        if let Some(id) = delete {
            let mut spec = MutationSpec::new(MutationKind::Delete);
            spec.thread_id = Some(id);
            self.mutate(ctx, spec);
        }
    }

    fn ui_usage_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // The page runs past one viewport once a window holds a chart and the
        // totals row, so it scrolls inside the workspace column rather than
        // being cut off by the composer.
        egui::ScrollArea::vertical()
            .id_salt("usage_page")
            .auto_shrink([false, false])
            .show(ui, |ui| self.ui_usage_page_body(ui, ctx));
    }

    fn ui_usage_page_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = t3_theme::palette();
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("\u{2190}").size(type_scale::lead())).frame(false))
                .on_hover_text("Back to the thread")
                .clicked()
            {
                self.page = WorkspacePage::Thread;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Usage")
                    .font(t3_theme::medium(14.0))
                    .color(pal.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for days in [30i64, 7i64, 1i64] {
                    let label = match days {
                        1 => "24h",
                        7 => "7d",
                        _ => "30d",
                    };
                    let on = self.usage_days == days;
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(label)
                                    .size(type_scale::small())
                                    .color(if on { pal.text } else { pal.text_muted }),
                            )
                            .frame(on)
                            .fill(pal.chip),
                        )
                        .clicked()
                        && !on
                    {
                        self.usage_days = days;
                        self.fetch_usage(ctx);
                    }
                }
            });
        });
        ui.add_space(14.0);
        let summary = self.usage.clone();
        let empty = summary
            .as_ref()
            .map(|v| v.get("providers").and_then(|p| p.as_array()).map(|a| a.is_empty()).unwrap_or(true))
            .unwrap_or(true);
        if empty {
            ui.label(
                RichText::new(if self.busy("usage") {
                    "Loading usage\u{2026}"
                } else {
                    "No usage recorded in this window."
                })
                .size(type_scale::body())
                .color(pal.text_muted),
            );
            return;
        }
        let total = summary
            .as_ref()
            .and_then(|v| v.get("total_tokens"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        ui.label(
            RichText::new(Self::format_tokens(total))
                .font(t3_theme::medium(36.0))
                .color(pal.text),
        );
        let provider_count = summary
            .as_ref()
            .and_then(|v| v.get("providers"))
            .and_then(|p| p.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        ui.label(
            RichText::new(format!(
                "processed tokens across {provider_count} provider{} in the last {}",
                if provider_count == 1 { "" } else { "s" },
                if self.usage_days == 1 {
                    "24 hours".to_owned()
                } else {
                    format!("{} days", self.usage_days)
                }
            ))
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(18.0);
        ui.label(
            RichText::new("By provider")
                .font(t3_theme::medium(14.0))
                .color(pal.text),
        );
        ui.add_space(8.0);
        let providers = summary
            .as_ref()
            .and_then(|v| v.get("providers"))
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default();
        for entry in &providers {
            let name = entry.get("provider").and_then(|v| v.as_str()).unwrap_or("unknown");
            let tokens = entry.get("tokens").and_then(|v| v.as_i64()).unwrap_or(0);
            let share = if total > 0 { tokens as f32 / total as f32 } else { 0.0 };
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).size(type_scale::body()).color(pal.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  {:.0}%",
                            Self::format_tokens(tokens),
                            share * 100.0
                        ))
                        .size(type_scale::small())
                        .color(pal.text_muted),
                    );
                });
            });
            let (bar, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(bar, egui::CornerRadius::same(4), Color32::from_rgb(0xef, 0xec, 0xec));
            let filled = egui::Rect::from_min_size(
                bar.min,
                egui::vec2(bar.width() * share.clamp(0.0, 1.0), bar.height()),
            );
            ui.painter()
                .rect_filled(filled, egui::CornerRadius::same(4), pal.accent);
            ui.add_space(8.0);
        }
        // T3's chart: one stacked column per day, provider colours from the
        // share bar palette, drawn from the server's daily buckets.
        let daily = summary
            .as_ref()
            .and_then(|v| v.get("daily"))
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        if !daily.is_empty() {
            ui.add_space(16.0);
            ui.label(
                RichText::new("Daily processed tokens")
                    .font(t3_theme::medium(14.0))
                    .color(pal.text),
            );
            ui.add_space(8.0);
            let (chart, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width().min(560.0), 120.0),
                egui::Sense::hover(),
            );
            let day_max = daily
                .iter()
                .map(|entry| {
                    entry
                        .get("providers")
                        .and_then(|p| p.as_object())
                        .map(|map| {
                            map.values().filter_map(|v| v.as_i64()).sum::<i64>()
                        })
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0)
                .max(1);
            let slot = chart.width() / daily.len().max(1) as f32;
            let bar_w = (slot * 0.55).clamp(6.0, 28.0);
            for (index, entry) in daily.iter().enumerate() {
                let x = chart.left() + slot * index as f32 + (slot - bar_w) * 0.5;
                let mut y = chart.bottom();
                if let Some(map) = entry.get("providers").and_then(|p| p.as_object()) {
                    for (provider, value) in map {
                        let tokens = value.as_i64().unwrap_or(0).max(0);
                        if tokens == 0 {
                            continue;
                        }
                        let height = chart.height() * (tokens as f32 / day_max as f32);
                        let segment =
                            egui::Rect::from_min_max(egui::pos2(x, y - height), egui::pos2(x + bar_w, y));
                        ui.painter().rect_filled(
                            segment,
                            egui::CornerRadius::same(2),
                            if provider == "codex" {
                                pal.accent
                            } else {
                                Color32::from_rgb(0x6b, 0x8f, 0xd6)
                            },
                        );
                        y -= height;
                    }
                }
            }
        }
        ui.add_space(16.0);
        // T3's Limits cards read the provider's own quota (session and weekly
        // windows with reset times). This server records tokens only, so the
        // section states that instead of drawing a bar it cannot fill: no
        // invented percentage, no placeholder quota.
        ui.label(
            RichText::new("Limits")
                .font(t3_theme::medium(14.0))
                .color(pal.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "This server does not report provider quotas, so there are no limit windows to show.",
            )
            .size(type_scale::small())
            .color(pal.text_muted),
        );
        ui.add_space(16.0);
        ui.label(
            RichText::new("Totals")
                .font(t3_theme::medium(14.0))
                .color(pal.text),
        );
        ui.add_space(8.0);
        let mut input = 0i64;
        let mut cached = 0i64;
        let mut output = 0i64;
        let mut reasoning = 0i64;
        for entry in &providers {
            input += entry.get("input").and_then(|v| v.as_i64()).unwrap_or(0);
            cached += entry.get("cached").and_then(|v| v.as_i64()).unwrap_or(0);
            output += entry.get("output").and_then(|v| v.as_i64()).unwrap_or(0);
            reasoning += entry.get("reasoning").and_then(|v| v.as_i64()).unwrap_or(0);
        }
        ui.horizontal_wrapped(|ui| {
            for (label, value) in [
                ("Input", input),
                ("Cached input", cached),
                ("Output", output),
                ("Reasoning", reasoning),
            ] {
                ui.vertical(|ui| {
                    ui.label(RichText::new(label).size(type_scale::caption()).color(pal.text_muted));
                    ui.label(
                        RichText::new(Self::format_tokens(value))
                            .size(type_scale::title())
                            .color(pal.text),
                    );
                });
                ui.add_space(28.0);
            }
        });
    }

    fn ui_central(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.ui_central_main(ui, ctx);
    }

    /// T3's side chat pane (`sideChatPane.ts`): the side thread's transcript
    /// and its own composer, beside the thread it was split from.
    fn ui_side_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(side_id) = self.side_pane else {
            return;
        };
        let title = self
            .threads
            .iter()
            .find(|thread| thread.id == side_id)
            .map(|thread| thread.title.clone())
            .unwrap_or_else(|| "Side chat".to_owned());
        let pane_title = self.tr("58340a699c9ec941");
        // T3's `SubagentPaneHeader` draws its header controls as icon-xs
        // ghost-muted buttons whose aria-label is also the tooltip: lucide's
        // X for Close and ArrowUpRight for Open in main view, in that
        // right-to-left order, not text labels.
        let close_label = self.tr("10da7d087cc8511f");
        let open_label = self.tr("21eea487049664c8");
        let pal = t3_theme::palette();
        let mut close_pane = false;
        let mut open_in_main = false;
        ui.horizontal(|ui| {
            ui.strong(pane_title).on_hover_text(title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = ui
                    .add(
                        egui::Button::new(
                            RichText::new("\u{00d7}")
                                .size(type_scale::lead())
                                .color(pal.text_muted),
                        )
                        .frame(false)
                        .min_size(egui::vec2(24.0, 24.0)),
                    )
                    .on_hover_text(close_label);
                close_pane = close.clicked();
                let open = ui
                    .add(
                        egui::Button::new(
                            RichText::new("\u{2197}")
                                .size(type_scale::small())
                                .color(pal.text_muted),
                        )
                        .frame(false)
                        .min_size(egui::vec2(24.0, 24.0)),
                    )
                    .on_hover_text(open_label);
                open_in_main = open.clicked();
            });
        });
        if close_pane || open_in_main {
            self.side_pane = None;
            self.side_snapshot = None;
        }
        if open_in_main {
            self.select_thread(ctx, side_id);
        }
        ui.separator();
        let transcript_height = (ui.available_height() - 120.0).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("side_transcript")
            .auto_shrink([false, false])
            .max_height(transcript_height)
            .show(ui, |ui| {
                let Some(snapshot) = self
                    .side_snapshot
                    .as_ref()
                    .filter(|snapshot| snapshot.thread.id == side_id)
                else {
                    ui.weak("Loading the side chat…");
                    return;
                };
                if snapshot.messages.is_empty() {
                    ui.weak(self.tr("local.no_messages_yet"));
                    return;
                }
                for message in &snapshot.messages {
                    let mine = message.role == "user";
                    ui.weak(if mine { "You" } else { "Agent" });
                    ui.label(&message.text);
                    ui.add_space(8.0);
                }
            });
        ui.separator();
        // T3 gives the side pane its own composer (`SideThreadPane.tsx`). It is
        // built the way the thread view's composer is built, with a stable id
        // salt: an auto id moves when the transcript's height changes, and the
        // field then loses focus between frames and never takes a keystroke.
        let mut send = false;
        let pane_hint = self.tr("local.message_agent");
        let response = egui::Frame::NONE
            .fill(t3_theme::palette().card)
            .stroke(egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 18)))
            .corner_radius(egui::CornerRadius::same(t3_theme::palette().radius_card))
            .inner_margin(egui::Margin {
                left: 12,
                right: 8,
                top: 10,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::TextEdit::multiline(&mut self.side_composer)
                        .id_salt("side_composer")
                        .frame(egui::Frame::NONE)
                        .hint_text(pane_hint.clone())
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                )
            })
            .inner;
        if std::env::var_os("WB_SIDE_DEBUG").is_some() {
            eprintln!(
                "side composer focus={} len={}",
                response.has_focus(),
                self.side_composer.len()
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button(self.tr("653405e4ed498d9f")).clicked() {
                send = true;
            }
        });
        let entered = response.has_focus()
            && ctx.input(|input| input.key_pressed(egui::Key::Enter) && !input.modifiers.shift);
        if send || entered {
            self.send_side_prompt(ctx, side_id);
        }
    }

    fn send_side_prompt(&mut self, ctx: &egui::Context, thread_id: i64) {
        let prompt = self.side_composer.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        self.side_composer.clear();
        self.spawn(
            ctx,
            Command::SendFiles {
                connection_generation: self.connection_generation,
                origin,
                token: self.token.clone(),
                thread_id,
                prompt,
                files: Vec::new(),
                steer: false,
            },
        );
    }

    fn ui_central_main(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.ui_toast(ui, ctx);
        match self.page {
            WorkspacePage::Thread => {}
            WorkspacePage::Usage => {
                self.ui_usage_page(ui, ctx);
                return;
            }
            WorkspacePage::Issues => {
                self.ui_issues_page(ui, ctx);
                return;
            }
            WorkspacePage::Pulls => {
                self.ui_pulls_page(ui, ctx);
                return;
            }
            WorkspacePage::Archived => {
                self.ui_archived_page(ui, ctx);
                return;
            }
            WorkspacePage::Settings => {
                self.ui_settings_page(ui, ctx);
                return;
            }
        }
        let Some(selected_id) = self.selected_thread else {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                if self.connect_error.is_some() || self.error.is_some() {
                    // Nothing is connected, so there is no sidebar to choose a
                    // thread from and no thread to create. Saying "select a
                    // thread" here sends a person looking for controls that
                    // are not on screen.
                    ui.heading("Not connected");
                    ui.label("Set the server URL and token above, then Connect.");
                } else {
                    ui.heading(self.tr("select_a_thread"));
                    ui.label(
                        "Choose a thread in the sidebar to read its transcript and send \
                         prompts, or create a new thread to get started.",
                    );
                }
                if self.busy("connect") {
                    ui.spinner();
                    ui.label("Connecting to the server…");
                }
            });
            return;
        };

        let snapshot_thread = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
            .map(|snapshot| snapshot.thread.clone());
        let Some(thread) = snapshot_thread else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Loading thread #{selected_id}…"));
                if ui.button(self.tr("retry")).clicked() {
                    self.fetch_snapshot(ctx, selected_id);
                }
            });
            return;
        };

        let queue = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
            .map_or_else(Vec::new, |snapshot| snapshot.queue.clone());
        let recent_runs: Vec<Run> = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
            .map_or_else(Vec::new, |snapshot| {
                snapshot.runs.iter().rev().take(3).cloned().collect()
            });
        let running = thread.status == "running";

        let title = if thread.title.trim().is_empty() {
            "Untitled thread".to_owned()
        } else {
            thread.title.clone()
        };
        // T3 keeps thread actions in the header, not in a row above the
        // transcript: that row cost 44 px and put our first card 24 px below
        // T3's. The control is the same, drawn as an overlay in the top-right
        // corner of the transcript area so it consumes no layout height, and
        // it sits outside the lane so nothing in the transcript covers it.
        {
            let avail = ui.available_rect_before_wrap();
            let rect = egui::Rect::from_min_size(
                egui::pos2(avail.right() - 34.0, avail.top() + 2.0),
                egui::vec2(24.0, 24.0),
            );
            let resp = ui
                .interact(rect, egui::Id::new("thread_actions"), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Thread actions");
            let pal = &t3_theme::palette();
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                // ASCII dots: the midline ellipsis glyph is not in the
                // software backend's font and painted as tofu.
                "...",
                egui::FontId::proportional(16.0),
                if resp.hovered() { pal.text } else { pal.text_muted },
            );
            if resp.clicked() {
                self.thread_menu_open = !self.thread_menu_open;
            }
        }
        // The header and the tab strip are pinned above the body: they are
        // the thread's only navigation, so nothing scrolls them away. They
        // had been nested inside the thread-actions menu, which meant the
        // tabs could not be reached at all until the menu was opened.
        ui.heading(title);
        let model = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            // The effort rides in the stored model as a `#level` suffix; T3
            // shows the model and the level separately, never the raw suffix.
            .map(|model| {
                model
                    .rsplit_once('#')
                    .map_or(model, |(base, _)| base)
                    .to_owned()
            })
            .map_or("(default model)".to_owned(), |model| model);
        let access = if thread.writable {
            self.tr("local.writable")
        } else {
            self.tr("read_only_dash")
        };
        let archived = if thread.archived { " · Archived" } else { "" };
        let shows = |item: &str| {
            self.desk
                .thread_details
                .split(',')
                .any(|part| part.trim() == item)
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Thread #{}", thread.id));
            ui.colored_label(status_color(&thread.status), self.status_label(&thread.status));
            if shows("project") {
                ui.label(format!(
                    "{}: {}",
                    self.tr("project"),
                    self.project_name(thread.project_id)
                ));
            }
            if shows("provider") {
                ui.label(format!("{}: {} ({model})", self.tr("provider"), thread.provider));
            }
            if shows("access") {
                ui.label(format!("{access}{archived}"));
            }
        });
        // T3 marks a side chat with the thread it was split from and gives a
        // way back to it. T3 draws the side transcript in a pane beside its
        // parent; until that pane lands, the side thread opens as its own
        // thread, labelled with its parent.
        if thread.side_chat {
            let parent_id = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.parent_id);
            let parent_title = parent_id.and_then(|id| {
                self.threads
                    .iter()
                    .find(|candidate| candidate.id == id)
                    .map(|candidate| candidate.title.clone())
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Side chat of {}",
                    parent_title.unwrap_or_else(|| "another thread".to_owned())
                ));
                if let Some(parent) = parent_id {
                    if ui.button("Back to thread").clicked() {
                        self.selected_thread = Some(parent);
                        self.snapshot = None;
                    }
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "{}: {}",
                self.tr("local.working_directory"),
                thread.cwd
            ));
            // T3 marks a thread that runs in a worktree with its branch.
            if let Some(branch) = self.worktree_branch(&thread) {
                ui.label(format!("· Worktree: {branch}"));
            }
        });

        self.ui_workspace_tab_strip(ui, ctx, selected_id, true, false);

        if self.workspace_tab != WorkspaceTab::Chat {
            let cwd = thread.cwd.clone();
            let archived = thread.archived;
            self.ui_workspace_panel(ui, ctx, selected_id, &cwd, archived, running, self.workspace_tab);
            return;
        }

        // Intents collected during rendering, executed at the end so no
        // borrowing of the snapshot outlives the widgets that read it.
        let mut cancel_clicked = false;
        let mut archive_clicked = false;
        let mut guest_share_clicked = false;
        let mut pin_clicked: Option<bool> = None;
        let mut restore_clicked = false;
        let mut queue_start_clicked = false;
        let mut refresh_clicked = false;
        let mut remove_queue_id: Option<i64> = None;
        let mut run_diff_clicked: Option<i64> = None;
        let mut approval_decision = None;

        // T3's panels open at the speed its animation setting names. egui's own
        // menus do not animate, and `animate_bool` initialises to its target so
        // it never ramps here: the fade is computed from the clock instead, over
        // `panel_animation_ms`, and 0 means the menu is simply there.
        let now = ctx.input(|input| input.time);
        if self.thread_menu_open {
            if self.thread_menu_opened_at.is_none() {
                self.thread_menu_opened_at = Some(now);
            }
        } else {
            self.thread_menu_opened_at = None;
        }
        let menu_fade = match self.thread_menu_opened_at {
            Some(opened) if self.desk.panel_animation_ms > 0 => {
                ctx.request_repaint();
                (((now - opened) as f32 * 1000.0) / self.desk.panel_animation_ms as f32)
                    .clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        if self.thread_menu_open {
        ui.multiply_opacity(menu_fade);
        let pin_label = if thread.pinned { "Unpin thread" } else { "Pin thread" };
        ui.horizontal_wrapped(|ui| {
            if running {
                cancel_clicked = ui
                    .add_enabled(!self.busy("cancel"), egui::Button::new("Cancel run"))
                    .clicked();
            }
            if !queue.is_empty() && !running && !thread.archived {
                queue_start_clicked = ui
                    .add_enabled(
                        !self.busy("queue_start"),
                        egui::Button::new("Run next queued prompt"),
                    )
                    .clicked();
            }
            if thread.archived {
                restore_clicked = ui
                    .add_enabled(!self.busy("archive"), egui::Button::new("Restore thread"))
                    .clicked();
            } else {
                let archive_label = if self.desk.confirm_archive && self.archive_armed {
                    "Confirm archive"
                } else {
                    "Archive thread"
                };
                if ui
                    .add_enabled(
                        !running && !self.busy("archive"),
                        egui::Button::new(archive_label),
                    )
                    .clicked()
                {
                    if self.desk.confirm_archive && !self.archive_armed {
                        self.archive_armed = true;
                    } else {
                        archive_clicked = true;
                        self.archive_armed = false;
                    }
                }
            }
            let pin_label = if self.desk.confirm_unpin && thread.pinned && self.unpin_armed {
                "Confirm unpin"
            } else {
                pin_label
            };
            if ui
                .add_enabled(!self.busy("pin"), egui::Button::new(pin_label))
                .clicked()
            {
                if self.desk.confirm_unpin && thread.pinned && !self.unpin_armed {
                    self.unpin_armed = true;
                } else {
                    pin_clicked = Some(!thread.pinned);
                    self.unpin_armed = false;
                }
            }
            guest_share_clicked = ui
                .add_enabled(
                    !self.busy("guest_share"),
                    egui::Button::new("Share with a guest"),
                )
                .clicked();
            if ui.button("Archived threads").clicked() {
                self.show_archived = true;
                self.page = WorkspacePage::Archived;
                self.fetch_threads(ctx);
            }
            refresh_clicked = ui
                .add_enabled(
                    !self.busy("snapshot"),
                    egui::Button::new("Refresh transcript"),
                )
                .clicked();
            if self.busy("snapshot") {
                ui.spinner();
            }
        });
        if !thread.archived && running {
            ui.label("Archiving is available once the run finishes.");
        }
        if let Some(link) = self.guest_share_link.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Guest link, good for 24 hours:")
                        .size(type_scale::small())
                        .color(t3_theme::palette().text_muted),
                );
                ui.label(RichText::new(&link).size(type_scale::small()).monospace());
                if ui.button("Copy link").clicked() {
                    ui.ctx().copy_text(link.clone());
                }
            });
        }
        if let Some(error) = self.guest_share_error.clone() {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not create a guest link: {error}"),
            );
        }

        ui.separator();
        }
        let save_settings_clicked = if self.thread_menu_open { self.ui_settings_editor(ui, running) } else { false };
        if let Some(snapshot) = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
        {
            for approval in &snapshot.approvals {
                ui.group(|ui| {
                    ui.label(RichText::new(&approval.title).strong());
                    ui.label(egui::RichText::new(&approval.details).monospace());
                    ui.horizontal_wrapped(|ui| {
                        for (approved, label) in [(true, "Approve once"), (false, "Decline")] {
                            if ui
                                .add_enabled(!self.busy("approval"), egui::Button::new(label))
                                .clicked()
                            {
                                approval_decision = Some(workbench::provider::ApprovalDecision {
                                    request_id: approval.request_id.clone(),
                                    approved,
                                });
                            }
                        }
                    });
                });
            }
        }

        if !queue.is_empty() {
            ui.separator();
            ui.label(RichText::new(format!("Queued prompts ({})", queue.len())).strong());
            egui::ScrollArea::vertical()
                .id_salt("queue_list")
                .max_height(130.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for item in &queue {
                        ui.horizontal_wrapped(|ui| {
                            let mut preview: String = item.prompt.chars().take(500).collect();
                            if item.prompt.chars().count() > 500 {
                                preview.push('…');
                            }
                            ui.label(preview);
                            if ui
                                .add_enabled(
                                    !self.busy("queue_remove"),
                                    egui::Button::new("Remove"),
                                )
                                .clicked()
                            {
                                remove_queue_id = Some(item.id);
                            }
                        });
                    }
                });
            if !running && !thread.archived {
                ui.label("Queued prompts run automatically after the current run, or start the next one now.");
            }
        }

        if !recent_runs.is_empty() {
            ui.separator();
            ui.label(RichText::new("Recent runs").strong());
            for run in &recent_runs {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("#{}", run.id));
                    ui.colored_label(status_color(&run.status), self.status_label(&run.status));
                    ui.label(format!("started {}", format_run_time(run.started_at)));
                    if let Some(ended) = run.ended_at {
                        ui.label(format!("ended {}", format_run_time(ended)));
                    }
                    if ui.small_button("Diff / restore").clicked() {
                        run_diff_clicked = Some(run.id);
                    }
                });
            }
        }
        if let Some(run_id) = run_diff_clicked {
            self.run_diff = None;
            self.run_diff_error = None;
            self.run_diff_for = Some((selected_id, run_id));
            self.fetch_run_diff(ctx, selected_id, run_id);
        }

        let mut toggled_messages: Vec<i64> = Vec::new();
        // The column width has to be known outside the scroll area's closure:
        // the "Scroll to end" pill is centred on the column.
        // T3 centres the content lane in the timeline's scroll container and
        // caps it at 46rem = 736px (index.css:143,1051-1057). The timeline
        // reserves a stable gutter on both sides (MessagesTimeline.tsx:1800).
        // Its CSS subtracts that same gutter from padding (ChatCanvas.tsx:135-137;
        // index.css:2815-2852), making the net inset 48px at this breakpoint.
        // The central panel has already taken 8px at each edge, so 40px more
        // per side reproduces T3's total inset. 980: 724 - 96 = 628px.
        let panel_left = ui.max_rect().left();
        let panel_w = ui.available_width();
        // T3's chatWidth setting: the reading lane widens to 980 px when the
        // user picks Wide, and stays at T3's 733 px lane otherwise.
        let lane_max = if self.desk.chat_width == "wide" {
            980.0
        } else {
            t3_theme::CONTENT_LANE_MAX
        };
        let col_w = (panel_w - 80.0).min(lane_max).max(320.0);
        let col_left = panel_left + (panel_w - col_w) * 0.5;
        let mut tr_sa = egui::ScrollArea::vertical()
            .id_salt("transcript")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            // T3's transcript is a web view: it never drags its content to
            // scroll. Leaving drag on also makes this area's background widget
            // take the press that belongs to a control inside it, so the
            // control sees hover but never a click.
            .scroll_source(egui::scroll_area::ScrollSource {
                drag: false,
                ..Default::default()
            });
        // A click on the pill asks for the end of the transcript; the request
        // is applied here, on the next frame, because the click is only known
        // after this scroll area has been laid out.
        {
            let req: f32 = ui
                .ctx()
                .data(|d| d.get_temp::<f32>(egui::Id::new("t3_scroll_end_req")))
                .unwrap_or(f32::NAN);
            if req.is_finite() {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(egui::Id::new("t3_scroll_end_req"), f32::NAN));
                tr_sa = tr_sa.vertical_scroll_offset(req);
            }
        }
        let mut image_reads = Vec::new();
        let tr_out = tr_sa
            .show(ui, |ui| {
                let Some(snapshot) = self
                    .snapshot
                    .as_ref()
                    .filter(|snapshot| snapshot.thread.id == selected_id)
                else {
                    return;
                };
                if snapshot.messages.is_empty() {
                    ui.label(self.tr("local.no_messages_yet"));
                    return;
                }
                // T3 reads in the same 733px column the composer uses, inset
                // from the panel edge; the transcript is not full bleed.
                ui.horizontal(|ui| {
                    ui.add_space((col_left - panel_left).max(0.0));
                    // T3's 733 px column is a maximum, not a constant: the
                    // width is derived above from the panel so a narrow window
                    // shrinks the column instead of running the card and the
                    // body text past the right edge (col-980).
                    ui.vertical(|ui| {
                        ui.set_max_width(col_w);
                        // T3's timeline starts 24 px into the scroll box:
                        // TIMELINE_LIST_HEADER `h-3 sm:h-4` = 16 px
                        // (MessagesTimeline.tsx:187) plus the user row's
                        // `pt-1 sm:pt-2` = 8 px (:1436).
                        ui.add_space(24.0);
                        // A failing turn is the one case where the provider's
                        // own stderr is the only explanation the user gets, so
                        // it is shown for that turn only.
                        let failing_from = snapshot
                            .messages
                            .iter()
                            .rposition(|m| m.role == "status" && m.text.starts_with("turn started"))
                            .filter(|start| {
                                snapshot.messages[start + 1..].iter().any(|m| {
                                    m.role == "status"
                                        && ((m.text.contains("exited with exit status:")
                                            && !m.text.contains("exit status: 0"))
                                            || m.text.contains("failed"))
                                })
                            });
                        // A failed turn's own error line already carries the
                        // stderr tail, so the per-line rows would repeat it.
                        let stderr_carried = failing_from
                            .map(|start| {
                                snapshot.messages[start + 1..]
                                    .iter()
                                    .any(|m| m.text.contains("; stderr: "))
                            })
                            .unwrap_or(false);
                        for (idx, message) in snapshot.messages.iter().enumerate() {
                            // T3's tool-call visibility. This build has two of
                            // T3's four modes: the transcript either shows the
                            // tool and status lines or hides them.
                            let is_tool_row = matches!(message.role.as_str(), "tool" | "status");
                            if is_tool_row && self.desk.tool_call_visibility == "hide_all" {
                                continue;
                            }
                            // The adapters forward each provider's stderr as a
                            // capped `stderr: ...` status row. That is process
                            // noise, not conversation: T3's timeline never shows
                            // it, and a first run reading codex's approval
                            // warnings as chat makes the app look unfinished.
                            // Other status rows (turn started/completed) stay.
                            if message.role == "status" && message.text.starts_with("stderr:") {
                                let in_failing_turn =
                                    failing_from.map(|start| idx > start).unwrap_or(false);
                                if !in_failing_turn || stderr_carried {
                                    continue;
                                }
                            }
                            let expanded = self.expanded_messages.contains(&message.id);
                            if Self::t3_message(
                                ui,
                                &message.images,
                                &self.message_images,
                                &mut image_reads,
                                &message.role,
                                &message.text,
                                message.id,
                                expanded,
                                message.created_at,
                            ) {
                                toggled_messages.push(message.id);
                            }
                            // Card bottom to the next message's first body
                            // ink: 52 px in T3's t3w8-1100x780 and 48 here at a
                            // 16 px gap, so the gap is 20. A work row that
                            // follows takes T3's `mt-1.5` instead, so a
                            // status badge sits under the message it
                            // describes rather than floating between two.
                            let next_is_work = snapshot
                                .messages
                                .get(idx + 1)
                                .filter(|next| {
                                    self.desk.tool_call_visibility != "hide_all"
                                        && matches!(next.role.as_str(), "tool" | "status")
                                })
                                .is_some_and(|next| {
                                    next.role == "tool" || !next.text.starts_with("stderr:")
                                });
                            ui.add_space(if next_is_work { 6.0 } else { 20.0 });
                        }
                    });
                });
            });

        if let Some(origin) = self.origin.clone() {
            for (message, position) in image_reads.into_iter().take(4_usize.saturating_sub(self.message_images_loading)) {
                // Insert a placeholder to avoid submitting the same request on successive frames.
                if self.message_images.contains_key(&(message, position)) { continue; }
                // Keep thumbnail textures bounded for very long threads.
                if self.message_images.len() >= 96 {
                    if let Some(stale) = self.message_images.iter().filter(|(key, value)| key.0.abs_diff(message) > 8 && !matches!(value, ImagePreview::Loading))
                        .max_by_key(|(key, _)| key.0.abs_diff(message)).map(|(key, _)| *key) {
                        self.message_images.remove(&stale);
                    }
                }
                self.message_images.insert((message, position), ImagePreview::Loading);
                self.message_images_loading += 1;
                self.spawn(ui.ctx(), Command::MessageImage {
                    origin: origin.clone(), token: self.token.clone(), workspace_epoch: self.workspace_epoch,
                    thread_id: selected_id, message, position,
                });
            }
        }
        if std::env::var_os("WB_SCROLL_DEBUG").is_some() {
            eprintln!(
                "transcript probe: off={:.1},{:.1} content={:.1}x{:.1} view={:.1},{:.1}-{:.1},{:.1}",
                tr_out.state.offset.x,
                tr_out.state.offset.y,
                tr_out.content_size.x,
                tr_out.content_size.y,
                tr_out.inner_rect.left(),
                tr_out.inner_rect.top(),
                tr_out.inner_rect.right(),
                tr_out.inner_rect.bottom()
            );
        }
        // "Scroll to end", measured off T3's wide-t3-table2: 107 x 22 px,
        // radius 11, centred on the transcript column, bottom edge 22 px above
        // the composer, page-colour fill with a hairline border and a soft
        // shadow, a chevron-down then the label at the 12 px medium face.
        // Visible exactly while the transcript is off the end.
        {
            let max_off = (tr_out.content_size.y - tr_out.inner_rect.height()).max(0.0);
            let off = tr_out.state.offset.y;
            let show_pill = off < max_off - 1.0;
            if std::env::var_os("WB_PILL_DEBUG").is_some() {
                eprintln!(
                    "pill probe: off={:.1} max={:.1} show={} view_bottom={:.1}",
                    off,
                    max_off,
                    show_pill,
                    tr_out.inner_rect.bottom()
                );
            }
            if show_pill {
                let composer_top = ui
                    .ctx()
                    .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("t3_composer_rect")))
                    .map_or(tr_out.inner_rect.bottom(), |r| r.top());
                let size = egui::vec2(107.0, 22.0);
                let centre = egui::pos2(col_left + col_w * 0.5, composer_top - 22.0 - 11.0);
                let rect = egui::Rect::from_center_size(centre, size);
                let resp = ui.interact(
                    rect,
                    egui::Id::new("t3_scroll_end_pill"),
                    egui::Sense::click(),
                );
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let painter = ui.painter();
                painter.rect_filled(
                    rect.translate(egui::vec2(0.0, 1.5)),
                    11.0,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 10),
                );
                painter.rect_filled(rect, 11.0, Color32::from_rgb(0xf0, 0xee, 0xee));
                painter.rect_filled(rect.shrink(1.0), 10.0, t3_theme::palette().page);
                let ink = Color32::from_rgb(27, 24, 24);
                let galley = painter.layout_no_wrap(
                    "Scroll to end".to_owned(),
                    t3_theme::medium(12.0),
                    ink,
                );
                let content_w = 10.0 + 6.0 + galley.size().x;
                let start_x = rect.center().x - content_w * 0.5;
                let mid_y = rect.center().y;
                let stroke = egui::Stroke::new(1.3, ink);
                let cx = start_x + 5.0;
                painter.line_segment(
                    [egui::pos2(cx - 4.0, mid_y - 2.0), egui::pos2(cx, mid_y + 2.0)],
                    stroke,
                );
                painter.line_segment(
                    [egui::pos2(cx, mid_y + 2.0), egui::pos2(cx + 4.0, mid_y - 2.0)],
                    stroke,
                );
                painter.galley(
                    egui::pos2(start_x + 16.0, mid_y - galley.size().y * 0.5),
                    galley,
                    ink,
                );
                if resp.clicked() {
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(egui::Id::new("t3_scroll_end_req"), max_off)
                    });
                }
            }
        }
        if std::env::var_os("WB_SHOWLESS_DEBUG").is_some() && !toggled_messages.is_empty() {
            eprintln!("toggle fired for {:?}", toggled_messages);
        }
        for message_id in toggled_messages {
            if !self.expanded_messages.remove(&message_id) {
                self.expanded_messages.insert(message_id);
            }
        }

        // Execute this frame's intents.
        if refresh_clicked {
            self.fetch_snapshot(ctx, selected_id);
        }
        if cancel_clicked {
            let mut spec = MutationSpec::new(MutationKind::Cancel);
            spec.thread_id = Some(selected_id);
            self.mutate(ctx, spec);
        }
        if guest_share_clicked {
            self.create_guest_share(ctx, selected_id);
        }
        if archive_clicked || restore_clicked {
            let mut spec = MutationSpec::new(if archive_clicked {
                MutationKind::Archive
            } else {
                MutationKind::Restore
            });
            spec.thread_id = Some(selected_id);
            // Archive asks the server for archived = true and Restore for
            // false. This used to be `spec.archived = restore_clicked`, which
            // sent false on every archive click: the button ran, the server
            // answered 200, and the thread stayed exactly where it was.
            spec.archived = !restore_clicked;
            self.mutate(ctx, spec);
        }
        if let Some(pinned) = pin_clicked {
            let mut spec = MutationSpec::new(MutationKind::Pin);
            spec.thread_id = Some(selected_id);
            spec.pinned = pinned;
            self.mutate(ctx, spec);
        }
        if queue_start_clicked {
            let mut spec = MutationSpec::new(MutationKind::QueueStart);
            spec.thread_id = Some(selected_id);
            self.mutate(ctx, spec);
        }
        if let Some(prompt_id) = remove_queue_id {
            let mut spec = MutationSpec::new(MutationKind::QueueRemove);
            spec.thread_id = Some(selected_id);
            spec.queue_prompt_id = Some(prompt_id);
            self.mutate(ctx, spec);
        }
        if save_settings_clicked {
            self.try_save_settings(ctx);
        }
        if let Some(decision) = approval_decision {
            let mut spec = MutationSpec::new(MutationKind::Approval);
            spec.thread_id = Some(selected_id);
            spec.approval = Some(decision);
            self.mutate(ctx, spec);
        }
    }

    fn ui_workspace_tab_strip(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        selected_id: i64,
        labels: bool,
        compact: bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            // T3's surface order: Terminal, Files, Diff, Pull request, Linked
            // items, each a glyph plus its label. Ours keeps Chat and Source
            // control at the end because those are Gravel surfaces.
            // The narrow panel carries only the five surfaces T3 has there;
            // Chat and Source control are Gravel surfaces and stay on the
            // workspace page strip.
            let mut tabs = vec![
                (WorkspaceTab::Terminal, Some(icons::PANEL_BOTTOM)),
                (WorkspaceTab::Files, Some(icons::FOLDER_OPEN)),
                (WorkspaceTab::Git, Some(icons::FILE_TEXT)),
                (WorkspaceTab::PullRequest, Some(icons::GIT_PULL_REQUEST)),
                (WorkspaceTab::LinkedItems, Some(icons::CIRCLE_DOT)),
            ];
            if !compact {
                tabs.push((WorkspaceTab::Chat, None));
                tabs.push((WorkspaceTab::SourceControl, None));
            }
            // With Chat selected the panel is showing Files, so Files is the
            // tab that reads as active there.
            let shown_tab = if compact && self.workspace_tab == WorkspaceTab::Chat {
                WorkspaceTab::Files
            } else {
                self.workspace_tab
            };
            for (tab, glyph) in tabs {
                let active = shown_tab == tab;
                // Literal labels: the i18n catalog has no entry for the
                // pull-request and linked-items keys, so the strip used to
                // render raw keys ("linked_items") next to real words.
                // T3's own catalog carries every label but "Linked items",
                // whose key does not exist upstream either, so that one stays
                // a literal rather than a raw key on the strip.
                let text = match tab {
                    WorkspaceTab::Terminal => self.tr("terminal"),
                    WorkspaceTab::Files => self.tr("files"),
                    WorkspaceTab::Git => self.tr("diff"),
                    WorkspaceTab::PullRequest => self.tr("pull_requests"),
                    WorkspaceTab::LinkedItems => "Linked items".to_owned(),
                    WorkspaceTab::Chat => self.tr("chat"),
                    WorkspaceTab::SourceControl => self.tr("source_control"),
                };
                let response = if labels {
                    // A nested horizontal layout claims whatever is left of the
                    // row, so the wrapped strip never wrapped and the last tab
                    // was clipped at the panel edge once the side pane narrowed
                    // the thread. Measuring the tab and allocating it at that
                    // width lets the wrap engage.
                    let font = ui
                        .style()
                        .text_styles
                        .get(&egui::TextStyle::Button)
                        .cloned()
                        .unwrap_or_else(|| egui::FontId::proportional(13.0));
                    let label_width = ui
                        .painter()
                        .layout_no_wrap(text.to_owned(), font, t3_theme::palette().text)
                        .size()
                        .x;
                    // The glyph, its 2 px gap and the label: the strip's own
                    // item spacing does the rest, so the tabs are no wider than
                    // they were before and still fit one row at full width.
                    let tab_width = label_width + if glyph.is_some() { 15.0 } else { 0.0 };
                    let height = ui.spacing().interact_size.y;
                    ui.allocate_ui_with_layout(
                        egui::vec2(tab_width, height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                        if let Some(glyph) = glyph {
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(13.0, 13.0), egui::Sense::hover());
                            icons::paint(
                                ui.painter(),
                                rect,
                                glyph,
                                if active {
                                    t3_theme::palette().text
                                } else {
                                    t3_theme::palette().text_muted
                                },
                                1.6,
                            );
                            ui.add_space(2.0);
                        }
                        let label = ui.selectable_label(active, text.as_str());
                        if std::env::var_os("WB_TABS_DEBUG").is_some() {
                            eprintln!(
                                "tab probe: {text} rect={:?} active={active} clicked={}",
                                label.rect,
                                label.clicked()
                            );
                        }
                        label.clicked()
                        },
                    )
                    .inner
                } else {
                    // The right panel is 280 px wide, so it carries the icons
                    // alone, the way T3 does in a narrow lane.
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
                    if active || resp.hovered() {
                        ui.painter().rect_filled(rect, 6.0, t3_theme::palette().chip);
                    }
                    if let Some(glyph) = glyph {
                        let icon_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(13.0, 13.0));
                        icons::paint(
                            ui.painter(),
                            icon_rect,
                            glyph,
                            if active {
                                t3_theme::palette().text
                            } else {
                                t3_theme::palette().text_muted
                            },
                            1.6,
                        );
                    } else {
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            &text[..1],
                            egui::FontId::proportional(11.0),
                            if active { t3_theme::palette().text } else { t3_theme::palette().text_muted },
                        );
                    }
                    resp.on_hover_text(text).clicked()
                };
                if response && !active {
                    if std::env::var_os("WB_EVENT_DEBUG").is_some() {
                        eprintln!("evt tab strip switched to {tab:?}");
                    }
                    self.workspace_tab = tab;
                    self.ensure_workspace_loaded(ctx, selected_id);
                }
            }
        });
    }

    fn ui_workspace_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        cwd: &str,
        archived: bool,
        running: bool,
        tab: WorkspaceTab,
    ) {
        match tab {
            WorkspaceTab::Chat => {}
            WorkspaceTab::Git => {
                egui::ScrollArea::vertical()
                    .id_salt("git_tab_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.ui_git_panel(ui, ctx, thread_id, cwd, archived, running);
                    });
            }
            WorkspaceTab::Files => {
                egui::ScrollArea::vertical()
                    .id_salt("files_tab_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.ui_files_panel(ui, ctx, thread_id, cwd, archived);
                    });
            }
            WorkspaceTab::Terminal => {
                self.ui_terminal_panel(ui, ctx, thread_id, cwd, archived);
            }
            WorkspaceTab::PullRequest => {
                egui::ScrollArea::vertical()
                    .id_salt("pull_tab_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.forge_reviews.is_empty() {
                            ui.label(
                                RichText::new("No open pull requests for this thread.")
                                    .size(type_scale::body())
                                    .color(t3_theme::palette().text_muted),
                            );
                        }
                        let project_id = self
                            .snapshot
                            .as_ref()
                            .map(|snapshot| snapshot.thread.project_id);
                        for review in self.forge_reviews.clone() {
                            ui.label(
                                RichText::new(format!("#{} {}", review.number, review.title))
                                    .font(t3_theme::medium(13.0)),
                            );
                            let mut parts: Vec<String> = Vec::new();
                            if !review.state.trim().is_empty() {
                                parts.push(review.state.clone());
                            }
                            if review.is_draft {
                                parts.push("draft".to_owned());
                            }
                            if !parts.is_empty() {
                                ui.label(
                                    RichText::new(parts.join(" \u{00b7} "))
                                        .size(type_scale::caption())
                                        .color(t3_theme::palette().text_muted),
                                );
                            }
                            // T3 opens a pull request's diff from this list;
                            // the patch comes from the server's own diff
                            // route, which the fixture answers with a canned
                            // two-file patch.
                            // The diff route wants the repository, and the
                            // review's own url carries it.
                            let repository = review
                                .url
                                .split("github.com/")
                                .nth(1)
                                .and_then(|rest| {
                                    let mut parts = rest.split('/');
                                    let owner = parts.next().unwrap_or_default();
                                    let repo = parts.next().unwrap_or_default();
                                    (!owner.is_empty() && !repo.is_empty())
                                        .then(|| format!("{owner}/{repo}"))
                                });
                            let open = self.pull_diff.as_ref().is_some_and(|(n, _)| *n == review.number);
                            if ui
                                .add_enabled(
                                    !self.busy("pull_diff") && project_id.is_some() && repository.is_some(),
                                    egui::Button::new(if open { "Refresh diff" } else { "Open diff" }),
                                )
                                .clicked()
                                && let (Some(project_id), Some(repository)) = (project_id, repository)
                            {
                                self.fetch_pull_diff(ctx, project_id, repository, review.number);
                            }
                            if open && let Some((_, patch)) = self.pull_diff.clone() {
                                ui.add_space(6.0);
                                ui_diff_block(ui, "pull_diff_block", &patch, 420.0);
                            }
                            ui.add_space(10.0);
                        }
                        if let Some(error) = self.pull_diff_error.clone() {
                            ui.label(
                                RichText::new(error).size(type_scale::small()).color(t3_theme::palette().text_muted),
                            );
                        }
                    });
            }
            WorkspaceTab::LinkedItems => {
                // T3 lists the issues actually linked to the thread, not the
                // repository's issue list, so this reads the link table.
                if !self.linked_issues_loaded {
                    self.linked_issues_loaded = true;
                    self.fetch_linked_issues(ctx);
                }
                egui::ScrollArea::vertical()
                    .id_salt("linked_tab_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.linked_issues.is_empty() {
                            ui.label(
                                RichText::new("No issues linked to this thread.")
                                    .size(type_scale::body())
                                    .color(t3_theme::palette().text_muted),
                            );
                        }
                        let rows = self.linked_issues.clone();
                        for issue in rows {
                            // A row measured to the clip edge puts its action
                            // column on the window border. Keep a gutter.
                            let row_width = (ui.available_width()
                                .min(ui.clip_rect().width())
                                - 16.0)
                                .max(240.0);
                            let (row, _) = ui.allocate_exact_size(
                                egui::vec2(row_width, 38.0),
                                egui::Sense::hover(),
                            );
                            // Painted text does not clip itself, so a long
                            // title ran past the panel edge here while the
                            // Issues lane ellipsized. Same treatment: one
                            // line, laid out to the action column, cut with
                            // an ellipsis.
                            let title_left = row.left() + 2.0;
                            let action_left = row.right() - ISSUE_ACTION_WIDTH;
                            let mut title_job = egui::text::LayoutJob::single_section(
                                format!("#{} {}", issue.key, issue.title),
                                egui::TextFormat {
                                    font_id: t3_theme::medium(13.0),
                                    color: t3_theme::palette().text,
                                    ..Default::default()
                                },
                            );
                            title_job.wrap.max_width = (action_left - 10.0) - title_left;
                            title_job.wrap.max_rows = 1;
                            title_job.wrap.overflow_character = Some('\u{2026}');
                            let title_galley = ui.painter().layout_job(title_job);
                            ui.painter().galley(
                                egui::pos2(title_left, row.min.y + 4.0),
                                title_galley,
                                t3_theme::palette().text,
                            );
                            let mut meta_job = egui::text::LayoutJob::single_section(
                                format!("{} {}", issue.tracker, issue.scope),
                                egui::TextFormat {
                                    font_id: egui::FontId::proportional(11.0),
                                    color: t3_theme::palette().text_muted,
                                    ..Default::default()
                                },
                            );
                            meta_job.wrap.max_width = (action_left - 10.0) - title_left;
                            meta_job.wrap.max_rows = 1;
                            meta_job.wrap.overflow_character = Some('\u{2026}');
                            let meta_galley = ui.painter().layout_job(meta_job);
                            ui.painter().galley(
                                egui::pos2(title_left, row.min.y + 21.0),
                                meta_galley,
                                t3_theme::palette().text_muted,
                            );
                            let unlink_rect = egui::Rect::from_min_max(
                                egui::pos2(action_left, row.center().y - 11.0),
                                egui::pos2(row.right() - 4.0, row.center().y + 11.0),
                            );
                            if ui
                                .put(
                                    unlink_rect,
                                    egui::Button::new(RichText::new("Unlink").size(type_scale::caption()))
                                        .frame(false),
                                )
                                .clicked()
                            {
                                self.unlink_issue_from_thread(ctx, thread_id, issue.id);
                            }
                        }
                    });
            }
            WorkspaceTab::SourceControl => {
                egui::ScrollArea::vertical()
                    .id_salt("source_control_tab_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.ui_source_control_panel(ui, ctx, thread_id, cwd, archived, running);
                    });
            }
        }
    }

    fn ui_git_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        cwd: &str,
        archived: bool,
        running: bool,
    ) {
        ui.label(RichText::new(self.tr("git")).strong());
        ui.label(format!("Working directory: {cwd}"));
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.ready() && !self.busy("git_view"),
                    egui::Button::new("Refresh Git status"),
                )
                .clicked()
            {
                self.fetch_git(ctx, thread_id);
            }
            if self.busy("git_view") {
                ui.spinner();
                ui.label("loading Git data…");
            }
            if self.busy("git_action") {
                ui.spinner();
                ui.label("Git action running…");
            }
        });
        if archived {
            ui.label("This thread is archived. Restore it before staging, committing, or pushing.");
        } else if running {
            ui.label("Wait for the current run to finish before staging, committing, or pushing.");
        }
        if let Some(output) = self.git_output.clone() {
            ui_code_block(
                ui,
                "git_action_output",
                "Last Git action output",
                &output,
                120.0,
            );
        }
        let Some(view) = self.git_view.clone() else {
            if self.git_thread == Some(thread_id) {
                ui.label("Git data could not be loaded. See the error above, then retry.");
            } else {
                ui.label("No Git data loaded yet.");
            }
            if ui
                .add_enabled(
                    self.ready() && !self.busy("git_view"),
                    egui::Button::new("Load Git status"),
                )
                .clicked()
            {
                self.fetch_git(ctx, thread_id);
            }
            return;
        };

        ui_code_block(ui, "git_status", "Working tree status", &view.status, 180.0);

        let actions_disabled = archived || running || !self.ready();
        ui.separator();
        ui.label(RichText::new("Stage, commit, push").strong());

        ui.label("Stage path");
        let stage_response = ui.add_enabled(
            !actions_disabled,
            egui::TextEdit::singleline(&mut self.git_stage_path).id_salt("git_stage_path")
                .hint_text("src/lib.rs")
                .desired_width(360.0),
        );
        let stage_entered = enter_pressed(ui, &stage_response);
        let stage_clicked = ui
            .add_enabled(
                !actions_disabled
                    && !self.git_stage_path.trim().is_empty()
                    && !self.busy("git_action"),
                egui::Button::new("Stage path"),
            )
            .clicked();
        if stage_clicked || (stage_entered && !actions_disabled) {
            self.try_git_stage(ctx);
        }
        // T3 offers both directions on a path; the same field serves both.
        if ui
            .add_enabled(
                !actions_disabled
                    && !self.git_stage_path.trim().is_empty()
                    && !self.busy("git_action"),
                egui::Button::new("Unstage path"),
            )
            .clicked()
        {
            self.try_git_unstage(ctx);
        }

        ui.label("Commit message (staged changes only)");
        ui.add_enabled(
            !actions_disabled,
            egui::TextEdit::multiline(&mut self.git_commit_message).id_salt("git_commit_message")
                .hint_text("Describe the staged changes")
                .desired_rows(2)
                .desired_width(520.0),
        );
        if ui
            .add_enabled(
                !actions_disabled
                    && !self.git_commit_message.trim().is_empty()
                    && !self.busy("git_action"),
                egui::Button::new("Commit staged changes"),
            )
            .clicked()
        {
            self.try_git_commit(ctx);
        }

        if ui
            .add_enabled(
                !actions_disabled && !self.busy("git_action"),
                egui::Button::new("Push branch"),
            )
            .clicked()
        {
            self.try_git_push(ctx);
        }

        ui.label("Branch");
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled(
                !actions_disabled,
                egui::TextEdit::singleline(&mut self.git_branch).id_salt("git_branch")
                    .hint_text("feature/my-branch")
                    .desired_width(360.0),
            );
            if ui
                .add_enabled(
                    !actions_disabled
                        && !self.git_branch.trim().is_empty()
                        && !self.busy("git_action"),
                    egui::Button::new("Switch branch"),
                )
                .clicked()
            {
                self.try_git_switch(ctx);
            }
            if ui
                .add_enabled(
                    !actions_disabled && !self.busy("git_action"),
                    egui::Button::new("List branches"),
                )
                .clicked()
            {
                self.try_git_branches(ctx);
            }
        });
        if !self.git_branch_list.trim().is_empty() {
            ui_code_block(ui, "git_branches", "Branches", &self.git_branch_list, 120.0);
        }

        ui_code_block(ui, "git_diff", "Diff", &view.diff, 260.0);
        ui_code_block(ui, "git_log", "Recent commits", &view.log, 140.0);
    }

    fn ui_files_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        cwd: &str,
        archived: bool,
    ) {
        ui.label(RichText::new(self.tr("files")).strong());
        ui.label(format!("Working directory: {cwd}"));
        let dirty = self.current_file_path.is_some()
            && self.current_file_text != self.current_file_loaded_text;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.ready() && !self.busy("files"),
                    egui::Button::new("Refresh listing"),
                )
                .clicked()
            {
                let path = self.files_path.clone();
                self.fetch_files(ctx, thread_id, path, false);
            }
            if self.busy("files") {
                ui.spinner();
                ui.label("loading…");
            }
        });

        ui.label(RichText::new(format!("Directory: {}", self.files_path)).monospace());
        ui.horizontal_wrapped(|ui| {
            match parent_path(&self.files_path) {
                Some(parent) => {
                    if ui
                        .add_enabled(
                            !dirty && self.ready() && !self.busy("files"),
                            egui::Button::new("Up to parent folder"),
                        )
                        .clicked()
                    {
                        self.fetch_files(ctx, thread_id, parent, false);
                    }
                }
                None => {
                    ui.label("Workspace root");
                }
            }
            let goto_response = ui.add(
                egui::TextEdit::singleline(&mut self.files_goto).id_salt("files_goto")
                    .hint_text("Open path, e.g. src/lib.rs")
                    .desired_width(320.0),
            );
            let goto_entered = enter_pressed(ui, &goto_response);
            let goto_clicked = ui
                .add_enabled(
                    !dirty
                        && self.ready()
                        && !self.busy("files")
                        && !self.files_goto.trim().is_empty(),
                    egui::Button::new("Open path"),
                )
                .clicked();
            if goto_clicked || (goto_entered && !dirty) {
                self.try_files_goto(ctx, thread_id);
            }
        });
        if dirty && let Some(path) = self.current_file_path.clone() {
            ui.colored_label(
                Color32::from_rgb(217, 119, 6),
                format!("Unsaved changes in {path} — Save or Reload before opening another file."),
            );
        }

        let entries = self.files_entries.clone();
        ui.label(RichText::new(format!("Entries ({})", entries.len())).strong());
        if entries.is_empty() && self.files_loaded_thread == Some(thread_id) {
            ui.label("This folder is empty.");
        }
        let mut clicked_entry: Option<(String, bool)> = None;
        egui::ScrollArea::vertical()
            .id_salt("files_entries")
            .max_height(210.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for entry in &entries {
                    let label = if entry.directory {
                        format!("{}/", entry.name)
                    } else {
                        entry.name.clone()
                    };
                    if ui
                        .add_enabled(!dirty && self.ready(), egui::Button::new(label))
                        .clicked()
                    {
                        clicked_entry = Some((entry.path.clone(), entry.directory));
                    }
                }
            });
        if let Some((path, is_directory)) = clicked_entry {
            self.fetch_files(ctx, thread_id, path, !is_directory);
        }

        ui.separator();
        match self.current_file_path.clone() {
            Some(path) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(path.clone()).strong());
                    if dirty {
                        ui.colored_label(Color32::from_rgb(217, 119, 6), "unsaved changes");
                    }
                    let save_clicked = ui
                        .add_enabled(
                            !archived
                                && dirty
                                && self.ready()
                                && !self.busy("file_save")
                                && self.current_file_text.len() <= MAX_FILE_SAVE_BYTES,
                            egui::Button::new("Save file"),
                        )
                        .clicked();
                    let reload_label = if dirty {
                        "Reload (discard changes)"
                    } else {
                        "Reload"
                    };
                    let reload_clicked = ui
                        .add_enabled(
                            self.ready() && !self.busy("files"),
                            egui::Button::new(reload_label),
                        )
                        .clicked();
                    if save_clicked {
                        self.try_save_current_file(ctx);
                    }
                    if reload_clicked {
                        self.fetch_files(ctx, thread_id, path.clone(), true);
                    }
                    if self.busy("file_save") {
                        ui.spinner();
                    }
                });
                if archived {
                    ui.label("This thread is archived. Restore it to edit and save files.");
                }
                ui.add_enabled(
                    !archived,
                    egui::TextEdit::multiline(&mut self.current_file_text)
                        .id_salt("file_editor")
                        .desired_rows(12)
                        .desired_width(f32::INFINITY)
                        .font(egui::FontId::monospace(13.0)),
                );
                let bytes = self.current_file_text.len();
                if bytes > MAX_FILE_SAVE_BYTES {
                    ui.colored_label(
                        Color32::from_rgb(220, 38, 38),
                        format!("{bytes} bytes — over the {MAX_FILE_SAVE_BYTES}-byte save limit."),
                    );
                } else {
                    ui.label(format!("{bytes} bytes"));
                }
                if let Some(message) = self.files_message.clone() {
                    ui.colored_label(Color32::from_rgb(22, 163, 74), message);
                }
            }
            None => {
                ui.label(
                    "Select a file above to read and edit it. Paths stay inside the \
                     workspace, and saving checks that the file has not changed \
                     since it was opened.",
                );
            }
        }
    }


    /// Draw the parsed grid at the panel's real size, and tell the PTY when
    /// that size changes so the shell lays out for the width it actually has.
    fn terminal_surface(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        running: bool,
    ) {
        let font = egui::FontId::monospace(12.0);
        let (cell_width, cell_height) = ui.fonts_mut(|fonts| {
            let galley = fonts.layout_no_wrap("M".to_owned(), font.clone(), egui::Color32::WHITE);
            (galley.size().x.max(1.0), fonts.row_height(&font))
        });
        let width = ui.available_width().max(cell_width * 20.0);
        // Fill the panel the way T3's drawer does, but keep room for the input
        // row and its note underneath, so the terminal can never push its own
        // controls off the page.
        let reserved = cell_height + 56.0;
        let height = (ui.available_height() - reserved).max(cell_height * 8.0);
        let cols = ((width / cell_width).floor() as i64).clamp(20, 500) as u16;
        let rows = ((height / cell_height).floor() as i64).clamp(4, 500) as u16;

        if let Some(grid) = self.terminal_grid.as_mut() {
            grid.resize(rows, cols);
        }
        // The grid is the authority on its own size; the shell hears about a
        // change once, not on every frame.
        if running && self.terminal_sent_size != Some((rows, cols)) {
            self.terminal_sent_size = Some((rows, cols));
            let mut spec = WorkspaceSpec::new(WorkspaceKind::TerminalResize, thread_id);
            spec.terminal_rows = rows;
            spec.terminal_columns = cols;
            self.workspace_mutate(ctx, spec);
        }

        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        if response.clicked() {
            response.request_focus();
        }
        let painter = ui.painter_at(rect);
        let pal = t3_theme::palette();
        painter.rect_filled(rect, 4.0, pal.page);

        // Read the cells out of the grid before touching the app again: the
        // key handling below needs a mutable borrow, so the grid borrow ends
        // here.
        let mut cells: Vec<(f32, f32, String, egui::Color32)> = Vec::new();
        let mut cursor = None;
        if let Some(grid) = self.terminal_grid.as_ref() {
            let screen = grid.parser.screen();
            for row in 0..rows {
                let y = rect.top() + f32::from(row) * cell_height;
                for col in 0..cols {
                    let Some(cell) = screen.cell(row, col) else {
                        continue;
                    };
                    if !cell.has_contents() {
                        continue;
                    }
                    cells.push((
                        rect.left() + f32::from(col) * cell_width,
                        y,
                        cell.contents(),
                        terminal_color(cell.fgcolor(), &pal),
                    ));
                }
            }
            if !screen.hide_cursor() && running {
                let (cursor_row, cursor_col) = screen.cursor_position();
                if cursor_row < rows && cursor_col < cols {
                    cursor = Some((
                        rect.left() + f32::from(cursor_col) * cell_width,
                        rect.top() + f32::from(cursor_row) * cell_height,
                    ));
                }
            }
        }
        for (x, y, text, color) in cells {
            painter.text(
                egui::pos2(x, y),
                egui::Align2::LEFT_TOP,
                text,
                font.clone(),
                color,
            );
        }
        if let Some((x, y)) = cursor {
            painter.rect_filled(
                egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cell_width, cell_height)),
                1.0,
                pal.text.gamma_multiply(0.35),
            );
        }

        // Clicking the grid moves the keyboard into the terminal, the way a
        // real terminal works: keys go to the shell byte for byte, so there is
        // one place that holds focus rather than two.
        if response.has_focus() && running {
            let mut bytes = String::new();
            ui.input(|input| {
                for event in &input.events {
                    match event {
                        egui::Event::Text(text) => bytes.push_str(text),
                        egui::Event::Key {
                            key,
                            pressed: true,
                            modifiers,
                            ..
                        } => {
                            if modifiers.ctrl && *key == egui::Key::C {
                                bytes.push('\u{3}');
                            } else if let Some(sequence) = terminal_key_bytes(*key) {
                                bytes.push_str(sequence);
                            }
                        }
                        _ => {}
                    }
                }
            });
            if !bytes.is_empty() {
                self.terminal_pending_keys.push_str(&bytes);
            }
        }
    }

    fn ui_terminal_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        cwd: &str,
        archived: bool,
    ) {
        ui.label(RichText::new(self.tr("terminal")).strong());
        ui.label(format!("Working directory: {cwd}"));

        let session = self.terminal_session.clone();
        let running = session.as_ref().is_some_and(|shell| shell.running);
        let has_session = session.is_some();

        ui.horizontal_wrapped(|ui| {
            if running {
                ui.colored_label(status_color("running"), "Running");
            } else if has_session {
                ui.colored_label(
                    Color32::from_rgb(217, 119, 6),
                    "Shell exited — output retained",
                );
            } else {
                ui.label("No terminal session open");
            }
            if self.busy("terminal_get") {
                ui.spinner();
                ui.label("loading output…");
            }
            if self.busy("terminal_session") {
                ui.spinner();
                ui.label("working…");
            }
        });

        ui.horizontal_wrapped(|ui| {
            if !running {
                let label = if has_session {
                    "Open new terminal"
                } else {
                    "Open terminal"
                };
                if ui
                    .add_enabled(
                        !archived && self.ready() && !self.busy("terminal_session"),
                        egui::Button::new(label),
                    )
                    .clicked()
                {
                    self.try_terminal_open(ctx);
                }
            }
            if has_session {
                if ui
                    .add_enabled(
                        self.ready() && !self.busy("terminal_get"),
                        egui::Button::new("Refresh output"),
                    )
                    .clicked()
                {
                    self.fetch_terminal(ctx, thread_id);
                }
                if ui
                    .add_enabled(
                        self.ready() && !self.busy("terminal_session"),
                        egui::Button::new("Close terminal"),
                    )
                    .clicked()
                {
                    self.try_terminal_close(ctx);
                }
            }
        });
        if has_session && !running {
            ui.label("Opening a new terminal discards the exited session's output.");
        }
        if archived {
            ui.label("This thread is archived. Restore it to open or use a terminal (closing still works).");
        }

        ui.label(RichText::new("Terminal output").strong());
        if has_session {
            self.terminal_surface(ui, ctx, thread_id, running);
            ui.label("Output refreshes automatically while the shell is running.");
        } else if self.terminal_loaded_thread == Some(thread_id) {
            ui.label("Terminal closed. Open a terminal to start a fresh shell.");
        } else {
            ui.label("No terminal session loaded yet.");
        }

        if running && !archived {
            ui.horizontal_wrapped(|ui| {
                let input_response = ui.add(
                    egui::TextEdit::singleline(&mut self.terminal_input).id_salt("terminal_input")
                        .hint_text("Command for the shell (Enter sends)")
                        .desired_width(420.0),
                );
                let input_entered = enter_pressed(ui, &input_response);
                let send_clicked = ui
                    .add_enabled(
                        self.ready()
                            && !self.busy("terminal_session")
                            && !self.terminal_input.is_empty(),
                        egui::Button::new("Send input"),
                    )
                    .clicked();
                if send_clicked || input_entered {
                    self.try_terminal_input(ctx);
                }
                if ui
                    .add_enabled(
                        self.ready() && !self.busy("terminal_session"),
                        egui::Button::new("Interrupt (Ctrl+C)"),
                    )
                    .clicked()
                {
                    self.try_terminal_interrupt(ctx);
                }
            });
        } else if running {
            ui.label("Restore the thread to send input to the terminal.");
        }

        ui.separator();
        ui.label(RichText::new("One-off command").strong());
        ui.label(
            "Runs through the shell in the workspace with stdin closed (server timeout 60 \
             seconds). Only run commands you enter here.",
        );
        ui.add_enabled(
            !archived,
            egui::TextEdit::multiline(&mut self.terminal_command).id_salt("terminal_command")
                .hint_text("e.g. cargo test --quiet")
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !archived
                        && self.ready()
                        && !self.busy("terminal_command")
                        && !self.terminal_command.trim().is_empty(),
                    egui::Button::new("Run one-off command"),
                )
                .clicked()
            {
                self.try_terminal_command(ctx);
            }
            if self.busy("terminal_command") {
                ui.spinner();
                ui.label("running…");
            }
        });
        if let Some(output) = self.terminal_command_output.clone() {
            ui_code_block(
                ui,
                "terminal_command_output",
                "One-off output",
                &output,
                220.0,
            );
        }
    }

    fn ui_source_control_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        thread_id: i64,
        cwd: &str,
        archived: bool,
        running: bool,
    ) {
        ui.label(RichText::new(self.tr("source_control")).strong());
        ui.label(format!("Working directory: {cwd}"));
        ui.label(
            "Issue and pull/merge request lists and creation use the server's generic \
            forge routes (GitHub, or a detected GitLab/Forgejo remote).",
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.ready() && !self.busy("forge_list"),
                    egui::Button::new("Refresh lists"),
                )
                .clicked()
            {
                self.fetch_forge(ctx, thread_id);
            }
            if self.busy("forge_list") {
                ui.spinner();
                ui.label("loading from the forge…");
            }
        });
        if let Some(created) = self.forge_created_url.clone() {
            forge_link(ui, &created, "Open created item".into());
        }

        let Some(info) = self.forge_info.clone() else {
            ui.label("Forge details not loaded yet. Click Refresh lists.");
            return;
        };
        let item_label = if info.is_merge_request() {
            "merge request"
        } else {
            "pull request"
        };
        let items_label = if info.is_merge_request() {
            "Merge requests".to_string()
        } else {
            self.tr("pull_requests")
        };
        let mut forge_line = info.label().to_owned();
        if let Some(host) = &info.host {
            forge_line.push_str(&format!(" · {host}"));
        }
        if let Some(repository) = &info.repository {
            forge_line.push_str(&format!(" · {repository}"));
        }
        ui.label(format!("Forge: {forge_line}"));

        ui.label(RichText::new(&items_label).strong());
        if let Some(error) = self.forge_reviews_error.clone() {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not list {items_label}: {error}"),
            );
        } else if self.forge_loaded_thread == Some(thread_id) {
            if self.forge_reviews.is_empty() {
                ui.label(format!("No open {item_label}s."));
            }
            for review in &self.forge_reviews {
                ui.vertical(|ui| {
                    forge_link(
                        ui,
                        &review.url,
                        format!("#{} {}", review.number, review.title),
                    );
                    let mut parts: Vec<String> = Vec::new();
                    if !review.state.trim().is_empty() {
                        parts.push(review.state.clone());
                    }
                    if review.is_draft {
                        parts.push("draft".to_owned());
                    }
                    if let (Some(head), Some(base)) = (&review.head_ref_name, &review.base_ref_name)
                    {
                        parts.push(format!("{head} → {base}"));
                    }
                    if !review.labels.is_empty() {
                        parts.push(review.labels.join(", "));
                    }
                    if !parts.is_empty() {
                        ui.label(parts.join(" · "));
                    }
                });
            }
        } else {
            ui.label("Not loaded yet — click Refresh lists.");
        }

        ui.label(RichText::new(self.tr("issues")).strong());
        if let Some(error) = self.forge_issues_error.clone() {
            ui.colored_label(
                Color32::from_rgb(220, 38, 38),
                format!("Could not list issues: {error}"),
            );
        } else if self.forge_loaded_thread == Some(thread_id) {
            if self.forge_issues.is_empty() {
                ui.label("No open issues.");
            }
            for issue in &self.forge_issues {
                ui.vertical(|ui| {
                    forge_link(ui, &issue.url, format!("#{} {}", issue.number, issue.title));
                    let mut parts: Vec<String> = Vec::new();
                    if !issue.state.trim().is_empty() {
                        parts.push(issue.state.clone());
                    }
                    if !issue.labels.is_empty() {
                        parts.push(issue.labels.join(", "));
                    }
                    if !issue.assignees.is_empty() {
                        parts.push(format!("assignees: {}", issue.assignees.join(", ")));
                    }
                    if !parts.is_empty() {
                        ui.label(parts.join(" · "));
                    }
                });
            }
        } else {
            ui.label("Not loaded yet — click Refresh lists.");
        }

        ui.separator();
        if archived || running {
            ui.label(
                "Creating an issue or review requires an active thread with no run in \
                 progress. Restore/finish first, then come back here.",
            );
            return;
        }

        ui.label(RichText::new(format!("Create a {item_label}")).strong());
        ui.label("Push the topic branch first (see the Git tab).");
        ui.label(self.tr("title"));
        ui.add(
            egui::TextEdit::singleline(&mut self.forge_review_title).id_salt("forge_review_title").desired_width(f32::INFINITY),
        );
        ui.label("Description");
        ui.add(
            egui::TextEdit::multiline(&mut self.forge_review_body).id_salt("forge_review_body")
                .desired_rows(4)
                .desired_width(f32::INFINITY),
        );
        ui.label("Base branch (optional — repository default)");
        ui.add(egui::TextEdit::singleline(&mut self.forge_review_base).id_salt("forge_review_base").desired_width(280.0));
        ui.checkbox(&mut self.forge_review_draft, "Draft");
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.forge_review_title.trim().is_empty()
                        && self.ready()
                        && !self.busy("forge_review"),
                    egui::Button::new(format!("Create {item_label}")),
                )
                .clicked()
            {
                self.try_forge_create_review(ctx);
            }
            if self.busy("forge_review") {
                ui.spinner();
                ui.label("creating…");
            }
        });

        ui.separator();
        ui.label(RichText::new("Create an issue").strong());
        ui.label(self.tr("title"));
        ui.add(
            egui::TextEdit::singleline(&mut self.forge_issue_title).id_salt("forge_issue_title").desired_width(f32::INFINITY),
        );
        ui.label("Description");
        ui.add(
            egui::TextEdit::multiline(&mut self.forge_issue_body).id_salt("forge_issue_body")
                .desired_rows(4)
                .desired_width(f32::INFINITY),
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.forge_issue_title.trim().is_empty()
                        && self.ready()
                        && !self.busy("forge_issue"),
                    egui::Button::new("Create issue"),
                )
                .clicked()
            {
                self.try_forge_create_issue(ctx);
            }
            if self.busy("forge_issue") {
                ui.spinner();
                ui.label("creating…");
            }
        });
    }

/// T3's filled action button: accent fill, white label, 26px tall. Drawn by
/// hand because egui's Button lets the widget visuals override the fill.
fn t3_accent_button(ui: &mut egui::Ui, label: &str, pal: &t3_theme::Palette) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), t3_theme::medium(12.0), pal.accent_text);
    let size = egui::vec2(galley.size().x + 20.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let fill = if response.hovered() {
        pal.accent_hover
    } else {
        pal.accent
    };
    ui.painter().rect_filled(rect, egui::CornerRadius::same(6), fill);
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        pal.accent_text,
    );
    response
}

    /// T3's provider toast: it appears over the thread when no provider can
    /// actually start, offers the setup action, and can be dismissed. Both the
    /// label and the decision come from the server's provider list.
    fn ui_toast(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.toast_dismissed || self.providers.is_empty() {
            return;
        }
        if self.providers.iter().any(|provider| provider.available) {
            return;
        }
        let Some(provider) = self.providers.iter().find(|provider| !provider.available).cloned() else {
            return;
        };
        let pal = t3_theme::palette();
        let area = ui.max_rect();
        let width = 480.0;
        let mut dismissed = false;
        let mut open_setup = false;
        egui::Area::new(egui::Id::new("t3_provider_toast"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(area.center().x - width / 2.0, area.top() + 15.0))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(t3_theme::hairline(&pal))
                    .corner_radius(egui::CornerRadius::same(10))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 2],
                        blur: 12,
                        spread: 0,
                        color: Color32::from_black_alpha(20),
                    })
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.set_width(width - 28.0);
                        ui.horizontal(|ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                            icons::paint(ui.painter(), icon_rect, icons::INFO, pal.text_muted, 2.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(if self.environment_label.is_empty() {
                                        format!("{} is not set up", provider.label)
                                    } else {
                                        format!(
                                            "{} is not set up on {}",
                                            provider.label, self.environment_label
                                        )
                                    })
                                        .font(t3_theme::medium(13.0))
                                        .color(pal.text),
                                );
                                ui.label(
                                    RichText::new("Install it and sign in. It takes about a minute.")
                                        .size(type_scale::body())
                                        .color(pal.text_muted),
                                );
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if icons::button(ui, icons::X, 13.0, pal.text_muted).clicked() {
                                    dismissed = true;
                                }
                                let action =
                                    Self::t3_accent_button(ui, &format!("Set up {}", provider.label), &pal);
                                if action.clicked() {
                                    open_setup = true;
                                }
                            });
                        });
                    });
            });
        if dismissed {
            self.toast_dismissed = true;
        }
        if open_setup {
            self.settings_provider = provider.id.clone();
            self.thread_menu_open = true;
        }
    }

    /// T3's `persistComposerContextStrip`. Once a thread has started, the branch
    /// and the working directory stay under the composer, so the place a prompt
    /// will run is visible where the prompt is written instead of only in the
    /// header. Nothing is drawn before the thread has a run to its name.
    /// The command the server's keybinding table assigns to the keys pressed
    /// this frame, if any. The Keybindings page lists this same table, so the
    /// page and the behaviour cannot drift apart.
    fn shortcut_command(&self, ctx: &egui::Context) -> Option<String> {
        if self.keybindings.is_empty() {
            return None;
        }
        let mut pressed: Vec<(&'static str, bool, bool, bool)> = Vec::new();
        let mut matches: Vec<String> = Vec::new();
        ctx.input(|input| {
            for event in &input.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                {
                    pressed.push((
                        shortcut_key_name(*key),
                        modifiers.command,
                        modifiers.shift,
                        modifiers.alt,
                    ));
                }
            }
        });
        for (name, module, shift, alt) in pressed {
            if name.is_empty() {
                continue;
            }
            // Every binding this loop can match is a platform-modifier
            // command (`!flag("modKey")` below rejects the rest), so the press
            // has to carry that modifier. Comparing only the key is how typing
            // a "d" in the composer fired `diff.toggle` and moved the
            // workspace to Diff under the draft: the letter reached the text
            // field and the shortcut table in the same frame. The table's own
            // `modKey` flag says what the binding is, not what was pressed.
            if !module {
                continue;
            }
            for entry in &self.keybindings {
                let Some(shortcut) = entry.get("shortcut") else {
                    continue;
                };
                let key = shortcut.get("key").and_then(|v| v.as_str()).unwrap_or_default();
                let flag = |field: &str| {
                    shortcut.get(field).and_then(|v| v.as_bool()).unwrap_or(false)
                };
                // Only the platform-modifier form is matched here; the table's
                // explicit ctrl/meta variants belong to panels this build does
                // not draw.
                if key != name
                    || !flag("modKey")
                    || flag("ctrlKey")
                    || flag("metaKey")
                    || flag("shiftKey") != shift
                    || flag("altKey") != alt
                {
                    continue;
                }
                if let Some(command) = entry.get("command").and_then(|v| v.as_str()) {
                    matches.push(command.to_owned());
                }
            }
        }
        if matches.is_empty() {
            return None;
        }
        // Several commands can share a key: T3 resolves them by context, so a
        // terminal split and a diff toggle are both Mod+D. The terminal's own
        // commands win while the terminal is showing, and everything else wins
        // elsewhere - the same rule, one level simpler.
        let terminal = self.workspace_tab == WorkspaceTab::Terminal;
        matches
            .iter()
            .find(|command| command.starts_with("terminal.") == terminal)
            .or_else(|| matches.first())
            .cloned()
    }

    /// Act on a keybinding. Commands whose surface this build does not draw are
    /// ignored rather than half-done.
    fn run_shortcut(&mut self, ctx: &egui::Context, command: &str) {
        let tabs = [
            WorkspaceTab::Chat,
            WorkspaceTab::Git,
            WorkspaceTab::Files,
            WorkspaceTab::Terminal,
            WorkspaceTab::SourceControl,
            WorkspaceTab::PullRequest,
            WorkspaceTab::LinkedItems,
        ];
        let step = |current: WorkspaceTab, forward: bool| {
            let index = tabs.iter().position(|tab| *tab == current).unwrap_or(0);
            let next = if forward {
                (index + 1) % tabs.len()
            } else {
                (index + tabs.len() - 1) % tabs.len()
            };
            tabs[next]
        };
        match command {
            "sidebar.toggle" => self.sidebar_visible = !self.sidebar_visible,
            "terminal.toggle" => {
                self.workspace_tab = if self.workspace_tab == WorkspaceTab::Terminal {
                    WorkspaceTab::Chat
                } else {
                    WorkspaceTab::Terminal
                };
            }
            "diff.toggle" => {
                self.workspace_tab = if self.workspace_tab == WorkspaceTab::Git {
                    WorkspaceTab::Chat
                } else {
                    WorkspaceTab::Git
                };
            }
            "workspace.focusNext" => self.workspace_tab = step(self.workspace_tab, true),
            "workspace.focusPrevious" => self.workspace_tab = step(self.workspace_tab, false),
            "navigation.back" if self.thread_history_index > 0 => {
                self.thread_history_index -= 1;
                if let Some(&id) = self.thread_history.get(self.thread_history_index) {
                    self.open_thread(ctx, id);
                }
            }
            "navigation.forward" if self.thread_history_index + 1 < self.thread_history.len() => {
                self.thread_history_index += 1;
                if let Some(&id) = self.thread_history.get(self.thread_history_index) {
                    self.open_thread(ctx, id);
                }
            }
            _ => return,
        }
        if std::env::var_os("WB_KEYS_DEBUG").is_some() {
            eprintln!("keys: {command}");
        }
        ctx.request_repaint();
    }

    /// T3's composer `/` menu. Only commands this build can actually carry out
    /// are listed: `/model` opens the composer's own model picker, `/clear`
    /// empties the prompt, and `/side` splits a side chat off the thread in view
    /// and opens it. The provider's own commands come from the snapshot.
    fn ui_composer_slash_menu(&mut self, ctx: &egui::Context, editor: egui::Rect) {
        let Some((start, query)) = mention_token(&self.composer, '/') else {
            return;
        };
        // Only at the start of the prompt, the way T3 treats a slash command:
        // a `/` inside a sentence is a path, not a command.
        if start != 0 {
            return;
        }
        if !self.composer_edit_focused {
            let stored = ctx.data(|d| {
                d.get_temp::<egui::Rect>(egui::Id::new("composer_slash_menu_rect"))
            });
            let hovering = ctx
                .pointer_hover_pos()
                .is_some_and(|pointer| stored.is_some_and(|rect| rect.contains(pointer)));
            if !hovering {
                return;
            }
        }
        let query = query.to_lowercase();
        let commands = [
            ("model", "Choose the model this thread runs on."),
            ("clear", "Clear the prompt."),
            ("side", "Open a side chat of this thread."),
        ];
        // T3's `showSkillsInSlashMenu`: skills always answer `$`, and this
        // adds them to `/` as well when the row is on. The list is fetched by
        // the `$` menu, so opening `/` first has to ask for it too.
        if self.desk.skills_in_slash_menu && !self.skills_fetched && !self.busy("skills") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("skills");
                self.spawn(
                    ctx,
                    Command::Skills {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        let skills: Vec<(String, String)> = if self.desk.skills_in_slash_menu {
            self.skills
                .iter()
                .map(|skill| (skill.name.clone(), skill.description.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let matches_query = |name: &str, description: &str| {
            query.is_empty() || name.contains(&query) || description.to_lowercase().contains(&query)
        };
        // The provider's own commands come first, the way T3 lists them: they
        // are the runtime's, not this app's.
        let provider_commands: Vec<(String, String)> = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == self.selected_thread.unwrap_or(-1))
            .map(|snapshot| {
                snapshot
                    .commands
                    .iter()
                    .map(|command| (command.name.clone(), command.description.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut matches: Vec<(&str, &str, bool)> = provider_commands
            .iter()
            .filter(|(name, description)| matches_query(name, description))
            .map(|(name, description)| (name.as_str(), description.as_str(), false))
            .collect();
        matches.extend(
            commands
                .iter()
                .filter(|(name, description)| matches_query(name, description))
                .map(|(name, description)| (*name, *description, false)),
        );
        for (name, description) in &skills {
            if matches_query(name, description) {
                matches.push((name.as_str(), description.as_str(), true));
            }
        }
        if matches.is_empty() {
            return;
        }
        let pal = t3_theme::palette();
        let mut picked: Option<(&str, bool)> = None;
        let height = 12.0 + matches.len() as f32 * 29.0;
        let area = egui::Area::new(egui::Id::new("composer_slash_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(editor.left(), editor.top() - 8.0 - height))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.hairline))
                    .corner_radius(egui::CornerRadius::same(pal.radius_card))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(320.0);
                        for (name, description, is_skill) in &matches {
                            let shown = if *is_skill {
                                format!("${name}")
                            } else {
                                format!("/{name}")
                            };
                            let response = ui.add(
                                egui::Button::new(
                                    RichText::new(shown).size(type_scale::meta()).color(pal.text),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE)
                                .min_size(egui::vec2(ui.available_width(), 0.0)),
                            );
                            if response.clicked() {
                                picked = Some((*name, *is_skill));
                            }
                            ui.label(
                                RichText::new(*description).size(type_scale::caption()).color(pal.text_muted),
                            );
                            ui.add_space(2.0);
                        }
                    });
            });
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("composer_slash_menu_rect"), area.response.rect)
        });
        if let Some((name, is_skill)) = picked {
            self.composer.clear();
            if is_skill {
                // A skill chosen from `/` is written the way `$` writes it.
                self.composer = format!("${name} ");
            } else {
                match name {
                    "model" => self.model_picker_open = true,
                    "clear" => {}
                    "side" => self.open_side(ctx),
                    _ => self.composer = format!("/{name} "),
                }
            }
        }
    }

    /// T3's composer `@` menu: typing `@` lists the thread's files and picking
    /// one writes its path into the prompt. The list is the thread's own working
    /// directory, read once per thread through the Files tab's route.
    /// The paperclip's picker: the thread workspace's files, from the same
    /// listing the `@` menu reads. Picking one fetches its text and stages it.
    fn ui_composer_attach_menu(&mut self, ctx: &egui::Context, editor: egui::Rect) {
        if !self.composer_attach_open {
            return;
        }
        let Some(thread_id) = self.selected_thread else {
            self.composer_attach_open = false;
            return;
        };
        if (!self.composer_files_fetched || self.composer_files_thread != Some(thread_id))
            && !self.busy("files")
            && let Some(origin) = self.origin.clone()
        {
            self.pending.insert("files");
            self.spawn(
                ctx,
                Command::Files {
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    path: String::new(),
                },
            );
        }
        let files: Vec<FileEntryData> = self
            .composer_files_list
            .iter()
            .filter(|entry| !entry.directory)
            .take(10)
            .cloned()
            .collect();
        let pal = t3_theme::palette();
        let mut picked: Option<String> = None;
        let height = 14.0 + files.len().max(1) as f32 * 22.0;
        let area = egui::Area::new(egui::Id::new("composer_attach_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(editor.left(), editor.top() - 8.0 - height))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.hairline))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(300.0);
                        if files.is_empty() {
                            ui.label(
                                RichText::new("No files in this thread's workspace.")
                                    .size(type_scale::small())
                                    .color(pal.text_muted),
                            );
                        }
                        for entry in &files {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(&entry.path)
                                            .size(type_scale::small())
                                            .color(pal.text),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                picked = Some(entry.path.clone());
                            }
                        }
                    });
            });
        if let Some(path) = picked {
            if self.busy("send") || self.composer_image_pending { return; }
            if is_composer_image_path(&path) {
                if let Some(origin) = self.origin.clone() {
                    self.composer_image_pending = true;
                    self.spawn(ctx, Command::LoadComposerImage {
                        origin, token: self.token.clone(), workspace_epoch: self.workspace_epoch, path, thread_id,
                    });
                }
            } else {
                self.composer_attach_pending = Some(path.clone());
                self.fetch_files(ctx, thread_id, path, true);
            }
            self.composer_attach_open = false;
            return;
        }
        if !self.composer_attach_armed {
            self.composer_attach_armed = true;
            return;
        }
        let inside = ctx
            .pointer_hover_pos()
            .is_some_and(|pointer| area.response.rect.contains(pointer));
        if (ctx.input(|input| input.pointer.any_click()) && !inside)
            || ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.composer_attach_open = false;
        }
    }

    fn ui_composer_files_menu(&mut self, ctx: &egui::Context, editor: egui::Rect) {
        let Some(thread_id) = self.selected_thread else {
            return;
        };
        let Some((start, query)) = mention_token(&self.composer, '@') else {
            return;
        };
        if !self.composer_edit_focused {
            let stored = ctx.data(|d| {
                d.get_temp::<egui::Rect>(egui::Id::new("composer_files_menu_rect"))
            });
            let hovering = ctx
                .pointer_hover_pos()
                .is_some_and(|pointer| stored.is_some_and(|rect| rect.contains(pointer)));
            if !hovering {
                return;
            }
        }
        if self.composer_files_thread != Some(thread_id) {
            self.composer_files_sub.clear();
            self.composer_files_sub_dir.clear();
        }
        if (!self.composer_files_fetched || self.composer_files_thread != Some(thread_id))
            && !self.busy("files")
            && let Some(origin) = self.origin.clone()
        {
            self.pending.insert("files");
            self.spawn(
                ctx,
                Command::Files {
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    path: String::new(),
                },
            );
        }
        let query = query.to_lowercase();
        // T3's `@` menu walks the tree: everything up to and including the last
        // `/` names the directory to list, and the part after it filters what is
        // in there. A typed path the menu has not read yet is fetched the way
        // the root listing is.
        let (dir, leaf) = match query.rfind('/') {
            Some(index) => (query[..=index].to_owned(), query[index + 1..].to_owned()),
            None => (String::new(), query.clone()),
        };
        if !dir.is_empty()
            && self.composer_files_sub_dir != dir
            && !self.busy("files")
            && let Some(origin) = self.origin.clone()
        {
            self.pending.insert("files");
            self.spawn(
                ctx,
                Command::Files {
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    path: dir.clone(),
                },
            );
        }
        let listing = if dir.is_empty() {
            &self.composer_files_list
        } else {
            &self.composer_files_sub
        };
        let matches: Vec<FileEntryData> = listing
            .iter()
            .filter(|entry| !entry.name.starts_with('.'))
            .filter(|entry| leaf.is_empty() || entry.name.to_lowercase().contains(&leaf))
            .take(8)
            .cloned()
            .collect();
        if matches.is_empty() {
            return;
        }
        let pal = t3_theme::palette();
        let mut picked: Option<(String, bool)> = None;
        let height = 12.0 + matches.len() as f32 * 22.0;
        let area = egui::Area::new(egui::Id::new("composer_files_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(editor.left(), editor.top() - 8.0 - height))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.hairline))
                    .corner_radius(egui::CornerRadius::same(pal.radius_card))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(320.0);
                        for entry in &matches {
                            let label = if entry.directory {
                                format!("{}/", entry.name)
                            } else {
                                entry.path.clone()
                            };
                            let response = ui.add(
                                egui::Button::new(
                                    RichText::new(label).size(type_scale::meta()).color(pal.text),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE)
                                .min_size(egui::vec2(ui.available_width(), 0.0)),
                            );
                            if response.clicked() {
                                picked = Some((entry.path.clone(), entry.directory));
                            }
                        }
                    });
            });
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("composer_files_menu_rect"), area.response.rect)
        });
        if let Some((path, directory)) = picked {
            if directory {
                // A directory is a step, not a choice: it stays inside the
                // token with a trailing slash so the menu lists what is under
                // it, the way T3's `@` picker walks down.
                self.composer =
                    format!("{}@{}", &self.composer[..start], path.trim_end_matches('/'));
                if !self.composer.ends_with('/') {
                    self.composer.push('/');
                }
                // The click landed outside the editor, so the editor lost focus
                // and the menu's focus gate would close it on the next frame.
                // Hand the focus back: the walk down should end with the next
                // level listed, not with an empty menu.
                self.composer_focus = true;
            } else {
                let rest = self.composer[start..].to_owned();
                let after = rest
                    .find(char::is_whitespace)
                    .map_or_else(String::new, |index| rest[index..].to_owned());
                self.composer = format!("{}{}@{path}{}", &self.composer[..start], "", after);
                if !self.composer.ends_with(' ') && after.is_empty() {
                    self.composer.push(' ');
                }
            }
        }
    }

    /// T3's composer `$` menu: typing `$` opens the skill list, and the token
    /// after it filters by name and description. Picking one writes the skill's
    /// name into the composer where the token was, so the prompt carries it.
    fn ui_composer_skills_menu(&mut self, ctx: &egui::Context, editor: egui::Rect) {
        let Some((start, query)) = mention_token(&self.composer, '$') else {
            return;
        };
        // A click outside the editor clears its focus before the click is
        // handled, so gating on focus alone closed the menu on the frame the
        // click arrived and nothing was ever selected. The menu stays up while
        // the pointer is over it.
        if !self.composer_edit_focused {
            let stored = ctx.data(|d| {
                d.get_temp::<egui::Rect>(egui::Id::new("composer_skills_menu_rect"))
            });
            let hovering = ctx
                .pointer_hover_pos()
                .is_some_and(|pointer| stored.is_some_and(|rect| rect.contains(pointer)));
            if !hovering {
                return;
            }
        }
        if !self.skills_fetched && !self.busy("skills") {
            if let Some(origin) = self.origin.clone() {
                self.pending.insert("skills");
                self.spawn(
                    ctx,
                    Command::Skills {
                        origin,
                        token: self.token.clone(),
                    },
                );
            }
        }
        let query = query.to_lowercase();
        let matches: Vec<SkillInfo> = self
            .skills
            .iter()
            .filter(|skill| skill.enabled)
            .filter(|skill| {
                query.is_empty()
                    || skill.name.to_lowercase().contains(&query)
                    || skill.description.to_lowercase().contains(&query)
            })
            .take(8)
            .cloned()
            .collect();
        if matches.is_empty() {
            return;
        }
        let pal = t3_theme::palette();
        let mut picked: Option<String> = None;
        // The menu sits above the composer, and its top-left is computed rather
        // than pivoted: a pivot moves what is painted without moving where the
        // rows are laid out, so the first frame's rows are not where they look.
        // 12 px of frame padding plus one row of name, description and gap each.
        let height = 12.0 + matches.len() as f32 * 29.0;
        let area = egui::Area::new(egui::Id::new("composer_skills_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(editor.left(), editor.top() - 8.0 - height))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.hairline))
                    .corner_radius(egui::CornerRadius::same(pal.radius_card))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(320.0);
                        for skill in &matches {
                            let label = format!("${}", skill.name);
                            let response = ui.add(
                                egui::Button::new(
                                    RichText::new(&label).size(type_scale::meta()).color(pal.text),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE)
                                .min_size(egui::vec2(ui.available_width(), 0.0)),
                            );
                            if response.clicked() {
                                picked = Some(skill.name.clone());
                            }
                            if !skill.description.is_empty() {
                                let short: String = skill.description.chars().take(70).collect();
                                ui.label(
                                    RichText::new(short).size(type_scale::caption()).color(pal.text_muted),
                                );
                            }
                            ui.add_space(2.0);
                        }
                    });
            });
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("composer_skills_menu_rect"), area.response.rect)
        });
        if let Some(name) = picked {
            let rest = self.composer[start..].to_owned();
            let after = rest
                .find(char::is_whitespace)
                .map_or_else(String::new, |index| rest[index..].to_owned());
            self.composer = format!("{}{}${name}{}", &self.composer[..start], "", after);
            if !self.composer.ends_with(' ') && after.is_empty() {
                self.composer.push(' ');
            }
        }
    }

    fn ui_composer_context_strip(&mut self, ui: &mut egui::Ui) {
        if !self.desk.persist_composer_context_strip {
            return;
        }
        let Some(selected_id) = self.selected_thread else {
            return;
        };
        let Some((started, thread)) = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
            .map(|snapshot| (!snapshot.runs.is_empty(), snapshot.thread.clone()))
        else {
            return;
        };
        if !started {
            return;
        }
        let branch = self.worktree_branch(&thread);
        let pal = t3_theme::palette();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if let Some(branch) = branch {
                ui.label(
                    RichText::new(format!("Worktree: {branch}"))
                        .size(type_scale::label())
                        .color(pal.text_muted),
                );
                ui.label(RichText::new("·").size(type_scale::label()).color(pal.text_muted));
            }
            ui.label(
                RichText::new(thread.cwd.clone())
                    .size(type_scale::label())
                    .color(pal.text_muted),
            );
        });
    }

    fn ui_composer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll_composer_pick(ctx);
        let Some(selected_id) = self.selected_thread else {
            return;
        };
        let snapshot_thread = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == selected_id)
            .map(|snapshot| snapshot.thread.clone());
        let Some(thread) = snapshot_thread else {
            ui.label("Loading thread…");
            return;
        };

        let busy = thread.status == "running"
            || self
                .snapshot
                .as_ref()
                .filter(|snapshot| snapshot.thread.id == selected_id)
                .is_some_and(|snapshot| !snapshot.queue.is_empty());
        // T3's send button names the flip while a turn is live: what a click
        // does, and the two ways to do the opposite.
        let action = workbench::composer::send_tooltip(
            thread.status == "running",
            self.desk.follow_up_behavior == workbench::composer::FOLLOW_UP_STEER,
            &self.desk.send_shortcut,
            &self.composer,
        );
        if thread.archived {
            ui.label("This thread is archived. Restore it to send new prompts.");
        }
        let pal = t3_theme::palette();
        let composer_muted = Color32::from_rgb(123, 113, 113);
        let byte_count = self.composer.len();
        let too_long = byte_count > MAX_PROMPT_BYTES;
        let has_nul = self.composer.contains('\0');
        let empty = self.composer.trim().is_empty();
        let can_send = !thread.archived
            && !empty
            && !too_long
            && !has_nul
            && !self.busy("send")
            && self.sendable();
        if std::env::var_os("GRAVEL_SEND_PROBE").is_some() && !empty {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/send-probe.log")
            {
                use std::io::Write as _;
                let _ = writeln!(
                    f,
                    "empty={empty} can_send={can_send} sendable={} ready={} origin={} token={} source={:?} connected={} busy_connect={} busy_send={} edit_focused={}",
                    self.sendable(),
                    self.ready(),
                    self.origin.is_some(),
                    self.token.is_some(),
                    self.token_source,
                    self.connected,
                    self.busy("connect"),
                    self.busy("send"),
                    self.composer_edit_focused,
                );
            }
        }
        // T3 tags the model chip when the host has no provider it can start at
        // all (`noProviderAvailable`), not when this thread's provider is the
        // one missing: with any provider available the composer stays clean.
        let provider_ok = self.providers.iter().any(|provider| provider.available);
        let model_label = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| m.rsplit_once('#').map_or(m, |(base, _)| base).to_owned())
            .map_or_else(|| thread.provider.clone(), |label| label);
        // T3's `effortDisplay`: the effort the model was asked for, either as
        // its name or as bars, on the same chip as the model.
        let model_effort = thread
            .model
            .as_deref()
            .and_then(|m| m.rsplit_once('#'))
            .map(|(_, effort)| effort.trim().to_string())
            .filter(|effort| !effort.is_empty());
        let mut send_clicked = false;
        let mut send_alternate = false;
        // Stage from the native drop event and the same bounded path the
        // capture harness uses on Xvfb, where no file manager is running.
        if !self.busy("send") && !thread.archived {
            let mut paths: Vec<_> = ctx.input(|input| input.raw.dropped_files.iter().filter_map(|file| file.path.clone()).collect());
            let probe = egui::Id::new("composer_drop_probe_used");
            if !ctx.data(|data| data.get_temp::<bool>(probe).unwrap_or(false))
                && let Some(path) = std::env::var_os("GRAVEL_DROP_TEST")
            {
                ctx.data_mut(|data| data.insert_temp(probe, true));
                paths.push(path.into());
            }
            for path in paths {
                if let Err(error) = self.stage_dropped_file(ctx, &path) { self.set_error(format!("{error:#}")); }
            }
        }
        if !self.composer_files.is_empty() {
            let mut remove: Option<usize> = None;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (index, file) in self.composer_files.iter().enumerate() {
                    if let Some(texture) = &file.thumbnail {
                        let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(64.0), egui::Sense::hover());
                        response.on_hover_text(&file.name);
                        egui::Image::new((texture.id(), texture.size_vec2()))
                            .uv(cover_rect(texture.size_vec2(), rect.size()))
                            .corner_radius(8)
                            .paint_at(ui, rect);
                        if !self.busy("send") {
                            let remove_rect = egui::Rect::from_min_size(rect.right_top() + egui::vec2(-23.0, 3.0), egui::Vec2::splat(20.0));
                            let response = ui.interact(remove_rect, ui.id().with(("remove-image", index)), egui::Sense::click());
                            ui.painter().circle_filled(remove_rect.center(), 9.0, Color32::from_black_alpha(175));
                            ui.painter().text(remove_rect.center(), egui::Align2::CENTER_CENTER, "×",
                                egui::FontId::proportional(14.0), Color32::WHITE);
                            if response.on_hover_text(format!("Remove {}", file.name)).clicked() {
                                remove = Some(index);
                            }
                        }
                        continue;
                    }
                    let label = format!("{} · {} B", file.name, file.bytes.len());
                    egui::Frame::NONE
                        .fill(pal.chip)
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin { left: 8, right: 4, top: 3, bottom: 3 })
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(label).size(type_scale::small()).color(pal.text));
                                if !self.busy("send") && ui
                                    .add(egui::Button::new(RichText::new("\u{00d7}").size(type_scale::small())).frame(false))
                                    .on_hover_text("Remove this attachment")
                                    .clicked()
                                {
                                    remove = Some(index);
                                }
                            });
                        });
                }
            });
            if let Some(index) = remove {
                self.composer_files.remove(index);
            }
            ui.add_space(4.0);
        }
        // T3's composer border is its own token, not the chrome hairline:
        // `--chat-composer-outline: rgb(0 0 0 / 8%)` composited over the page
        // (ComposerSurface.tsx:14). The hairline is a warm grey and measured
        // 231/228/228 where T3's border is a neutral 234/234/234.
        let composer_border = egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 18));
        let mut composer_edit_rect: Option<egui::Rect> = None;
        let composer_frame = egui::Frame::NONE
            .fill(pal.card)
            .stroke(composer_border)
            .corner_radius(egui::CornerRadius::same(pal.radius_card))
            .inner_margin(egui::Margin { left: 16, right: 6, top: 19, bottom: 8 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let composer_placeholder = self.tr("2e90146a23faa738");
                let resp = ui.scope(|ui| {
                    // TextEdit applies weak_text_color over the hint's RichText colour.
                    ui.visuals_mut().weak_text_color = Some(composer_muted);
                    let edit = ui.add_enabled(
                        !thread.archived,
                        egui::TextEdit::multiline(&mut self.composer).id_salt("composer")
                            .frame(egui::Frame::NONE)
                            .hint_text(RichText::new(composer_placeholder.clone()).size(type_scale::lead()))
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    );
                    composer_edit_rect = Some(edit.rect);
                    edit
                })
                .inner;
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    // T3's paperclip. It opens the thread's own workspace, since
                    // this build has no native file dialog: the same listing the
                    // Files tab and the `@` menu read, and a click stages the
                    // selected text file or PNG/JPEG image.
                    let (clip_rect, clip) =
                        ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
                    // `GRAVEL_RECT_LOG=1` prints the paperclip's rectangle in
                    // window pixels so a capture harness can click the control
                    // instead of guessing where the glyph landed. Inert unless
                    // the variable is set.
                    if std::env::var_os("GRAVEL_RECT_LOG").is_some() {
                        let ppp = ui.ctx().pixels_per_point();
                        eprintln!(
                            "RECT attach x={:.1} y={:.1} w={:.1} h={:.1} ppp={ppp:.3}",
                            clip_rect.left() * ppp,
                            clip_rect.top() * ppp,
                            clip_rect.width() * ppp,
                            clip_rect.height() * ppp
                        );
                    }
                    icons::paint(
                        ui.painter(),
                        clip_rect.shrink(4.0),
                        icons::PAPERCLIP,
                        if clip.hovered() || self.composer_attach_open {
                            pal.text
                        } else {
                            pal.text_muted
                        },
                        1.6,
                    );
                    // T3's paperclip opens the OS file dialog
                    // (`dialog.showOpenDialog`). The workspace listing stays
                    // reachable from the `@` menu.
                    if clip
                        .on_hover_text(self.tr("a13e3bbafd7c8946"))
                        .clicked()
                        && !self.busy("send") && !self.composer_image_pending && !thread.archived
                    {
                        self.pick_composer_files(ctx);
                    }
                    ui.add_space(2.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (rect, send) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
                        // Same hook as the paperclip: `GRAVEL_RECT_LOG=1` prints
                        // the send arrow's rectangle in window pixels so the
                        // capture harness can click the control itself.
                        if std::env::var_os("GRAVEL_RECT_LOG").is_some() {
                            let ppp = ui.ctx().pixels_per_point();
                            eprintln!(
                                "RECT send x={:.1} y={:.1} w={:.1} h={:.1} ppp={ppp:.3}",
                                rect.left() * ppp,
                                rect.top() * ppp,
                                rect.width() * ppp,
                                rect.height() * ppp
                            );
                        }
                        let fill = if can_send { pal.fill_dark } else { pal.chip };
                        ui.painter().circle_filled(rect.center() - egui::vec2(2.0, 0.0), 16.0, fill);
                        icons::paint(
                            ui.painter(),
                            egui::Rect::from_center_size(rect.center() - egui::vec2(2.0, 0.0), egui::vec2(14.0, 14.0)),
                            icons::ARROW_UP,
                            if can_send { pal.card } else { composer_muted },
                            2.2,
                        );
                        if send.on_hover_text(&action).clicked() && can_send {
                            // T3 reads the click's own modifier: Ctrl-click is
                            // the flip, the same as the keyboard chord.
                            send_clicked = true;
                            send_alternate = thread.status == "running"
                                && ui.input(|input| input.modifiers.command || input.modifiers.ctrl);
                        }
                        // T3's footer spaces the primary action and the mic about
                        // 29 px apart at the icon edges.
                        ui.add_space(5.0);
                        // T3 puts a dictation mic here; voice has no desktop
                        // surface yet, so the width stays and the glyph does not.
                        ui.add_space(16.0);
                        // T3 tags a model that the host cannot actually start,
                        // and the tag reflects the provider list the server
                        // reported, not a static label.
                        // T3 draws the mark, the model name and the
                        // availability tag on one surface, so the chip reads as
                        // a single control that will open the model picker.
                        // T3 leaves 27 px between the mic and the model chip;
                        // ours measured 11.
                        // T3 leaves 26px of clear space between the mic and the
                        // chip's own ink; 12px here plus the chip's padding
                        // lands on that.
                        ui.add_space(12.0);
                        let chip_background = ui.painter().add(egui::Shape::Noop);
                        let chip_rect = ui
                            .scope(|ui| {
                                // T3 measures mark->name 8px and name->tag 7px
                                // between ink edges; the tag carries 5px of its
                                // own padding, so the layout gap is 1px with a
                                // 6px spacer before the mark.
                                ui.spacing_mut().item_spacing.x = 1.0;
                                if !provider_ok {
                                    // T3 draws this tag as a 1 px pill 16 px tall
                                    // with a compact label. A Frame inside this
                                    // right-to-left row stretched to the 32 px row
                                    // height instead, so paint the pill at the size
                                    // of its own text: 4 px of side padding and 1 px
                                    // of vertical padding inside the border.
                                    let galley = ui.painter().layout_no_wrap(
                                        "Unavailable".to_owned(),
                                        egui::FontId::proportional(12.0),
                                        pal.text,
                                    );
                                    // T3's pill is 16px tall whatever the text
                                    // metrics, with 5px of padding each side
                                    // inside a 1px border.
                                    let pill = egui::vec2(galley.size().x + 10.0, 16.0);
                                    let (rect, _) = ui.allocate_exact_size(pill, egui::Sense::hover());
                                    ui.painter().rect(
                                        rect,
                                        egui::CornerRadius::same(4),
                                        Color32::from_rgb(252, 252, 252),
                                        egui::Stroke::new(1.0, Color32::from_rgb(235, 233, 233)),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().galley(
                                        rect.min + egui::vec2(5.0, (16.0 - galley.size().y) * 0.5),
                                        galley,
                                        pal.text,
                                    );
                                }
                                ui.label(RichText::new(&model_label).size(type_scale::lead()).color(pal.text));
                                if let Some(effort) = &model_effort {
                                    ui.add_space(5.0);
                                    if self.desk.effort_display == "bars" {
                                        // Three bars, the first `level` filled.
                                        let level = match effort.as_str() {
                                            "low" | "minimal" => 1,
                                            "high" => 3,
                                            _ => 2,
                                        };
                                        let (bars_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(11.0, 10.0),
                                            egui::Sense::hover(),
                                        );
                                        for index in 0..3 {
                                            let height = 4.0 + index as f32 * 3.0;
                                            let bar = egui::Rect::from_min_size(
                                                egui::pos2(
                                                    bars_rect.left() + index as f32 * 4.0,
                                                    bars_rect.bottom() - height,
                                                ),
                                                egui::vec2(2.5, height),
                                            );
                                            ui.painter().rect_filled(
                                                bar,
                                                egui::CornerRadius::same(1),
                                                if (index as i32) < level {
                                                    pal.text_muted
                                                } else {
                                                    Color32::from_rgb(214, 210, 210)
                                                },
                                            );
                                        }
                                    } else {
                                        ui.label(
                                            RichText::new(format!("· {effort}"))
                                                .size(type_scale::small())
                                                .color(pal.text_muted),
                                        );
                                    }
                                }
                                ui.add_space(6.0);
                                if let Some(texture) = provider_mark(ui.ctx(), &self.local_data_dir, &thread.provider) {
                                    let (mark_rect, _) = ui
                                        .allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                    ui.painter().image(
                                        texture,
                                        mark_rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        pal.text_muted,
                                    );
                                }
                            })
                            .response
                            .rect
                            .expand2(egui::vec2(7.0, 2.0));
                        // At rest the chip is only mark, name and tag; the
                        // surface appears on hover, which is how T3 draws it.
                        let chip_fill = if ui.rect_contains_pointer(chip_rect) {
                            pal.chip
                        } else {
                            Color32::TRANSPARENT
                        };
                        ui.painter().set(
                            chip_background,
                            egui::Shape::rect_filled(chip_rect, egui::CornerRadius::same(8), chip_fill),
                        );
                        // T3's chip opens the model picker. The chip is painted
                        // by hand, so give it a click sense of its own; the id
                        // is stable across frames.
                        let chip_click = ui.interact(
                            chip_rect,
                            egui::Id::new("composer_model_chip"),
                            egui::Sense::click(),
                        );
                        if chip_click.clicked() {
                            self.model_picker_open = true;
                        }
                        if chip_click.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                    });
                });
                if too_long {
                    ui.colored_label(Color32::from_rgb(220, 38, 38), "Prompt is over the server's size limit.");
                } else if has_nul {
                    ui.colored_label(Color32::from_rgb(220, 38, 38), "Prompt contains a NUL byte.");
                }
                if self.busy("send") {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("sending…");
                    });
                }
                resp
            });
        self.composer_edit_focused = composer_frame.inner.has_focus();
        let edit_response = composer_frame.inner;
        // The pill sits 22 px above the composer's top edge; the composer is
        // laid out after the transcript, so this is read a frame later.
        ui.ctx().data_mut(|d| {
            d.insert_temp(egui::Id::new("t3_composer_rect"), composer_frame.response.rect)
        });
        // The `$` menu hangs off the editor's own rect and only while the editor
        // has the caret, so it never floats over a transcript the user is reading.
        if let Some(editor) = composer_edit_rect {
            // One menu at a time: whichever marker is the last thing typed wins,
            // and a `/` only counts at the start of the prompt.
            let at = self.composer.rfind('@');
            let dollar = self.composer.rfind('$');
            let slash = self.composer.rfind('/').filter(|start| *start == 0);
            let last = [
                (at, 0u8),
                (dollar, 1),
                (slash, 2),
            ]
            .into_iter()
            .filter_map(|(position, kind)| position.map(|position| (position, kind)))
            .max_by_key(|(position, _)| *position);
            self.ui_composer_attach_menu(ctx, editor);
            match last {
                Some((_, 0)) => self.ui_composer_files_menu(ctx, editor),
                Some((_, 1)) => self.ui_composer_skills_menu(ctx, editor),
                Some((_, 2)) => self.ui_composer_slash_menu(ctx, editor),
                _ => {}
            }
        }
        if self.composer_focus {
            edit_response.request_focus();
            self.composer_focus = false;
        }
        if send_clicked {
            self.try_send_composer(ctx, send_alternate);
        }

        // T3's `sendShortcut` and its modifier flip: `enter` sends on Enter and
        // makes Mod+Enter the opposite follow-up for one message, while
        // `mod-enter` and `mod-enter-multiline` send on Mod+Enter and move the
        // flip to Mod+Shift+Enter. `composer::intent` is upstream's
        // `composerSubmissionIntentForKey`, pinned by its own test table.
        let (enter_pressed, modifier, shift, alt) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::Enter),
                input.modifiers.command || input.modifiers.ctrl,
                input.modifiers.shift,
                input.modifiers.alt,
            )
        });
        // Upstream `thread.steerQueuedMessage` acts on the queue, not on the
        // editor, so it has to work with an empty composer - which is exactly
        // the state a prompt is in right after it was queued. `can_send` below
        // requires text, so this chord is decided before that gate.
        if enter_pressed && self.composer_edit_focused && modifier && shift && !alt {
            let queued = self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.thread.id == thread.id && !snapshot.queue.is_empty()
            });
            let chord = workbench::composer::EnterChord {
                modifier,
                shift,
                alt,
            };
            let steers = workbench::composer::intent(
                &self.desk.send_shortcut,
                "",
                chord,
                thread.status == "running",
                queued,
            ) == Some(workbench::composer::ComposerIntent::SteerQueued);
            if steers {
                if self.composer.ends_with('\n') {
                    self.composer.pop();
                }
                self.steer_first_queued(ctx);
                return;
            }
        }
        if enter_pressed && self.composer_edit_focused && can_send {
            let running = thread.status == "running";
            let chord = workbench::composer::EnterChord {
                modifier,
                shift,
                alt,
            };
            // Upstream's `thread.steerQueuedMessage` is only reachable while a
            // queued prompt exists, so the decision needs to know that.
            let queued = self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.thread.id == thread.id && !snapshot.queue.is_empty());
            let intent = workbench::composer::intent(
                &self.desk.send_shortcut,
                &self.composer,
                chord,
                running,
                queued,
            );
            // The decision itself, under the same opt-in the send path uses:
            // which shortcut the composer is actually reading, which chord the
            // frame saw, and what came out of them.
            if std::env::var_os("GRAVEL_SEND_PROBE").is_some() {
                eprintln!(
                    "key probe: shortcut={} modifier={modifier} shift={shift} alt={alt} running={running} intent={intent:?}",
                    self.desk.send_shortcut
                );
            }
            if intent == Some(workbench::composer::ComposerIntent::SteerQueued) {
                // The prompt that goes is the queued one, not what the editor
                // holds: this chord acts on the queue, so the editor keeps its
                // text and only loses the newline egui just added.
                if self.composer.ends_with('\n') {
                    self.composer.pop();
                }
                self.steer_first_queued(ctx);
                return;
            }
            let advance = intent == Some(workbench::composer::ComposerIntent::Next);
            let alternate = match intent {
                // `Next` sends and then moves to the next thread, which is
                // upstream's send-and-advance; the move happens below, once the
                // prompt is on its way.
                Some(workbench::composer::ComposerIntent::Foreground)
                | Some(workbench::composer::ComposerIntent::Next) => false,
                Some(workbench::composer::ComposerIntent::Alternate) => true,
                Some(workbench::composer::ComposerIntent::SteerQueued) | None => {
                    // Handled above; `None` keeps the editor's newline.
                    false
                }
            };
            if intent.is_some() {
                // The editor also took the key, so drop the newline it added
                // rather than sending a prompt that ends in one.
                if self.composer.ends_with('\n') {
                    self.composer.pop();
                }
                self.try_send_composer(ctx, alternate);
                if advance {
                    if let Some(next) = self.next_thread_id(thread.id) {
                        self.select_thread(ctx, next);
                    }
                }
            }
        }
    }
}

thread_local! {
    /// Provider marks are rasterised registry icons, tinted at paint time.
    static PROVIDER_MARK: std::cell::RefCell<Option<egui::TextureHandle>> =
        const { std::cell::RefCell::new(None) };
}

fn provider_mark(
    ctx: &egui::Context,
    data_dir: &std::path::Path,
    provider: &str,
) -> Option<egui::TextureId> {
    let agent_id = match provider {
        "codex" | "codex-acp" => "codex-acp",
        _ => return None,
    };
    PROVIDER_MARK.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            // The registry's own icon first, from the cache it wrote, then the
            // bundled copy of the same file, then the bundled raster.
            let bundled_svg = include_str!("../../assets/provider/codex-acp.svg");
            let cached = std::fs::read_to_string(provider_registry::icon_path(data_dir, agent_id)).ok();
            let pixels = cached
                .as_deref()
                .and_then(|svg| provider_registry::rasterize(svg, 64))
                .or_else(|| provider_registry::rasterize(bundled_svg, 64));
            let pixels = match pixels {
                Some(pixels) => pixels,
                None => {
                    let bytes = include_bytes!("../../assets/provider/codex-white.png");
                    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
                    egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    )
                }
            };
            *slot = Some(ctx.load_texture("provider-codex", pixels, egui::TextureOptions::LINEAR));
        }
        slot.as_ref().map(|texture| texture.id())
    })
}

/// Decode the window icon PNG into egui's icon form.
fn load_window_icon(bytes: &[u8]) -> anyhow::Result<std::sync::Arc<egui::IconData>> {
    let decoded = image::load_from_memory(bytes).context("Could not load the Gravel icon")?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(std::sync::Arc::new(egui::IconData { rgba: rgba.into_raw(), width, height }))
}

impl egui_software_backend::App for DesktopApp {
    fn on_exit(&mut self, _ctx: &egui::Context) {
        self.shutdown_local_server();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _backend: &mut egui_software_backend::SoftwareBackend) {
        // The type scale is one table in `t3_theme`; the preference is applied
        // before anything draws so every size in the frame agrees.
        t3_theme::set_type_scale_percent(self.desk.type_scale_percent);
        if !self.awareness_registered && self.ready() {
            self.awareness_registered = true;
            self.register_awareness_device(ui.ctx());
        }
        if t3_theme::theme_family_name() != self.desk.theme_family {
            t3_theme::set_theme_family(&self.desk.theme_family);
            t3_theme::apply(ui.ctx(), &t3_theme::palette());
        }
        let dark = match self.desk.theme_mode.as_str() {
            "dark" => true,
            "light" => false,
            // System: follow the desktop, and keep looking so a change lands
            // without a relaunch. Reading the preference spawns gsettings, so
            // it happens at most every five seconds rather than every frame.
            _ => {
                let stale = self
                    .system_checked
                    .map_or(true, |at| at.elapsed() >= std::time::Duration::from_secs(5));
                if stale {
                    self.system_dark = os_prefers_dark();
                    self.system_checked = Some(std::time::Instant::now());
                    if std::env::var("WB_THEME_DEBUG").as_deref() == Ok("1") {
                        eprintln!("theme: system reports dark={}", self.system_dark);
                    }
                }
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(5));
                self.system_dark
            }
        };
        if t3_theme::dark_mode() != dark {
            t3_theme::set_dark_mode(dark);
            t3_theme::apply(ui.ctx(), &t3_theme::palette());
        }
        // Another launch asked this window to come forward, and possibly asked
        // for a particular thread - a deep link arriving while the app runs.
        let _ = APP_CONTEXT.set(ui.ctx().clone());
        if std::env::var_os("WB_EVENT_DEBUG").is_some() {
            ui.ctx().input(|input| {
                for event in &input.events {
                    match event {
                        egui::Event::Key {
                            key,
                            pressed,
                            modifiers,
                            ..
                        } => eprintln!("evt key {key:?} pressed={pressed} mods={modifiers:?}"),
                        egui::Event::PointerButton {
                            pos,
                            button,
                            pressed,
                            ..
                        } => eprintln!("evt ptr {button:?} pressed={pressed} pos={pos:?}"),
                        egui::Event::Text(text) => eprintln!("evt text {text:?}"),
                        _ => {}
                    }
                }
            });
        }
        if let Some(command) = self.shortcut_command(ui.ctx()) {
            self.run_shortcut(ui.ctx(), &command);
        }
        let open = PENDING_OPEN_THREAD.swap(0, std::sync::atomic::Ordering::Relaxed);
        if open != 0 {
            if std::env::var_os("WB_INSTANCE_DEBUG").is_some() {
                eprintln!("instance: opening thread {open}");
            }
            self.select_thread(ui.ctx(), open);
        }
        if RAISE_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            if std::env::var_os("WB_INSTANCE_DEBUG").is_some() {
                eprintln!("instance: raising the open window");
            }
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        let theme_ctx = ui.ctx().clone();
        if !self.fonts_installed {
            t3_theme::install_fonts(&theme_ctx);
            self.fonts_installed = true;
        }
        // The saved contrast has to reach the palette before anything is drawn,
        // or a slider position restored from disk would only take effect the
        // next time it was moved.
        t3_theme::set_contrast(self.desk.contrast / 100.0);
        t3_theme::set_glass_opacity(self.desk.glass_opacity);
        TIMESTAMP_FORMAT.store(
            timestamp_format_code(&self.desk.timestamp_format),
            std::sync::atomic::Ordering::Relaxed,
        );
        // Keep the saved window size current. A resize is written at most once a
        // second, and a maximised window does not overwrite the size it will
        // return to when it is restored.
        // The window's own size. `screen_rect` is what this backend reports for
        // the inner area; `viewport().inner_rect` is empty here, which is why the
        // first attempt at this saved nothing.
        let viewport = ui.ctx().input(|i| {
            (
                i.viewport()
                    .inner_rect
                    .map(|rect| rect.size())
                    .or_else(|| Some(i.screen_rect().size())),
                i.viewport().maximized.unwrap_or(false),
            )
        });

        if let (Some(size), maximized) = viewport {
            let rounded = (size.x.round() as u32, size.y.round() as u32);
            let stale = if maximized {
                !self.desk.window_maximized
            } else {
                self.window_size_saved != Some(rounded)
            };
            let due = self
                .window_saved_at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
            if stale && !due {
                // A resize does not necessarily ask for another frame, so the
                // save would wait for the next unrelated repaint. Ask for one.
                ui.ctx().request_repaint_after(Duration::from_millis(300));
            }
            if stale && due {
                if !maximized {
                    self.window_size_saved = Some(rounded);
                    self.desk.window_width = rounded.0 as f32;
                    self.desk.window_height = rounded.1 as f32;
                }
                self.desk.window_maximized = maximized;
                self.window_saved_at = Some(Instant::now());
                self.desk.save();
                if std::env::var_os("WB_WINDOW_DEBUG").is_some() {
                    eprintln!(
                        "window: saved {rounded:?} maximized={maximized} at {}",
                        DesktopSettings::path().display()
                    );
                }
            }
        }
        let animation = self.desk.panel_animation_ms.min(400) as f32 / 1000.0;
        theme_ctx.style_mut(|style| style.animation_time = animation);
        t3_theme::apply(&theme_ctx, &t3_theme::palette());
        let ctx: &egui::Context = ui.ctx();
        if std::env::var_os("WB_INPUT_DEBUG").is_some() {
            let (pressed, down, released, clicked, pos, latest, has, nev, ptrbtn) = ctx.input(|i| {
                (
                    i.pointer.any_pressed(),
                    i.pointer.any_down(),
                    i.pointer.any_released(),
                    i.pointer.any_click(),
                    i.pointer.interact_pos(),
                    i.pointer.latest_pos(),
                    i.pointer.has_pointer(),
                    i.raw.events.len(),
                    i.raw
                        .events
                        .iter()
                        .filter(|e| matches!(e, egui::Event::PointerButton { .. }))
                        .count(),
                )
            });
            use std::sync::atomic::{AtomicU64, Ordering};
            static TOP_FRAMES: AtomicU64 = AtomicU64::new(0);
            let n = TOP_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
            if pressed || down || released || clicked || ptrbtn > 0 || n % 240 == 0 {
                eprintln!(
                    "TOP frame={} pressed={} down={} released={} clicked={} interact_pos={:?} latest_pos={:?} has_pointer={} events={} ptrbtn={}",
                    n, pressed, down, released, clicked, pos, latest, has, nev, ptrbtn
                );
            }
        }
        if !self.started {
            self.started = true;
            // Opt-in managed startup; remote/HTTPS URLs (and an unchecked
            // box) keep the plain external Connect behaviour.
            if self.local_enabled && loopback_http_origin(&self.server_url).is_ok() {
                self.start_local(ctx);
            } else {
                self.connect(ctx);
            }
            // Same source and cache path T3 uses for the agent registry; a
            // failure leaves the bundled copies in place.
            provider_registry::spawn_refresh(self.local_data_dir.clone(), ctx.clone());
        }
        self.drain_messages(ctx);
        self.poll_local_exit();
        self.maybe_poll(ctx);
        self.poll_awareness(ctx);
        let toggle_palette = ctx.input(|input| {
            (input.modifiers.command || input.modifiers.ctrl)
                && input.key_pressed(egui::Key::K)
        });
        if toggle_palette {
            self.palette_open = !self.palette_open;
            self.palette_query.clear();
        }

        // Window title carries the pending-approval count (upstream's
        // notification badge, window-title edition).
        let approval_count = self
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.approvals.len());
        if self.last_approval_count != Some(approval_count) {
            self.last_approval_count = Some(approval_count);
            let title = if approval_count > 0 {
                format!("({approval_count}) Gravel")
            } else {
                "Gravel".to_string()
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

        // Keep the system titlebar available while the connection form is
        // open. The connected workspace supplies its own controls and drag area.
        let titlebar_id = egui::Id::new("system_titlebar_visible");
        let system_titlebar = !self.connected;
        let changed = ctx.data_mut(|data| {
            if data.get_temp::<bool>(titlebar_id) == Some(system_titlebar) { return false; }
            data.insert_temp(titlebar_id, system_titlebar);
            true
        });
        if changed {
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(system_titlebar));
        }
        if !self.connected {
            egui::TopBottomPanel::top("menu_bar").show(ctx, |ui| {
                self.ui_menu_bar(ui, ctx);
            });
        }
        let mut top_bar = egui::TopBottomPanel::top("top_bar");
        if self.connected {
            // ChatView's header has a fixed block size; avoid counting the
            // toolkit's outer panel padding as part of the transcript inset.
            top_bar = top_bar.exact_height(t3_theme::HEADER_HEIGHT)
                // egui draws a separator line at every panel edge by default,
                // from visuals.widgets.noninteractive.bg_stroke, which in this
                // theme is the hairline colour. That was the full-width line at
                // y=51: T3 has no border under its page header (no border-b in
                // WorkspacePageHeader or its container, and none in the
                // 1100/1440 captures). The sidebar keeps its separator, because
                // T3 does draw a border at x=255.
                .show_separator_line(false)
                .frame(egui::Frame::NONE.fill(t3_theme::palette().page));
        }
        top_bar.show(ctx, |ui| self.ui_top_bar(ui, ctx));
        if self.sidebar_visible || !self.connected {
            egui::SidePanel::left("sidebar")
                .exact_width(t3_theme::SIDEBAR_WIDTH)
                .resizable(false)
                .frame(egui::Frame::NONE.fill(t3_theme::palette().sidebar))
                .show(ctx, |ui| {
                    self.ui_sidebar(ui, ctx);
                });
        }
        // The panel, drawer and details window used to hang off the loaded
        // snapshot, so a selected thread whose snapshot had not landed yet (or
        // had landed for a different thread) left every header toggle looking
        // dead: the click flipped the flag and nothing drew. The thread list is
        // the source for cwd and archive state; the snapshot only fills in when
        // the list is cold.
        let active_thread = self.selected_thread.map(|id| {
            let listed = self.threads.iter().find(|thread| thread.id == id);
            let cwd = listed
                .map(|thread| thread.cwd.clone())
                .or_else(|| {
                    self.snapshot
                        .as_ref()
                        .filter(|snap| snap.thread.id == id)
                        .map(|snap| snap.thread.cwd.clone())
                })
                .unwrap_or_default();
            let archived = listed.is_some_and(|thread| thread.archived);
            (id, cwd, archived)
        });
        if let Some((id, cwd, archived)) = active_thread.filter(|_| self.workspace_tab == WorkspaceTab::Chat) {
            if self.header_workspace_open {
                egui::SidePanel::right("header_workspace_panel")
                    .default_width(280.0)
                    .resizable(true)
                    .show(ctx, |ui| {
                        self.ui_workspace_tab_strip(ui, ctx, id, false, true);
                        let tab = if self.workspace_tab == WorkspaceTab::Chat {
                            WorkspaceTab::Files
                        } else {
                            self.workspace_tab
                        };
                        let running = self
                            .snapshot
                            .as_ref()
                            .is_some_and(|snap| snap.thread.status == "running");
                        egui::ScrollArea::vertical()
                            .id_salt("right_panel_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.ui_workspace_panel(ui, ctx, id, &cwd, archived, running, tab);
                            });
                    });
            }
            if self.header_terminal_open {
                egui::TopBottomPanel::bottom("header_terminal_drawer")
                    .default_height(220.0)
                    .resizable(true)
                    .show(ctx, |ui| self.ui_terminal_panel(ui, ctx, id, &cwd, archived));
            }
        }
        // T3's side chat pane sits to the right of the thread it was split
        // from, so the thread's own panel narrows to make room for it.
        if self.side_pane.is_some() {
            egui::SidePanel::right("side_chat_pane")
                .resizable(false)
                .exact_width(360.0)
                .frame(
                    egui::Frame::NONE
                        .fill(t3_theme::palette().page)
                        .inner_margin(egui::Margin {
                            left: 12,
                            right: 12,
                            top: 8,
                            bottom: 8,
                        }),
                )
                .show(ctx, |ui| self.ui_side_pane(ui, ctx));
        }
        // A settings page is a full-page route in T3: no composer under it.
        if self.selected_thread.is_some()
            && self.workspace_tab == WorkspaceTab::Chat
            && matches!(self.page, WorkspacePage::Thread)
        {
            egui::TopBottomPanel::bottom("composer_panel")
                // Same as the top bar: egui's panel separator would paint a
                // hairline at the panel's edge (y=642 at 1100x780), and T3 has
                // no line above the composer.
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(t3_theme::palette().page)
                        .inner_margin(egui::Margin {
                            left: 48,
                            right: 48,
                            top: 6,
                            bottom: 20,
                        }),
                )
                .show(ctx, |ui| {
                    // T3's comfortable composer caps at 46rem, even when
                    // the workspace lane continues growing on wide windows.
                    let width = ui.available_width().min(t3_theme::CONTENT_LANE_MAX);
                    let gutter = (ui.available_width() - width) / 2.0;
                    ui.horizontal_top(|ui| {
                        ui.add_space(gutter);
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                self.ui_composer(ui, ctx);
                                self.ui_composer_context_strip(ui);
                            },
                        );
                    });
                });
        }
        // T3's transcript starts directly under the header. The central
        // panel's default frame added 10 px above it, which is what put our
        // first card 14 px below T3's (90 against 76) after the actions row
        // and the 24 px content pad had already landed. A centred lane's x
        // does not depend on symmetric margins, so the horizontal geometry
        // measured at all three widths is unaffected.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(t3_theme::palette().page)
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 0,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                self.ui_central(ui, ctx);
            });
        if self.header_details_open && self.workspace_tab == WorkspaceTab::Chat {
            if let Some(thread) = self.snapshot.as_ref().map(|snap| &snap.thread).filter(|thread| Some(thread.id) == self.selected_thread) {
                egui::Window::new("Thread details")
                    .id(egui::Id::new("workspace_thread_details"))
                    .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-174.0, 54.0))
                    .collapsible(false)
                    .resizable(false)
                    .default_width(260.0)
                    .open(&mut self.header_details_open)
                    .show(ctx, |ui| {
                        ui.strong(&thread.title);
                        ui.label(format!("Status: {}", thread.status));
                        ui.label(format!("Provider: {}", thread.provider));
                        if let Some(model) = &thread.model { ui.label(format!("Model: {model}")); }
                        ui.label(format!("Working directory: {}", thread.cwd));
                    });
            }
        }
        self.ui_awareness_window(ctx);
        self.ui_project_remove_window(ctx);
        self.ui_model_picker_window(ctx);
        self.ui_palette(ctx);
        self.ui_run_diff_window(ctx);

        if self.selected_thread.is_some()
            || self.connected
            || !self.pending.is_empty()
            || self.local_server.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }
}

/// Read-only monospace block with its own bounded scroll area, for Git
/// status/diff/log and command output.
fn ui_code_block(ui: &mut egui::Ui, salt: &str, title: &str, text: &str, max_height: f32) {
    ui.label(RichText::new(title).strong());
    if text.trim().is_empty() {
        ui.label("No output.");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt(salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace());
        });
}

/// Strip ANSI/VT escape sequences (CSI, OSC, and other escapes) from
/// terminal scrollback for display, and normalize CR/CRLF line endings to
/// LF. Deliberately small: the desktop only renders the result as text.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: ESC [ ... final byte (0x40..=0x7e).
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... terminated by BEL or ST (ESC \).
                Some(']') => {
                    let mut previous = '\0';
                    for next in chars.by_ref() {
                        if next == '\u{07}' || (previous == '\u{1b}' && next == '\\') {
                            break;
                        }
                        previous = next;
                    }
                }
                // Any other escape: swallow its single following character.
                _ => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            c => out.push(c),
        }
    }
    out
}

/// Parent of a workspace-relative directory path, with `"."` as the root.
/// Returns `None` at (or above) the root.
fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => Some(parent.to_owned()),
        _ => Some(".".to_owned()),
    }
}

/// "12m ago" from an epoch-millis timestamp, for the archived row description.
fn relative_age(ms: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let seconds = ((now - ms).max(0)) / 1000;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

/// Append one line to the mutation probe file. Off unless
/// `GRAVEL_MUTATE_PROBE` is set, so it costs nothing in a normal run.
fn mutate_probe(line: String) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/mutate-probe.log")
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{line}");
    }
}

/// Enter was pressed while a single-line field had focus (egui moves focus
/// out of single-line edits on Enter, which is the signal used here).
/// Desktop-local settings. T3 stores these in the browser; this build keeps
/// them in a JSON file beside the server's data directory.
/// T3's `timestampFormat`: 0 = locale (what this build already did), 1 = 12-hour,
/// 2 = 24-hour. A global because the timestamp formatter is a plain function
/// called from deep inside the transcript, where threading the settings would
/// touch every call site.
static TIMESTAMP_FORMAT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn timestamp_format_code(value: &str) -> u8 {
    match value {
        "12-hour" => 1,
        "24-hour" => 2,
        _ => 0,
    }
}

/// 100 is T3's own type sizes, so a settings file written before this row
/// existed reads as the app always looked.
fn default_type_scale_percent() -> u32 {
    100
}

/// What the desktop itself is set to.
///
/// The software-rendered build has no windowing toolkit handing it a theme, so
/// it asks the desktop the way a shell would: the freedesktop colour-scheme
/// setting first, then whether the GTK theme is a dark one. `WORKBENCH_SYSTEM_THEME`
/// (a literal `dark`/`light`) and `WORKBENCH_SYSTEM_THEME_FILE` (a file holding
/// one of those words) override both, which is how the capture harness drives
/// the System setting on a box that reports `default`.
fn os_prefers_dark() -> bool {
    let word = |text: &str| match text.trim().trim_matches(|c| c == '"' || c == '\'').to_lowercase() {
        ref value if value.contains("dark") => Some(true),
        ref value if value.contains("light") => Some(false),
        _ => None,
    };
    if let Ok(value) = std::env::var("WORKBENCH_SYSTEM_THEME") {
        if let Some(dark) = word(&value) {
            return dark;
        }
    }
    if let Ok(path) = std::env::var("WORKBENCH_SYSTEM_THEME_FILE") {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(dark) = word(&text) {
                return dark;
            }
        }
    }
    let read = |key: &str| {
        std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", key])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).to_string())
    };
    if let Some(scheme) = read("color-scheme") {
        if let Some(dark) = word(&scheme) {
            return dark;
        }
    }
    if let Some(theme) = read("gtk-theme") {
        if let Some(dark) = word(&theme) {
            return dark;
        }
    }
    false
}

/// T3's own default family.
fn default_theme_family() -> String {
    "t3-chat".to_owned()
}

/// One desktop per server is the common case; the id only has to be stable
/// across launches so the device row is updated rather than duplicated.
fn default_awareness_device_id() -> String {
    "gravel-desktop".to_owned()
}

/// Light is what this build has always looked like.
fn default_theme_mode() -> String {
    "light".to_owned()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DesktopSettings {
    /// Type size, in percent of the base scale. 100 is T3's own sizes.
    type_scale_percent: u32,
    /// "light" or "dark"; the Appearance row sets it.
    theme_mode: String,
    /// T3's `toolCallVisibility`: "show_all" or "hide_all" here.
    tool_call_visibility: String,
    /// T3's `showSkillsInSlashMenu`.
    skills_in_slash_menu: bool,
    /// Which phases this desktop wants to hear about. The server filters
    /// deliveries per registered device, so these are not display filters.
    notify_on_approval: bool,
    notify_on_input: bool,
    notify_on_completion: bool,
    notify_on_failure: bool,
    /// The id this desktop registers under, so its inbox is its own.
    awareness_device_id: String,
    /// One of `t3_theme::THEME_FAMILIES`.
    theme_family: String,
    /// Upstream `inAppNotificationsEnabled`. Default on, which is T3's.
    #[serde(default = "default_true")]
    in_app_notifications: bool,
    /// Upstream `sendShortcut`: `enter`, `mod-enter-multiline` or `mod-enter`.
    /// T3's default is `enter`, so plain Enter sends and Shift+Enter breaks the
    /// line.
    #[serde(default = "default_send_shortcut")]
    send_shortcut: String,
    /// Upstream `followUpBehavior`: what a send does while the agent is
    /// running - queue behind the run, or steer it by interrupting the run and
    /// starting this prompt instead. T3 defaults to steer.
    #[serde(default = "default_follow_up_behavior")]
    follow_up_behavior: String,
    /// Upstream `confirmThreadUnpin` / `confirmThreadArchive`: the two
    /// confirmations T3 keeps on General.
    #[serde(default)]
    confirm_unpin: bool,
    #[serde(default)]
    confirm_archive: bool,
    /// Upstream `sidebarRowLayout`: T3's comfortable row carries a second line,
    /// the compact one is the title alone.
    #[serde(default = "default_sidebar_row_layout")]
    sidebar_row_layout: String,
    /// Upstream `effortDisplay`: the model's reasoning effort on the composer
    /// chip, as its name (`label`) or as a small bar glyph (`bars`).
    #[serde(default = "default_effort_display")]
    effort_display: String,
    /// Upstream `threadDetailsItems`: which facts the line under a thread's
    /// title carries, as a comma list of item names.
    #[serde(default = "default_thread_details")]
    thread_details: String,
    /// Unsent composer text per thread id, the way T3 keeps a draft per thread
    /// instead of one shared box.
    #[serde(default)]
    drafts: std::collections::BTreeMap<String, String>,
    /// Upstream's `chatWidth`: `comfortable` keeps T3's 733 px reading lane,
    /// `wide` lets the transcript use up to 980 px.
    #[serde(default = "default_chat_width")]
    chat_width: String,
    /// Upstream keeps the sidebar's project order in its UI state store as
    /// `projectOrder`, a list of project keys, and sets it by dragging a
    /// project row - it is not a settings toggle there either. Stored the same
    /// way here: project ids in the order the user arranged them. A project
    /// that is not in the list yet sits after the ones that are.
    #[serde(default)]
    project_order: Vec<String>,
    /// The window's size when it was last not maximised, and whether it was
    /// maximised. T3's shell restores both on launch.
    #[serde(default)]
    window_width: f32,
    #[serde(default)]
    window_height: f32,
    #[serde(default)]
    window_maximized: bool,
    /// Upstream `sidebarProjectSortOrder`: `manual`, `created_at` or
    /// `updated_at`. Manual is the dragged order kept in `project_order`; the
    /// other two sort the sidebar's project cards by a timestamp, newest first.
    #[serde(default = "default_sidebar_project_sort")]
    sidebar_project_sort: String,
    /// Upstream's `hiddenNavigationEntries` (localStorage key
    /// `t3code.hiddenNavigationEntries`): which of the sidebar's optional
    /// links are hidden. Settings is never hideable, so it is not stored here.
    #[serde(default)]
    hidden_nav_entries: Vec<String>,
    /// Upstream `persistComposerContextStrip`: once a thread has started, keep
    /// the branch and worktree controls below the composer instead of leaving
    /// them only in the thread header.
    #[serde(default)]
    persist_composer_context_strip: bool,
    /// Upstream `contrast`: 0..100 with 50 neutral. Applied to the palette
    /// itself - ink and hairlines - not kept as a flag that changes nothing.
    #[serde(default = "default_contrast")]
    contrast: f32,
    /// Upstream `panelAnimationDurationMs`: 0..400, default 0. Fed to egui's
    /// own animation time, so it changes how fast panels open and close rather
    /// than storing a number nothing reads.
    #[serde(default)]
    panel_animation_ms: u32,
    /// Upstream `glassOpacity`: 40..100, default 80. How solid the floating
    /// surfaces are, read by the theme when it builds the window fill.
    #[serde(default = "default_glass_opacity")]
    glass_opacity: f32,
    /// Upstream `timestampFormat`: `locale`, `12-hour` or `24-hour`.
    #[serde(default = "default_timestamp_format")]
    timestamp_format: String,
}

fn default_timestamp_format() -> String {
    "locale".to_owned()
}

fn default_sidebar_project_sort() -> String {
    "manual".to_owned()
}

fn default_glass_opacity() -> f32 {
    80.0
}

fn default_contrast() -> f32 {
    50.0
}

fn default_chat_width() -> String {
    "comfortable".to_string()
}

fn default_send_shortcut() -> String {
    "enter".to_string()
}

fn default_follow_up_behavior() -> String {
    "steer".to_string()
}

fn default_sidebar_row_layout() -> String {
    "comfortable".to_string()
}

fn default_effort_display() -> String {
    "label".to_string()
}

fn default_thread_details() -> String {
    "project,provider,access".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            type_scale_percent: default_type_scale_percent(),
            theme_mode: default_theme_mode(),
            tool_call_visibility: "show_all".to_owned(),
            skills_in_slash_menu: false,
            notify_on_approval: true,
            notify_on_input: true,
            notify_on_completion: true,
            notify_on_failure: true,
            awareness_device_id: default_awareness_device_id(),
            theme_family: default_theme_family(),
            in_app_notifications: true,
            send_shortcut: default_send_shortcut(),
            follow_up_behavior: default_follow_up_behavior(),
            confirm_unpin: false,
            confirm_archive: false,
            sidebar_row_layout: default_sidebar_row_layout(),
            effort_display: default_effort_display(),
            thread_details: default_thread_details(),
            drafts: std::collections::BTreeMap::new(),
            chat_width: default_chat_width(),
            project_order: Vec::new(),
            sidebar_project_sort: default_sidebar_project_sort(),
            window_width: 0.0,
            window_height: 0.0,
            window_maximized: false,
            hidden_nav_entries: Vec::new(),
            persist_composer_context_strip: false,
            contrast: default_contrast(),
            panel_animation_ms: 0,
            glass_opacity: default_glass_opacity(),
            timestamp_format: default_timestamp_format(),
        }
    }
}

impl DesktopSettings {
    fn path() -> PathBuf {
        default_data_dir().join("desktop-settings.json")
    }

    fn load() -> Self {
        let Some(text) = std::fs::read_to_string(Self::path()).ok() else {
            return Self::default();
        };
        if let Ok(settings) = serde_json::from_str(&text) {
            return settings;
        }
        // A settings file written before a field existed would otherwise fail
        // to parse and silently reset everything the user has set. Fill the
        // fields this build added and read the rest back as written.
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self::default();
        };
        if let Some(map) = value.as_object_mut() {
            map.entry("type_scale_percent")
                .or_insert_with(|| serde_json::json!(default_type_scale_percent()));
            map.entry("theme_mode")
                .or_insert_with(|| serde_json::json!(default_theme_mode()));
            map.entry("tool_call_visibility")
                .or_insert_with(|| serde_json::json!("show_all"));
            map.entry("skills_in_slash_menu")
                .or_insert_with(|| serde_json::json!(false));
            map.entry("theme_family")
                .or_insert_with(|| serde_json::json!(default_theme_family()));
            map.entry("notify_on_approval")
                .or_insert_with(|| serde_json::json!(true));
            map.entry("notify_on_input")
                .or_insert_with(|| serde_json::json!(true));
            map.entry("notify_on_completion")
                .or_insert_with(|| serde_json::json!(true));
            map.entry("notify_on_failure")
                .or_insert_with(|| serde_json::json!(true));
            map.entry("awareness_device_id")
                .or_insert_with(|| serde_json::json!(default_awareness_device_id()));
        }
        serde_json::from_value(value).unwrap_or_default()
    }

    fn save(&self) {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
    }
}

/// A unified diff, line by line, the way T3 colours one: additions green,
/// deletions red, hunk and file headers muted.
fn ui_diff_block(ui: &mut egui::Ui, salt: &str, patch: &str, max_height: f32) {
    egui::ScrollArea::vertical()
        .id_salt(salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for line in patch.lines() {
                let color = if line.starts_with("+++") || line.starts_with("---") {
                    t3_theme::palette().text_muted
                } else if line.starts_with('+') {
                    Color32::from_rgb(22, 128, 61)
                } else if line.starts_with('-') {
                    Color32::from_rgb(190, 45, 45)
                } else if line.starts_with("@@") || line.starts_with("diff --git") {
                    t3_theme::palette().text_muted
                } else {
                    t3_theme::palette().text
                };
                ui.label(
                    RichText::new(line)
                        .monospace()
                        .size(type_scale::small())
                        .color(color),
                );
            }
        });
}

fn enter_pressed(ui: &egui::Ui, response: &egui::Response) -> bool {
    response.lost_focus() && ui.ctx().input(|input| input.key_pressed(egui::Key::Enter))
}

fn status_color(status: &str) -> Color32 {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" | "active" | "streaming" | "working" | "busy" | "generating" | "queued"
        | "pending" | "processing" => Color32::from_rgb(22, 163, 74),
        "completed" | "complete" | "done" | "success" | "succeeded" | "ok" => {
            Color32::from_rgb(22, 163, 74)
        }
        "failed" | "error" | "errored" => Color32::from_rgb(220, 38, 38),
        "cancelled" | "canceled" | "interrupted" => Color32::from_rgb(217, 119, 6),
        _ => Color32::from_rgb(100, 116, 139),
    }
}

fn role_color(role: &str) -> Color32 {
    match role.trim().to_ascii_lowercase().as_str() {
        "user" => Color32::from_rgb(37, 99, 235),
        "assistant" => Color32::from_rgb(22, 163, 74),
        "tool" => Color32::from_rgb(217, 119, 6),
        "error" => Color32::from_rgb(220, 38, 38),
        _ => Color32::from_rgb(100, 116, 139),
    }
}

/// Format a Unix timestamp in seconds as `YYYY-MM-DD HH:MM:SS UTC` without
/// external crates (civil-from-days algorithm, as in the web UI).
/// `Access` serialises kebab-case (`read-only`, `operator`, `admin`); older
/// rows may carry the variant name, so both spellings land on the same label.
/// T3's own option labels for `sendShortcut` (Settings > Chat), with the
/// modifier spelled the way a Linux T3 spells it.
fn send_shortcut_label(value: &str) -> &'static str {
    match value {
        "mod-enter" => "Ctrl + Enter always",
        "mod-enter-multiline" => "Ctrl + Enter for multiline prompts",
        _ => "Enter",
    }
}

fn schedule_interval_label(seconds: i64) -> String {
    match seconds {
        0 => "Once".to_string(),
        value if value % 86_400 == 0 => format!("Every {} day(s)", value / 86_400),
        value if value % 3600 == 0 => format!("Every {} hour(s)", value / 3600),
        value => format!("Every {} minutes", value / 60),
    }
}

fn access_label(value: &str) -> String {
    match value {
        "ReadOnly" | "read-only" => "read-only".to_string(),
        "Operator" | "operator" => "operator".to_string(),
        "Admin" | "admin" => "admin".to_string(),
        other => other.to_string(),
    }
}

fn format_timestamp(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (hour, minute, second) = (secs / 3600, (secs % 3600) / 60, secs % 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Run timestamps from the API are milliseconds (`store::timestamp`);
/// message timestamps are seconds. Normalize before formatting.
fn format_run_time(value: i64) -> String {
    let seconds = if value > 10_000_000_000 {
        value / 1000
    } else {
        value
    };
    format_timestamp(seconds)
}

/// Read a file the composer is about to carry: its name, its bytes, and
/// whether it is an image, with the limits the server would enforce.
fn read_composer_file(path: &std::path::Path) -> Result<(String, Vec<u8>, bool)> {
    use std::io::Read as _;
    let name = path
        .file_name()
        .context("File has no name")?
        .to_string_lossy()
        .into_owned();
    ensure!(std::fs::metadata(path)?.is_file(), "`{name}` is not a regular file");
    let image = is_composer_image_path(&name);
    let limit = if image {
        workbench::composer_image::MAX_IMAGE_BYTES
    } else {
        32 * 1024
    };
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "`{name}` exceeds the {limit}-byte attachment limit");
    Ok((name, bytes, image))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The picker hands the composer a path; this is that path becoming a
    /// staged attachment, with the same limits a dropped file meets.
    #[test]
    fn a_chosen_path_becomes_a_staged_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "hello from the picker").unwrap();
        let (name, bytes, image) = read_composer_file(&notes).unwrap();
        assert_eq!(name, "notes.txt");
        assert_eq!(bytes, b"hello from the picker");
        assert!(!image);

        let big = dir.path().join("big.txt");
        std::fs::write(&big, vec![b'x'; 33 * 1024]).unwrap();
        assert!(read_composer_file(&big).is_err());
    }

    #[test]
    fn palette_commands_include_actions_and_threads() {
        let thread = Thread {
            id: 7,
            project_id: 1,
            title: "Review the build".into(),
            provider: "codex".into(),
            model: None,
            status: "idle".into(),
            writable: true,
            cwd: "/repo".into(),
            archived: false,
            side_chat: false,
            pinned: false,
            created_at: None,
            archived_at: None,
            updated_at: None,
        };
        let commands = palette_commands(&[thread]);
        assert!(commands
            .iter()
            .any(|(label, action)| label == "Review the build"
                && *action == PaletteAction::Thread(7)));
        assert!(commands
            .iter()
            .any(|(_, action)| *action == PaletteAction::Refresh));
        assert!(commands
            .iter()
            .any(|(_, action)| *action == PaletteAction::Tab(WorkspaceTab::Terminal)));
    }

    #[test]
    fn connection_catalog_upserts_removes_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = ConnectionCatalog::load(dir.path());
        assert!(catalog.profiles.is_empty());
        assert_eq!(catalog.active, None);

        let alpha = ConnectionProfile {
            label: "alpha".into(),
            url: "http://127.0.0.1:1111".into(),
            token_file: "/tmp/a-token".into(),
        };
        let beta = ConnectionProfile {
            label: "beta".into(),
            url: "http://127.0.0.1:2222".into(),
            token_file: String::new(),
        };
        assert_eq!(catalog.upsert(alpha.clone()), "alpha");
        catalog.upsert(beta.clone());
        catalog.active = Some("beta".into());
        catalog.save(dir.path()).unwrap();

        let loaded = ConnectionCatalog::load(dir.path());
        assert_eq!(loaded.profiles.len(), 2);
        assert_eq!(loaded.active.as_deref(), Some("beta"));
        assert_eq!(
            loaded.find("http://127.0.0.1:1111", "/tmp/a-token").map(|p| p.label.as_str()),
            Some("alpha")
        );
        assert_eq!(loaded.active_profile().map(|p| p.label.as_str()), Some("beta"));

        // Same (url, token_file) replaces the label instead of duplicating.
        let mut loaded = loaded;
        let renamed = ConnectionProfile {
            label: "alpha2".into(),
            ..alpha
        };
        assert_eq!(loaded.upsert(renamed), "alpha2");
        assert_eq!(loaded.profiles.len(), 2);

        // Removing the active profile clears active; others stay.
        loaded.remove("beta");
        assert_eq!(loaded.active, None);
        assert_eq!(loaded.profiles.len(), 1);

        // Corrupt/missing files load as an empty catalog, never error.
        std::fs::write(dir.path().join("connections.json"), "not json").unwrap();
        assert!(ConnectionCatalog::load(dir.path()).profiles.is_empty());

        assert_eq!(default_profile_label("http://127.0.0.1:7878"), "127.0.0.1:7878");
        assert_eq!(default_profile_label("https://example.com"), "example.com");
    }

    #[test]
    fn editor_reseeds_on_connection_switch_same_thread_id() {
        // Same connection + thread: keep in-progress edits.
        assert!(!editor_needs_seed(Some((0, 1)), 0, 1));
        // Same numeric id after a reconnect must reseed (the stale-title bug).
        assert!(editor_needs_seed(Some((0, 1)), 1, 1));
        // Different thread on the same connection reseeds.
        assert!(editor_needs_seed(Some((0, 1)), 0, 2));
        // Never seeded always seeds.
        assert!(editor_needs_seed(None, 0, 1));
    }

    #[test]
    fn server_url_rules_mirror_the_cli() {
        let loopback = validate_server_url("http://127.0.0.1:7878").unwrap();
        assert_eq!(loopback.as_str(), "http://127.0.0.1:7878/");
        assert!(validate_server_url("http://localhost:7878").is_ok());
        assert!(validate_server_url("http://[::1]:7878").is_ok());
        assert!(validate_server_url("https://workbench.example").is_ok());
        assert!(validate_server_url("http://workbench.example").is_err());
        assert!(validate_server_url("http://127.0.0.1:7878@evil.example").is_err());
        assert!(validate_server_url("ftp://127.0.0.1:7878").is_err());
        assert!(validate_server_url("").is_err());
        assert!(validate_server_url("not a url").is_err());
        // Path/query/fragment are dropped: the client always uses origin +
        // /api/v1/…, exactly like the CLI's absolute joins.
        let with_path = validate_server_url("https://example.com/some/path?x=1#frag").unwrap();
        assert_eq!(with_path.as_str(), "https://example.com/");
    }

    #[test]
    fn tokens_must_be_header_safe() {
        assert_eq!(clean_token("  abc123\n").unwrap(), "abc123");
        assert!(clean_token("").is_err());
        assert!(clean_token("has space").is_err());
        assert!(clean_token("tab\ttoken").is_err());
        assert!(clean_token("café").is_err());
    }

    #[test]
    fn timestamp_formatting_matches_web_ui() {
        assert_eq!(format_timestamp(1_700_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(format_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_run_time(1_700_000_000_123),
            "2023-11-14 22:13:20 UTC"
        );
    }

    #[test]
    fn model_validation_mirrors_server() {
        assert_eq!(validated_model("  ").unwrap(), None);
        assert_eq!(validated_model("gpt-5").unwrap(), Some("gpt-5".to_owned()));
        assert!(validated_model("-flag").is_err());
        assert!(validated_model("two words").is_err());
    }

    #[test]
    fn ansi_stripping_keeps_plain_text() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m plain"), "red plain");
        assert_eq!(strip_ansi("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://example.com\u{07}link\u{1b}]8;;\u{07}"),
            "link"
        );
        assert_eq!(strip_ansi("no escapes"), "no escapes");
    }

    #[test]
    fn parent_paths_stop_at_workspace_root() {
        assert_eq!(parent_path("."), None);
        assert_eq!(parent_path(""), None);
        assert_eq!(parent_path("src"), Some(".".to_owned()));
        assert_eq!(parent_path("src/lib.rs"), Some("src".to_owned()));
        assert_eq!(parent_path("src/lib/"), Some("src".to_owned()));
    }

    #[test]
    fn local_status_describes_ownership_honestly() {
        assert!(LocalStatus::NotStarted.describe().contains("not started"));
        let external = LocalStatus::External("http://127.0.0.1:7878/".into()).describe();
        assert!(external.contains("not owned"), "{external}");
        let running = LocalStatus::Running {
            pid: 42,
            origin: "http://127.0.0.1:7878/".into(),
        }
        .describe();
        assert!(running.contains("pid 42"), "{running}");
        let failed = LocalStatus::Failed("boom\ndetails".into()).describe();
        assert!(
            failed.contains("boom") && !failed.contains("details"),
            "{failed}"
        );
    }

    #[test]
    fn absolutize_keeps_absolute_paths() {
        assert_eq!(
            absolutize("/tmp/project").unwrap(),
            Path::new("/tmp/project").display().to_string()
        );
    }

    /// Draws known colours through the same renderer the window presents with
    /// and reads the bytes back. A channel swap used to hide behind a grey
    /// palette: the accent arrived with red and blue reversed.
    #[test]
    fn renderer_preserves_requested_colour_channels() {
        use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};

        let colours = [
            ("red", Color32::from_rgb(255, 0, 0)),
            ("green", Color32::from_rgb(0, 255, 0)),
            ("blue", Color32::from_rgb(0, 0, 255)),
            ("accent", t3_theme::palette().accent),
            ("grey", Color32::from_rgb(0x80, 0x80, 0x80)),
        ];
        let size = 48usize;
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size as f32, size as f32),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    for (index, (_, colour)) in colours.iter().enumerate() {
                        let x = index as f32 * 9.0;
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(egui::pos2(x, 4.0), egui::vec2(8.0, 8.0)),
                            0,
                            *colour,
                        );
                    }
                });
        });
        let primitives = ctx.tessellate(output.shapes, 1.0);
        let mut buffer = vec![[0u8, 0, 0, 0]; size * size];
        let mut renderer = EguiSoftwareRender::new(ColorFieldOrder::Rgba);
        {
            let mut target = BufferMutRef::new(&mut buffer, size, size);
            renderer.render(&mut target, &primitives, &output.textures_delta, 1.0);
        }
        for (index, (name, colour)) in colours.iter().enumerate() {
            let x = index * 9 + 4;
            let pixel = buffer[8 * size + x];
            assert_eq!(
                [pixel[0], pixel[1], pixel[2]],
                [colour.r(), colour.g(), colour.b()],
                "{name} came back as {pixel:?}",
            );
        }
    }
}
