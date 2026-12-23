//! A connection that heals itself. It connects and says hello, resubscribes
//! from the last cursor, re-sends visibility, reconnects with backoff, and
//! reports the host state an app shows while the host is away. A paused link
//! lets its connection go once idle and picks up from its cursor on resume;
//! audio streams the host has open on it count as busy.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Notify, mpsc, watch};

use ratspeak_api::events::{AudioClose, AudioOpen, IDENTITY_CHANGES};
use ratspeak_api::{ApiRange, BinaryCommand, Command, Event, Secret};

use crate::{
    CallReply, ClientError, ClientKind, Cursor, Endpoint, ErrorBody, EventEnvelope, HostClient,
    IdentityState, Incoming, Update, codes,
};

const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
const MISMATCH_RETRY: Duration = Duration::from_secs(30);
const LINK_EVENTS: usize = 1024;
/// How long a paused link keeps its connection, so a quick return costs nothing.
pub const PAUSE_GRACE: Duration = Duration::from_secs(10);

/// How long a resume has to bring the connection back: a call waits for it,
/// and the state holds, no longer than this.
const RETURN_WAIT: Duration = Duration::from_secs(5);

/// What the UI shows. Serialized as `{state, host_version?, identity?,
/// message?, update?}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostState {
    Absent,
    Connecting,
    /// Attached while the host's runtime starts; its lists are not there yet.
    Starting {
        host_version: String,
    },
    /// Attached while the host switches identity.
    Switching {
        host_version: String,
    },
    Ready {
        host_version: String,
        identity: IdentityState,
        /// The offline host serves: Ratspeak Core is off (`host_info.mode`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        offline: bool,
    },
    /// The apps cannot talk; `update` names the one to update.
    VersionMismatch {
        message: String,
        update: Update,
    },
}

impl HostState {
    /// The serialized `state` tag; names no identity, so it is safe to log.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Connecting => "connecting",
            Self::Starting { .. } => "starting",
            Self::Switching { .. } => "switching",
            Self::Ready { .. } => "ready",
            Self::VersionMismatch { .. } => "version_mismatch",
        }
    }

    /// Connected to a host, whatever it is doing.
    pub fn is_attached(&self) -> bool {
        matches!(
            self,
            Self::Starting { .. } | Self::Switching { .. } | Self::Ready { .. }
        )
    }
}

