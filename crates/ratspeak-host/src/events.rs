//! The host's event bus. Every runtime emit lands here: one-shot events go to
//! live subscribers only, the rest are numbered into the replay ring so a
//! reconnecting client catches up from its cursor instead of reloading.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use ratspeak_api::Event;
use ratspeak_api::events::{
    ActivityBatchV1, ActivityStatusV1, AnnounceStamp, AppLockChanged, AppRoute, AppSettingsUpdated,
    Attention, AudioClose, AudioOpen, BlePeerStatusUpdate, BridgeChanged, BridgePairRequest,
    CallLogChanged, ChannelsUnread, ClientAlertsChanged, HandoverProgress, HardwareLocked,
    HubInterfacesUpdate, IdentityError, IdentitySwitching, MobileHardwareState, NetworkReach,
    NetworkStatus, NotificationPreviewUpdated, PathIndexDelta, StatsUpdate, SystemStatus,
    UnreadTotal, VoiceCallUpdate, VoiceIncomingCall,
};
use ratspeak_common::{EmitError, Emitter};
use ratspeak_ipc::{ClientKind, Cursor, EventClass, EventEnvelope, ReplayRing, ResyncReason};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::client_alerts::ClientAlertsHub;
use crate::limits::HostLimits;
use crate::state::AppState;

pub use ratspeak_ipc::events::{CLIENTS_EVENT, MESSENGER_VISIBLE_EVENT};

/// Periodic full-state events; only the latest of each is replayed.
const SNAPSHOT_EVENTS: &[&str] = &[
    "network-migration",
    CLIENTS_EVENT,
    MESSENGER_VISIBLE_EVENT,
    StatsUpdate::NAME,
    NetworkReach::NAME,
    NetworkStatus::NAME,
    CallLogChanged::NAME,
    ClientAlertsChanged::NAME,
    BridgeChanged::NAME,
    AnnounceStamp::NAME,
    SystemStatus::NAME,
    UnreadTotal::NAME,
    ChannelsUnread::NAME,
    BlePeerStatusUpdate::NAME,
    MobileHardwareState::NAME,
];

/// Delivered live, never ringed: attention, app routes and identity errors
/// fire once, a path delta a client missed is caught by the revision in the
/// next stats or reach, Activity batches are replayed by `activity_replay`,
/// and Activity status carries a capture bearer.
const ONE_SHOT_EVENTS: &[&str] = &[
    Attention::NAME,
    BridgePairRequest::NAME,
    AppRoute::NAME,
    IdentityError::NAME,
    PathIndexDelta::NAME,
    ActivityBatchV1::NAME,
    ActivityStatusV1::NAME,
];

/// Sent by the server to one connection, the attached audio device, and
/// never through the bus.
const TARGETED_EVENTS: &[&str] = &[AudioOpen::NAME, AudioClose::NAME];

/// What an alerts-only Ratspeak client (`ratspeak_ipc::ALERTS_ONLY`, Android's `:alerts`)
/// acts on: whether a window of Ratspeak's shows, what needs the user, ringing, and the
/// identity session ending. Nothing else wakes it.
pub fn alerts_need(event: &str) -> bool {
    [
        MESSENGER_VISIBLE_EVENT,
        ratspeak_api::events::Attention::NAME,
        ratspeak_api::events::VoiceCallUpdate::NAME,
        ratspeak_api::events::IdentitySwitching::NAME,
        ratspeak_api::events::HardwareLocked::NAME,
    ]
    .contains(&event)
}

/// What a client of a locked app still hears: what draws the lock and the
/// network around it, calls, and what alerts act on.
const WHILE_LOCKED: &[&str] = &[
    AppLockChanged::NAME,
    AppRoute::NAME,
    AudioOpen::NAME,
    AudioClose::NAME,
    CLIENTS_EVENT,
    MESSENGER_VISIBLE_EVENT,
    HardwareLocked::NAME,
    IdentitySwitching::NAME,
    NotificationPreviewUpdated::NAME,
    AppSettingsUpdated::NAME,
    NetworkReach::NAME,
    VoiceCallUpdate::NAME,
    VoiceIncomingCall::NAME,
];

