//! Local, persistent, interactive terminals backed by a real PTY.
//!
//! One terminal (one shell process attached to one pseudo-terminal) is kept
//! per thread id for as long as the host process runs. A shell is spawned
//! *only* when [`Terminals::open`] is explicitly called, and only on this
//! machine: there are no remote invocations of any kind. Closing the browser
//! client does not close a terminal; dropping the connection is harmless
//! because all terminal state lives here, not in a request handler. Call
//! [`Terminals::close`] for one thread or [`Terminals::shutdown`] for all of
//! them when cleanup is actually wanted (for example from the host's own
//! Ctrl-C / SIGINT handling).
//!
//! Input bytes are passed through to the PTY master unchanged, so control
//! bytes keep their normal terminal meaning: `0x03` is Ctrl-C (the line
//! discipline turns it into SIGINT for the foreground process group),
//! `0x04` is Ctrl-D, arrow keys and other escape sequences reach the shell
//! exactly as a local terminal would send them.
//!
//! Output is kept in a bounded in-memory scrollback buffer. [`Terminals::snapshot`]
//! returns the current scrollback as text, and [`Terminals::subscribe`]
//! offers the raw output chunks as they arrive for streaming callers.

use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use portable_pty::{Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, broadcast};

/// Default terminal height used when a terminal is first opened. Callers
/// (usually a browser terminal widget) resize it to the real size.
const DEFAULT_ROWS: u16 = 24;
/// Default terminal width used when a terminal is first opened.
const DEFAULT_COLS: u16 = 80;
/// Maximum scrollback retained per terminal, in bytes of raw PTY output.
/// Older output is dropped from the front once this bound is exceeded.
const MAX_SCROLLBACK_BYTES: usize = 256 * 1024;
/// Maximum number of input bytes accepted by a single
/// [`Terminals::write`] call.
const MAX_WRITE_BYTES: usize = 256 * 1024;
/// Read chunk size for the PTY output reader thread.
const READ_CHUNK_BYTES: usize = 8 * 1024;
/// Number of output chunks retained for [`Terminals::subscribe`] callers
/// that temporarily fall behind. Slow subscribers may see a
/// `broadcast::error::RecvError::Lagged` and can resync from a snapshot.
const BROADCAST_CAPACITY: usize = 256;
/// Grace period after SIGHUP before escalating a close to SIGTERM.
const HUP_GRACE: Duration = Duration::from_millis(500);
/// Grace period after SIGTERM before escalating a close to SIGKILL.
const TERM_GRACE: Duration = Duration::from_millis(500);
/// How long to wait for a killed shell to be reaped before giving up and
/// detaching its monitor thread.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for a session's reader/monitor thread to finish during
/// close before detaching it. This only matters if a detached grandchild
/// process is still holding the PTY slave side open.
const JOIN_GRACE: Duration = Duration::from_millis(500);

/// A point-in-time view of one terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct TerminalSnapshot {
    /// Everything currently in the terminal's scrollback buffer, decoded as
    /// UTF-8 lossily and including any ANSI escape sequences the shell or
    /// its programs emitted.
    pub text: String,
    /// Whether the shell process is still alive.
    pub running: bool,
}

/// Handle to the set of live terminals, one per thread id.
///
/// Cheap to clone; all clones share the same terminals. This is the object
/// the host application owns for its whole lifetime.
#[derive(Clone, Default)]
pub(crate) struct Terminals {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    sessions: Mutex<HashMap<i64, Arc<Session>>>,
    /// Final scrollback kept after a close that asked to keep history.
    histories: Mutex<HashMap<i64, TerminalSnapshot>>,
    /// Serializes concurrent `open` calls so two racing callers for the
    /// same thread cannot both spawn a shell.
    open_gate: AsyncMutex<()>,
    /// Serializes concurrent `shutdown` calls so one finishing cannot
    /// clear the shutting-down flag while another is still closing sessions.
    shutdown_gate: AsyncMutex<()>,
    shutting_down: AtomicBool,
}

/// Bounded scrollback plus the state the reader/monitor threads publish.
#[derive(Default)]
struct Scrollback {
    buffer: VecDeque<u8>,
    /// Whether the "[Terminal exited]" marker has been appended yet.
    exit_marker_appended: bool,
    /// Human-readable note about how the shell exited, recorded by the
    /// monitor thread. Empty for a clean exit; used in the exit marker.
    exit_status: Option<String>,
}

impl Scrollback {
    fn append(&mut self, bytes: &[u8]) {
        self.buffer.extend(bytes.iter().copied());
        if self.buffer.len() > MAX_SCROLLBACK_BYTES {
            let excess = self.buffer.len() - MAX_SCROLLBACK_BYTES;
            self.buffer.drain(..excess);
        }
    }

