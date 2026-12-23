//! IPC server. A connection proves its protocol and kind in `hello`, then runs
//! registered commands by name and streams the events its kind may see.
//! Per-client visibility folds into the runtime's single foreground flag and
//! the messenger's own visibility, which its resident alerts client follows.
//! A CLI reading events keeps stats live, as a window on screen does.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratspeak_api::app_lock::GetAppLock;
use ratspeak_api::system::{
    ClientAlertAction, ClientAlertOutcome, GetClientAlerts, RegisterClientAlerts,
    UnregisterClientAlerts,
};
use ratspeak_api::voice::{
    AttachAudio, AudioClose, AudioOpen, DetachAudio, ReportAudioInterrupted, ReportAudioPlayed,
    ReportAudioStats, SetExternalBusy,
};
use ratspeak_api::{Ack, Command, Event, Secret};
use ratspeak_common::Emitter;
use ratspeak_ipc::events::{AttachedClient, MESSENGER_VISIBLE_EVENT, MessengerVisible};
use ratspeak_ipc::transport::{Connection, FrameReader, Listener, Writer, write_frame};
use ratspeak_ipc::{
    API_VERSION, ClientKind, ClientMessage, ErrorBody, EventEnvelope, Frame, HostMessage,
    IdentityState, MAX_FRAME_LEN, PROTOCOL, ProtocolVersion, ResyncReason, check_api, codes,
    negotiate, scrub,
};
use ratspeak_runtime::app_lock::Shown;
use ratspeak_runtime::audio_device::DeviceLink;
use ratspeak_runtime::profile::Profile;
use ratspeak_runtime::vault::assist;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, watch};

use crate::client_alerts::{ClientAlertsHub, Registration};
use crate::dispatch::Hold;
use crate::events::{self, EventBus};
use crate::host::HostOptions;
use crate::limits::HostLimits;
use crate::memory::MemoryPressure;
use crate::protect::Unprotected;
use crate::state::AppState;
use crate::{Reply, dispatch, helpers};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const OUTBOUND_FRAMES: usize = 256;
const CALLS_IN_FLIGHT: usize = 64;
// Length prefix plus kind byte.
const FRAME_OVERHEAD: usize = 5;

pub struct Server {
    state: Arc<AppState>,
    bus: Arc<EventBus>,
    host_version: String,
    started: Instant,
    clients: Mutex<BTreeMap<u64, AttachedClient>>,
    next_client: AtomicU64,
    any_visible: AtomicBool,
    messenger_visible: AtomicBool,
    orphan_call: crate::orphan_call::OrphanCall,
    network_visible: AtomicBool,
    cli_watchers: Mutex<BTreeSet<u64>>,
    /// Connections whose device is on another call.
    external_busy: Mutex<BTreeSet<u64>>,
    /// Connections that subscribed: only they receive a one-shot route.
    listening: Mutex<BTreeSet<u64>>,
    stretching: Mutex<BTreeSet<u64>>,
    /// Apps that attached before, by kind, so Turn off can name them.
    known_apps: Mutex<BTreeMap<String, KnownApp>>,
    shutdown: watch::Sender<bool>,
    shutdown_reason: Mutex<Option<String>>,
    /// Where sessions run, so a connection can be adopted from any thread.
    runtime: tokio::runtime::Handle,
    /// What it was started within. A client may leave `client_byte_budget`
    /// unread before it is dropped, so one that stops reading cannot make the
    /// host hold its traffic (256 frames of up to 4 MiB); it reconnects and
    /// catches up from its cursor.
    limits: HostLimits,
    /// With [`ClientTrust::AppToken`], what Ratspeak Core and the CLI present.
    app_token: Option<Secret>,
    alerts: Arc<ClientAlertsHub>,
    /// `host_info`'s `encryption`.
    encryption: OnceLock<Value>,
}

/// How the server tells Ratspeak Core and the CLI from other apps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientTrust {
    /// The transport admits only this user's processes, which is enough.
    #[default]
    SameUser,
    /// Every app runs as one user (iOS): Ratspeak Core and the CLI also
    /// present a token the server makes for its run, which only Ratspeak
    /// Network can read. The messenger needs none.
    AppToken,
}

/// Where the apps that attached before are kept.
const KNOWN_APPS_SETTING: &str = "known_apps.v1";
/// An app not seen for this long counts as gone.
const KNOWN_APP_DAYS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct KnownApp {
    kind: ClientKind,
    name: String,
    app_version: String,
    last_seen: u64,
}

impl Server {
    pub fn new(state: Arc<AppState>, bus: Arc<EventBus>, host_version: String) -> Arc<Self> {
        Self::with_limits(state, bus, host_version, &HostLimits::desktop())
    }

    pub fn with_limits(
        state: Arc<AppState>,
        bus: Arc<EventBus>,
        host_version: String,
        limits: &HostLimits,
    ) -> Arc<Self> {
        Self::with_options(state, bus, host_version, limits, &HostOptions::default())
    }

    /// A server whose trust and alerts `options` set; its endpoint is the
    /// host's to bind.
    pub fn with_options(
        state: Arc<AppState>,
        bus: Arc<EventBus>,
        host_version: String,
        limits: &HostLimits,
        options: &HostOptions,
    ) -> Arc<Self> {
        let app_token = (options.trust == ClientTrust::AppToken).then(new_app_token);
        let alerts = ClientAlertsHub::new(&state, options.alert_sink.clone());
        bus.observe_alerts(&alerts);
        let known_apps = crate::db::get_setting(&state.db, KNOWN_APPS_SETTING)
            .and_then(|saved| serde_json::from_str(&saved).ok())
            .unwrap_or_default();
        Arc::new(Self {
            state,
            bus,
            host_version,
            started: Instant::now(),
            clients: Mutex::new(BTreeMap::new()),
            next_client: AtomicU64::new(1),
            any_visible: AtomicBool::new(false),
            messenger_visible: AtomicBool::new(false),
            orphan_call: Default::default(),
            network_visible: AtomicBool::new(false),
            cli_watchers: Mutex::new(BTreeSet::new()),
            external_busy: Mutex::new(BTreeSet::new()),
            listening: Mutex::new(BTreeSet::new()),
            stretching: Mutex::new(BTreeSet::new()),
            known_apps: Mutex::new(known_apps),
            shutdown: watch::channel(false).0,
            shutdown_reason: Mutex::default(),
            encryption: OnceLock::new(),
            runtime: tokio::runtime::Handle::current(),
            limits: *limits,
            app_token,
            alerts,
        })
    }

    /// The token Ratspeak Core and the CLI connect with, for a server that
    /// asks for one.
    pub fn app_token(&self) -> Option<&Secret> {
        self.app_token.as_ref()
    }

    /// What apps registered for Ratspeak Core to post.
    pub fn client_alerts(&self) -> ratspeak_api::system::ClientAlerts {
        self.alerts.registrations()
    }

    /// Act on a posted alert. Decline rejects the call it is about while that
    /// call still rings, and withdraws the alert; `seen` withdraws a counted
    /// message alert, whose count starts over.
    pub async fn client_alert_action(
        &self,
        alert_id: &str,
        decline: bool,
        seen: bool,
    ) -> Result<ClientAlertOutcome, ErrorBody> {
        let refused = Ok(ClientAlertOutcome { declined: false });
        if seen {
            self.alerts.seen(alert_id);
        }
        let Some(link_id) = self.alerts.posted_call(alert_id).filter(|_| decline) else {
            return refused;
        };
        #[cfg(feature = "lxst-voice")]
        {
            if !crate::voice::call_unanswered(&self.state, &link_id) {
                return refused;
            }
            crate::voice::reject(&self.state)
                .await
                .map_err(|error| ErrorBody::new("service_unavailable", error))?;
            self.alerts.settle_call(&link_id);
            Ok(ClientAlertOutcome { declined: true })
        }
        #[cfg(not(feature = "lxst-voice"))]
        {
            let _ = link_id;
            refused
        }
    }