/// `event` as a client may hear it now: whole, `None` while the app is
/// locked, or an attention that names nobody and quotes nothing.
pub fn while_locked<'a>(
    state: &AppState,
    event: &'a EventEnvelope,
) -> Option<Cow<'a, EventEnvelope>> {
    if !state.app_lock_due() || WHILE_LOCKED.contains(&event.name.as_str()) {
        return Some(Cow::Borrowed(event));
    }
    if event.name != Attention::NAME {
        return None;
    }
    let mut event = event.clone();
    if event.payload["kind"] != "call"
        && let Some(payload) = event.payload.as_object_mut()
    {
        for field in ["name", "nickname", "text"] {
            if let Some(value) = payload.get_mut(field) {
                *value = "".into();
            }
        }
        payload.remove("conversation");
    }
    Some(Cow::Owned(event))
}

/// Whether `client` receives `event` at all.
pub fn delivers(client: ClientKind, event: &str) -> bool {
    if TARGETED_EVENTS.contains(&event) {
        return false;
    }
    match client {
        // The full statistics and configuration are Ratspeak Core's; the
        // messenger reads `network_status` and `network_reach`.
        ClientKind::Messenger => {
            !event.starts_with("activity_")
                && ![
                    CLIENTS_EVENT,
                    StatsUpdate::NAME,
                    HubInterfacesUpdate::NAME,
                    ClientAlertsChanged::NAME,
                    HandoverProgress::NAME,
                    BridgeChanged::NAME,
                    BridgePairRequest::NAME,
                ]
                .contains(&event)
        }
        ClientKind::NetworkApp | ClientKind::Cli => true,
        ClientKind::Browser | ClientKind::ThirdParty => false,
    }
}

/// Whether `client` receives this live event now: [`delivers_event`], and a
/// path delta only while a client of its kind is visible (the CLI always).
pub fn delivers_live(client: ClientKind, event: &EventEnvelope, kind_visible: bool) -> bool {
    delivers_event(client, event)
        && (event.name != PathIndexDelta::NAME || kind_visible || client == ClientKind::Cli)
}

/// Whether `client` receives this event: [`delivers`], and an app route only
/// by the app it names (the CLI sees every one).
pub fn delivers_event(client: ClientKind, event: &EventEnvelope) -> bool {
    if !delivers(client, &event.name) {
        return false;
    }
    if event.name != AppRoute::NAME {
        return true;
    }
    match client {
        ClientKind::Cli => true,
        kind => app_kind(event.payload["app"].as_str().unwrap_or_default()) == Some(kind),
    }
}

/// The client kind an app route names.
pub fn app_kind(app: &str) -> Option<ClientKind> {
    match app {
        "messenger" => Some(ClientKind::Messenger),
        "network_app" => Some(ClientKind::NetworkApp),
        _ => None,
    }
}

pub struct Subscription {
    /// Missed events since the client's cursor, or why it must resync.
    pub replay: Result<Vec<EventEnvelope>, ResyncReason>,
    pub live: broadcast::Receiver<Arc<EventEnvelope>>,
}

pub struct EventBus {
    ring: Mutex<ReplayRing>,
    live: broadcast::Sender<Arc<EventEnvelope>>,
    state: OnceLock<Weak<AppState>>,
    /// Sees every event the bus lets through, in order.
    alerts: OnceLock<Weak<ClientAlertsHub>>,
}

impl EventBus {
    pub fn new(epoch: String) -> Arc<Self> {
        Self::with_limits(epoch, &HostLimits::desktop())
    }

    /// A bus whose replay ring and live queue are sized by `limits`: big
    /// lists age out of the ring sooner, and a client that falls behind
    /// resyncs instead.
    pub fn with_limits(epoch: String, limits: &HostLimits) -> Arc<Self> {
        Arc::new(Self {
            ring: Mutex::new(
                ReplayRing::new(epoch, 0, 0, limits.event_ring_capacity)
                    .with_byte_budget(limits.event_ring_bytes),
            ),
            live: broadcast::channel(limits.event_live_capacity).0,
            state: OnceLock::new(),
            alerts: OnceLock::new(),
        })
    }

    /// Follow the runtime's identity session generation from now on.
    pub fn attach(&self, state: &Arc<AppState>) {
        let _ = self.state.set(Arc::downgrade(state));
        drop(self.lock());
    }