    fn text(&self) -> String {
        let bytes: Vec<u8> = self.buffer.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

struct Session {
    thread_id: i64,
    /// PID of the shell (the PTY session leader), if the platform reports
    /// one. Used for process-group signalling during close.
    pid: Option<u32>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    killer: Arc<Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>>,
    scrollback: Arc<Mutex<Scrollback>>,
    chunks: broadcast::Sender<Vec<u8>>,
    clears: broadcast::Sender<()>,
    running: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
    size_rows: AtomicU16,
    size_cols: AtomicU16,
    /// Serializes async `write` calls so input chunks reach the PTY in
    /// the order callers submitted them, even though the actual write
    /// happens on a blocking thread.
    write_gate: AsyncMutex<()>,
    resize_gate: AsyncMutex<()>,
    /// Serializes `close_session_blocking` for this session.
    close_gate: Mutex<()>,
    reader_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    monitor_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Session {
    fn is_live(&self) -> bool {
        self.running.load(Ordering::SeqCst)
            && !self.closing.load(Ordering::SeqCst)
            && !self.exited.load(Ordering::SeqCst)
            && !self.reader_eof.load(Ordering::SeqCst)
    }

    fn ensure_live(&self) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            bail!("terminal for thread {} is closing", self.thread_id);
        }
        if self.exited.load(Ordering::SeqCst)
            || self.reader_eof.load(Ordering::SeqCst)
            || !self.running.load(Ordering::SeqCst)
        {
            bail!(
                "terminal for thread {} has exited; open a new terminal to start another shell",
                self.thread_id
            );
        }
        Ok(())
    }

    fn snapshot(&self) -> TerminalSnapshot {
        TerminalSnapshot {
            text: lock(&self.scrollback).text(),
            running: self.is_live(),
        }
    }
}

/// Lock a std mutex, recovering the inner value if a previous holder
/// panicked, so a poisoned lock never takes down terminal handling.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Terminals {
    /// Open the terminal for `thread_id`, starting a shell in `cwd` if one
    /// is not already running.
    ///
    /// Idempotent while a shell is live for this thread: an existing live
    /// terminal is kept as-is (its working directory and state are left
    /// untouched) and no second shell is spawned. If the previous shell
    /// has exited, a fresh shell is started with an empty scrollback.
    ///
    /// This is the only operation that launches a shell, and it should only
    /// be called in response to an explicit user request to open a terminal.
    pub(crate) async fn open(&self, thread_id: i64, cwd: PathBuf) -> Result<()> {
        let _open_guard = self.inner.open_gate.lock().await;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("terminal manager is shutting down");
        }
        lock(&self.inner.histories).remove(&thread_id);