    /// One of [`CLIENT_ALERT_COMMANDS`]: a registration belongs to the
    /// caller's kind; reading them and acting on alerts are Ratspeak Core's.
    async fn client_alert_command(
        &self,
        kind: ClientKind,
        name: &str,
        payload: Value,
    ) -> Result<Value, ErrorBody> {
        let bad_request =
            |error: serde_json::Error| ErrorBody::new(codes::BAD_REQUEST, error.to_string());
        let forbidden = || ErrorBody::new(codes::FORBIDDEN, "Only Ratspeak Core can do that.");
        match name {
            RegisterClientAlerts::NAME | UnregisterClientAlerts::NAME => {
                let core = matches!(kind, ClientKind::NetworkApp | ClientKind::Cli);
                let (app, registration) = if name == RegisterClientAlerts::NAME {
                    let args: RegisterClientAlerts =
                        serde_json::from_value(payload).map_err(bad_request)?;
                    let registration = Registration {
                        app_name: args.app_name,
                        message: args.message,
                        call: args.call,
                        channel: args.channel,
                        game: args.game,
                    };
                    (kind_key(kind), Some(registration))
                } else {
                    // An app from before `app` sends nothing.
                    let args: UnregisterClientAlerts = if payload.is_null() {
                        UnregisterClientAlerts { app: None }
                    } else {
                        serde_json::from_value(payload).map_err(bad_request)?
                    };
                    // Ratspeak Core drops another app's, such as a deleted Ratspeak's.
                    match args.app.as_deref() {
                        Some(app) if core => (
                            crate::events::app_kind(app)
                                .map(kind_key)
                                .ok_or_else(|| ErrorBody::new(codes::BAD_REQUEST, "no such app"))?,
                            None,
                        ),
                        Some(app) if app != kind_key(kind) => return Err(forbidden()),
                        _ => (kind_key(kind), None),
                    }
                };
                if core && app == kind_key(kind) {
                    return Err(ErrorBody::new(
                        codes::FORBIDDEN,
                        "Ratspeak Core posts its own alerts.",
                    ));
                }
                self.alerts
                    .set(app, registration)
                    .await
                    .map_err(|error| ErrorBody::new(codes::BAD_REQUEST, error))?;
                Ok(json!(Ack { ok: true }))
            }
            GetClientAlerts::NAME => match kind {
                ClientKind::NetworkApp | ClientKind::Cli => Ok(json!(self.client_alerts())),
                _ => Err(forbidden()),
            },
            ClientAlertAction::NAME => {
                if kind != ClientKind::NetworkApp {
                    return Err(forbidden());
                }
                let args: ClientAlertAction =
                    serde_json::from_value(payload).map_err(bad_request)?;
                Ok(json!(
                    self.client_alert_action(&args.alert_id, args.decline, args.seen == Some(true))
                        .await?
                ))
            }
            _ => Err(ErrorBody::new(codes::UNKNOWN_COMMAND, name)),
        }
    }

    /// Give back what the host can do without at `pressure`: a smaller replay
    /// ring, idle SQLite page caches and free allocator pages, and at
    /// `Critical` staged attachments too. `Normal` restores the ring.
    /// Callable from any thread; it never waits.
    pub fn memory_pressure(&self, pressure: MemoryPressure) {
        let (capacity, bytes) = pressure.ring(&self.limits);
        self.bus.set_ring_limits(capacity, bytes);
        if pressure == MemoryPressure::Normal {
            return;
        }
        ratspeak_runtime::bridge::shed(&self.state);
        if pressure == MemoryPressure::Critical {
            self.state.handle_attachment_memory_pressure(true);
        }
        let pool = self.state.db.clone();
        self.runtime
            .spawn_blocking(move || crate::memory::release(&pool));
    }

    /// Give back free pages and idle caches before returning; blocks, so
    /// never on a runtime worker.
    pub fn release_memory_now(&self) {
        crate::memory::release(&self.state.db);
    }