/// What an attached host is doing, from its `host_info`; `None` when the
/// reply names no identity.
fn attached_state(info: &Value, host_version: &str) -> Option<HostState> {
    let identity = serde_json::from_value(info["identity"].clone()).ok()?;
    let host_version = host_version.to_owned();
    Some(if info["switching"] == true {
        HostState::Switching { host_version }
    } else if matches!(info["stage"].as_str(), Some("checking" | "rns" | "lxmf")) {
        HostState::Starting { host_version }
    } else {
        HostState::Ready {
            host_version,
            identity,
            offline: info["mode"] == "offline",
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    State(HostState),
    Event(EventEnvelope),
    /// A frame of a stream the host opened on this connection.
    Stream {
        stream: u32,
        data: Vec<u8>,
    },
    /// Replay was impossible; reload everything from the host.
    Resync,
}

/// What a link presents to a host that asks for a token, read before every
/// connect so a host's new run is met with its new token.
pub type TokenProvider = Arc<dyn Fn() -> Option<Secret> + Send + Sync>;

struct Shared {
    endpoint: Endpoint,
    kind: ClientKind,
    app_version: String,
    token: Option<TokenProvider>,
    capabilities: Vec<String>,
    client: watch::Sender<Option<Arc<HostClient>>>,
    cursor: Mutex<Option<Cursor>>,
    visible: watch::Sender<bool>,
    /// The next time the window goes, it is for a picker the app opened.
    picking: AtomicBool,
    audio_device: watch::Sender<bool>,
    state: watch::Sender<HostState>,
    nudge: Notify,
    paused: watch::Sender<bool>,
    in_flight: AtomicUsize,
    /// Milliseconds a paused link keeps its connection; [`PAUSE_GRACE`] unless set.
    pause_grace_ms: AtomicU64,
    idle: Notify,
    /// Since when every connect found no listener at the endpoint.
    refused_since: Mutex<Option<std::time::Instant>>,
}

/// Work that needs the connection across calls, such as a send or an
/// attachment stream; a paused link keeps its connection while any is held.
pub struct LinkHold(Arc<Shared>);

impl Drop for LinkHold {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

fn hold(shared: &Arc<Shared>) -> LinkHold {
    shared.in_flight.fetch_add(1, Ordering::SeqCst);
    LinkHold(Arc::clone(shared))
}

#[derive(Clone)]
pub struct HostLink(Arc<Shared>);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl HostLink {
    /// Start supervising the connection. Events and state changes arrive on
    /// the receiver for as long as the link lives.
    pub fn start(
        endpoint: Endpoint,
        kind: ClientKind,
        app_version: impl Into<String>,
    ) -> (Self, mpsc::Receiver<LinkEvent>) {
        Self::start_with(endpoint, kind, app_version, None, Vec::new())
    }

    /// As [`Self::start`], naming `capabilities` in every hello
    /// (e.g. [`crate::ALERTS_ONLY`]).
    pub fn start_declaring(
        endpoint: Endpoint,
        kind: ClientKind,
        app_version: impl Into<String>,
        capabilities: Vec<String>,
    ) -> (Self, mpsc::Receiver<LinkEvent>) {
        Self::start_with(endpoint, kind, app_version, None, capabilities)
    }

    /// As [`Self::start`], asking `token` for what to present before every
    /// connect.
    pub fn start_with_token(
        endpoint: Endpoint,
        kind: ClientKind,
        app_version: impl Into<String>,
        token: TokenProvider,
    ) -> (Self, mpsc::Receiver<LinkEvent>) {
        Self::start_with(endpoint, kind, app_version, Some(token), Vec::new())
    }

    /// As [`Self::start`], with both a `token` and `capabilities`.
    pub fn start_with(
        endpoint: Endpoint,
        kind: ClientKind,
        app_version: impl Into<String>,
        token: Option<TokenProvider>,
        capabilities: Vec<String>,
    ) -> (Self, mpsc::Receiver<LinkEvent>) {
        let shared = Arc::new(Shared {
            endpoint,
            kind,
            app_version: app_version.into(),
            token,
            capabilities,
            client: watch::channel(None).0,
            cursor: Mutex::new(None),
            visible: watch::channel(false).0,
            picking: AtomicBool::new(false),
            audio_device: watch::channel(false).0,
            state: watch::channel(HostState::Connecting).0,
            nudge: Notify::new(),
            paused: watch::channel(false).0,
            in_flight: AtomicUsize::new(0),
            pause_grace_ms: AtomicU64::new(PAUSE_GRACE.as_millis() as u64),
            idle: Notify::new(),
            refused_since: Mutex::default(),
        });
        let (events, receiver) = mpsc::channel(LINK_EVENTS);
        tokio::spawn(supervise(Arc::clone(&shared), events));
        (Self(shared), receiver)
    }

    /// How long every connect has found nothing listening at the endpoint
    /// (refused, or no socket); `None` once one connects or fails otherwise.
    pub fn refused_for(&self) -> Option<Duration> {
        lock(&self.0.refused_since).map(|since| since.elapsed())
    }

    pub fn state(&self) -> HostState {
        self.0.state.borrow().clone()
    }

    /// Where this link connects.
    pub fn endpoint(&self) -> &Endpoint {
        &self.0.endpoint
    }

    /// Follow state changes, e.g. to wait for `Ready` with a deadline.
    pub fn subscribe_state(&self) -> watch::Receiver<HostState> {
        self.0.state.subscribe()
    }

    /// Retry now and soon after instead of waiting out the backoff, e.g. after starting the host.
    pub fn reconnect_now(&self) {
        self.0.nudge.notify_one();
    }

    fn client(&self) -> Option<Arc<HostClient>> {
        self.0.client.borrow().clone()
    }

    /// The connection, or the one a resume is bringing back: the state still
    /// reads attached then, and turns if the host proves to be gone.
    async fn returning_client(&self) -> Option<Arc<HostClient>> {
        let mut client = self.0.client.subscribe();
        let mut state = self.0.state.subscribe();
        let mut paused = self.0.paused.subscribe();
        let back = async {
            loop {
                if let Some(client) = client.borrow_and_update().clone() {
                    return Some(client);
                }
                if *paused.borrow_and_update() || !state.borrow_and_update().is_attached() {
                    return None;
                }
                let changed = tokio::select! {
                    changed = client.changed() => changed,
                    changed = state.changed() => changed,
                    changed = paused.changed() => changed,
                };
                if changed.is_err() {
                    return None;
                }
            }
        };
        tokio::time::timeout(RETURN_WAIT, back).await.ok().flatten()
    }

    /// Keep the connection through a paused window until the hold drops.
    pub fn hold(&self) -> LinkHold {
        hold(&self.0)
    }

    /// Holds and calls in flight now: while any is, a paused link keeps its connection.
    pub fn holds(&self) -> usize {
        self.0.in_flight.load(Ordering::SeqCst)
    }

    /// How long a paused link keeps its connection. iOS suspends a background
    /// process within seconds, so a grace there would never run out.
    pub fn set_pause_grace(&self, grace: Duration) {
        let ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.0.pause_grace_ms.store(ms, Ordering::SeqCst);
    }

    /// The window went to the background: after the pause grace, and once no
    /// call or hold is in flight, let the connection go, so a frozen process
    /// never sits on the host's queue. The cursor stays for the resume.
    pub fn pause(&self) {
        self.0
            .paused
            .send_if_modified(|paused| !std::mem::replace(paused, true));
    }

    /// Reconnect now if paused away; replay picks up from the cursor.
    pub fn resume(&self) {
        if self
            .0
            .paused
            .send_if_modified(|paused| std::mem::replace(paused, false))
        {
            // What was refused before the pause says nothing of now.
            *lock(&self.0.refused_since) = None;
            self.0.nudge.notify_one();
        }
    }

    pub fn is_paused(&self) -> bool {
        *self.0.paused.borrow()
    }

    /// Run a command. One made as the window returns waits for its connection;
    /// with no host it is refused at once.
    pub async fn call(&self, name: &str, payload: Value) -> Result<CallReply, ErrorBody> {
        let _hold = hold(&self.0);
        match self.returning_client().await {
            Some(client) => client.call(name, payload).await,
            None => Err(ErrorBody::new(
                codes::HOST_UNAVAILABLE,
                "Ratspeak Core is not running",
            )),
        }
    }

    /// Run a typed command; the reply decodes into its contract type.
    pub async fn invoke<C: Command>(&self, command: &C) -> Result<C::Reply, ErrorBody> {
        crate::decode::<C>(self.call(C::NAME, crate::encode(command)?).await?)
    }

    /// Run a typed command that replies with raw bytes.
    pub async fn invoke_bytes<C: BinaryCommand>(&self, command: &C) -> Result<Vec<u8>, ErrorBody> {
        crate::bytes(C::NAME, self.call(C::NAME, crate::encode(command)?).await?)
    }

    /// Send one frame of a stream the host opened; best effort, false while
    /// not connected.
    pub fn send_stream(&self, stream: u32, data: Vec<u8>) -> bool {
        self.client()
            .is_some_and(|client| client.send_stream(stream, data))
    }

    /// Whether this app last reported its window on screen.
    pub fn is_visible(&self) -> bool {
        *self.0.visible.borrow()
    }

    /// Whether the window, when it next goes, goes to a file picker or camera
    /// the app opened itself; the lock then allows longer.
    pub fn set_picking(&self, picking: bool) {
        self.0.picking.store(picking, Ordering::SeqCst);
    }

    /// The latest report wins. Reports reach the host in order, and again
    /// after every reconnect, since a new connection starts invisible.
    pub fn set_visibility(&self, visible: bool) {
        self.0.visible.send_if_modified(|current| {
            let changed = *current != visible;
            *current = visible;
            changed
        });
    }

    /// Make this app the host's audio device, or stop being it. Sent again on
    /// every connection, since the host releases a device with its connection.
    pub fn set_audio_device(&self, on: bool) {
        self.0.audio_device.send_if_modified(|current| {
            let changed = *current != on;
            *current = on;
            changed
        });
    }

    pub async fn shutdown_host(&self, reason: &str) -> Result<(), ErrorBody> {
        let client = self.client().ok_or_else(|| {
            ErrorBody::new(codes::HOST_UNAVAILABLE, "Ratspeak Core is not running")
        })?;
        client
            .shutdown_host(reason)
            .await
            .map_err(|error| ErrorBody::new(codes::HOST_UNAVAILABLE, error.to_string()))
    }
}

fn set_state(shared: &Shared, events: &mpsc::Sender<LinkEvent>, state: HostState) {
    let changed = shared.state.send_if_modified(|current| {
        let changed = *current != state;
        *current = state.clone();
        changed
    });
    if changed {
        let _ = events.try_send(LinkEvent::State(state));
    }
}

async fn supervise(shared: Arc<Shared>, events: mpsc::Sender<LinkEvent>) {
    let mut retry = FIRST_RETRY;
    let mut paused = shared.paused.subscribe();
    loop {
        if events.is_closed() {
            return;
        }
        // A paused link stays away; the state it last showed holds until resume.
        while *paused.borrow_and_update() {
            if paused.changed().await.is_err() {
                return;
            }
        }
        let token = shared.token.as_ref().and_then(|token| token());
        let connect = HostClient::connect_declaring(
            &shared.endpoint,
            shared.kind,
            &shared.app_version,
            ApiRange::CURRENT,
            token,
            &shared.capabilities,
        );
        tokio::pin!(connect);
        let connected = tokio::select! {
            connected = &mut connect => connected,
            _ = tokio::time::sleep(RETURN_WAIT) => {
                // A host that takes the connection and says nothing.
                if shared.state.borrow().is_attached() {
                    set_state(&shared, &events, HostState::Connecting);
                }
                connect.await
            }
        };
        note_refusal(&shared, &connected);
        let wait = match connected {
            Ok((client, incoming)) => {
                retry = FIRST_RETRY;
                match serve(&shared, &events, Arc::new(client), incoming).await {
                    Ended::Closed => set_state(&shared, &events, HostState::Connecting),
                    Ended::Paused => continue,
                }
                FIRST_RETRY
            }
            Err(ClientError::Rejected(error)) if error.code == codes::VERSION_MISMATCH => {
                set_state(
                    &shared,
                    &events,
                    HostState::VersionMismatch {
                        update: error.update.unwrap_or(Update::Both),
                        message: error.message,
                    },
                );
                MISMATCH_RETRY
            }
            Err(_) => {
                set_state(&shared, &events, HostState::Absent);
                let wait = retry;
                retry = (retry * 2).min(LAST_RETRY);
                wait
            }
        };
        // A nudge means a host is on its way: retry soon again, not after the backoff built up
        // while none ran, which a host taking a second to serve would otherwise wait out.
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shared.nudge.notified() => retry = FIRST_RETRY,
        }
    }
}

/// Keeps when the endpoint started refusing every connect.
fn note_refusal<T>(shared: &Shared, connected: &Result<T, ClientError>) {
    let refused = matches!(
        connected,
        Err(ClientError::Unreachable(error))
            if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
    );
    let mut since = lock(&shared.refused_since);
    *since = if refused {
        Some(since.unwrap_or_else(std::time::Instant::now))
    } else {
        None
    };
}

enum Ended {
    Closed,
    Paused,
}

/// Resolves once the link is paused, its grace has passed and nothing holds
/// the connection; a resume in between starts it over.
async fn paused_and_idle(shared: &Shared) {
    let mut paused = shared.paused.subscribe();
    loop {
        while !*paused.borrow_and_update() {
            if paused.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        let grace = Duration::from_millis(shared.pause_grace_ms.load(Ordering::SeqCst));
        tokio::select! {
            _ = tokio::time::sleep(grace) => {}
            _ = paused.changed() => continue,
        }
        let mut resumed = false;
        loop {
            // Registered before the count is read, so a release in between wakes it.
            let idle = shared.idle.notified();
            if shared.in_flight.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::select! {
                _ = idle => {}
                _ = paused.changed() => {
                    resumed = true;
                    break;
                }
            }
        }
        if !resumed {
            return;
        }
    }
}

async fn serve(
    shared: &Arc<Shared>,
    events: &mpsc::Sender<LinkEvent>,
    client: Arc<HostClient>,
    mut incoming: mpsc::Receiver<Incoming>,
) -> Ended {
    let welcome = client.welcome().clone();
    let cursor = lock(&shared.cursor)
        .clone()
        .filter(|cursor| cursor.epoch == welcome.epoch && cursor.igen == welcome.igen);
    if cursor.is_none() && lock(&shared.cursor).is_some() {
        // A new host run or identity: whatever the app holds is stale.
        let _ = events.send(LinkEvent::Resync).await;
    }
    if client.subscribe(cursor).await.is_err() {
        return Ended::Closed;
    }
    let mut visibility = shared.visible.subscribe();
    let visible = *visibility.borrow_and_update();
    if visible && client.set_visibility(true).await.is_err() {
        return Ended::Closed;
    }
    let mut device = shared.audio_device.subscribe();
    if *device.borrow_and_update() {
        attach_audio(&client, true).await;
    }
    shared.client.send_replace(Some(Arc::clone(&client)));
    let state = match client.call("host_info", Value::Null).await {
        Ok(CallReply::Json(info)) => attached_state(&info, &welcome.host_version),
        _ => None,
    };
    set_state(
        shared,
        events,
        state.unwrap_or_else(|| HostState::Ready {
            host_version: welcome.host_version.clone(),
            identity: welcome.identity.clone(),
            offline: false,
        }),
    );

    let refresh = Arc::new(Notify::new());
    let helpers = [
        tokio::spawn(forward_visibility(
            Arc::clone(shared),
            Arc::clone(&client),
            visibility,
        )),
        tokio::spawn(forward_audio_device(Arc::clone(&client), device)),
        tokio::spawn(refresh_state(
            Arc::clone(shared),
            events.clone(),
            Arc::clone(&client),
            Arc::clone(&refresh),
            welcome.host_version.clone(),
        )),
    ];
    let mut igen = welcome.igen;
    let mut audio = AudioHolds::default();
    let mut ended = Ended::Closed;
    let suspend = paused_and_idle(shared);
    tokio::pin!(suspend);
    loop {
        let message = tokio::select! {
            message = incoming.recv() => message,
            _ = &mut suspend => {
                ended = Ended::Paused;
                break;
            }
        };
        let Some(message) = message else { break };
        match message {
            Incoming::Event(event) => {
                if event.seq > 0 {
                    *lock(&shared.cursor) = Some(Cursor {
                        epoch: event.epoch.clone(),
                        igen: event.igen,
                        seq: event.seq,
                    });
                }
                if event.igen != igen || IDENTITY_CHANGES.contains(&event.name.as_str()) {
                    igen = event.igen;
                    refresh.notify_one();
                }
                audio.follow(shared, &event);
                if events.send(LinkEvent::Event(event)).await.is_err() {
                    break;
                }
            }
            Incoming::Stream { stream, data } => {
                if events
                    .send(LinkEvent::Stream { stream, data })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Incoming::Resync { .. } => {
                *lock(&shared.cursor) = None;
                if events.send(LinkEvent::Resync).await.is_err() {
                    break;
                }
            }
            Incoming::Closed => break,
        }
    }
    // Awaited, so neither can publish after the link has moved on.
    for helper in helpers {
        helper.abort();
        let _ = helper.await;
    }
    shared.client.send_replace(None);
    ended
}

/// Holds for the audio streams the host has open on this connection, which a
/// pause must not cut off (a call or a voice message going on in the
/// background). They end with their `audio_close` or the connection.
#[derive(Default)]
struct AudioHolds(Vec<(Vec<u32>, LinkHold)>);

impl AudioHolds {
    fn follow(&mut self, shared: &Arc<Shared>, event: &EventEnvelope) {
        let streams = |payload: &Value| -> Vec<u32> {
            ["stream_in", "stream_out"]
                .into_iter()
                .filter_map(|key| payload[key].as_u64())
                .filter_map(|stream| u32::try_from(stream).ok())
                .collect()
        };
        if event.name == AudioOpen::NAME {
            let opened = streams(&event.payload);
            if !opened.is_empty() {
                self.0.push((opened, hold(shared)));
            }
        } else if event.name == AudioClose::NAME {
            let closed = streams(&event.payload);
            self.0
                .retain(|(open, _)| !open.iter().any(|stream| closed.contains(stream)));
        }
    }
}

async fn forward_audio_device(client: Arc<HostClient>, mut device: watch::Receiver<bool>) {
    while device.changed().await.is_ok() {
        let on = *device.borrow_and_update();
        attach_audio(&client, on).await;
    }
}

/// A host without the device commands (protocol 1.0) refuses; nothing to do then.
async fn attach_audio(client: &HostClient, on: bool) {
    let name = if on {
        ratspeak_api::voice::AttachAudio::NAME
    } else {
        ratspeak_api::voice::DetachAudio::NAME
    };
    let _ = client.call(name, Value::Object(Default::default())).await;
}

async fn forward_visibility(
    shared: Arc<Shared>,
    client: Arc<HostClient>,
    mut visibility: watch::Receiver<bool>,
) {
    while visibility.changed().await.is_ok() {
        let visible = *visibility.borrow_and_update();
        let sent = if !visible && shared.picking.load(Ordering::SeqCst) {
            client.leave_to_pick().await
        } else {
            client.set_visibility(visible).await
        };
        if sent.is_err() {
            return;
        }
    }
}

/// Re-read what the host is doing once per burst of events that may have
/// changed its identity, its runtime or a switch.
async fn refresh_state(
    shared: Arc<Shared>,
    events: mpsc::Sender<LinkEvent>,
    client: Arc<HostClient>,
    refresh: Arc<Notify>,
    host_version: String,
) {
    loop {
        refresh.notified().await;
        if let Ok(CallReply::Json(info)) = client.call("host_info", Value::Null).await
            && let Some(state) = attached_state(&info, &host_version)
        {
            set_state(&shared, &events, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_attached_host_is_starting_switching_or_ready() {
        let identity = json!({"locked": false, "active": "a1"});
        let state = |info: Value| attached_state(&info, "1.0.0");
        for stage in ["checking", "rns", "lxmf"] {
            assert_eq!(
                state(json!({"identity": identity, "stage": stage, "switching": false})),
                Some(HostState::Starting {
                    host_version: "1.0.0".into()
                }),
                "{stage}"
            );
        }
        assert_eq!(
            state(json!({"identity": identity, "stage": "lxmf", "switching": true})),
            Some(HostState::Switching {
                host_version: "1.0.0".into()
            })
        );
        for stage in [
            json!("ready"),
            json!("hw_locked"),
            json!("error"),
            json!("stopped"),
            Value::Null,
        ] {
            assert!(
                matches!(
                    state(json!({"identity": identity, "stage": stage})),
                    Some(HostState::Ready { .. })
                ),
                "{stage}"
            );
        }
        assert_eq!(state(json!({"stage": "ready"})), None);
        assert!(
            HostState::Starting {
                host_version: String::new()
            }
            .is_attached()
        );
        assert!(!HostState::Connecting.is_attached());
    }
}

#[cfg(test)]
mod pause_tests {
    use ratspeak_ipc::transport::{FrameReader, Listener, write_frame};
    use ratspeak_ipc::{ClientMessage, Frame, HostMessage, MAX_FRAME_LEN, PROTOCOL};
    use serde_json::json;

    use super::*;

    /// What the fake host saw, in order.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Connected,
        Subscribed(Option<u64>),
        /// An `audio_*` command; other calls go unreported.
        Audio(String),
        Closed,
    }

    /// A host that answers the handshake and `host_info`, sends one event per
    /// connection after the subscribe, and reports what each client did.
    async fn fake_host(endpoint: &Endpoint) -> mpsc::UnboundedReceiver<Seen> {
        fake_host_sending(endpoint, "stats_update", "ready").await
    }

    /// As [`fake_host`], sending `event` after the subscribe and in `first_stage` until then.
    async fn fake_host_sending(
        endpoint: &Endpoint,
        event: &'static str,
        first_stage: &'static str,
    ) -> mpsc::UnboundedReceiver<Seen> {
        let mut listener = Listener::bind(endpoint).await.expect("bind");
        let (seen, report) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut seq = 0;
            while let Ok(connection) = listener.accept().await {
                let seen = seen.clone();
                seq += 1;
                tokio::spawn(async move {
                    let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
                    let mut writer = connection.writer;
                    let send = |message: HostMessage| Frame::message(&message).expect("frame");
                    let Ok(Some(_hello)) = frames.next().await else {
                        return;
                    };
                    let welcome = send(HostMessage::Welcome {
                        protocol: PROTOCOL,
                        api: Some(crate::API_VERSION),
                        host_version: "0.1.0".into(),
                        epoch: "e".into(),
                        igen: 1,
                        rgen: 1,
                        identity: IdentityState {
                            locked: false,
                            active: None,
                        },
                    });
                    write_frame(&mut writer, &welcome, MAX_FRAME_LEN)
                        .await
                        .expect("welcome");
                    let _ = seen.send(Seen::Connected);
                    let mut stage = first_stage;
                    while let Ok(Some(frame)) = frames.next().await {
                        match frame.parse::<ClientMessage>().expect("client message") {
                            ClientMessage::Call { id, name, .. } => {
                                if name.starts_with("audio_") {
                                    let _ = seen.send(Seen::Audio(name.clone()));
                                }
                                let reply = send(HostMessage::ok(
                                    id,
                                    json!({"identity": {"locked": false}, "stage": stage}),
                                ));
                                let _ = write_frame(&mut writer, &reply, MAX_FRAME_LEN).await;
                                if name == "host_info" && stage != "ready" {
                                    stage = "ready";
                                    let _ = write_frame(
                                        &mut writer,
                                        &send(sent(seq, event)),
                                        MAX_FRAME_LEN,
                                    )
                                    .await;
                                }
                            }
                            ClientMessage::Subscribe { after } => {
                                let _ = seen.send(Seen::Subscribed(after.map(|cursor| cursor.seq)));
                                let event = send(sent(seq, "stats_update"));
                                let _ = write_frame(&mut writer, &event, MAX_FRAME_LEN).await;
                            }
                            _ => {}
                        }
                    }
                    let _ = seen.send(Seen::Closed);
                });
            }
        });
        report
    }

    fn sent(seq: u64, name: &str) -> HostMessage {
        HostMessage::Event(EventEnvelope {
            epoch: "e".into(),
            seq,
            igen: 1,
            rgen: 1,
            name: name.into(),
            payload: Value::Null,
        })
    }

    async fn ready(link: &HostLink) {
        let mut state = link.subscribe_state();
        while !matches!(*state.borrow_and_update(), HostState::Ready { .. }) {
            state.changed().await.expect("link alive");
        }
    }

    async fn next(seen: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
        tokio::time::timeout(Duration::from_secs(60), seen.recv())
            .await
            .expect("the host saw something")
            .expect("host running")
    }

    async fn quiet(seen: &mut mpsc::UnboundedReceiver<Seen>, for_: Duration) {
        if let Ok(Some(what)) = tokio::time::timeout(for_, seen.recv()).await {
            panic!("the host saw {what:?}");
        }
    }

    fn setup() -> (tempfile::TempDir, Endpoint) {
        let root = tempfile::tempdir().expect("tempdir");
        let endpoint = Endpoint::for_data_root(root.path());
        (root, endpoint)
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_link_lets_go_after_its_grace_and_resumes_from_its_cursor() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, mut events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        assert_eq!(next(&mut seen).await, Seen::Connected);
        assert_eq!(next(&mut seen).await, Seen::Subscribed(None));
        ready(&link).await;
        while !matches!(events.recv().await, Some(LinkEvent::Event(_))) {}

        link.pause();
        quiet(&mut seen, PAUSE_GRACE - Duration::from_secs(1)).await;
        assert_eq!(next(&mut seen).await, Seen::Closed);
        assert!(
            matches!(link.state(), HostState::Ready { .. }),
            "the gate keeps its state"
        );
        assert_eq!(
            link.call("host_info", Value::Null).await.unwrap_err().code,
            codes::HOST_UNAVAILABLE
        );
        quiet(&mut seen, Duration::from_secs(30)).await;

        link.resume();
        assert_eq!(next(&mut seen).await, Seen::Connected);
        assert_eq!(
            next(&mut seen).await,
            Seen::Subscribed(Some(1)),
            "replay from the cursor"
        );
    }

    /// A locked app keeps its start to itself; the unlock is what this link hears.
    #[tokio::test]
    async fn a_link_made_while_a_locked_host_starts_is_ready_after_the_unlock() {
        let (_root, endpoint) = setup();
        let _seen = fake_host_sending(&endpoint, "app_lock_changed", "lxmf").await;
        let (link, _events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        tokio::time::timeout(Duration::from_secs(10), ready(&link))
            .await
            .expect("ready after the unlock");
    }

    #[tokio::test(start_paused = true)]
    async fn the_audio_device_attaches_again_on_every_connection() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        link.set_audio_device(true);
        assert_eq!(next(&mut seen).await, Seen::Connected);
        assert_eq!(next(&mut seen).await, Seen::Subscribed(None));
        assert_eq!(next(&mut seen).await, Seen::Audio("audio_attach".into()));
        ready(&link).await;

        // A pause lets the connection go and the host releases its device; the
        // state reads Ready throughout, so only the link knows to attach again.
        link.pause();
        assert_eq!(next(&mut seen).await, Seen::Closed);
        link.resume();
        assert_eq!(next(&mut seen).await, Seen::Connected);
        assert_eq!(next(&mut seen).await, Seen::Subscribed(Some(1)));
        assert_eq!(next(&mut seen).await, Seen::Audio("audio_attach".into()));

        // Round trips, not the paused clock, which jumps while a frame is in flight.
        while link.call("host_info", Value::Null).await.is_err() {
            tokio::task::yield_now().await;
        }
        link.set_audio_device(false);
        let mut detached = None;
        for _ in 0..100 {
            assert!(link.call("host_info", Value::Null).await.is_ok());
            if let Ok(what) = seen.try_recv() {
                detached = Some(what);
                break;
            }
        }
        assert_eq!(detached, Some(Seen::Audio("audio_detach".into())));
    }

    // Real time: the refusals are real connects to a socket nobody listens on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_nobody_listens_on_counts_as_refused_until_a_host_answers() {
        let (_root, endpoint) = setup();
        let (link, _events) = HostLink::start(endpoint.clone(), ClientKind::Messenger, "test");
        // No socket at all, then one left by a host that died: both refuse.
        for _ in 0..300 {
            if link.refused_for().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(link.refused_for().is_some(), "no socket refuses");
        let left = std::os::unix::net::UnixListener::bind(match &endpoint {
            Endpoint::Socket(path) => path,
            _ => unreachable!(),
        })
        .unwrap();
        drop(left);
        let first = link.refused_for().unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            link.refused_for().unwrap() > first,
            "one streak across both"
        );

        let Endpoint::Socket(path) = &endpoint else {
            unreachable!()
        };
        std::fs::remove_file(path).unwrap();
        let mut seen = fake_host(&endpoint).await;
        link.reconnect_now();
        assert_eq!(next(&mut seen).await, Seen::Connected);
        ready(&link).await;
        assert_eq!(link.refused_for(), None, "an answer ends the streak");

        // A pause forgets what was refused before it.
        *lock(&link.0.refused_since) = Some(std::time::Instant::now());
        link.pause();
        link.resume();
        assert_eq!(link.refused_for(), None);
    }

    // Real time, as above. After a while with no host the backoff is long; a
    // nudge (Turn on) whose own try comes too early must not wait it out again,
    // or a host serving a second later is reached only seconds after.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_nudge_retries_soon_again_when_the_host_is_still_on_its_way() {
        let (_root, endpoint) = setup();
        let (link, _events) = HostLink::start(endpoint.clone(), ClientKind::NetworkApp, "test");
        while link
            .refused_for()
            .is_none_or(|refused| refused < Duration::from_millis(1800))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        link.reconnect_now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut seen = fake_host(&endpoint).await;
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), ready(&link))
            .await
            .expect("attached");
        assert_eq!(next(&mut seen).await, Seen::Connected);
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "attached {:?} after the host came up",
            started.elapsed()
        );
    }

    // Real time: a paused clock jumps to the link's next timer while a socket
    // closes, so it cannot tell "at once" from "after the default grace".
    #[tokio::test]
    async fn a_link_without_a_grace_lets_go_at_once() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint, ClientKind::NetworkApp, "test");
        link.set_pause_grace(Duration::ZERO);
        assert_eq!(next(&mut seen).await, Seen::Connected);
        ready(&link).await;
        let _ = next(&mut seen).await;

        link.pause();
        let closed = tokio::time::timeout(PAUSE_GRACE / 3, seen.recv()).await;
        assert_eq!(
            closed.ok().flatten(),
            Some(Seen::Closed),
            "no default grace"
        );
    }

    // Real time: a paused clock would run the wait out before the socket answers.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_made_as_the_window_returns_waits_for_its_connection() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint.clone(), ClientKind::Messenger, "test");
        link.set_pause_grace(Duration::ZERO);
        ready(&link).await;
        for round in 0..20 {
            link.pause();
            while next(&mut seen).await != Seen::Closed {}
            while link.client().is_some() {
                tokio::task::yield_now().await;
            }
            link.resume();
            let reply = link.call("host_info", Value::Null).await;
            assert!(reply.is_ok(), "round {round}: {reply:?}");
        }

        // Gone for good while the window was away: refused once a connect says so.
        link.pause();
        while next(&mut seen).await != Seen::Closed {}
        while link.client().is_some() {
            tokio::task::yield_now().await;
        }
        let Endpoint::Socket(path) = &endpoint else {
            unreachable!()
        };
        std::fs::remove_file(path).unwrap();
        link.resume();
        for _ in 0..2 {
            let started = std::time::Instant::now();
            let refused = link.call("host_info", Value::Null).await.unwrap_err();
            assert_eq!(refused.code, codes::HOST_UNAVAILABLE);
            assert!(
                started.elapsed() < RETURN_WAIT / 2,
                "{:?}",
                started.elapsed()
            );
        }
    }

    // Real time, as above.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_that_stopped_answering_is_not_ready_until_it_does() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint.clone(), ClientKind::Messenger, "test");
        link.set_pause_grace(Duration::ZERO);
        ready(&link).await;
        link.pause();
        while next(&mut seen).await != Seen::Closed {}
        while link.client().is_some() {
            tokio::task::yield_now().await;
        }
        let Endpoint::Socket(path) = &endpoint else {
            unreachable!()
        };
        std::fs::remove_file(path).unwrap();
        let silent = tokio::net::UnixListener::bind(path).unwrap();
        link.resume();
        let (held, refused) = tokio::join!(silent.accept(), link.call("host_info", Value::Null));
        assert_eq!(refused.unwrap_err().code, codes::HOST_UNAVAILABLE);
        let mut state = link.subscribe_state();
        while *state.borrow_and_update() != HostState::Connecting {
            state.changed().await.expect("link alive");
        }

        std::fs::remove_file(path).unwrap();
        let _seen = fake_host(&endpoint).await;
        drop((held, silent));
        ready(&link).await;
        assert!(link.call("host_info", Value::Null).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_keeps_a_paused_link_until_it_drops() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        assert_eq!(next(&mut seen).await, Seen::Connected);
        ready(&link).await;
        let _ = next(&mut seen).await;

        let hold = link.hold();
        link.pause();
        quiet(&mut seen, PAUSE_GRACE * 3).await;
        drop(hold);
        assert_eq!(next(&mut seen).await, Seen::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_return_within_the_grace_keeps_the_connection() {
        let (_root, endpoint) = setup();
        let mut seen = fake_host(&endpoint).await;
        let (link, _events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        assert_eq!(next(&mut seen).await, Seen::Connected);
        ready(&link).await;
        let _ = next(&mut seen).await;

        link.pause();
        tokio::time::sleep(PAUSE_GRACE / 2).await;
        link.resume();
        link.pause();
        // A pause after a return starts its grace over.
        quiet(&mut seen, PAUSE_GRACE - Duration::from_secs(1)).await;
        link.resume();
        quiet(&mut seen, PAUSE_GRACE * 3).await;
        assert!(link.call("host_info", Value::Null).await.is_ok());
    }
}

#[cfg(test)]
mod audio_tests {
    use ratspeak_api::voice::{AudioCloseReason, AudioPurpose};
    use ratspeak_ipc::transport::{FrameReader, Listener, write_frame};
    use ratspeak_ipc::{ClientMessage, Frame, HostMessage, MAX_FRAME_LEN, PROTOCOL};
    use serde_json::json;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Seen {
        Stream(u32, Vec<u8>),
        Closed,
    }

    fn event<E: Event>(payload: &E::Payload) -> HostMessage {
        HostMessage::Event(EventEnvelope {
            epoch: "e".into(),
            seq: 0,
            igen: 1,
            rgen: 1,
            name: E::NAME.into(),
            payload: json!(payload),
        })
    }

    /// A host that opens a call's streams on the first connection once it
    /// subscribes, sends one frame, and closes them when `close` fires.
    async fn audio_host(
        endpoint: &Endpoint,
    ) -> (
        mpsc::UnboundedReceiver<Seen>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let mut listener = Listener::bind(endpoint).await.expect("bind");
        let (seen, report) = mpsc::unbounded_channel();
        let (close, closing) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let Ok(connection) = listener.accept().await else {
                return;
            };
            let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
            let mut writer = connection.writer;
            let _hello = frames.next().await;
            let welcome = HostMessage::Welcome {
                protocol: PROTOCOL,
                api: Some(crate::API_VERSION),
                host_version: "0.1.0".into(),
                epoch: "e".into(),
                igen: 1,
                rgen: 1,
                identity: IdentityState {
                    locked: false,
                    active: None,
                },
            };
            let send = |message: &HostMessage| Frame::message(message).expect("frame");
            let _ = write_frame(&mut writer, &send(&welcome), MAX_FRAME_LEN).await;
            let mut closing = Some(closing);
            loop {
                let frame = tokio::select! {
                    frame = frames.next() => frame,
                    _ = async { closing.as_mut().expect("once").await }, if closing.is_some() => {
                        closing = None;
                        let close = event::<ratspeak_api::events::AudioClose>(
                            &ratspeak_api::voice::AudioClose {
                                stream_in: Some(4),
                                stream_out: Some(5),
                                reason: Some(AudioCloseReason::Ended),
                            },
                        );
                        let _ = write_frame(&mut writer, &send(&close), MAX_FRAME_LEN).await;
                        continue;
                    }
                };
                let Ok(Some(frame)) = frame else { break };
                match frame {
                    Frame::Stream { stream, data } => {
                        let _ = seen.send(Seen::Stream(stream, data));
                    }
                    frame => match frame.parse::<ClientMessage>().expect("client message") {
                        ClientMessage::Call { id, .. } => {
                            let reply = HostMessage::ok(
                                id,
                                json!({"identity": {"locked": false}, "stage": "ready"}),
                            );
                            let _ = write_frame(&mut writer, &send(&reply), MAX_FRAME_LEN).await;
                        }
                        ClientMessage::Subscribe { .. } => {
                            let open = event::<ratspeak_api::events::AudioOpen>(
                                &ratspeak_api::voice::AudioOpen {
                                    stream_in: Some(4),
                                    stream_out: Some(5),
                                    purpose: AudioPurpose::Call,
                                    sample_rate: 48_000,
                                    channels: 1,
                                    frame_ms: 20,
                                },
                            );
                            let _ = write_frame(&mut writer, &send(&open), MAX_FRAME_LEN).await;
                            let frame = Frame::Stream {
                                stream: 5,
                                data: vec![1, 2],
                            };
                            let _ = write_frame(&mut writer, &frame, MAX_FRAME_LEN).await;
                        }
                        _ => {}
                    },
                }
            }
            let _ = seen.send(Seen::Closed);
        });
        (report, close)
    }

    #[tokio::test(start_paused = true)]
    async fn open_audio_streams_keep_a_paused_link_until_they_close() {
        let root = tempfile::tempdir().expect("tempdir");
        let endpoint = Endpoint::for_data_root(root.path());
        let (mut seen, close) = audio_host(&endpoint).await;
        let (link, mut events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
        // No timeout: paused time would jump past real socket round trips.
        let frame = loop {
            if let Some(LinkEvent::Stream { stream, data }) = events.recv().await {
                break (stream, data);
            }
        };
        assert_eq!(frame, (5, vec![1, 2]));
        assert!(link.send_stream(4, vec![3, 4]));
        assert_eq!(seen.recv().await, Some(Seen::Stream(4, vec![3, 4])));

        link.pause();
        let held = tokio::time::timeout(PAUSE_GRACE * 3, seen.recv()).await;
        assert!(held.is_err(), "a pause cut off open audio: {held:?}");
        close.send(()).expect("host running");
        assert_eq!(seen.recv().await, Some(Seen::Closed));
        assert!(!link.send_stream(4, vec![5]), "no connection, nothing sent");
    }
}