        if let Some(existing) = self.session(thread_id) {
            if existing.is_live() {
                return Ok(());
            }
            // The old shell is gone but its scrollback is still around.
            // Remove it (only if the map still points at this session) and
            // clean it up before starting a replacement, so a lingering
            // reader thread or detached grandchild from the old terminal
            // cannot outlive the new one unintentionally.
            {
                let mut sessions = lock(&self.inner.sessions);
                if sessions
                    .get(&thread_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &existing))
                {
                    sessions.remove(&thread_id);
                }
            }
            if let Err(error) = close_session_async(existing).await {
                tracing::warn!(
                    thread_id,
                    error = %error,
                    "cleaning up the previous exited terminal failed; starting a fresh one anyway"
                );
            }
        }

        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("terminal manager is shutting down");
        }
        lock(&self.inner.histories).remove(&thread_id);

        let session = tokio::task::spawn_blocking(move || create_session(thread_id, cwd))
            .await
            .context("terminal startup task failed")??;

        enum InsertOutcome {
            Inserted,
            DuplicateLive,
            ShuttingDown,
        }
        let outcome = {
            let mut sessions = lock(&self.inner.sessions);
            if self.inner.shutting_down.load(Ordering::SeqCst) {
                InsertOutcome::ShuttingDown
            } else if sessions
                .get(&thread_id)
                .is_some_and(|current| current.is_live())
            {
                // Defensive: the open gate should make this unreachable,
                // but never spawn a second live shell for one thread.
                InsertOutcome::DuplicateLive
            } else {
                sessions.insert(thread_id, Arc::clone(&session));
                InsertOutcome::Inserted
            }
        };

        match outcome {
            InsertOutcome::Inserted => Ok(()),
            InsertOutcome::DuplicateLive => {
                let _ = close_session_async(session).await;
                Ok(())
            }
            InsertOutcome::ShuttingDown => {
                let _ = close_session_async(session).await;
                bail!("terminal manager is shutting down")
            }
        }
    }

    /// Write raw input bytes (keystrokes, pasted text, control bytes) to
    /// the terminal for `thread_id`, exactly as if typed on a keyboard.
    ///
    /// The write itself runs on a blocking thread, so a PTY whose input
    /// buffer is momentarily full cannot stall the async runtime.
    pub(crate) async fn write(&self, thread_id: i64, text: Vec<u8>) -> Result<()> {
        if text.len() > MAX_WRITE_BYTES {
            bail!(
                "terminal write of {} bytes exceeds the {} byte limit per write",
                text.len(),
                MAX_WRITE_BYTES
            );
        }
        let session = self.live_session(thread_id)?;
        if text.is_empty() {
            return Ok(());
        }
        // Hold the per-session write gate across the blocking write so
        // concurrent callers cannot overtake each other.
        let _write_guard = session.write_gate.lock().await;
        session.ensure_live()?;
        let writer = Arc::clone(&session.writer);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut guard = lock(&writer);
            let Some(writer) = guard.as_mut() else {
                bail!("terminal for thread {thread_id} is closing");
            };
            writer
                .write_all(&text)
                .with_context(|| format!("failed to write to terminal for thread {thread_id}"))?;
            writer
                .flush()
                .with_context(|| format!("failed to flush terminal for thread {thread_id}"))?;
            Ok(())
        })
        .await
        .context("terminal writer task failed")?
    }

    /// Resize the terminal for `thread_id` to `rows` x `cols`.
    ///
    /// Resizing to the size the terminal already has is a no-op. A resize
    /// delivers SIGWINCH to the foreground process group, as a real
    /// terminal resize would.
    pub(crate) async fn resize(&self, thread_id: i64, rows: u16, cols: u16) -> Result<()> {
        if rows == 0 || cols == 0 {
            bail!("terminal resize requires at least 1 row and 1 column");
        }
        let session = self.live_session(thread_id)?;
        if session.size_rows.load(Ordering::SeqCst) == rows
            && session.size_cols.load(Ordering::SeqCst) == cols
        {
            return Ok(());
        }
        let _resize_guard = session.resize_gate.lock().await;
        session.ensure_live()?;
        if session.size_rows.load(Ordering::SeqCst) == rows
            && session.size_cols.load(Ordering::SeqCst) == cols
        {
            return Ok(());
        }
        let master = Arc::clone(&session.master);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut guard = lock(&master);
            let Some(master) = guard.as_mut() else {
                bail!("terminal for thread {thread_id} is closing");
            };
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .with_context(|| {
                    format!("failed to resize terminal for thread {thread_id} to {cols}x{rows}")
                })?;
            Ok(())
        })
        .await
        .context("terminal resize task failed")??;
        session.size_rows.store(rows, Ordering::SeqCst);
        session.size_cols.store(cols, Ordering::SeqCst);
        Ok(())
    }

    /// Return the current scrollback and liveness for `thread_id`, or
    /// `None` if no terminal has been opened for it (or it has been closed).
    ///
    /// A terminal whose shell has exited but which has not been closed yet
    /// returns `Some` snapshot with `running == false`, so callers can show
    /// the final output before reopening.
    pub(crate) async fn snapshot(&self, thread_id: i64) -> Option<TerminalSnapshot> {
        if let Some(session) = self.session(thread_id) {
            return Some(session.snapshot());
        }
        lock(&self.inner.histories).get(&thread_id).cloned()
    }

    /// Subscribe to the terminal's raw output stream.
    ///
    /// Returns the current snapshot together with a receiver for output
    /// chunks arriving after this call. The snapshot and receiver are taken
    /// atomically with respect to output, so replaying the snapshot and
    /// then appending received chunks reproduces the terminal output
    /// without gaps or duplicates.
    ///
    /// Chunks are raw PTY bytes and may split or merge terminal output
    /// arbitrarily. If the caller falls too far behind it may receive
    /// `broadcast::error::RecvError::Lagged`; resync by taking a fresh
    /// snapshot. This is the efficient streaming path: no polling and no
    /// copying of the whole scrollback per update.
    pub(crate) async fn subscribe(
        &self,
        thread_id: i64,
    ) -> Result<(
        TerminalSnapshot,
        broadcast::Receiver<Vec<u8>>,
        broadcast::Receiver<()>,
    )> {
        let Some(session) = self.session(thread_id) else {
            if let Some(history) = lock(&self.inner.histories).get(&thread_id).cloned() {
                // A closed terminal with kept history has no live output; the
                // sender is dropped so the caller's stream completes.
                let (sender, receiver) = broadcast::channel(1);
                let (clear_sender, clear_receiver) = broadcast::channel(1);
                drop(sender);
                drop(clear_sender);
                return Ok((history, receiver, clear_receiver));
            }
            bail!("terminal for thread {thread_id} is not open");
        };
        // Hold the scrollback lock while subscribing so no chunk can be
        // both included in the snapshot and delivered to the receiver (or
        // missed by both): the reader broadcasts while holding this lock.
        let scrollback = lock(&session.scrollback);
        let receiver = session.chunks.subscribe();
        let clear_receiver = session.clears.subscribe();
        let snapshot = TerminalSnapshot {
            text: scrollback.text(),
            running: session.is_live(),
        };
        drop(scrollback);
        Ok((snapshot, receiver, clear_receiver))
    }

    /// (thread_id, running, pid) for every known terminal session.
    pub(crate) async fn summaries(&self) -> Vec<(i64, bool, Option<u32>)> {
        lock(&self.inner.sessions)
            .values()
            .map(|session| (session.thread_id, session.is_live(), session.pid))
            .collect()
    }

    /// Clear the scrollback for `thread_id` (the shell keeps running).
    pub(crate) async fn clear(&self, thread_id: i64) -> Result<()> {
        let Some(session) = self.session(thread_id) else {
            bail!("terminal for thread {thread_id} is not open");
        };
        lock(&session.scrollback).buffer.clear();
        let _ = session.clears.send(());
        Ok(())
    }

    /// Close the terminal for `thread_id`, terminating its shell.
    ///
    /// Closing a thread with no open terminal is a no-op. The scrollback
    /// is discarded; reopening starts a fresh shell. Safe to call when a
    /// browser client disconnects if the application wants disconnect to
    /// end the terminal (terminals otherwise survive disconnects).
    pub(crate) async fn close(&self, thread_id: i64) -> Result<()> {
        self.close_with_history(thread_id, false).await
    }

    /// Close the terminal, optionally keeping its final scrollback for a
    /// later attach (`deleteHistory: false`).
    pub(crate) async fn close_with_history(
        &self,
        thread_id: i64,
        keep_history: bool,
    ) -> Result<()> {
        let session = {
            let mut sessions = lock(&self.inner.sessions);
            sessions.remove(&thread_id)
        };
        let snapshot = session.as_ref().map(|session| {
            let mut snapshot = session.snapshot();
            snapshot.running = false;
            snapshot
        });
        if keep_history {
            if let Some(snapshot) = snapshot {
                lock(&self.inner.histories).insert(thread_id, snapshot);
            }
        } else {
            lock(&self.inner.histories).remove(&thread_id);
        }
        let Some(session) = session else {
            return Ok(());
        };
        close_session_async(session).await
    }

    /// Close every open terminal, terminating all shells. Intended for
    /// host cleanup when the application itself is shutting down (for
    /// example on Ctrl-C). Idempotent.
    pub(crate) async fn shutdown(&self) {
        let _shutdown_guard = self.inner.shutdown_gate.lock().await;
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let sessions: Vec<Arc<Session>> = {
            let mut map = lock(&self.inner.sessions);
            map.drain().map(|(_, session)| session).collect()
        };
        if !sessions.is_empty() {
            // Close sessions in parallel on a blocking thread: each close
            // may take its grace period, and shutdown should not pay that
            // serially per terminal.
            let joined = tokio::task::spawn_blocking(move || {
                std::thread::scope(|scope| {
                    for session in &sessions {
                        let session = Arc::clone(session);
                        scope.spawn(move || {
                            if let Err(error) = close_session_blocking(&session) {
                                tracing::warn!(
                                    thread_id = session.thread_id,
                                    error = %error,
                                    "failed to clean up terminal during shutdown"
                                );
                            }
                        });
                    }
                });
            })
            .await;
            if let Err(error) = joined {
                tracing::warn!(error = %error, "terminal shutdown task failed");
            }
        }
        self.inner.shutting_down.store(false, Ordering::SeqCst);
    }

    fn session(&self, thread_id: i64) -> Option<Arc<Session>> {
        lock(&self.inner.sessions).get(&thread_id).cloned()
    }

    fn live_session(&self, thread_id: i64) -> Result<Arc<Session>> {
        let Some(session) = self.session(thread_id) else {
            bail!("terminal for thread {thread_id} is not open; open it first");
        };
        session.ensure_live()?;
        Ok(session)
    }
}