    /// Serve a connection whose trust was settled where it came from, such as
    /// one end of a socket pair Android's binder handed over. Its hello must
    /// name `allowed`, or it is refused `forbidden`. Callable from any thread.
    #[cfg(unix)]
    pub fn adopt(
        self: &Arc<Self>,
        stream: std::os::unix::net::UnixStream,
        allowed: ClientKind,
    ) -> io::Result<()> {
        if self.is_shutting_down() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the host is stopping",
            ));
        }
        let connection = {
            let _runtime = self.runtime.enter();
            ratspeak_ipc::transport::adopt(stream)?
        };
        self.runtime
            .spawn(session(Arc::clone(self), connection, Some(allowed)));
        Ok(())
    }

    /// Resolves once a stop was requested, including before this call.
    pub async fn shutdown_requested(&self) {
        let mut stop = self.shutdown.subscribe();
        let _ = stop.wait_for(|stop| *stop).await;
    }

    pub fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// A client's stop, remembered for [`Self::shutdown_reason`].
    pub fn request_shutdown_for(&self, reason: &str) {
        let mut kept = self
            .shutdown_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        kept.get_or_insert_with(|| reason.chars().take(64).collect());
        drop(kept);
        self.request_shutdown();
    }

    /// Why the first client that stopped this host asked; `None` for any
    /// other stop.
    pub fn shutdown_reason(&self) -> Option<String> {
        self.shutdown_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Messengers connected now.
    pub fn messengers_attached(&self) -> usize {
        self.lock_clients()
            .values()
            .filter(|client| client.kind == ClientKind::Messenger)
            .count()
    }

    /// Whether a client of `kind` is on screen now.
    fn kind_visible(&self, kind: ClientKind) -> bool {
        match kind {
            ClientKind::Messenger => self.messenger_visible.load(Ordering::SeqCst),
            ClientKind::NetworkApp => self.network_visible.load(Ordering::SeqCst),
            ClientKind::Cli | ClientKind::Browser | ClientKind::ThirdParty => false,
        }
    }

    #[cfg(feature = "web-gateway")]
    pub(crate) fn event_bus(&self) -> Arc<EventBus> {
        self.bus.clone()
    }

    /// Attached apps, then each app that attached in the last 30 days and is
    /// not attached now. The CLI is never remembered.
    pub fn clients(&self) -> Vec<AttachedClient> {
        let mut clients: Vec<AttachedClient> = self.lock_clients().values().cloned().collect();
        let now = unix_secs();
        let known = self
            .known_apps
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for app in known.into_values() {
            if now.saturating_sub(app.last_seen) <= KNOWN_APP_DAYS * 86_400
                && !clients.iter().any(|client| client.kind == app.kind)
            {
                clients.push(AttachedClient {
                    id: format!("known-{}", kind_key(app.kind)),
                    kind: app.kind,
                    app_version: app.app_version,
                    visible: false,
                    connected_at: app.last_seen,
                    name: Some(app.name),
                    attached: false,
                });
            }
        }
        clients
    }

    /// Remember an app of `kind` as seen now.
    fn remember_app(&self, kind: ClientKind, app_version: &str) {
        if kind == ClientKind::Cli {
            return;
        }
        let saved = {
            let mut known = self
                .known_apps
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            known.insert(
                kind_key(kind).to_owned(),
                KnownApp {
                    kind,
                    name: app_name(kind).to_owned(),
                    app_version: app_version.to_owned(),
                    last_seen: unix_secs(),
                },
            );
            serde_json::to_string(&*known).unwrap_or_default()
        };
        let pool = self.state.db.clone();
        drop(tokio::task::spawn_blocking(move || {
            let _ = crate::db::try_set_setting(&pool, KNOWN_APPS_SETTING, &saved);
        }));
    }

    fn lock_clients(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, AttachedClient>> {
        self.clients
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn identity(&self) -> IdentityState {
        let active = helpers::active_identity_id(&self.state);
        IdentityState {
            locked: self.state.app_locked() || self.state.hw_locked_hash().is_some(),
            active: (!active.is_empty()).then_some(active),
        }
    }

    /// Whether the profile is encrypted, and if not, why.
    pub(crate) fn report_encryption(&self, on: bool, why: Option<&Unprotected>) {
        let mut encryption = json!({ "on": on });
        if let Some(why) = why.filter(|_| !on) {
            encryption["reason"] = why.reason().into();
            encryption["short_by"] = why.short_by().into();
        }
        let _ = self.encryption.set(encryption);
    }

    fn info(&self) -> Value {
        let (epoch, igen, rgen) = self.bus.generations();
        let mut info = json!({
            "epoch": epoch,
            "igen": igen,
            "rgen": rgen,
            "protocol": format!("{}.{}", PROTOCOL.major, PROTOCOL.minor),
            "api": API_VERSION.to_string(),
            "host_version": self.host_version,
            "uptime_s": self.started.elapsed().as_secs(),
            "pid": std::process::id(),
            "identity": self.identity(),
            // What the runtime is doing: apps wait while it starts or switches.
            "stage": self.state.get_startup_stage(),
            "switching": self.state.identity_switching.load(Ordering::SeqCst),
            "messenger_visible": self.messenger_visible.load(Ordering::SeqCst),
            "core_version": ratspeak_common::display_version(),
            "schema": crate::db::adoption::CURRENT_SCHEMA,
            "adoption": crate::commands::system::adoption_info(&self.state),
        });
        if let Some(encryption) = self.encryption.get() {
            info["encryption"] = encryption.clone();
        }
        // API 1.1: only the offline host says; absent means full.
        if self.state.profile().is_offline() {
            info["mode"] = "offline".into();
        }
        info
    }

    fn connect(&self, kind: ClientKind, app_version: String) -> u64 {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let connected_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        self.remember_app(kind, &app_version);
        let mut clients = self.lock_clients();
        clients.insert(
            id,
            AttachedClient {
                id: id.to_string(),
                kind,
                app_version,
                visible: false,
                connected_at,
                name: Some(app_name(kind).to_owned()),
                attached: true,
            },
        );
        self.count_attached(&clients);
        drop(clients);
        if kind == ClientKind::Messenger {
            self.orphan_call.messenger_attached();
        }
        self.publish_clients();
        // An app that attaches has seen what its counted messages alert said.
        self.alerts.attached(kind_key(kind));
        id
    }

    async fn disconnect(&self, id: u64) {
        let (gone, messengers) = {
            let mut clients = self.lock_clients();
            let gone = clients.remove(&id);
            self.lock_listening().remove(&id);
            self.lock_stretching().remove(&id);
            self.count_attached(&clients);
            let messengers = clients
                .values()
                .any(|client| client.kind == ClientKind::Messenger);
            (gone, messengers)
        };
        if let Some(gone) = gone {
            self.remember_app(gone.kind, &gone.app_version);
            if gone.kind == ClientKind::Messenger {
                self.orphan_call.messenger_left(&self.state, !messengers);
            }
        }
        self.state.attachment_client_left(id);
        self.set_cli_watching(id, false);
        self.publish_clients();
        self.apply_visibility().await;
    }

    fn set_cli_watching(&self, id: u64, watching: bool) {
        let mut watchers = self
            .cli_watchers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if watching {
            watchers.insert(id);
        } else {
            watchers.remove(&id);
        }
        self.state.set_stats_watched(!watchers.is_empty());
    }

    async fn set_visible(&self, id: u64, visible: bool, picking: bool) {
        if picking && !visible {
            self.state.app_picking();
        }
        if let Some(client) = self.lock_clients().get_mut(&id) {
            client.visible = visible;
        }
        self.publish_clients();
        self.apply_visibility().await;
    }

    /// Apps that stretch the passcodes they send.
    fn lock_stretching(&self) -> std::sync::MutexGuard<'_, BTreeSet<u64>> {
        self.stretching
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn lock_listening(&self) -> std::sync::MutexGuard<'_, BTreeSet<u64>> {
        self.listening
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// A connection hears events once it subscribed, so a route asked for
    /// between its hello and its subscription is not delivered.
    fn listen(&self, id: u64) {
        let clients = self.lock_clients();
        self.lock_listening().insert(id);
        self.count_attached(&clients);
    }

    /// Under the clients lock, so counts never lag a later change; only
    /// subscribed connections count.
    fn count_attached(&self, clients: &BTreeMap<u64, AttachedClient>) {
        let listening = self.lock_listening();
        let count = |kind| {
            clients
                .iter()
                .filter(|(id, client)| client.kind == kind && listening.contains(id))
                .count()
        };
        self.state
            .set_attached_apps(count(ClientKind::Messenger), count(ClientKind::NetworkApp));
    }

    fn publish_clients(&self) {
        let _ = self
            .bus
            .try_emit(events::CLIENTS_EVENT, json!(self.clients()));
    }

    /// Any window on screen keeps the runtime in the foreground; alerts follow
    /// the messenger's windows alone, so a visible network app never silences
    /// them.
    async fn apply_visibility(&self) -> bool {
        let mut shown = Shown::default();
        for client in self.lock_clients().values().filter(|client| client.visible) {
            shows(&mut shown, client.kind);
        }
        let (visible, messenger, network) = (shown.any(), shown.messenger, shown.network);
        self.state.app_windows_shown(shown);
        self.state.set_network_app_visible(network);
        self.network_visible.store(network, Ordering::SeqCst);
        if visible && !self.any_visible.swap(visible, Ordering::SeqCst) {
            let bridge = self.state.mobile_platform_bridge();
            drop(tokio::task::spawn_blocking(move || bridge.on_ui_visible()));
        } else if !visible {
            self.any_visible.store(false, Ordering::SeqCst);
        }
        if self.messenger_visible.swap(messenger, Ordering::SeqCst) != messenger {
            let _ = self.bus.try_emit(
                MESSENGER_VISIBLE_EVENT,
                json!(MessengerVisible { visible: messenger }),
            );
        }
        let _ =
            crate::commands::system::apply_foreground_state(Arc::clone(&self.state), visible).await;
        visible
    }

    /// While any connection's device is on another call, a call that arrives
    /// meets a busy line; a closed connection's word goes with it.
    fn set_external_busy(&self, client: u64, busy: bool) {
        let mut connections = self
            .external_busy
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if busy {
            connections.insert(client);
        } else {
            connections.remove(&client);
        }
        let busy = !connections.is_empty();
        drop(connections);
        #[cfg(feature = "lxst-voice")]
        crate::voice::set_external_busy(&self.state, busy);
        #[cfg(not(feature = "lxst-voice"))]
        let _ = busy;
    }

    /// One of [`AUDIO_COMMANDS`], which belong to the connection that sends them.
    fn audio_command(
        &self,
        client: u64,
        protocol: ProtocolVersion,
        outbound: &Outbound,
        name: &str,
        payload: Value,
    ) -> Result<Value, ErrorBody> {
        let devices = &self.state.audio_devices;
        let done = || Ok(json!(Ack { ok: true }));
        match name {
            AttachAudio::NAME if !protocol.has_streams() => Err(ErrorBody::new(
                codes::BAD_REQUEST,
                "audio needs protocol 1.1, which carries its streams",
            )),
            AttachAudio::NAME => {
                let link = ConnectionAudio {
                    outbound: outbound.clone(),
                    bus: Arc::clone(&self.bus),
                };
                devices.attach(client, Arc::new(link));
                done()
            }
            DetachAudio::NAME => {
                devices.detach(client, true);
                done()
            }
            ReportAudioPlayed::NAME => match serde_json::from_value::<ReportAudioPlayed>(payload) {
                Ok(report) => {
                    devices.played(client, report.stream, report.frames);
                    done()
                }
                Err(error) => Err(ErrorBody::new(codes::BAD_REQUEST, error.to_string())),
            },
            ReportAudioInterrupted::NAME => {
                match serde_json::from_value::<ReportAudioInterrupted>(payload) {
                    Ok(report) => {
                        devices.interrupted(client, report.stream);
                        done()
                    }
                    Err(error) => Err(ErrorBody::new(codes::BAD_REQUEST, error.to_string())),
                }
            }
            ReportAudioStats::NAME => match serde_json::from_value::<ReportAudioStats>(payload) {
                Ok(report) => {
                    devices.device_stats(client, report.stats);
                    done()
                }
                Err(error) => Err(ErrorBody::new(codes::BAD_REQUEST, error.to_string())),
            },
            SetExternalBusy::NAME => match serde_json::from_value::<SetExternalBusy>(payload) {
                Ok(word) => {
                    self.set_external_busy(client, word.busy);
                    done()
                }
                Err(error) => Err(ErrorBody::new(codes::BAD_REQUEST, error.to_string())),
            },
            _ => Err(ErrorBody::new(codes::UNKNOWN_COMMAND, name)),
        }
    }

    async fn call(
        &self,
        client: u64,
        kind: ClientKind,
        id: u64,
        name: &str,
        payload: Value,
        igen: Option<u64>,
    ) -> (Frame, Option<Hold>) {
        let outcome = self.run(client, kind, name, payload, igen).await;
        // Every reply says which session it was made in.
        let session = self.state.current_identity_session_generation();
        let stamped = |message: HostMessage| {
            let mut message = message.in_session(session);
            let frame = reply_frame(id, &message);
            message.scrub();
            frame
        };
        match outcome {
            Ok(Reply::Json(value)) => (stamped(HostMessage::ok(id, value)), None),
            Ok(Reply::Held(value, hold)) => (stamped(HostMessage::ok(id, value)), Some(hold)),
            Ok(Reply::Binary(data)) if data.len() + FRAME_OVERHEAD + 8 <= MAX_FRAME_LEN => {
                (Frame::Binary { id, data }, None)
            }
            Ok(Reply::Binary(_)) => (stamped(HostMessage::err(id, too_large())), None),
            Err(error) => (stamped(HostMessage::err(id, error)), None),
        }
    }

    async fn dispatch_for(
        &self,
        client: u64,
        name: &str,
        mut payload: Value,
    ) -> Result<Reply, ErrorBody> {
        let assisted = (self.limits.apps_stretch && self.lock_stretching().contains(&client))
            .then(|| assist::assisted(&mut payload))
            .flatten();
        let work = dispatch(Arc::clone(&self.state), name, payload);
        let outcome = ratspeak_common::session::for_client(client, work)
            .await
            .map_err(|error| {
                ErrorBody::new(error.code, error.message).with_tries_left(error.tries_left)
            });
        let asks = assisted.map(|call| call.asks()).unwrap_or_default();
        if asks.is_empty() || !stopped(&outcome) {
            return outcome;
        }
        let mut refused = ErrorBody::new(
            "passcode_unchecked",
            "The passcode couldn't be checked. Try again.",
        );
        refused.stretch = Some(json!(asks));
        Err(refused)
    }

    async fn run(
        &self,
        client: u64,
        kind: ClientKind,
        name: &str,
        payload: Value,
        igen: Option<u64>,
    ) -> Result<Reply, ErrorBody> {
        // Identity-scoped calls wait out a switch and must come from the
        // current session; a few host-level ones answer regardless.
        if !SESSION_FREE.contains(&name) {
            if self.state.identity_switching.load(Ordering::SeqCst) {
                return Err(ErrorBody::new(codes::CONFLICT, "switching identity"));
            }
            if igen.is_some_and(|igen| igen != self.state.current_identity_session_generation()) {
                return Err(ErrorBody::new(codes::CONFLICT, "identity changed"));
            }
        }
        if let Some(refused) = offline_refusal(&self.state, name) {
            return Err(refused);
        }
        if let Some(refused) = identity_refusal(&self.state, name) {
            return Err(refused);
        }
        match name {
            // A page can ask before its window's return is reported.
            GetAppLock::NAME => {
                let mut asking = Shown::default();
                shows(&mut asking, kind);
                self.state.app_returns(asking);
                self.dispatch_for(client, name, payload).await
            }
            "host_info" => Ok(Reply::Json(self.info())),
            "host_clients" => Ok(Reply::Json(json!(self.clients()))),
            "api_set_foreground" => {
                let visible = payload["args"]["foreground"].as_bool().unwrap_or(true);
                self.set_visible(client, visible, false).await;
                let foreground = self.state.is_foreground();
                Ok(Reply::Json(json!({ "foreground": foreground })))
            }
            _ if CLIENT_ALERT_COMMANDS.contains(&name) => self
                .client_alert_command(kind, name, payload)
                .await
                .map(Reply::Json),
            _ => self.dispatch_for(client, name, payload).await,
        }
    }
}

fn shows(shown: &mut Shown, kind: ClientKind) {
    match kind {
        ClientKind::Messenger => shown.messenger = true,
        ClientKind::NetworkApp => shown.network = true,
        _ => shown.other = true,
    }
}

/// Whether a call that `asked` its app to stretch a passcode got no further.
fn stopped(outcome: &Result<Reply, ErrorBody>) -> bool {
    match outcome {
        Ok(Reply::Json(value)) => value["ok"] == false,
        Ok(_) => false,
        Err(_) => true,
    }
}

/// The audio device's commands and its word on another call: the server
/// answers them for the connection that sends them, whatever its identity
/// session or lock.
const AUDIO_COMMANDS: &[&str] = &[
    AttachAudio::NAME,
    DetachAudio::NAME,
    ReportAudioPlayed::NAME,
    ReportAudioInterrupted::NAME,
    ReportAudioStats::NAME,
    SetExternalBusy::NAME,
];

/// Alerts apps register for Ratspeak Core to post: the server answers them,
/// since a registration belongs to the caller's kind.
const CLIENT_ALERT_COMMANDS: &[&str] = &[
    RegisterClientAlerts::NAME,
    UnregisterClientAlerts::NAME,
    GetClientAlerts::NAME,
    ClientAlertAction::NAME,
];

/// Whether this host answers `name`, in its registry or the server itself.
fn answers(name: &str) -> bool {
    crate::registry::handler(name).is_some()
        || matches!(name, "host_info" | "host_clients")
        || AUDIO_COMMANDS.contains(&name)
        || CLIENT_ALERT_COMMANDS.contains(&name)
}

/// Commands that do not depend on the identity session.
const SESSION_FREE: &[&str] = &[
    // The lock over the whole app.
    "add_app_lock_key",
    "api_app_lock",
    "app_in_use",
    "app_lock_challenge",
    "lock_app",
    "recover_app_lock",
    "remove_app_passcode",
    "set_app_lock_biometrics",
    "set_app_lock_minutes",
    "set_app_passcode",
    "unlock_app",
    "host_info",
    "host_clients",
    "api_set_foreground",
    RegisterClientAlerts::NAME,
    UnregisterClientAlerts::NAME,
    GetClientAlerts::NAME,
    ClientAlertAction::NAME,
    "api_handover",
    "api_diagnostic_log",
    "set_diagnostic_log",
    "api_diagnostic_log_tail",
    "api_diagnostic_bundle",
    "api_version",
    "api_startup_progress",
    "api_setup_status",
    "api_adoption_notice_seen",
    "get_network_migration_status",
    "api_app_settings",
    "request_app_route",
    "api_browser_access",
    "set_browser_access",
    "close_browser_pairing",
    "deny_browser",
    "revoke_browser",
    "revoke_all_browsers",
    // Your devices: the device's, not an identity's.
    "api_bridge",
    "set_bridge_share",
    "open_bridge_pairing",
    "close_bridge_pairing",
    "answer_bridge_pairing",
    "remove_bridge_phone",
    "set_bridge_phone_access",
    "pair_bridge_device",
    "cancel_bridge_pairing",
    "rename_bridge_device",
    "remove_bridge_device",
    "bridge_page_login",
];

/// What a host with a locked identity still answers: itself, app settings and
/// identity management (unlock, switch, add, remove). The rest is the locked
/// identity's and waits for the unlock.
const LOCK_FREE: &[&str] = &[
    // The lock over the whole app.
    "add_app_lock_key",
    "api_app_lock",
    "app_in_use",
    "app_lock_challenge",
    "lock_app",
    "recover_app_lock",
    "remove_app_passcode",
    "set_app_lock_biometrics",
    "set_app_lock_minutes",
    "set_app_passcode",
    "unlock_app",
    // Your devices: the device's, not an identity's.
    "api_bridge",
    "set_bridge_share",
    "open_bridge_pairing",
    "close_bridge_pairing",
    "answer_bridge_pairing",
    "remove_bridge_phone",
    "set_bridge_phone_access",
    "pair_bridge_device",
    "cancel_bridge_pairing",
    "rename_bridge_device",
    "remove_bridge_device",
    "bridge_page_login",
    "api_browser_access",
    "set_browser_access",
    "close_browser_pairing",
    "deny_browser",
    "revoke_browser",
    "revoke_all_browsers",
    "host_info",
    "host_clients",
    "api_set_foreground",
    "api_diagnostic_log",
    "set_diagnostic_log",
    "api_diagnostic_log_tail",
    // A support bundle is most needed when an unlock fails.
    "api_diagnostic_bundle",
    "api_version",
    "api_startup_progress",
    "api_adoption_notice_seen",
    "api_setup_status",
    "get_network_migration_status",
    "api_setup_restart",
    "api_factory_reset",
    "request_app_route",
    // App settings.
    "api_app_settings",
    "api_notification_settings",
    "set_appearance",
    "set_text_scale",
    "set_conversation_background",
    "set_haptics_enabled",
    "set_desktop_notifications",
    "set_notification_preview",
    "set_hide_callers",
    "set_core_alerts_allowed",
    "set_hide_known_spam_peers",
    "set_paper_messages_enabled",
    "set_lxmf_limit_1mb",
    "set_lxmf_keep_trying",
    "set_peers_sort",
    "accept_public_channel_consent",
    "set_auto_announce",
    "set_hardware_lock_timeout",
    "set_developer_mode",
    "set_announce_ratspeak_usage",
    "set_android_ble_rnode_auto_resume",
    "set_activity_identity_protection",
    "set_window_decorations_setting",
    "set_ui_state",
    "api_key_sync",
    "set_key_sync",
    // Identities. Keys and phrases still take the identity's PIN.
    "api_identity",
    "api_list_identities",
    "unlock_identity",
    "api_create_identity",
    "api_import_identity_base64",
    "api_preview_identity_import_base64",
    "restore_seed_identity",
    "switch_identity",
    "api_activate_identity",
    "api_delete_identity",
    "set_identity_passcode",
    "remove_identity_passcode",
    "reveal_identity_mnemonic",
    "set_identity_backup",
    "api_export_identity_backup_base64",
    "api_export_identity_reticulum_base64",
    "api_export_identity_reticulum_base32",
    "hw_detect",
    "hw_provision_recoverable",
    "hw_provision_hardware_only",
    "hw_import_existing",
    "hw_restore",
    "hw_reset_piv",
    "hw_change_pin",
    "hw_remove",
    "hw_activate_and_unlock",
    // What Ratspeak handed over, before any identity is in use here.
    "api_handover",
];

/// What a host with no active identity also answers, beyond `LOCK_FREE`:
/// setup and the probes a page reads at load.
const IDENTITY_FREE: &[&str] = &[
    "get_network_migration_status",
    "retry_network_migration",
    "skip_network_migration",
    "api_setup_complete",
    "api_setup_create",
    "api_ble_available",
    "api_ble_peer_available",
    "api_lxmf_limits",
    "voice_status",
    "api_handover",
];

/// Whether the device page's actions wait: they run identity-scoped commands, so a switch under
/// way, a locked identity or none at all refuses them as the server would.
pub(crate) fn page_action_refused(state: &AppState) -> bool {
    state.identity_switching.load(Ordering::SeqCst)
        || identity_refusal(state, "pause_interface").is_some()
}

/// Why the active identity's state refuses `name`, from memory only.
/// Commands keep their own checks as defense in depth.
fn identity_refusal(state: &AppState, name: &str) -> Option<ErrorBody> {
    // An unknown command stays `unknown_command`: it names the app to update.
    if LOCK_FREE.contains(&name) || crate::registry::handler(name).is_none() {
        return None;
    }
    if state.hw_locked_hash().is_some() {
        return Some(ErrorBody::new(codes::LOCKED, "Unlock this identity first."));
    }
    if !IDENTITY_FREE.contains(&name) && helpers::active_identity_known_absent(state) {
        return Some(ErrorBody::new(codes::CONFLICT, "no active identity"));
    }
    None
}

fn too_large() -> ErrorBody {
    ErrorBody::new(codes::INTERNAL, "reply exceeds the IPC frame limit")
}

/// A frame that always encodes: an oversized reply becomes an error reply.
fn reply_frame(id: u64, message: &HostMessage) -> Frame {
    match Frame::message(message) {
        Ok(Frame::Message(bytes)) if bytes.len() + FRAME_OVERHEAD > MAX_FRAME_LEN => {
            error_frame(id, too_large())
        }
        Ok(frame) => frame,
        Err(_) => error_frame(
            id,
            ErrorBody::new(codes::INTERNAL, "reply could not be encoded"),
        ),
    }
}

/// Replies that carry a secret go only to Ratspeak Core and the CLI.
fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn kind_key(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Messenger => "messenger",
        ClientKind::NetworkApp => "network_app",
        ClientKind::Browser => "browser",
        ClientKind::Cli => "cli",
        ClientKind::ThirdParty => "third_party",
    }
}

/// What Turn off calls an app of `kind`.
pub(crate) fn app_name(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Messenger => "Ratspeak",
        ClientKind::NetworkApp => "Ratspeak Core",
        ClientKind::Browser => "Ratspeak Browser",
        ClientKind::Cli => "Terminal",
        ClientKind::ThirdParty => "Another app",
    }
}