    /// The ring, purged first if the identity session or the runtime run moved
    /// on, so nothing from an old one is replayed or numbered into the new one.
    fn lock(&self) -> MutexGuard<'_, ReplayRing> {
        let mut ring = self.ring.lock().unwrap_or_else(|error| error.into_inner());
        let (igen, rgen) = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .map_or((0, 0), |state| {
                let session = state.current_session();
                (session.igen, session.rgen)
            });
        if (ring.igen(), ring.rgen()) != (igen, rgen) {
            ring.switch_identity(igen, rgen);
        }
        ring
    }

    /// Let `alerts` follow every event from now on.
    pub(crate) fn observe_alerts(&self, alerts: &Arc<ClientAlertsHub>) {
        let _ = self.alerts.set(Arc::downgrade(alerts));
    }

    pub fn cursor(&self) -> Cursor {
        self.lock().cursor()
    }

    /// Resize the replay ring now; see [`ReplayRing::set_limits`].
    pub fn set_ring_limits(&self, capacity: usize, bytes: usize) {
        self.lock().set_limits(capacity, bytes);
    }

    /// Whether `event` belongs to the identity session in use now.
    pub fn is_current(&self, event: &EventEnvelope) -> bool {
        let ring = self.lock();
        event.epoch == ring.epoch() && event.igen == ring.igen()
    }

    pub fn generations(&self) -> (String, u64, u64) {
        let ring = self.lock();
        (ring.epoch().to_owned(), ring.igen(), ring.rgen())
    }

    /// Replay and the live receiver are taken under one lock with every emit,
    /// so a subscriber neither misses nor repeats an event.
    pub fn subscribe(&self, after: Option<&Cursor>) -> Subscription {
        let ring = self.lock();
        Subscription {
            replay: after.map_or(Ok(Vec::new()), |cursor| ring.since(cursor)),
            live: self.live.subscribe(),
        }
    }
}