async fn close_session_async(session: Arc<Session>) -> Result<()> {
    tokio::task::spawn_blocking(move || close_session_blocking(&session))
        .await
        .context("terminal cleanup task failed")?
}

/// Create a PTY and start a shell in it. Blocking; call via
/// `spawn_blocking`. On any failure after the shell was spawned, the shell
/// is signalled for termination and the PTY is dropped, so a half-started
/// terminal does not leave a running shell behind.
fn create_session(thread_id: i64, cwd: PathBuf) -> Result<Arc<Session>> {
    let cwd = resolve_cwd(&cwd)?;
    let (program, args) = interactive_shell();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to create a pseudo-terminal")?;

    let mut command = CommandBuilder::new(&program);
    command.cwd(&cwd);
    for arg in &args {
        command.arg(arg);
    }
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");

    let child = pair
        .slave
        .spawn_command(command)
        .with_context(|| format!("failed to start shell {program:?} in {}", cwd.display()))?;
    // The parent must drop its slave handle or the reader will never see
    // EOF when the shell exits. (The field order also drops it first.)
    drop(pair.slave);

    let pid = child.process_id();
    let mut killer = child.clone_killer();

    let reader = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(error) => {
            let _ = killer.kill();
            return Err(error).context("failed to open the pseudo-terminal for reading");
        }
    };
    let writer = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(error) => {
            let _ = killer.kill();
            return Err(error).context("failed to open the pseudo-terminal for writing");
        }
    };

    let scrollback = Arc::new(Mutex::new(Scrollback::default()));
    let (chunks, _) = broadcast::channel(BROADCAST_CAPACITY);
    let (clears, _) = broadcast::channel(8);
    let running = Arc::new(AtomicBool::new(true));
    let closing = Arc::new(AtomicBool::new(false));
    let exited = Arc::new(AtomicBool::new(false));
    let reader_eof = Arc::new(AtomicBool::new(false));

    // The monitor thread owns the child handle and blocks in `wait`, which
    // is what reaps the shell. Nobody else waits on the child, so there is
    // no double-wait race; close operations signal through the killer.
    let monitor_handle = std::thread::Builder::new()
        .name(format!("pty-monitor-{thread_id}"))
        .spawn({
            let running = Arc::clone(&running);
            let exited = Arc::clone(&exited);
            let scrollback = Arc::clone(&scrollback);
            move || monitor_loop(child, running, exited, scrollback)
        });
    let monitor_handle = match monitor_handle {
        Ok(handle) => handle,
        Err(error) => {
            let _ = killer.kill();
            return Err(error).context("failed to start the terminal monitor thread");
        }
    };

    let reader_handle = std::thread::Builder::new()
        .name(format!("pty-reader-{thread_id}"))
        .spawn({
            let running = Arc::clone(&running);
            let reader_eof = Arc::clone(&reader_eof);
            let scrollback = Arc::clone(&scrollback);
            let chunks = chunks.clone();
            move || reader_loop(reader, scrollback, chunks, running, reader_eof)
        });
    let reader_handle = match reader_handle {
        Ok(handle) => handle,
        Err(error) => {
            let _ = killer.kill();
            return Err(error).context("failed to start the terminal reader thread");
        }
    };

    Ok(Arc::new(Session {
        thread_id,
        pid,
        writer: Arc::new(Mutex::new(Some(writer))),
        master: Arc::new(Mutex::new(Some(pair.master))),
        killer: Arc::new(Mutex::new(Some(killer))),
        scrollback,
        chunks,
        clears,
        running,
        closing,
        exited,
        reader_eof,
        size_rows: AtomicU16::new(DEFAULT_ROWS),
        size_cols: AtomicU16::new(DEFAULT_COLS),
        write_gate: AsyncMutex::new(()),
        resize_gate: AsyncMutex::new(()),
        close_gate: Mutex::new(()),
        reader_handle: Mutex::new(Some(reader_handle)),
        monitor_handle: Mutex::new(Some(monitor_handle)),
    }))
}

/// Blocking reader loop: copies PTY output into the bounded scrollback and
/// onto the broadcast channel until EOF/error, then records the exit.
fn reader_loop(
    mut reader: Box<dyn Read + Send>,
    scrollback: Arc<Mutex<Scrollback>>,
    chunks: broadcast::Sender<Vec<u8>>,
    running: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
) {
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let chunk = &buffer[..count];
                // Broadcast while holding the scrollback lock so that
                // `subscribe` cannot slip between appending a chunk and
                // publishing it (see `Terminals::subscribe`).
                let mut state = lock(&scrollback);
                state.append(chunk);
                let _ = chunks.send(chunk.to_vec());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                tracing::debug!(error = %error, "terminal reader stopped");
                break;
            }
        }
    }

    reader_eof.store(true, Ordering::SeqCst);
    running.store(false, Ordering::SeqCst);
    let mut state = lock(&scrollback);
    if !state.exit_marker_appended {
        state.exit_marker_appended = true;
        let marker = match state.exit_status.as_deref() {
            Some(note) if !note.is_empty() => {
                format!("\r\n[Terminal exited: {note}]\r\n").into_bytes()
            }
            _ => b"\r\n[Terminal exited]\r\n".to_vec(),
        };
        state.append(&marker);
        let _ = chunks.send(marker);
    }
}