/// What the messenger also calls on a host of its own, with no Ratspeak Core
/// to show a recovery phrase.
const EMBEDDED_MESSENGER_COMMANDS: &[&str] = &[
    "remove_app_passcode",
    "reveal_identity_mnemonic",
    "set_app_lock_minutes",
    "set_app_passcode",
    "set_identity_backup",
];

fn may_call(kind: ClientKind, profile: Profile, name: &str) -> bool {
    match kind {
        ClientKind::Messenger
            if profile == Profile::Embedded && EMBEDDED_MESSENGER_COMMANDS.contains(&name) =>
        {
            true
        }
        ClientKind::NetworkApp | ClientKind::Cli => true,
        // A command this host lacks is answered as unknown, for the app to update.
        ClientKind::Messenger => ratspeak_api::MESSENGER_COMMANDS.contains(&name) || !answers(name),
        ClientKind::Browser | ClientKind::ThirdParty => {
            !ratspeak_api::SECRET_REPLIES.contains(&name)
                && !ratspeak_runtime::browser_access::policy::is_administration(name)
        }
    }
}

/// What the offline host refuses: every registered command it does not serve.
fn offline_refusal(state: &AppState, name: &str) -> Option<ErrorBody> {
    (state.profile().is_offline()
        && crate::registry::handler(name).is_some()
        && crate::offline::class(name) == crate::offline::Class::Network)
        .then(|| ErrorBody::new(codes::CORE_OFF, crate::offline::REFUSAL))
}

