//! Touch-first `eframe`/`egui` UI.
//!
//! One portable screen flow drives every platform:
//! Connection/Profile → Projects → Threads (per project, or all) → Thread
//! transcript. Layout is a single column with large touch targets; there
//! is no hover-only or keyboard-only path to any action.
//!
//! # Concurrency / backpressure
//!
//! The egui thread only renders and collects intents. All network work
//! runs on a Tokio runtime owned by the app and reports back over a
//! *bounded* [`std::sync::mpsc::sync_channel`] (capacity 32). Every
//! request kind is single-flight via a pending-key set, polling is
//! interval-gated, and a generation counter discards results from a
//! superseded connection. A slow server therefore cannot pile up
//! duplicate work, and the UI thread never waits on the network.

use std::{
    collections::HashSet,
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText};
use reqwest::{Client, Url};

use crate::{
    ApiError, ListsData, MobileConfig, PairResponse, Project, ProviderInfo, SessionStore, Snapshot,
    Thread, access_allows_mutation, cancel_thread, decide_approval, fetch_lists, fetch_snapshot,
    fetch_threads, redeem_pairing, send_prompt, validate_prompt, validate_server_url,
};

const CHANNEL_CAPACITY: usize = 32;
const POLL_RUNNING: Duration = Duration::from_secs(2);
const POLL_IDLE: Duration = Duration::from_secs(5);
const POLL_THREADS: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Connection,
    Projects,
    Threads(Option<i64>), // None = all projects
    Thread(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenOrigin {
    /// Token loaded from app-private storage at startup.
    Saved,
    /// Token typed/pasted into the password field this session.
    Manual,
    /// Token minted by redeeming a pairing code.
    Paired,
}

enum Command {
    Connect {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Pair {
        origin: Url,
        code: String,
        access_request: Option<String>,
        generation: u64,
    },
    RefreshLists {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Threads {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Snapshot {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    Send {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        prompt: String,
        generation: u64,
    },
    Cancel {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    Approval {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        request_id: String,
        approved: bool,
        generation: u64,
    },
}

enum Msg {
    Connect {
        origin: Url,
        token: Option<String>,
        generation: u64,
        result: Result<ListsData, ApiError>,
    },
    Pair {
        origin: Url,
        generation: u64,
        /// `Some` once the code was redeemed (even if the follow-up list
        /// fetch failed — the minted token is still valid).
        paired: Option<PairResponse>,
        result: Result<ListsData, ApiError>,
    },
    Lists {
        generation: u64,
        result: Result<ListsData, ApiError>,
    },
    Threads {
        generation: u64,
        result: Result<Vec<Thread>, ApiError>,
    },
    Snapshot {
        thread_id: i64,
        generation: u64,
        result: Result<Snapshot, ApiError>,
    },
    Send {
        thread_id: i64,
        generation: u64,
        result: Result<crate::AcceptedRun, ApiError>,
    },
    Cancel {
        thread_id: i64,
        generation: u64,
        result: Result<(), ApiError>,
    },
    Approval {
        thread_id: i64,
        request_id: String,
        generation: u64,
        result: Result<(), ApiError>,
    },
}

/// Run one command on the background runtime; wake the UI on completion.
fn spawn_command(
    handle: &tokio::runtime::Handle,
    client: Client,
    tx: SyncSender<Msg>,
    ctx: egui::Context,
    command: Command,
) {
    handle.spawn(async move {
        let msg = match command {
            Command::Connect {
                origin,
                token,
                generation,
            } => {
                let result = fetch_lists(&client, &origin, token.as_deref()).await;
                Msg::Connect {
                    origin,
                    token,
                    generation,
                    result,
                }
            }
            Command::Pair {
                origin,
                code,
                access_request,
                generation,
            } => match redeem_pairing(&client, &origin, &code, access_request.as_deref()).await {
                Ok(paired) => {
                    let result = fetch_lists(&client, &origin, Some(&paired.token)).await;
                    Msg::Pair {
                        origin,
                        generation,
                        paired: Some(paired),
                        result,
                    }
                }
                Err(error) => Msg::Pair {
                    origin,
                    generation,
                    paired: None,
                    result: Err(error),
                },
            },
            Command::RefreshLists {
                origin,
                token,
                generation,
            } => {
                let result = fetch_lists(&client, &origin, token.as_deref()).await;
                Msg::Lists { generation, result }
            }
            Command::Threads {
                origin,
                token,
                generation,
            } => {
                let result = fetch_threads(&client, &origin, token.as_deref()).await;
                Msg::Threads { generation, result }
            }
            Command::Snapshot {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result = fetch_snapshot(&client, &origin, token.as_deref(), thread_id).await;
                Msg::Snapshot {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Send {
                origin,
                token,
                thread_id,
                prompt,
                generation,
            } => {
                let result =
                    send_prompt(&client, &origin, token.as_deref(), thread_id, &prompt).await;
                Msg::Send {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Cancel {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result = cancel_thread(&client, &origin, token.as_deref(), thread_id).await;
                Msg::Cancel {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Approval {
                origin,
                token,
                thread_id,
                request_id,
                approved,
                generation,
            } => {
                let result = decide_approval(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &request_id,
                    approved,
                )
                .await;
                Msg::Approval {
                    thread_id,
                    request_id,
                    generation,
                    result,
                }
            }
        };
        let _ = tx.send(msg);
        ctx.request_repaint();
    });
}

pub struct MobileApp {
    /// Kept alive for the app's lifetime; dropping it aborts background tasks.
    _runtime: tokio::runtime::Runtime,
    handle: tokio::runtime::Handle,
    client: Client,
    ctx: egui::Context,
    tx: SyncSender<Msg>,
    rx: Receiver<Msg>,
    store: Box<dyn SessionStore>,

    screen: Screen,
    pending: HashSet<String>,
    generation: u64,
    pending_origin: Option<TokenOrigin>,
    error: Option<String>,
    notice: Option<String>,

    // Connection/profile form.
    server_url_input: String,
    label_input: String,
    token_input: String,
    pair_code_input: String,
    request_read_only: bool,

    // Established connection.
    origin: Option<Url>,
    token: Option<String>,
    token_origin: Option<TokenOrigin>,
    device_id: Option<i64>,
    access: Option<String>,
    connected: bool,

    // Server data.
    providers: Vec<ProviderInfo>,
    projects: Vec<Project>,
    threads: Vec<Thread>,
    snapshot: Option<Snapshot>,
    composer: String,
    pending_send_text: Option<String>,
    last_snapshot_at: Option<Instant>,
    last_threads_at: Option<Instant>,
    style_applied: bool,
    forget_armed: bool,
}

impl MobileApp {
    pub fn new(
        config: MobileConfig,
        runtime: tokio::runtime::Runtime,
        client: Client,
        ctx: egui::Context,
    ) -> Self {
        let handle = runtime.handle().clone();
        let (tx, rx) = sync_channel(CHANNEL_CAPACITY);
        let store: Box<dyn SessionStore> =
            Box::new(crate::FileSessionStore::load(config.session_dir.clone()));

        let mut server_url_input = config
            .initial_url
            .clone()
            .unwrap_or_else(|| crate::DEFAULT_SERVER_URL.to_owned());
        let mut label_input = String::new();
        let saved_token = store.token().map(str::to_owned);
        if let Some(profile) = store.profile() {
            server_url_input.clone_from(&profile.server_url);
            label_input.clone_from(&profile.label);
        }

        let mut app = Self {
            _runtime: runtime,
            handle,
            client,
            ctx,
            tx,
            rx,
            store,
            screen: Screen::Connection,
            pending: HashSet::new(),
            generation: 0,
            pending_origin: None,
            error: None,
            notice: None,
            server_url_input,
            label_input,
            token_input: String::new(),
            pair_code_input: String::new(),
            request_read_only: false,
            origin: None,
            token: None,
            token_origin: None,
            device_id: None,
            access: None,
            connected: false,
            providers: Vec::new(),
            projects: Vec::new(),
            threads: Vec::new(),
            snapshot: None,
            composer: String::new(),
            pending_send_text: None,
            last_snapshot_at: None,
            last_threads_at: None,
            style_applied: false,
            forget_armed: false,
        };

        // Reconnect a previously paired/entry session when one is saved.
        // Failures land on the Connection screen with the reason shown
        // (and a rejected saved token is cleared — see drain_messages).
        if let Some(token) = saved_token {
            app.start_connect(Some(token), TokenOrigin::Saved);
        }
        app
    }

    // -- plumbing -----------------------------------------------------------

    fn busy(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    fn ready(&self) -> bool {
        self.origin.is_some() && self.connected
    }

    fn set_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
        self.notice = None;
    }

    fn spawn(&self, command: Command) {
        spawn_command(
            &self.handle,
            self.client.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            command,
        );
    }

    fn read_only(&self) -> bool {
        !access_allows_mutation(self.access.as_deref())
    }

    fn apply_touch_style(&mut self) {
        if self.style_applied {
            return;
        }
        self.style_applied = true;
        let mut style = egui::Style::default();
        style.spacing.button_padding = egui::vec2(16.0, 12.0);
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.interact_size.y = 44.0;
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(26.0));
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(19.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(19.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(15.0));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(15.0));
        self.ctx.set_style(style);
    }

    // -- connection lifecycle ----------------------------------------------

    fn start_connect(&mut self, token: Option<String>, kind: TokenOrigin) {
        if self.busy("connect") || self.busy("pair") {
            return;
        }
        match validate_server_url(&self.server_url_input) {
            Err(message) => {
                self.connected = false;
                self.set_error(message);
            }
            Ok(origin) => {
                self.generation = self.generation.wrapping_add(1);
                self.pending.clear();
                self.origin = Some(origin.clone());
                self.token = None;
                self.token_origin = None;
                self.device_id = None;
                self.access = None;
                self.connected = false;
                self.error = None;
                self.notice = None;
                self.pending_origin = Some(kind);
                let generation = self.generation;
                self.pending.insert("connect".into());
                self.spawn(Command::Connect {
                    origin,
                    token,
                    generation,
                });
            }
        }
    }

    fn start_pair(&mut self) {
        if self.busy("connect") || self.busy("pair") {
            return;
        }
        let code = match crate::clean_pair_code(&self.pair_code_input) {
            Ok(code) => code,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        match validate_server_url(&self.server_url_input) {
            Err(message) => {
                self.connected = false;
                self.set_error(message);
            }
            Ok(origin) => {
                self.generation = self.generation.wrapping_add(1);
                self.pending.clear();
                self.connected = false;
                self.error = None;
                self.notice = None;
                self.pending_origin = Some(TokenOrigin::Paired);
                let generation = self.generation;
                self.pending.insert("pair".into());
                self.spawn(Command::Pair {
                    origin,
                    code,
                    access_request: self.request_read_only.then(|| "read-only".to_owned()),
                    generation,
                });
            }
        }
    }

    fn try_connect_with_typed_token(&mut self) {
        let typed = self.token_input.trim().to_owned();
        let token = if typed.is_empty() {
            // No typed token: fall back to the saved session if there is one.
            match self.store.token() {
                Some(saved) => Some(saved.to_owned()),
                None => None,
            }
        } else {
            match crate::clean_credential(&typed, "Access token") {
                Ok(clean) => Some(clean),
                Err(message) => {
                    self.set_error(message);
                    return;
                }
            }
        };
        let kind = if typed.is_empty() && self.store.token().is_some() {
            TokenOrigin::Saved
        } else {
            TokenOrigin::Manual
        };
        self.start_connect(token, kind);
    }

    fn persist(&mut self) {
        let Some(origin) = &self.origin else { return };
        let profile = crate::StoredProfile {
            server_url: origin.to_string(),
            label: self.label_input.trim().to_owned(),
            device_id: self.device_id,
            access: self.access.clone(),
        };
        if let Err(error) = self.store.save(profile, self.token.as_deref()) {
            let message =
                format!("Connected, but the session could not be saved on this device: {error}");
            self.error = Some(message);
        }
    }

    /// Memory-only disconnect: the saved token (if any) stays for reconnect.
    fn disconnect(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.pending_origin = None;
        self.token = None;
        self.token_origin = None;
        self.device_id = None;
        self.access = None;
        self.connected = false;
        self.snapshot = None;
        self.screen = Screen::Connection;
        self.notice = Some("Disconnected. Tap “Reconnect saved session” to reconnect.".into());
        self.error = None;
    }

    /// Forget the saved session entirely (files + memory).
    fn forget(&mut self) {
        self.forget_armed = false;
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.pending_origin = None;
        let _ = self.store.clear_all();
        self.token = None;
        self.token_input.clear();
        self.pair_code_input.clear();
        self.token_origin = None;
        self.device_id = None;
        self.access = None;
        self.connected = false;
        self.snapshot = None;
        self.screen = Screen::Connection;
        self.notice = Some("Saved session forgotten on this device.".into());
        self.error = None;
    }

    fn on_unauthorized(&mut self, error: ApiError) {
        let kind = self.pending_origin.take().or(self.token_origin);
        self.connected = false;
        self.screen = Screen::Connection;
        let mut message = error.message;
        if kind == Some(TokenOrigin::Saved) {
            // Expired (30-day inactivity) or revoked: drop the dead token
            // so the next launch does not retry it, keep the URL profile.
            let _ = self.store.clear_token();
            message.push_str(". The saved token was cleared — pair again or enter a token.");
        }
        self.token = None;
        self.set_error(message);
    }

    fn apply_lists(&mut self, data: ListsData) {
        self.providers = data.providers;
        self.projects = data.projects;
        self.threads = data.threads;
        self.last_threads_at = Some(Instant::now());
    }

    fn refresh_lists(&mut self) {
        if self.busy("lists") || self.busy("connect") || self.busy("pair") {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("lists".into());
        self.spawn(Command::RefreshLists {
            origin,
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_threads(&mut self) {
        if self.busy("threads") || self.busy("lists") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let generation = self.generation;
        self.last_threads_at = Some(Instant::now());
        self.pending.insert("threads".into());
        self.spawn(Command::Threads {
            origin,
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_snapshot(&mut self, thread_id: i64) {
        if self.busy("snapshot") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let generation = self.generation;
        self.last_snapshot_at = Some(Instant::now());
        self.pending.insert("snapshot".into());
        self.spawn(Command::Snapshot {
            origin,
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn select_thread(&mut self, thread_id: i64) {
        if self.screen == Screen::Thread(thread_id) {
            return;
        }
        self.snapshot = None;
        self.last_snapshot_at = None;
        // A draft written for one thread must never be sent to another.
        self.composer.clear();
        self.pending_send_text = None;
        self.screen = Screen::Thread(thread_id);
        self.fetch_snapshot(thread_id);
    }

    fn thread_project_id(&self, thread_id: i64) -> Option<i64> {
        if let Some(snapshot) = &self.snapshot
            && snapshot.thread.id == thread_id
        {
            return Some(snapshot.thread.project_id);
        }
        self.threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.project_id)
    }

    // -- mutations ----------------------------------------------------------

    fn try_send(&mut self) {
        if self.busy("send") || self.read_only() {
            return;
        }
        let Screen::Thread(thread_id) = self.screen else {
            return;
        };
        let prompt = match validate_prompt(&self.composer) {
            Ok(prompt) => prompt,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        self.pending_send_text = Some(prompt.clone());
        let generation = self.generation;
        self.pending.insert("send".into());
        self.spawn(Command::Send {
            origin,
            token: self.token.clone(),
            thread_id,
            prompt,
            generation,
        });
    }

    fn try_cancel(&mut self) {
        if self.busy("cancel") || self.read_only() {
            return;
        }
        let Screen::Thread(thread_id) = self.screen else {
            return;
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("cancel".into());
        self.spawn(Command::Cancel {
            origin,
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn decide(&mut self, thread_id: i64, request_id: &str, approved: bool) {
        if self.read_only() {
            return;
        }
        let key = format!("approval:{thread_id}:{request_id}");
        if self.busy(&key) {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert(key);
        self.spawn(Command::Approval {
            origin,
            token: self.token.clone(),
            thread_id,
            request_id: request_id.to_owned(),
            approved,
            generation,
        });
    }

    // -- message handling ---------------------------------------------------

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Connect {
                    origin,
                    token,
                    generation,
                    result,
                } => {
                    self.pending.remove("connect");
                    if generation != self.generation {
                        continue;
                    }
                    let kind = self.pending_origin.take();
                    self.origin = Some(origin);
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.token = token;
                            self.token_origin = kind;
                            self.device_id = self.store.profile().and_then(|p| p.device_id);
                            self.access = self.store.profile().and_then(|p| p.access.clone());
                            if kind == Some(TokenOrigin::Manual) {
                                self.access = None;
                                self.device_id = None;
                            }
                            self.error = None;
                            self.notice = Some("Connected.".into());
                            self.apply_lists(data);
                            self.persist();
                            self.screen = Screen::Projects;
                        }
                        Err(error) => {
                            self.connected = false;
                            if error.unauthorized {
                                self.pending_origin = kind;
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Pair {
                    origin,
                    generation,
                    paired,
                    result,
                } => {
                    self.pending.remove("pair");
                    if generation != self.generation {
                        continue;
                    }
                    self.pending_origin.take();
                    match (paired, result) {
                        (Some(pair), Ok(data)) => {
                            self.origin = Some(origin);
                            self.connected = true;
                            self.token = Some(pair.token);
                            self.token_origin = Some(TokenOrigin::Paired);
                            self.device_id = Some(pair.id);
                            self.access = Some(pair.access.clone());
                            self.pair_code_input.clear();
                            self.error = None;
                            self.notice =
                                Some(format!("Paired as device #{} ({}).", pair.id, pair.access));
                            self.apply_lists(data);
                            self.persist();
                            self.screen = Screen::Projects;
                        }
                        (Some(pair), Err(error)) => {
                            // The code was redeemed and the token is real;
                            // save it, but stay on Connection so the user
                            // can retry the connection with it.
                            self.origin = Some(origin);
                            self.token = Some(pair.token);
                            self.token_origin = Some(TokenOrigin::Paired);
                            self.device_id = Some(pair.id);
                            self.access = Some(pair.access);
                            self.pair_code_input.clear();
                            self.persist();
                            self.connected = false;
                            self.set_error(format!(
                                "Paired, but loading server data failed: {}",
                                error.message
                            ));
                        }
                        (None, Err(error)) => {
                            self.connected = false;
                            self.set_error(error.message);
                        }
                        // (Some, Ok) is covered by the first arm.
                        (None, Ok(_)) => unreachable!("lists cannot load without pairing"),
                    }
                }
                Msg::Lists { generation, result } => {
                    self.pending.remove("lists");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.error = None;
                            self.apply_lists(data);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Threads { generation, result } => {
                    self.pending.remove("threads");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(threads) => {
                            self.threads = threads;
                            self.last_threads_at = Some(Instant::now());
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Snapshot {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("snapshot");
                    if generation != self.generation {
                        continue;
                    }
                    if self.screen != Screen::Thread(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(snapshot) => {
                            if let Some(entry) =
                                self.threads.iter_mut().find(|t| t.id == snapshot.thread.id)
                            {
                                *entry = snapshot.thread.clone();
                            }
                            self.snapshot = Some(snapshot);
                            self.last_snapshot_at = Some(Instant::now());
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Send {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("send");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(accepted) => {
                            self.error = None;
                            self.notice = Some(match (accepted.queued_id, accepted.run_id) {
                                (Some(q), _) => format!("Prompt queued (#{q})."),
                                (None, Some(r)) => format!("Prompt sent (run #{r})."),
                                (None, None) => "Prompt sent.".into(),
                            });
                            if self.pending_send_text.as_deref() == Some(self.composer.as_str()) {
                                self.composer.clear();
                            }
                            self.pending_send_text = None;
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            // Keep the draft so it can be retried.
                            self.pending_send_text = None;
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Cancel {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("cancel");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.error = None;
                            self.notice = Some("Cancel requested.".into());
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Approval {
                    thread_id,
                    request_id,
                    generation,
                    result,
                } => {
                    self.pending
                        .remove(&format!("approval:{thread_id}:{request_id}"));
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.error = None;
                            self.notice = Some("Decision sent.".into());
                            if let Some(snapshot) = &mut self.snapshot
                                && snapshot.thread.id == thread_id
                            {
                                snapshot.approvals.retain(|a| a.request_id != request_id);
                            }
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
            }
        }
    }

    fn maybe_poll(&mut self) {
        if !self.ready() {
            return;
        }
        match self.screen {
            Screen::Thread(thread_id) => {
                if !self.busy("snapshot") {
                    let interval = match &self.snapshot {
                        Some(s) if s.thread.id == thread_id => {
                            if s.thread.status == "running" || !s.queue.is_empty() {
                                POLL_RUNNING
                            } else {
                                POLL_IDLE
                            }
                        }
                        _ => Duration::ZERO,
                    };
                    let due = self
                        .last_snapshot_at
                        .is_none_or(|last| last.elapsed() >= interval);
                    if due {
                        self.fetch_snapshot(thread_id);
                    }
                }
                let threads_due = self
                    .last_threads_at
                    .is_none_or(|last| last.elapsed() >= POLL_THREADS);
                if threads_due {
                    self.fetch_threads();
                }
            }
            Screen::Projects | Screen::Threads(_) => {
                let threads_due = self
                    .last_threads_at
                    .is_none_or(|last| last.elapsed() >= POLL_THREADS);
                if threads_due {
                    self.fetch_threads();
                }
            }
            Screen::Connection => {}
        }
    }

    // -- small helpers ------------------------------------------------------

    fn project_name(&self, project_id: i64) -> String {
        self.projects
            .iter()
            .find(|p| p.id == project_id)
            .map_or_else(
                || format!("Project #{project_id}"),
                |p| {
                    if p.name.trim().is_empty() {
                        p.path.clone()
                    } else {
                        p.name.clone()
                    }
                },
            )
    }

    fn thread_count(&self, project_id: i64) -> usize {
        self.threads
            .iter()
            .filter(|t| t.project_id == project_id)
            .count()
    }
}

fn role_color(role: &str) -> Color32 {
    match role {
        "user" => Color32::from_rgb(80, 140, 255),
        "assistant" => Color32::from_rgb(60, 180, 110),
        "tool" | "status" => Color32::from_rgb(230, 170, 60),
        "system" | "error" => Color32::from_rgb(230, 90, 70),
        _ => Color32::GRAY,
    }
}

fn status_color(status: &str) -> Color32 {
    match status {
        "running" => Color32::from_rgb(60, 180, 110),
        "failed" | "cancelled" => Color32::from_rgb(230, 90, 70),
        _ => Color32::GRAY,
    }
}

/// Full-width touch button (minimum 52pt tall).
fn big_button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(text).min_size(egui::vec2(ui.available_width(), 52.0)),
    )
    .clicked()
}

/// `HH:MM` (UTC) from a unix timestamp; empty for unset values.
fn clock_label(created_at: i64) -> String {
    if created_at <= 0 {
        return String::new();
    }
    let seconds_of_day = created_at.rem_euclid(86_400);
    format!(
        "{:02}:{:02}",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60
    )
}

impl eframe::App for MobileApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_touch_style();
        self.drain_messages();
        self.maybe_poll();

        // Composer docked at the bottom of the thread screen only.
        if let Screen::Thread(thread_id) = self.screen {
            self.show_composer(ctx, thread_id);
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            self.show_banner(ui);
            match self.screen {
                Screen::Connection => self.show_connection(ui),
                Screen::Projects => self.show_projects(ui),
                Screen::Threads(project_id) => self.show_threads(ui, project_id),
                Screen::Thread(thread_id) => self.show_thread(ui, thread_id),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

impl MobileApp {
    fn show_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(
                Color32::from_rgb(230, 90, 70),
                RichText::new(error).size(17.0),
            );
            ui.add_space(6.0);
        } else if let Some(notice) = &self.notice {
            ui.colored_label(
                Color32::from_rgb(60, 180, 110),
                RichText::new(notice).size(17.0),
            );
            ui.add_space(6.0);
        }
    }

    /// Top bar: optional back button, title, optional Refresh.
    /// Returns `(back_clicked, refresh_clicked)`.
    fn top_bar(
        &mut self,
        ui: &mut egui::Ui,
        back_label: Option<&str>,
        title: &str,
        show_refresh: bool,
    ) -> (bool, bool) {
        let mut back = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            if let Some(label) = back_label
                && ui
                    .add(egui::Button::new(label).min_size(egui::vec2(110.0, 48.0)))
                    .clicked()
            {
                back = true;
            }
            ui.heading(title);
            if show_refresh {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.busy("lists") && !self.busy("connect") && !self.busy("pair"),
                            egui::Button::new("↻ Refresh").min_size(egui::vec2(120.0, 48.0)),
                        )
                        .clicked()
                    {
                        refresh = true;
                    }
                });
            }
        });
        ui.separator();
        (back, refresh)
    }

    fn connection_line(&self) -> String {
        match (&self.origin, &self.access, self.device_id) {
            (Some(origin), access, id) => {
                let mut text = origin.to_string();
                if let Some(id) = id {
                    text.push_str(&format!(" · device #{id}"));
                }
                if let Some(access) = access {
                    text.push_str(&format!(" · {access}"));
                }
                text
            }
            _ => "Not connected".into(),
        }
    }

    fn show_connection(&mut self, ui: &mut egui::Ui) {
        // Clone saved-session details up front so button handlers below
        // can borrow `self` mutably.
        let saved_profile = self.store.profile().cloned();
        let has_saved_token = self.store.token().is_some();
        let busy = self.busy("connect") || self.busy("pair");

        egui::ScrollArea::vertical()
            .id_salt("connection")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.heading("Workbench");
                ui.label(
                    "Drive your host computer’s agents from this device. \
                     Create a pairing code (or copy the access token) in the \
                     host’s Settings → Sharing & access / Device access page.",
                );
                ui.add_space(8.0);

                if self.connected {
                    ui.colored_label(Color32::from_rgb(60, 180, 110), self.connection_line());
                    if big_button(ui, "Continue to projects →", true) {
                        self.screen = Screen::Projects;
                    }
                    if big_button(ui, "Disconnect (keeps saved session)", true) {
                        self.disconnect();
                    }
                    ui.add_space(8.0);
                }

                if let Some(profile) = &saved_profile {
                    ui.strong("Saved on this device");
                    let mut text = profile.server_url.clone();
                    if let Some(id) = profile.device_id {
                        text.push_str(&format!(" · device #{id}"));
                    }
                    if let Some(access) = &profile.access {
                        text.push_str(&format!(" · {access}"));
                    }
                    if !profile.label.is_empty() {
                        text.push_str(&format!(" · {}", profile.label));
                    }
                    ui.label(text);
                    ui.small(
                        "Stored in app-private storage on this device only \
                         (not a URL, never logged).",
                    );
                }

                ui.add_space(8.0);
                ui.label("Server URL");
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url_input)
                        .hint_text("https://your-server.example")
                        .desired_width(f32::INFINITY),
                );
                ui.small(
                    "HTTPS is required for remote servers. Plain HTTP works \
                     only for loopback (this device) — e.g. through \
                     `adb reverse tcp:7878 tcp:7878` or an SSH tunnel.",
                );
                ui.label("Profile name (optional, stored with the session)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.label_input)
                        .hint_text("e.g. My phone")
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(10.0);
                ui.heading("Pair a new device");
                ui.label("One-time code from the host (valid 10 minutes):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.pair_code_input)
                        .password(true)
                        .hint_text("wbp_…")
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(if self.request_read_only {
                                "✓ Read-only only"
                            } else {
                                "Read-only only"
                            })
                            .min_size(egui::vec2(180.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.request_read_only = !self.request_read_only;
                    }
                    if ui
                        .add(
                            egui::Button::new(if self.request_read_only {
                                "Issued access"
                            } else {
                                "✓ Issued access"
                            })
                            .min_size(egui::vec2(180.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.request_read_only = false;
                    }
                });
                ui.small(
                    "“Read-only only” downgrades an operator code; the host \
                     decides the issued access and will refuse upgrades.",
                );
                if busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Working…");
                    });
                } else if big_button(ui, "Pair & connect", true) {
                    self.start_pair();
                }

                ui.add_space(10.0);
                ui.heading("Use an existing token");
                ui.label("Access token:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.token_input)
                        .password(true)
                        .hint_text("Access token")
                        .desired_width(f32::INFINITY),
                );
                let connect_label = if self.token_input.trim().is_empty() && has_saved_token {
                    "Reconnect saved session"
                } else {
                    "Connect"
                };
                if !busy && big_button(ui, connect_label, true) {
                    self.try_connect_with_typed_token();
                }

                if saved_profile.is_some() || has_saved_token {
                    ui.add_space(6.0);
                    let forget_label = if self.forget_armed {
                        "Tap again to forget the saved session"
                    } else {
                        "Forget saved session on this device"
                    };
                    if big_button(ui, forget_label, !busy) {
                        if self.forget_armed {
                            self.forget();
                        } else {
                            self.forget_armed = true;
                        }
                    }
                }

                if !self.providers.is_empty() {
                    ui.add_space(12.0);
                    ui.strong("Providers on the host");
                    for provider in &self.providers {
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                if provider.available {
                                    Color32::from_rgb(60, 180, 110)
                                } else {
                                    Color32::from_rgb(230, 90, 70)
                                },
                                if provider.available { "●" } else { "○" },
                            );
                            ui.label(format!("{} ({})", provider.label, provider.id));
                        });
                    }
                }

                ui.add_space(12.0);
                ui.small(
                    "This client talks only to the Workbench HTTP API on your \
                     host. It does not run agents locally. Projects and \
                     threads are created on the host (web/desktop/CLI).",
                );
            });
    }

    fn show_projects(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some("‹ Connection"), "Projects", true);
        if back {
            self.screen = Screen::Connection;
            return;
        }
        if refresh {
            self.refresh_lists();
            return;
        }
        ui.label(self.connection_line());
        if self.busy("lists") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Refreshing…");
            });
        }
        if big_button(ui, "All threads", true) {
            self.screen = Screen::Threads(None);
        }
        ui.add_space(6.0);
        let projects = self.projects.clone();
        if projects.is_empty() {
            ui.label(
                "No projects on this server yet. Add one from the host app, \
                 then pull to refresh here.",
            );
            return;
        }
        let mut chosen: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("projects")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for project in &projects {
                    let label = format!(
                        "{}\n{} · {} thread{}",
                        if project.name.trim().is_empty() {
                            project.path.as_str()
                        } else {
                            project.name.as_str()
                        },
                        project.path,
                        self.thread_count(project.id),
                        if self.thread_count(project.id) == 1 {
                            ""
                        } else {
                            "s"
                        }
                    );
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 64.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(project.id);
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(project_id) = chosen {
            self.screen = Screen::Threads(Some(project_id));
        }
    }

    fn show_threads(&mut self, ui: &mut egui::Ui, filter: Option<i64>) {
        let title = match filter {
            Some(id) => self.project_name(id),
            None => "All threads".to_owned(),
        };
        let (back, refresh) = self.top_bar(ui, Some("‹ Projects"), &title, true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.refresh_lists();
            return;
        }
        ui.label(self.connection_line());
        let threads: Vec<Thread> = self
            .threads
            .iter()
            .filter(|t| filter.is_none_or(|id| t.project_id == id))
            .cloned()
            .collect();
        if threads.is_empty() {
            ui.label("No threads here yet. Threads are created on the host.");
            return;
        }
        let mut chosen: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("threads")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for thread in &threads {
                    let model = thread.model.as_deref().unwrap_or("-");
                    let label = format!(
                        "{}\n{} · {} · {}",
                        thread.title, thread.provider, model, thread.status
                    );
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 64.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(thread.id);
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(thread_id) = chosen {
            self.select_thread(thread_id);
        }
    }

    fn show_thread(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let project_id = self.thread_project_id(thread_id);
        let (back, refresh) =
            self.top_bar(ui, Some("‹ Threads"), &format!("Thread #{thread_id}"), true);
        if back {
            self.screen = Screen::Threads(project_id);
            return;
        }
        if refresh {
            self.fetch_snapshot(thread_id);
            return;
        }

        // Header facts (cloned out so handlers below can mutate freely).
        let (title, status, provider_line, approvals, queued, message_count) = match &self.snapshot
        {
            Some(s) if s.thread.id == thread_id => (
                s.thread.title.clone(),
                s.thread.status.clone(),
                format!(
                    "{} · {} · {}",
                    s.thread.provider,
                    s.thread.model.as_deref().unwrap_or("-"),
                    s.thread.cwd
                ),
                s.approvals.clone(),
                s.queue.clone(),
                s.messages.len(),
            ),
            _ => (
                format!("Thread #{thread_id}"),
                String::new(),
                String::new(),
                Vec::new(),
                Vec::new(),
                0,
            ),
        };
        if !title.is_empty() {
            ui.heading(&title);
        }
        ui.horizontal(|ui| {
            if !status.is_empty() {
                ui.colored_label(status_color(&status), RichText::new(&status).strong());
            }
            ui.small(&provider_line);
        });
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — sending, cancelling, and approvals are disabled here (the host enforces this too).",
            );
        }

        // Approvals first: they block the running agent.
        let mut decision: Option<(String, bool)> = None;
        for approval in &approvals {
            ui.group(|ui| {
                ui.colored_label(
                    Color32::from_rgb(230, 170, 60),
                    RichText::new("Approval required").strong().size(19.0),
                );
                ui.strong(&approval.title);
                if !approval.details.trim().is_empty() {
                    ui.add(egui::Label::new(&approval.details).wrap_mode(egui::TextWrapMode::Wrap));
                }
                let key = format!("approval:{thread_id}:{}", approval.request_id);
                let pending = self.busy(&key);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.read_only() && !pending,
                            egui::Button::new("✓ Approve").min_size(egui::vec2(150.0, 52.0)),
                        )
                        .clicked()
                    {
                        decision = Some((approval.request_id.clone(), true));
                    }
                    if ui
                        .add_enabled(
                            !self.read_only() && !pending,
                            egui::Button::new("Decline").min_size(egui::vec2(150.0, 52.0)),
                        )
                        .clicked()
                    {
                        decision = Some((approval.request_id.clone(), false));
                    }
                    if pending {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(6.0);
        }
        if let Some((request_id, approved)) = decision {
            self.decide(thread_id, &request_id, approved);
        }

        if !queued.is_empty() {
            ui.strong(format!("Queued prompts ({})", queued.len()));
            for prompt in &queued {
                ui.label(format!("• {}", prompt.prompt));
            }
            ui.add_space(6.0);
        }

        if self.snapshot.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading transcript…");
            });
            return;
        }
        if message_count == 0 {
            ui.label("No messages yet. Send the first prompt below.");
            return;
        }

        let messages = self
            .snapshot
            .as_ref()
            .map(|s| s.messages.clone())
            .unwrap_or_default();
        egui::ScrollArea::vertical()
            .id_salt("transcript")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for message in &messages {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            role_color(&message.role),
                            RichText::new(&message.role).strong(),
                        );
                        let clock = clock_label(message.created_at);
                        if !clock.is_empty() {
                            ui.small(clock);
                        }
                    });
                    ui.add(
                        egui::Label::new(RichText::new(&message.text).size(18.0))
                            .wrap_mode(egui::TextWrapMode::Wrap)
                            .selectable(true),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                }
            });
    }

    fn show_composer(&mut self, ctx: &egui::Context, thread_id: i64) {
        let running = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.thread.id == thread_id && s.thread.status == "running");
        let read_only = self.read_only();
        let sending = self.busy("send");
        let cancelling = self.busy("cancel");
        let byte_len = self.composer.len();
        egui::TopBottomPanel::bottom("composer")
            .resizable(false)
            .show(ctx, |ui| {
                ui.add_enabled(
                    !read_only,
                    egui::TextEdit::multiline(&mut self.composer)
                        .hint_text("Message the agent…")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                if byte_len > 55_000 {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        format!("{byte_len} / {} bytes", crate::MAX_PROMPT_BYTES),
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !read_only && !sending && self.composer.trim().len() > 0,
                            egui::Button::new("Send").min_size(egui::vec2(140.0, 52.0)),
                        )
                        .clicked()
                    {
                        self.try_send();
                    }
                    if ui
                        .add_enabled(
                            !read_only && running && !cancelling,
                            egui::Button::new("Cancel run").min_size(egui::vec2(160.0, 52.0)),
                        )
                        .clicked()
                    {
                        self.try_cancel();
                    }
                    if sending || cancelling {
                        ui.spinner();
                        ui.label(if sending {
                            "Sending…"
                        } else {
                            "Cancelling…"
                        });
                    }
                });
            });
    }
}