/// Blocking monitor loop: waits for (and thereby reaps) the shell, then
/// publishes its exit. Runs until the shell exits, however long that is.
fn monitor_loop(
    mut child: Box<dyn Child + Send + Sync>,
    running: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    scrollback: Arc<Mutex<Scrollback>>,
) {
    let note = match child.wait() {
        Ok(status) if status.success() => String::new(),
        Ok(status) => status.to_string(),
        Err(error) => format!("could not be reaped ({error})"),
    };
    exited.store(true, Ordering::SeqCst);
    running.store(false, Ordering::SeqCst);
    lock(&scrollback).exit_status = Some(note);
    // `child` is dropped here, after `wait` has reaped the process.
}

/// Terminate a session's shell and join its threads, with bounded waits at
/// every step. Blocking; must be called from a blocking thread (via
/// `spawn_blocking` or a shutdown scope thread). Best-effort signals are
/// escalated SIGHUP -> SIGTERM -> SIGKILL on Unix so a shell ignoring one
/// signal still cannot outlive its terminal.
fn close_session_blocking(session: &Session) -> Result<()> {
    let _close_guard = lock(&session.close_gate);
    session.closing.store(true, Ordering::SeqCst);
    session.running.store(false, Ordering::SeqCst);

    // Only signal a pid that has not been confirmed reaped: once the
    // monitor has waited on it, the pid may already have been recycled by
    // an unrelated process.
    if !session.exited.load(Ordering::SeqCst) {
        #[cfg(unix)]
        {
            signal_terminal(session, libc::SIGHUP);
            wait_for_exit(session, HUP_GRACE);
        }
        #[cfg(not(unix))]
        {
            kill_child(session);
            wait_for_exit(session, HUP_GRACE);
        }
    }
    if !session.exited.load(Ordering::SeqCst) {
        #[cfg(unix)]
        {
            signal_terminal(session, libc::SIGTERM);
            wait_for_exit(session, TERM_GRACE);
        }
        #[cfg(not(unix))]
        {
            kill_child(session);
            wait_for_exit(session, TERM_GRACE);
        }
    }
    if !session.exited.load(Ordering::SeqCst) {
        #[cfg(unix)]
        signal_terminal(session, libc::SIGKILL);
        kill_child(session);
        wait_for_exit(session, KILL_GRACE);
    }

    // Close our ends of the PTY. Non-blocking lock acquisition: a write
    // blocked on a full PTY holds the writer lock, and close must not
    // deadlock behind it. Anything not taken here is closed when the
    // last in-flight operation drops its references.
    let writer_to_drop = match session.writer.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(_) => None,
    };
    drop(writer_to_drop);
    let master_to_drop = match session.master.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(_) => None,
    };
    drop(master_to_drop);

    join_thread_bounded(
        &session.monitor_handle,
        JOIN_GRACE,
        "monitor",
        session.thread_id,
    );
    join_thread_bounded(
        &session.reader_handle,
        JOIN_GRACE,
        "reader",
        session.thread_id,
    );

    if session.exited.load(Ordering::SeqCst) {
        Ok(())
    } else {
        bail!(
            "terminal for thread {} did not exit after termination attempts (pid {:?}); \
             its monitor thread was detached",
            session.thread_id,
            session.pid
        )
    }
}

fn wait_for_exit(session: &Session, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if session.exited.load(Ordering::SeqCst) {
            return;
        }
        let monitor_finished = lock(&session.monitor_handle)
            .as_ref()
            .is_some_and(|handle| handle.is_finished());
        if monitor_finished || Instant::now() >= deadline {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(10).min(remaining));
    }
}

fn join_thread_bounded(
    slot: &Mutex<Option<std::thread::JoinHandle<()>>>,
    timeout: Duration,
    kind: &str,
    thread_id: i64,
) {
    let Some(handle) = lock(slot).take() else {
        return;
    };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(10).min(remaining));
    }
    if handle.is_finished() {
        if let Err(error) = handle.join() {
            tracing::warn!(
                thread_id,
                kind,
                "terminal {kind} thread panicked: {error:?}"
            );
        }
    } else {
        tracing::warn!(
            thread_id,
            kind,
            "terminal {kind} thread did not finish within {timeout:?}; detaching it"
        );
        drop(handle);
    }
}

fn kill_child(session: &Session) {
    let mut guard = lock(&session.killer);
    let Some(killer) = guard.as_mut() else {
        return;
    };
    if let Err(error) = killer.kill() {
        if session.exited.load(Ordering::SeqCst) {
            tracing::debug!(
                thread_id = session.thread_id,
                error = %error,
                "terminal shell was already gone when signalled"
            );
        } else {
            tracing::warn!(
                thread_id = session.thread_id,
                error = %error,
                "failed to signal terminal shell"
            );
        }
    }
}