/// The messenger switches connections but never a server this device hosts,
/// and turns Local Network on only with its defaults.
fn messenger_refusal(state: &AppState, name: &str, payload: &Value) -> Option<ErrorBody> {
    let refused = |message: &str| Some(ErrorBody::new(codes::FORBIDDEN, message));
    match name {
        "pause_interface" | "resume_interface" => {
            let target = payload["args"]["name"].as_str().unwrap_or_default();
            let ifaces = ratspeak_runtime::rns_config::get_all_interfaces(
                &crate::commands::shared::active_rns_config_dir(state),
            );
            let hosted = ["tcp_server", "backbone_server"].into_iter().any(|group| {
                ifaces[group].as_array().is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry["name"].as_str() == Some(target))
                })
            });
            if hosted {
                return refused("Servers you host are managed in Ratspeak Core.");
            }
            None
        }
        "pause_all_interfaces" if payload["keepHosted"] != true => {
            refused("Servers you host are managed in Ratspeak Core.")
        }
        "enable_auto_interface" if !payload["options"].is_null() => {
            refused("Local Network's options are set in Ratspeak Core.")
        }
        _ => None,
    }
}

/// 32 random bytes as hex, new for each run.
fn new_app_token() -> Secret {
    let bytes = zeroize::Zeroizing::new(rns_crypto::random::random_32());
    Secret::new(hex::encode(*bytes))
}

/// Whether `presented` is `expected`, in time that depends on the length alone.
fn token_matches(expected: &Secret, presented: Option<&Secret>) -> bool {
    let Some(presented) = presented else {
        return false;
    };
    let (expected, presented) = (expected.expose().as_bytes(), presented.expose().as_bytes());
    if expected.len() != presented.len() {
        return false;
    }
    let difference = expected
        .iter()
        .zip(presented)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b));
    std::hint::black_box(difference) == 0
}