impl Emitter for EventBus {
    fn try_emit(&self, event: &str, payload: Value) -> Result<(), EmitError> {
        let mut ring = self.lock();
        // Work from an ended session must not reach the session after it.
        if let Some(origin) = ratspeak_common::session::current()
            && (origin.igen, origin.rgen) != (ring.igen(), ring.rgen())
        {
            return Err(EmitError::Stale);
        }
        let envelope = if ONE_SHOT_EVENTS.contains(&event) {
            EventEnvelope {
                epoch: ring.epoch().to_owned(),
                seq: 0,
                igen: ring.igen(),
                rgen: ring.rgen(),
                name: event.to_owned(),
                payload,
            }
        } else {
            let class = if SNAPSHOT_EVENTS.contains(&event) {
                EventClass::Snapshot
            } else {
                EventClass::Change
            };
            let igen = ring.igen();
            ring.push(class, igen, event, payload)
                .ok_or(EmitError::Rejected)?
        };
        let envelope = Arc::new(envelope);
        // No subscriber yet is fine; the ring still holds the event.
        let _ = self.live.send(Arc::clone(&envelope));
        // Still under the ring's lock, so alerts follow events in their order.
        if let Some(alerts) = self.alerts.get().and_then(Weak::upgrade) {
            alerts.observe(&envelope);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_alerts_only_client_hears_only_what_alerts_act_on() {
        for wanted in [
            MESSENGER_VISIBLE_EVENT,
            "attention",
            "voice_call_update",
            "identity_switching",
            "hardware_locked",
        ] {
            assert!(super::alerts_need(wanted), "{wanted}");
        }
        for noise in [
            "peers_updated",
            "auto_carrier_state",
            "network_status",
            "network_reach",
            "system_status",
            "unread_total",
            "path_index_delta",
        ] {
            assert!(!super::alerts_need(noise), "{noise}");
        }
    }

    use serde_json::json;

    use super::*;

    #[test]
    fn subscribers_replay_from_their_cursor_and_one_shots_never_replay() {
        let bus = EventBus::new("boot".into());
        let start = bus.cursor();
        bus.try_emit("lxmf_message", json!({"id": 1})).unwrap();
        bus.try_emit(Attention::NAME, json!({"kind": "call"}))
            .unwrap();
        bus.try_emit("stats_update", json!({"n": 1})).unwrap();
        bus.try_emit("stats_update", json!({"n": 2})).unwrap();

        let subscription = bus.subscribe(Some(&start));
        let replay = subscription.replay.unwrap();
        let names: Vec<_> = replay.iter().map(|event| event.name.as_str()).collect();
        assert_eq!(names, ["lxmf_message", "stats_update"]);
        assert_eq!(replay[1].payload, json!({"n": 2}));
    }

    #[test]
    fn a_live_subscriber_sees_every_later_event_once() {
        let bus = EventBus::new("boot".into());
        let mut subscription = bus.subscribe(None);
        bus.try_emit("contacts_update", json!({})).unwrap();
        bus.try_emit(Attention::NAME, json!({})).unwrap();
        let first = subscription.live.try_recv().unwrap();
        let second = subscription.live.try_recv().unwrap();
        assert_eq!((first.name.as_str(), first.seq), ("contacts_update", 1));
        assert_eq!((second.name.as_str(), second.seq), (Attention::NAME, 0));
        assert!(subscription.live.try_recv().is_err());
    }

    #[test]
    fn the_messenger_hears_status_and_reach_but_not_the_full_statistics() {
        for withheld in [StatsUpdate::NAME, HubInterfacesUpdate::NAME, CLIENTS_EVENT] {
            assert!(!delivers(ClientKind::Messenger, withheld), "{withheld}");
            assert!(delivers(ClientKind::NetworkApp, withheld), "{withheld}");
        }
        for heard in [
            NetworkStatus::NAME,
            NetworkReach::NAME,
            CallLogChanged::NAME,
        ] {
            assert!(delivers(ClientKind::Messenger, heard), "{heard}");
        }
    }

    #[test]
    fn audio_streams_reach_no_one_through_the_bus() {
        for kind in [
            ClientKind::Messenger,
            ClientKind::NetworkApp,
            ClientKind::Cli,
        ] {
            assert!(!delivers(kind, AudioOpen::NAME), "{kind:?}");
            assert!(!delivers(kind, AudioClose::NAME), "{kind:?}");
        }
    }

    #[test]
    fn app_routes_reach_only_the_app_they_name_and_never_replay() {
        let bus = EventBus::new("boot".into());
        let start = bus.cursor();
        let mut live = bus.subscribe(None).live;
        bus.try_emit(
            AppRoute::NAME,
            json!({"app": "messenger", "route": "conversation"}),
        )
        .unwrap();
        let route = live.try_recv().unwrap();
        assert_eq!(route.seq, 0);
        assert!(bus.subscribe(Some(&start)).replay.unwrap().is_empty());
        assert!(delivers_event(ClientKind::Messenger, &route));
        assert!(delivers_event(ClientKind::Cli, &route));
        assert!(!delivers_event(ClientKind::NetworkApp, &route));
        assert!(!delivers_event(ClientKind::Browser, &route));
        let mut other = (*route).clone();
        other.payload = json!({"app": "network_app", "route": "identity"});
        assert!(delivers_event(ClientKind::NetworkApp, &other));
        assert!(!delivers_event(ClientKind::Messenger, &other));
    }

    #[test]
    fn a_path_delta_reaches_a_kind_only_while_one_of_it_is_visible_and_never_replays() {
        let bus = EventBus::new("boot".into());
        let start = bus.cursor();
        let mut live = bus.subscribe(None).live;
        bus.try_emit(
            PathIndexDelta::NAME,
            json!({"base": 1, "revision": 2, "upsert": {}, "remove": []}),
        )
        .unwrap();
        let delta = live.try_recv().unwrap();
        assert_eq!(delta.seq, 0);
        assert!(bus.subscribe(Some(&start)).replay.unwrap().is_empty());
        for kind in [ClientKind::Messenger, ClientKind::NetworkApp] {
            assert!(delivers_live(kind, &delta, true));
            assert!(!delivers_live(kind, &delta, false));
        }
        assert!(delivers_live(ClientKind::Cli, &delta, false));
        assert!(!delivers_live(ClientKind::Browser, &delta, true));
        let mut stats = (*delta).clone();
        stats.name = StatsUpdate::NAME.into();
        assert!(delivers_live(ClientKind::NetworkApp, &stats, false));
    }

    #[test]
    fn what_apps_registered_for_alerts_is_the_network_apps() {
        assert!(!delivers(ClientKind::Messenger, ClientAlertsChanged::NAME));
        assert!(delivers(ClientKind::NetworkApp, ClientAlertsChanged::NAME));
        assert!(delivers(ClientKind::Cli, ClientAlertsChanged::NAME));
    }

    #[test]
    fn activity_stays_with_the_network_app() {
        assert!(!delivers(ClientKind::Messenger, "activity_status_v1"));
        assert!(delivers(ClientKind::NetworkApp, "activity_status_v1"));
        assert!(delivers(ClientKind::Messenger, "lxmf_message"));
        assert!(!delivers(ClientKind::Browser, "lxmf_message"));
    }
}