/// Validate and normalize the working directory a shell should start in.
fn resolve_cwd(cwd: &Path) -> Result<PathBuf> {
    if cwd.as_os_str().is_empty() {
        bail!("terminal working directory must not be empty");
    }
    let metadata = std::fs::metadata(cwd).with_context(|| {
        format!(
            "terminal working directory {} is not accessible",
            cwd.display()
        )
    })?;
    if !metadata.is_dir() {
        bail!(
            "terminal working directory {} is not a directory",
            cwd.display()
        );
    }
    // Canonicalize on Unix so the shell's `pwd` matches what the caller
    // sees even through symlinks. On Windows, canonical paths carry a
    // `\\?\` prefix that shells handle poorly, so keep the given path.
    #[cfg(unix)]
    let resolved = std::fs::canonicalize(cwd).with_context(|| {
        format!(
            "terminal working directory {} could not be resolved",
            cwd.display()
        )
    })?;
    #[cfg(not(unix))]
    let resolved = cwd.to_path_buf();
    Ok(resolved)
}

/// Pick the shell program (and any arguments) for a new terminal.
#[cfg(unix)]
fn interactive_shell() -> (String, Vec<String>) {
    // No arguments are passed: a shell whose standard streams are a TTY
    // starts interactively on its own, which works the same for bash,
    // zsh, fish and sh, and avoids assuming every shell accepts `-i`.
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |candidate: &str| {
        let candidate = candidate.trim();
        if !candidate.is_empty() && !candidates.iter().any(|c| c == candidate) {
            candidates.push(candidate.to_owned());
        }
    };
    if let Ok(shell) = std::env::var("SHELL") {
        push(&shell);
    }
    for candidate in [
        "/bin/zsh",
        "/usr/bin/zsh",
        "/usr/local/bin/zsh",
        "/bin/bash",
        "/usr/bin/bash",
        "/usr/local/bin/bash",
        "/bin/fish",
        "/usr/bin/fish",
        "/usr/local/bin/fish",
        "/bin/sh",
        "/usr/bin/sh",
    ] {
        push(candidate);
    }

    for candidate in candidates {
        if candidate.contains('/') {
            if is_executable(Path::new(&candidate)) {
                return (candidate, Vec::new());
            }
        } else if find_in_path(&candidate).is_some() {
            return (candidate, Vec::new());
        }
    }
    // Nothing suitable was found; let the spawn fail with a clear error
    // naming this program rather than silently running something else.
    ("/bin/sh".to_owned(), Vec::new())
}

/// Pick the shell program (and any arguments) for a new terminal.
///
/// Windows has no equivalent of `$SHELL`; `COMSPEC` (normally `cmd.exe`)
/// is present in virtually every Windows session, and PowerShell is the
/// fallback if it is somehow unset.
#[cfg(windows)]
fn interactive_shell() -> (String, Vec<String>) {
    if let Ok(comspec) = std::env::var("COMSPEC") {
        let comspec = comspec.trim();
        if !comspec.is_empty() {
            return (comspec.to_owned(), Vec::new());
        }
    }
    ("powershell.exe".to_owned(), vec!["-NoLogo".to_owned()])
}

#[cfg(not(any(unix, windows)))]
fn interactive_shell() -> (String, Vec<String>) {
    ("/bin/sh".to_owned(), Vec::new())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(unix)]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).find_map(|dir| {
        let candidate = dir.join(name);
        is_executable(&candidate).then_some(candidate)
    })
}

/// Send `signal` to everything that belongs to this terminal session: the
/// foreground process group (what is currently running in the terminal),
/// the shell's own process group, the shell itself, and — on Linux — every
/// process still in the shell's session. A foreground job (`sleep`, an
/// editor, a test suite) lives in a different process group than an
/// interactive shell, so signalling only the shell would leave it behind.
#[cfg(unix)]
fn signal_terminal(session: &Session, signal: libc::c_int) {
    let foreground = match session.master.try_lock() {
        Ok(guard) => guard
            .as_ref()
            .and_then(|master| master.process_group_leader()),
        Err(_) => None,
    };
    if let Some(foreground) = foreground {
        signal_process_group(foreground, signal);
    }
    if let Some(pid) = session.pid.filter(|pid| *pid > 1) {
        signal_process_group(pid as libc::pid_t, signal);
        signal_pid(pid, signal);
        for member in session_member_pids(pid) {
            signal_pid(member, signal);
        }
    }
}

/// Signal a whole process group. Never signals group 1 or broadcasts.
#[cfg(unix)]
fn signal_process_group(pgid: libc::pid_t, signal: libc::c_int) {
    if pgid <= 1 {
        return;
    }
    let result = unsafe { libc::kill(-pgid, signal) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            tracing::debug!(
                pgid,
                signal,
                error = %error,
                "failed to signal terminal process group"
            );
        }
    }
}

/// Signal one process. Never signals pid 1 or this process itself.
#[cfg(unix)]
fn signal_pid(pid: u32, signal: libc::c_int) {
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            tracing::debug!(
                pid,
                signal,
                error = %error,
                "failed to signal terminal process"
            );
        }
    }
}

/// Every process whose session id is `session_pid`, found by scanning
/// `/proc` on Linux. This catches detached grandchildren that escaped
/// their process group (but not their session) while still belonging to
/// this terminal.
#[cfg(target_os = "linux")]
fn session_member_pids(session_pid: u32) -> Vec<u32> {
    let mut members = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return members;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `/proc/<pid>/stat` is `pid (comm) state ppid pgrp session ...`;
        // `comm` may contain spaces and parentheses, so parse fields
        // after the final ')'.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        // fields: state, ppid, pgrp, session
        let session_field = fields.nth(3);
        if session_field.and_then(|field| field.parse::<u32>().ok()) == Some(session_pid) {
            members.push(pid);
        }
    }
    members
}