fn error_frame(id: u64, error: ErrorBody) -> Frame {
    Frame::message(&HostMessage::err(id, error)).expect("error replies always encode")
}

/// Accept until a client asks the host to stop.
pub async fn serve(server: Arc<Server>, mut listener: Listener) {
    let stop = server.shutdown_requested();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    tokio::spawn(session(Arc::clone(&server), connection, None));
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    tracing::warn!(reason = "foreign_peer", "refused an IPC client");
                }
                Err(error) => {
                    tracing::warn!(
                        reason = "accept_failed",
                        kind = ?error.kind(),
                        "IPC accept failed"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = &mut stop => break,
        }
    }
}

/// A client's outbound queue, counted in bytes against its budget.
#[derive(Clone)]
struct Outbound {
    frames: mpsc::Sender<Frame>,
    queued: Arc<AtomicUsize>,
    budget: usize,
    over_budget: Arc<Notify>,
}

impl Outbound {
    fn new(budget: usize) -> (Self, mpsc::Receiver<Frame>) {
        let (frames, queue) = mpsc::channel(OUTBOUND_FRAMES);
        let outbound = Self {
            frames,
            queued: Arc::new(AtomicUsize::new(0)),
            budget,
            over_budget: Arc::new(Notify::new()),
        };
        (outbound, queue)
    }

    /// Counts `len` against the budget; false when it does not fit.
    fn reserve(&self, len: usize) -> bool {
        if self.queued.fetch_add(len, Ordering::SeqCst) + len > self.budget {
            self.queued.fetch_sub(len, Ordering::SeqCst);
            self.over_budget.notify_one();
            return false;
        }
        true
    }

    async fn send(&self, frame: Frame) -> Result<(), ()> {
        let len = frame.wire_len();
        if !self.reserve(len) {
            return Err(());
        }
        self.frames.send(frame).await.map_err(|_| {
            self.queued.fetch_sub(len, Ordering::SeqCst);
        })
    }

    /// As `send`, dropping the frame when the queue is full.
    fn try_send(&self, frame: Frame) -> bool {
        let len = frame.wire_len();
        if !self.reserve(len) {
            return false;
        }
        let sent = self.frames.try_send(frame).is_ok();
        if !sent {
            self.queued.fetch_sub(len, Ordering::SeqCst);
        }
        sent
    }
}

/// The audio device a connection attached: its events and frames go to that
/// connection alone, in order, and never wait.
struct ConnectionAudio {
    outbound: Outbound,
    bus: Arc<EventBus>,
}

impl ConnectionAudio {
    fn event<E: Event>(&self, payload: &E::Payload) -> bool {
        let (epoch, igen, rgen) = self.bus.generations();
        let event = HostMessage::Event(EventEnvelope {
            epoch,
            seq: 0,
            igen,
            rgen,
            name: E::NAME.to_owned(),
            payload: json!(payload),
        });
        Frame::message(&event).is_ok_and(|frame| self.outbound.try_send(frame))
    }
}

impl DeviceLink for ConnectionAudio {
    fn open(&self, open: &AudioOpen) -> bool {
        self.event::<ratspeak_api::events::AudioOpen>(open)
    }

    fn close(&self, close: &AudioClose) {
        self.event::<ratspeak_api::events::AudioClose>(close);
    }

    fn send(&self, stream: u32, frame: Vec<u8>) -> bool {
        self.outbound.try_send(Frame::Stream {
            stream,
            data: frame,
        })
    }
}

async fn write_frames(
    mut writer: Writer,
    mut queue: mpsc::Receiver<Frame>,
    queued: Arc<AtomicUsize>,
) {
    while let Some(frame) = queue.recv().await {
        let written = write_frame(&mut writer, &frame, MAX_FRAME_LEN).await;
        queued.fetch_sub(frame.wire_len(), Ordering::SeqCst);
        if written.is_err() {
            break;
        }
    }
}

async fn handshake(
    server: &Server,
    frames: &mut FrameReader,
    outbound: &Outbound,
    allowed: Option<ClientKind>,
) -> Option<(u64, ClientKind, ProtocolVersion, bool)> {
    let first = tokio::time::timeout(HELLO_TIMEOUT, frames.next())
        .await
        .ok()?
        .ok()??;
    let ClientMessage::Hello {
        protocol,
        app_version,
        client,
        api,
        token,
        capabilities,
    } = first.parse().ok()?
    else {
        return None;
    };
    let reject = |error: ErrorBody| async move {
        if let Ok(frame) = Frame::message(&HostMessage::Rejected { error }) {
            let _ = outbound.send(frame).await;
        }
    };
    if allowed.is_some_and(|allowed| allowed != client) {
        reject(ErrorBody::new(
            codes::FORBIDDEN,
            "this connection was handed over for another app",
        ))
        .await;
        return None;
    }
    // A handed-over connection's trust was settled where it came from.
    if allowed.is_none()
        && matches!(client, ClientKind::NetworkApp | ClientKind::Cli)
        && let Some(expected) = &server.app_token
        && !token_matches(expected, token.as_ref())
    {
        reject(ErrorBody::new(
            codes::FORBIDDEN,
            "Only Ratspeak Core can connect as Ratspeak Core.",
        ))
        .await;
        return None;
    }
    drop(token);
    let protocol = match negotiate(PROTOCOL, protocol) {
        Ok(protocol) => protocol,
        Err(error) => {
            reject(error).await;
            return None;
        }
    };
    if let Err(error) = check_api(Some(API_VERSION), &server.host_version, api) {
        reject(error).await;
        return None;
    }
    if matches!(client, ClientKind::Browser | ClientKind::ThirdParty) {
        reject(ErrorBody::new(
            codes::FORBIDDEN,
            "scoped clients are not supported yet",
        ))
        .await;
        return None;
    }
    let id = server.connect(client, app_version);
    if capabilities.iter().any(|c| c == ratspeak_ipc::STRETCHES) {
        server.lock_stretching().insert(id);
    }
    let (epoch, igen, rgen) = server.bus.generations();
    let welcome = HostMessage::Welcome {
        protocol,
        api: Some(API_VERSION),
        host_version: server.host_version.clone(),
        epoch,
        igen,
        rgen,
        identity: server.identity(),
    };
    outbound.send(Frame::message(&welcome).ok()?).await.ok()?;
    let alerts_only = client == ClientKind::Messenger
        && capabilities.iter().any(|c| c == ratspeak_ipc::ALERTS_ONLY);
    Some((id, client, protocol, alerts_only))
}