/// Without `/proc` there is no portable way to enumerate a session's
/// processes; the foreground-group and shell-group signals in
/// `signal_terminal` cover the normal cases there.
#[cfg(all(unix, not(target_os = "linux")))]
fn session_member_pids(_session_pid: u32) -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn write_str(terminals: &Terminals, thread_id: i64, text: &str) {
        terminals
            .write(thread_id, text.as_bytes().to_vec())
            .await
            .expect("write to terminal should succeed");
    }

    fn tail_text(text: &str) -> String {
        let mut start = text.len().saturating_sub(500);
        while start > 0 && !text.is_char_boundary(start) {
            start += 1;
        }
        text[start..].to_owned()
    }

    async fn wait_for_text(
        terminals: &Terminals,
        thread_id: i64,
        needle: &str,
    ) -> TerminalSnapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = terminals
                .snapshot(thread_id)
                .await
                .expect("terminal should exist while waiting for output");
            if snapshot.text.contains(needle) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in terminal {thread_id}; snapshot tail: {:?}",
                tail_text(&snapshot.text)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_running(
        terminals: &Terminals,
        thread_id: i64,
        expected: bool,
    ) -> TerminalSnapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = terminals
                .snapshot(thread_id)
                .await
                .expect("terminal should exist while waiting for it to change state");
            if snapshot.running == expected {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for terminal {thread_id} running={expected}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[test]
    fn scrollback_trims_to_the_bound() {
        let mut scrollback = Scrollback::default();
        scrollback.append(&vec![b'x'; MAX_SCROLLBACK_BYTES + 128]);
        assert_eq!(scrollback.buffer.len(), MAX_SCROLLBACK_BYTES);
        scrollback.append(b"end");
        assert_eq!(scrollback.buffer.len(), MAX_SCROLLBACK_BYTES);
        assert!(scrollback.text().ends_with("end"));
    }

    #[test]
    fn resolve_cwd_rejects_empty_missing_and_file_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(resolve_cwd(dir.path()).is_ok());
        assert!(resolve_cwd(Path::new("")).is_err());
        assert!(resolve_cwd(&dir.path().join("does-not-exist")).is_err());
        let file = dir.path().join("plain-file");
        std::fs::write(&file, b"x").expect("write temp file");
        assert!(resolve_cwd(&file).is_err());
    }

    #[test]
    fn interactive_shell_is_a_non_empty_program() {
        let (program, _args) = interactive_shell();
        assert!(!program.is_empty());
        #[cfg(unix)]
        if program.contains('/') && program != "/bin/sh" {
            assert!(
                is_executable(Path::new(&program)),
                "selected shell {program} should be executable"
            );
        }
    }

    #[tokio::test]
    async fn open_without_a_terminal_reports_clear_errors() {
        let terminals = Terminals::default();
        let other = Terminals::clone(&terminals);
        assert!(terminals.snapshot(4242).await.is_none());
        let error = terminals
            .write(4242, b"echo hi\n".to_vec())
            .await
            .expect_err("write before open should fail");
        assert!(
            format!("{error:#}").contains("not open"),
            "unexpected error: {error:#}"
        );
        assert!(terminals.resize(4242, 24, 80).await.is_err());
        // Closing a terminal that was never opened is a no-op.
        terminals.close(4242).await.expect("close before open");
        assert!(other.snapshot(4242).await.is_none());
        terminals.shutdown().await;
    }

    #[tokio::test]
    async fn open_rejects_an_invalid_working_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let error = terminals
            .open(2001, dir.path().join("missing"))
            .await
            .expect_err("open with a missing cwd should fail");
        assert!(
            format!("{error:#}").contains("working directory"),
            "unexpected error: {error:#}"
        );
        // A failed open must not leave a half-created terminal behind.
        assert!(terminals.snapshot(2001).await.is_none());

        let error = terminals
            .open(2001, PathBuf::new())
            .await
            .expect_err("open with an empty cwd should fail");
        assert!(format!("{error:#}").contains("working directory"));

        let zero_error = terminals
            .resize(2001, 0, 80)
            .await
            .expect_err("zero-row resize should fail");
        assert!(format!("{zero_error:#}").contains("at least 1"));

        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_open_echo_resize_ctrl_c_exit_reopen_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other_dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let shared_handle = terminals.clone();
        let thread_id = 1001;

        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("open terminal");
        // A clone sees the same terminal.
        wait_for_running(&shared_handle, thread_id, true).await;

        write_str(&terminals, thread_id, "export PTY_TEST_MARKER=alive-1001\n").await;
        wait_for_text(&terminals, thread_id, "alive-1001").await;

        // Idempotent open with a different cwd keeps the live shell,
        // including its state.
        terminals
            .open(thread_id, other_dir.path().to_path_buf())
            .await
            .expect("second open should be idempotent");
        write_str(&terminals, thread_id, "echo marker:$PTY_TEST_MARKER\n").await;
        wait_for_text(&terminals, thread_id, "marker:alive-1001").await;

        // Oversized and zero-size handling.
        let error = terminals
            .write(thread_id, vec![b'x'; MAX_WRITE_BYTES + 1])
            .await
            .expect_err("oversized write should fail");
        assert!(format!("{error:#}").contains("exceeds"));
        terminals
            .write(thread_id, Vec::new())
            .await
            .expect("empty write is a no-op");

        // Resize is visible to programs in the terminal.
        terminals
            .resize(thread_id, 40, 100)
            .await
            .expect("resize terminal");
        write_str(&terminals, thread_id, "stty size\n").await;
        wait_for_text(&terminals, thread_id, "40 100").await;

        // Ctrl-C (0x03) interrupts the foreground program but not the shell.
        write_str(&terminals, thread_id, "sleep 30\n").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        write_str(&terminals, thread_id, "\u{3}").await;
        write_str(&terminals, thread_id, "echo after-ctrl-c\n").await;
        wait_for_text(&terminals, thread_id, "after-ctrl-c").await;
        let snapshot = terminals
            .snapshot(thread_id)
            .await
            .expect("terminal should still exist after Ctrl-C");
        assert!(snapshot.running, "shell should survive Ctrl-C");

        // Exiting the shell leaves a readable, not-running snapshot...
        write_str(&terminals, thread_id, "exit\n").await;
        let exited = wait_for_running(&terminals, thread_id, false).await;
        assert!(exited.text.contains("marker:alive-1001"));

        // ...writes and resizes now fail clearly...
        assert!(
            terminals
                .write(thread_id, b"echo nope\n".to_vec())
                .await
                .is_err()
        );
        assert!(terminals.resize(thread_id, 24, 80).await.is_err());

        // ...and opening again starts a fresh shell.
        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("reopen after exit");
        wait_for_running(&terminals, thread_id, true).await;
        write_str(&terminals, thread_id, "echo reopened-shell\n").await;
        wait_for_text(&terminals, thread_id, "reopened-shell").await;

        terminals.close(thread_id).await.expect("close terminal");
        assert!(terminals.snapshot(thread_id).await.is_none());
        // Close is idempotent.
        terminals.close(thread_id).await.expect("second close");
        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_open_and_per_thread_isolation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other_dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let (first, second) = (3001, 3002);

        let (one, two) = tokio::join!(
            terminals.open(first, dir.path().to_path_buf()),
            terminals.open(second, other_dir.path().to_path_buf())
        );
        one.expect("open first terminal");
        two.expect("open second terminal");

        write_str(&terminals, first, "export ISOLATION_MARKER=alpha-3001\n").await;
        write_str(&terminals, second, "export ISOLATION_MARKER=beta-3002\n").await;
        write_str(&terminals, first, "echo isolation:$ISOLATION_MARKER\n").await;
        write_str(&terminals, second, "echo isolation:$ISOLATION_MARKER\n").await;
        wait_for_text(&terminals, first, "isolation:alpha-3001").await;
        wait_for_text(&terminals, second, "isolation:beta-3002").await;
        assert!(
            !terminals
                .snapshot(second)
                .await
                .expect("second snapshot")
                .text
                .contains("alpha-3001")
        );

        // Racing opens for a live thread must not replace its shell.
        let (a, b) = tokio::join!(
            terminals.open(first, other_dir.path().to_path_buf()),
            terminals.open(first, other_dir.path().to_path_buf())
        );
        a.expect("racing open one");
        b.expect("racing open two");
        write_str(
            &terminals,
            first,
            "echo isolation-after-reopen:$ISOLATION_MARKER\n",
        )
        .await;
        wait_for_text(&terminals, first, "isolation-after-reopen:alpha-3001").await;

        terminals.close(first).await.expect("close first");
        terminals.close(second).await.expect("close second");
        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_signals_observers_and_resets_scrollback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let thread_id = 5101;
        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("open terminal");
        let (_snapshot, _output, mut cleared) = terminals
            .subscribe(thread_id)
            .await
            .expect("subscribe to terminal");
        write_str(&terminals, thread_id, "echo clear-marker-5101\n").await;
        wait_for_text(&terminals, thread_id, "clear-marker-5101").await;
        terminals.clear(thread_id).await.expect("clear scrollback");
        tokio::time::timeout(Duration::from_secs(2), cleared.recv())
            .await
            .expect("cleared signal timed out")
            .expect("cleared signal");
        let snapshot = terminals.snapshot(thread_id).await.expect("snapshot");
        assert!(!snapshot.text.contains("clear-marker-5101"));
        terminals.close(thread_id).await.expect("close terminal");
        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subscribe_delivers_output_chunks_after_the_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let thread_id = 5001;
        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("open terminal");

        let (snapshot, mut receiver, _clears) = terminals
            .subscribe(thread_id)
            .await
            .expect("subscribe to terminal");
        assert!(snapshot.running);
        assert!(!snapshot.text.contains("subscribe-marker-5001"));

        write_str(&terminals, thread_id, "echo subscribe-marker-5001\n").await;
        let needle = b"subscribe-marker-5001".to_vec();
        let mut seen: Vec<u8> = Vec::new();
        let collect = async {
            while !seen
                .windows(needle.len())
                .any(|window| window == needle.as_slice())
            {
                match receiver.recv().await {
                    Ok(chunk) => seen.extend_from_slice(&chunk),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), collect)
            .await
            .expect("timed out waiting for subscribed output");

        // Subscribing to an unopened thread fails clearly.
        assert!(terminals.subscribe(9999).await.is_err());

        terminals.close(thread_id).await.expect("close terminal");
        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scrollback_stays_bounded_under_heavy_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let thread_id = 6001;
        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("open terminal");

        write_str(
            &terminals,
            thread_id,
            "head -c 300000 /dev/zero | tr '\\0' 'x'; echo SCROLLBACK-DONE-6001\n",
        )
        .await;
        let snapshot = wait_for_text(&terminals, thread_id, "SCROLLBACK-DONE-6001").await;
        assert!(
            snapshot.text.len() <= MAX_SCROLLBACK_BYTES,
            "scrollback grew to {} bytes",
            snapshot.text.len()
        );

        terminals.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_closes_open_terminals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let terminals = Terminals::default();
        let thread_id = 7001;
        terminals
            .open(thread_id, dir.path().to_path_buf())
            .await
            .expect("open terminal");
        wait_for_running(&terminals, thread_id, true).await;

        // Even with a foreground program running, shutdown terminates the
        // whole terminal instead of leaving the process behind.
        write_str(&terminals, thread_id, "sleep 30\n").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Concurrent shutdowns are safe and serialize instead of racing
        // to clear the shutting-down flag.
        let _ = tokio::join!(terminals.shutdown(), terminals.shutdown());
        assert!(terminals.snapshot(thread_id).await.is_none());
        assert!(
            terminals
                .write(thread_id, b"echo nope\n".to_vec())
                .await
                .is_err()
        );
        // Shutdown is idempotent.
        terminals.shutdown().await;
    }
}