/// One client's connection; `allowed` restricts the kind its hello may name.
async fn session(server: Arc<Server>, connection: Connection, allowed: Option<ClientKind>) {
    let Connection { reader, writer } = connection;
    let mut frames = FrameReader::new(reader, MAX_FRAME_LEN);
    let (outbound, queue) = Outbound::new(server.limits.client_byte_budget);
    let writer = tokio::spawn(write_frames(writer, queue, Arc::clone(&outbound.queued)));
    let over_budget = Arc::clone(&outbound.over_budget);
    let Some((client, kind, protocol, alerts_only)) =
        handshake(&server, &mut frames, &outbound, allowed).await
    else {
        drop(outbound);
        let _ = writer.await;
        return;
    };

    let calls = Arc::new(Semaphore::new(CALLS_IN_FLIGHT));
    let mut events: Option<tokio::task::JoinHandle<()>> = None;
    let stop = server.shutdown_requested();
    tokio::pin!(stop);
    loop {
        let frame = tokio::select! {
            frame = frames.next() => frame,
            _ = &mut stop => break,
            _ = over_budget.notified() => {
                tracing::warn!(client = ?kind, "client fell behind its byte budget; dropped");
                break;
            }
        };
        let Ok(Some(frame)) = frame else {
            break;
        };
        // A stream the host did not open on this connection is ignored.
        if let Frame::Stream { stream, data } = &frame {
            server.state.audio_devices.recorded(client, *stream, data);
            continue;
        }
        let Ok(message) = frame.parse::<ClientMessage>() else {
            break;
        };
        match message {
            ClientMessage::Call {
                id,
                name,
                mut payload,
                igen,
            } => {
                if !may_call(kind, server.state.profile(), &name) {
                    scrub(&mut payload);
                    let refused =
                        ErrorBody::new(codes::FORBIDDEN, "Only Ratspeak Core can do that.");
                    if outbound.send(error_frame(id, refused)).await.is_err() {
                        break;
                    }
                    continue;
                }
                if AUDIO_COMMANDS.contains(&name.as_str()) {
                    let outcome = server.audio_command(client, protocol, &outbound, &name, payload);
                    let session = server.state.current_identity_session_generation();
                    let reply = match outcome {
                        Ok(value) => HostMessage::ok(id, value),
                        Err(error) => HostMessage::err(id, error),
                    };
                    if outbound
                        .send(reply_frame(id, &reply.in_session(session)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let Ok(permit) = Arc::clone(&calls).acquire_owned().await else {
                    break;
                };
                let (server, outbound) = (Arc::clone(&server), outbound.clone());
                tokio::spawn(async move {
                    // Core being off is the reason, ahead of what the messenger may not do.
                    let refused = offline_refusal(&server.state, &name).or_else(|| {
                        (kind == ClientKind::Messenger)
                            .then(|| messenger_refusal(&server.state, &name, &payload))
                            .flatten()
                    });
                    let (frame, hold) = match refused {
                        Some(refused) => (error_frame(id, refused), None),
                        None => server.call(client, kind, id, &name, payload, igen).await,
                    };
                    let _ = outbound.send(frame).await;
                    // A held guard is released only once its reply is queued.
                    drop((hold, permit));
                });
            }
            ClientMessage::Subscribe { after } => {
                if let Some(task) = events.take() {
                    task.abort();
                }
                // Install the live receiver before accepting the next frame. A following
                // host_info read and its readiness event must describe one continuous view.
                let subscription = server.bus.subscribe(after.as_ref());
                events = Some(tokio::spawn(forward_events(
                    Arc::clone(&server),
                    kind,
                    alerts_only,
                    subscription,
                    outbound.clone(),
                )));
                server.listen(client);
                if kind == ClientKind::Cli {
                    server.set_cli_watching(client, true);
                }
            }
            ClientMessage::SetVisibility { visible, picking } => {
                server.set_visible(client, visible, picking).await;
            }
            ClientMessage::Shutdown { reason } => {
                // The messenger's Shut down stops the network for every app.
                if matches!(
                    kind,
                    ClientKind::NetworkApp | ClientKind::Cli | ClientKind::Messenger
                ) {
                    tracing::info!(client = ?kind, "host stop requested");
                    server.request_shutdown_for(&reason);
                }
            }
            ClientMessage::FileResolve { id, .. } => {
                let unsupported = ErrorBody::new(codes::NOT_FOUND, "file.resolve is not available");
                let _ = outbound.send(error_frame(id, unsupported)).await;
            }
            ClientMessage::Hello { .. } => break,
        }
    }
    if let Some(task) = events {
        task.abort();
    }
    server.state.audio_devices.detach(client, false);
    server.set_external_busy(client, false);
    server.disconnect(client).await;
    // Replies still in flight are moot once the client or the host is gone.
    writer.abort();
}

async fn send_event(outbound: &Outbound, event: &EventEnvelope) -> bool {
    match Frame::message(&HostMessage::Event(event.clone())) {
        Ok(frame) => outbound.send(frame).await.is_ok(),
        Err(_) => true,
    }
}

async fn send_resync(bus: &EventBus, outbound: &Outbound, reason: ResyncReason) -> bool {
    let (epoch, igen, _) = bus.generations();
    match Frame::message(&HostMessage::Resync {
        epoch,
        igen,
        reason,
    }) {
        Ok(frame) => outbound.send(frame).await.is_ok(),
        Err(_) => true,
    }
}

async fn forward_events(
    server: Arc<Server>,
    kind: ClientKind,
    alerts_only: bool,
    subscription: events::Subscription,
    outbound: Outbound,
) {
    let wanted = |event: &EventEnvelope| !alerts_only || events::alerts_need(&event.name);
    let bus = &server.bus;
    let mut live = subscription.live;
    // An event a locked app's client did not get: it reloads once it opens.
    let mut withheld = false;
    match subscription.replay {
        Ok(missed) => {
            for event in missed {
                if !events::delivers_event(kind, &event) || !wanted(&event) {
                    continue;
                }
                match events::while_locked(&server.state, &event) {
                    Some(event) if !send_event(&outbound, &event).await => return,
                    Some(_) => {}
                    None => withheld = true,
                }
            }
        }
        Err(reason) => {
            if !send_resync(bus, &outbound, reason).await {
                return;
            }
        }
    }
    loop {
        match live.recv().await {
            // An event still queued here when its session ended is dropped.
            Ok(event) if !bus.is_current(&event) => {}
            Ok(event) => {
                if !events::delivers_live(kind, &event, server.kind_visible(kind))
                    || !wanted(&event)
                {
                    continue;
                }
                match events::while_locked(&server.state, &event) {
                    Some(event) if !send_event(&outbound, &event).await => return,
                    Some(_) => {}
                    None => withheld = true,
                }
                // Ratspeak 2.0 finds a lock by reloading, and every page what it missed.
                if event.name == <ratspeak_api::events::AppLockChanged as ratspeak_api::Event>::NAME
                {
                    let locked = event.payload["locked"] == true;
                    if (locked || std::mem::take(&mut withheld))
                        && !send_resync(bus, &outbound, ResyncReason::Gap).await
                    {
                        return;
                    }
                }
            }
            // A client too slow for the live queue reloads instead.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if !send_resync(bus, &outbound, ResyncReason::Gap).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use r2d2_sqlite::SqliteConnectionManager;

    use super::*;
    use crate::config::DashboardConfig;

    // Ratspeak's Pause all must leave the servers this device hosts running.
    #[test]
    fn the_messengers_pause_all_keeps_hosted_servers() {
        let root = tempfile::tempdir().unwrap();
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        crate::db::init_schema(&pool).unwrap();
        let state = AppState::new(
            DashboardConfig::new(root.path().to_path_buf()),
            pool,
            Arc::new(ratspeak_common::NoopEmitter),
        );
        for payload in [json!({}), json!({ "keepHosted": false }), json!(null)] {
            let refused = messenger_refusal(&state, "pause_all_interfaces", &payload)
                .expect("Pause all without keepHosted");
            assert_eq!(refused.code, codes::FORBIDDEN);
        }
        assert!(
            messenger_refusal(
                &state,
                "pause_all_interfaces",
                &json!({ "keepHosted": true })
            )
            .is_none()
        );
        assert!(messenger_refusal(&state, "resume_all_interfaces", &json!({})).is_none());
    }

    #[test]
    fn a_locked_identity_keeps_only_host_settings_and_identity_calls() {
        for name in LOCK_FREE {
            assert!(
                matches!(*name, "host_info" | "host_clients" | "api_set_foreground")
                    || crate::registry::handler(name).is_some(),
                "{name} is not a command"
            );
        }
        for scoped in [
            "api_lxmf_conversations",
            "api_contacts",
            "api_contact_card",
            "api_channels",
            "api_announces",
            "api_list_network_interfaces",
            "activity_status",
            "get_all_game_sessions",
            "voice_status",
            "api_set_display_name",
            "set_identity_status",
        ] {
            assert!(!LOCK_FREE.contains(&scoped), "{scoped}");
        }
        // Notification settings, like their previews, and the support bundle.
        for free in [
            "set_notification_preview",
            "set_hide_callers",
            "set_core_alerts_allowed",
            "api_diagnostic_bundle",
        ] {
            assert!(LOCK_FREE.contains(&free), "{free}");
        }
        assert!(
            !LOCK_FREE.contains(&"import_handover"),
            "it needs the identity unlocked"
        );
        assert!(SESSION_FREE.contains(&"api_diagnostic_bundle"));
    }

    #[test]
    fn with_no_active_identity_only_setup_settings_and_identity_calls_answer() {
        for name in IDENTITY_FREE {
            assert!(crate::registry::handler(name).is_some(), "{name}");
        }
        let root = tempfile::tempdir().unwrap();
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        crate::db::init_schema(&pool).unwrap();
        let state = AppState::new(
            DashboardConfig::new(root.path().to_path_buf()),
            pool,
            Arc::new(ratspeak_common::NoopEmitter),
        );
        // Unknown until read: an unread cache never refuses.
        assert!(identity_refusal(&state, "api_contacts").is_none());
        assert!(helpers::active_identity_id(&state).is_empty());
        let refused = identity_refusal(&state, "api_contacts").expect("no identity refuses");
        assert_eq!(refused.code, codes::CONFLICT);
        assert!(identity_refusal(&state, "no_such_command").is_none());
        for name in [
            "api_setup_complete",
            "api_list_identities",
            "api_app_settings",
        ] {
            assert!(identity_refusal(&state, name).is_none(), "{name}");
        }
        crate::db::save_identity(&state.db, &"aa".repeat(16), &"bb".repeat(16), "", "");
        crate::db::set_active_identity(&state.db, &"aa".repeat(16)).unwrap();
        assert!(identity_refusal(&state, "api_contacts").is_none());
    }

    // The server answers these itself, so the registry alone cannot gate them.
    #[test]
    fn the_messenger_registers_its_alerts_but_never_reads_or_acts_on_them() {
        for name in [RegisterClientAlerts::NAME, UnregisterClientAlerts::NAME] {
            assert!(
                may_call(ClientKind::Messenger, Profile::Full, name),
                "{name}"
            );
        }
        for name in [GetClientAlerts::NAME, ClientAlertAction::NAME] {
            assert!(
                !may_call(ClientKind::Messenger, Profile::Full, name),
                "{name}"
            );
            assert!(
                may_call(ClientKind::NetworkApp, Profile::Full, name),
                "{name}"
            );
        }
        assert!(may_call(
            ClientKind::Messenger,
            Profile::Full,
            "no_such_command"
        ));
    }

    #[test]
    fn a_token_matches_only_itself() {
        let token = new_app_token();
        assert_eq!(token.expose().len(), 64);
        assert!(token.expose().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(new_app_token(), token);
        assert!(token_matches(&token, Some(&token.clone())));
        assert!(!token_matches(&token, None));
        let mut flipped = token.expose().to_owned();
        let last = if flipped.ends_with('0') { "1" } else { "0" };
        flipped.replace_range(63.., last);
        assert!(!token_matches(&token, Some(&Secret::new(flipped))));
        assert!(!token_matches(
            &token,
            Some(&Secret::new(&token.expose()[..63]))
        ));
        assert!(!token_matches(&token, Some(&Secret::new(""))));
    }

    #[test]
    fn only_the_network_app_and_the_cli_receive_secrets() {
        for kind in [ClientKind::NetworkApp, ClientKind::Cli] {
            assert!(may_call(kind, Profile::Full, "reveal_identity_mnemonic"));
            for name in ratspeak_runtime::browser_access::policy::ADMIN_COMMANDS {
                assert!(may_call(kind, Profile::Full, name), "{name}");
            }
        }
        for kind in [
            ClientKind::Messenger,
            ClientKind::Browser,
            ClientKind::ThirdParty,
        ] {
            assert!(!may_call(
                kind,
                Profile::Full,
                "api_interface_private_options"
            ));
            assert!(may_call(kind, Profile::Full, "api_hub_interfaces"));
            for name in ratspeak_runtime::browser_access::policy::ADMIN_COMMANDS {
                // Ratspeak opens its own lock beside Ratspeak Core too.
                let own_lock = kind == ClientKind::Messenger
                    && [
                        "add_app_lock_key",
                        "recover_app_lock",
                        "set_app_lock_biometrics",
                    ]
                    .contains(name);
                assert_eq!(may_call(kind, Profile::Full, name), own_lock, "{name}");
            }
        }
    }

    #[test]
    fn the_messenger_shows_a_phrase_only_from_a_host_of_its_own() {
        for name in EMBEDDED_MESSENGER_COMMANDS {
            assert!(crate::registry::handler(name).is_some(), "{name}");
            for profile in [Profile::Full, Profile::PacketTunnel, Profile::Offline] {
                assert!(!may_call(ClientKind::Messenger, profile, name), "{name}");
            }
            assert!(may_call(ClientKind::Messenger, Profile::Embedded, name));
        }
        for kind in [ClientKind::Browser, ClientKind::ThirdParty] {
            assert!(!may_call(
                kind,
                Profile::Embedded,
                "reveal_identity_mnemonic"
            ));
        }
        assert!(!may_call(
            ClientKind::Messenger,
            Profile::Embedded,
            "api_export_identity_backup_base64"
        ));
    }

    #[tokio::test]
    async fn a_stop_requested_before_serving_starts_still_stops_it() {
        let root = tempfile::tempdir().unwrap();
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        let state = Arc::new(AppState::new(
            DashboardConfig::new(root.path().to_path_buf()),
            pool,
            Arc::new(ratspeak_common::NoopEmitter),
        ));
        let server = Server::new(state, EventBus::new("boot".into()), "test".into());
        let listener = Listener::bind(&ratspeak_ipc::Endpoint::for_data_root(root.path()))
            .await
            .unwrap();
        server.request_shutdown();
        tokio::time::timeout(Duration::from_secs(5), serve(server, listener))
            .await
            .expect("an earlier stop request was lost");
    }

    // Each limit a host starts with reaches what it limits.
    #[tokio::test]
    async fn a_phone_host_runs_within_the_phone_limits() {
        let root = tempfile::tempdir().unwrap();
        let limits = HostLimits::phone_extension();
        let host = crate::host::Host::start_with(root.path().into(), "test", limits)
            .await
            .unwrap();
        assert_eq!(host.server.limits, limits);
        assert_eq!(host.state.db.max_size(), limits.db_pool.max_size);
        host.state.set_lxmf_limit_1mb_enabled(false);
        assert_eq!(
            host.state.lxmf_delivery_limit_bytes(),
            limits.transfer_limit_bytes.unwrap()
        );
        let cache_kib: i64 = host
            .state
            .db
            .get()
            .unwrap()
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cache_kib, -i64::from(limits.db_pool.cache_kib.unwrap()));
        // Past the ring's count, then past its bytes, an old cursor resyncs.
        let bus = &host.server.bus;
        let start = bus.cursor();
        for n in 0..=limits.event_ring_capacity {
            bus.try_emit("contacts_update", json!({ "n": n })).unwrap();
        }
        assert!(bus.subscribe(Some(&start)).replay.is_err());
        let start = bus.cursor();
        let large = "x".repeat(limits.event_ring_bytes);
        bus.try_emit("contacts_update", json!({ "rows": large }))
            .unwrap();
        bus.try_emit("contacts_update", json!({})).unwrap();
        assert!(bus.subscribe(Some(&start)).replay.is_err());
        host.stop().await;
    }

    // Pressure shrinks the ring and drops staged attachments; Normal restores the ring.
    #[tokio::test]
    async fn memory_pressure_shrinks_the_ring_until_it_ends() {
        let root = tempfile::tempdir().unwrap();
        let limits = HostLimits::phone_extension();
        let host = crate::host::Host::start_with(root.path().into(), "test", limits)
            .await
            .unwrap();
        let bus = &host.server.bus;
        let critical = MemoryPressure::Critical.ring(&limits).0;
        let past = |count: usize| {
            let start = bus.cursor();
            for n in 0..=count {
                bus.try_emit("contacts_update", json!({ "n": n })).unwrap();
            }
            bus.subscribe(Some(&start)).replay.is_err()
        };
        let staged = host
            .state
            .begin_attachment_staging("a.txt".into(), "text/plain".into(), 4, false)
            .unwrap();

        host.memory_pressure(MemoryPressure::Critical);
        assert!(past(critical), "the ring kept its size under pressure");
        assert!(
            host.state
                .append_attachment_staging(&staged, 0, b"data")
                .is_err()
        );
        host.memory_pressure(MemoryPressure::Normal);
        assert!(!past(critical), "the ring stayed small after the pressure");
        host.stop().await;
    }
}
