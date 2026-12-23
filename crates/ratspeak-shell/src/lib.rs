//! The app side of the split. Links a Tauri app to the Ratspeak Core host,
//! forwards WebView commands to it by name, relays its events into the
//! WebView under their own names and to the app's observers, and posts the
//! alerts an app composes.

pub mod agreement;
#[cfg(any(target_os = "android", test))]
mod android_failure;
#[cfg(target_os = "android")]
pub mod android_host;
#[cfg(any(target_os = "linux", all(unix, test)))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod appimage;
pub mod autostart;
pub mod badge;
pub mod biometry;
pub mod commands;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod core_host;
pub mod download;
mod error;
pub mod installed;
#[cfg(target_os = "ios")]
mod ios_backup;
pub mod ios_group;
#[cfg(target_os = "ios")]
pub mod ios_host;
#[cfg(target_os = "ios")]
mod ios_passcodes;
pub mod lifecycle;
pub mod native_theme;
pub mod notifier;
pub mod old_app;
pub mod preferences;
pub mod recovery;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod tray;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod window_fit;
pub mod window_prefs;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub use error::ShellError;
pub use ratspeak_common::alloc::ZeroizingAllocator;
/// Each app embeds its own display version; Ratspeak Core's is `version::display_version`.
pub use ratspeak_common::version;
pub use ratspeak_ipc_client::{
    CallReply, ClientKind, DATA_IDENTIFIER, EventEnvelope, HostLink, HostState, default_data_root,
};
use ratspeak_ipc_client::{Endpoint, LinkEvent};
use tauri::{AppHandle, Emitter, Manager};

/// The name this app shows, when it differs from the bundle's product name (Linux keeps
/// Ratspeak Core's package under its earlier name). Managed by the app before `install`.
pub struct AppName(pub &'static str);

/// This app's shown name: its [`AppName`], else the product name.
pub fn app_name(app: &AppHandle) -> String {
    app.try_state::<AppName>()
        .map_or_else(|| app.package_info().name.clone(), |name| name.0.to_owned())
}

/// Emitted with a [`HostState`] whenever the link changes state.
pub const HOST_STATE_EVENT: &str = "host_state";
/// Emitted with `{ "shown": bool }` when this app's window shows or hides, so
/// the page pauses its animations and periodic refreshes while hidden.
pub const WINDOW_SHOWN_EVENT: &str = "window_shown";
/// Emitted when replay was impossible and the UI must reload from the host.
pub const HOST_RESYNC_EVENT: &str = "host_resync";

pub struct Shell {
    pub link: HostLink,
    pub kind: ClientKind,
    /// This app's display version.
    pub version: &'static str,
    app: AppHandle,
    data_root: PathBuf,
    #[cfg(target_os = "ios")]
    watch: IosWatch,
    blocked: Mutex<Option<Blocked>>,
    /// What the app adds to its host state for its page ([`Shell::set_state_extra`]).
    extra: std::sync::Mutex<serde_json::Map<String, serde_json::Value>>,
    observers: std::sync::Mutex<Vec<Observer>>,
    visibility: std::sync::Mutex<Vec<VisibilityObserver>>,
    streams: Mutex<Option<StreamHandler>>,
}

/// Why no host can serve the profile, reported with an unattached state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// Another process holds the profile's owner lock but answers no app:
    /// an older Ratspeak that runs the network itself.
    ProfileInUse,
    /// The host refused a database from a newer version (`ratspeakd` exit 4).
    NewerDatabase,
    /// The profile is encrypted and this device has no key for it, as after a
    /// restored backup; a recovery phrase opens it.
    KeyLost,
    /// The profile's passcode was not typed since the device started.
    PasscodeNeeded,
    /// The device's keystore did not answer; trying again may work.
    KeystoreUnavailable,
    /// Android and iOS: the user stopped the network service (iOS: its
    /// tunnel); it stays stopped. Desktop: Ratspeak Core was turned off
    /// (`.ratspeak-host.off`) and no host answers.
    Stopped,
    /// iOS: the system has no VPN configuration for the tunnel yet (its
    /// prompt was declined, or the VPN was removed in Settings).
    NotAdded,
    /// iOS: another VPN took the one slot iOS gives; turning Ratspeak Core
    /// on turns it off.
    Superseded,
    /// Android and iOS: the service could not open the profile's storage.
    Storage,
    /// Android: moving the profile from Ratspeak failed; Ratspeak keeps it.
    Handover,
    /// Android: Ratspeak's profile is moving here, which can take minutes.
    Moving,
    /// Android: the package is missing the host's native library.
    Incomplete,
    /// Android: Ratspeak from before Ratspeak Core holds the profile.
    UpdateMessenger,
    /// Another app, or Core's own window before its agreement: Ratspeak Core
    /// was never set up (iOS: never turned on; Android: its agreement is not
    /// accepted, so its service holds).
    NotSetUp,
    /// iOS, another app: the tunnel is starting its host.
    Starting,
    /// iOS, another app: the tunnel's host could not start for another reason.
    Failed,
    /// iOS, another app: Ratspeak Core is not installed, and the group
    /// still holds its profile.
    Removed,
    /// iOS, another app: Ratspeak Core is not installed.
    NotInstalled,
    /// Desktop: the host is adopting a Ratspeak 1.x profile, or encrypting
    /// one that was plain, once.
    Adopting,
    /// Desktop: the one-time update did not finish (no space, or a failed
    /// check); the 1.x data is as it was.
    AdoptFailed,
    /// Desktop: a host without the person's agreement found Ratspeak 1.x
    /// data and left it alone; Ratspeak Core adopts it.
    LegacyProfile,
    /// iOS, another app: the group holds Ratspeak Core's profile but this
    /// iPhone's tunnel never ran: it was set up from a backup.
    Restored,
}

impl Blocked {
    fn name(self) -> &'static str {
        match self {
            Self::ProfileInUse => "profile_in_use",
            Self::NewerDatabase => "newer_database",
            Self::KeyLost => "key_lost",
            Self::PasscodeNeeded => "passcode_needed",
            Self::KeystoreUnavailable => "keystore_unavailable",
            Self::Stopped => "stopped",
            Self::NotAdded => "not_added",
            Self::Superseded => "superseded",
            Self::Storage => "storage",
            Self::Handover => "handover",
            Self::Moving => "moving",
            Self::Incomplete => "incomplete",
            Self::UpdateMessenger => "update_messenger",
            Self::NotSetUp => "not_set_up",
            Self::Starting => "starting",
            Self::Failed => "failed",
            Self::Removed => "removed",
            Self::NotInstalled => "not_installed",
            Self::Adopting => "adopting",
            Self::AdoptFailed => "adopt_failed",
            Self::LegacyProfile => "legacy_profile",
            Self::Restored => "restored",
        }
    }
}

/// iOS: what says why no host serves an app.
#[cfg(any(target_os = "ios", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IosWatch {
    /// Ratspeak Core: its tunnel, through `RatspeakTunnelControl`.
    Tunnel,
    /// Another app at the group's socket: what the tunnel publishes there.
    Group,
    /// A host reached through a hand-off says why itself.
    Nothing,
}

#[cfg(any(target_os = "ios", test))]
fn ios_watch(kind: ClientKind, endpoint: &Endpoint) -> IosWatch {
    match endpoint {
        _ if kind == ClientKind::NetworkApp => IosWatch::Tunnel,
        Endpoint::Socket(_) => IosWatch::Group,
        _ => IosWatch::Nothing,
    }
}

/// iOS: only Ratspeak Core presents the run's token; the messenger needs none.
#[cfg(any(target_os = "ios", test))]
fn presents_token(kind: ClientKind) -> bool {
    kind == ClientKind::NetworkApp
}

/// The token the tunnel handed over, when it is one: 64 hex digits.
#[cfg(any(target_os = "ios", test))]
fn host_token(reply: Option<String>) -> Option<ratspeak_ipc_client::api::Secret> {
    let token = ratspeak_ipc_client::api::Secret::new(reply?);
    let well_formed = token.expose().len() == 64
        && token
            .expose()
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    well_formed.then_some(token)
}

/// Why no host serves now, as `watch` sees it; `None` when it cannot tell.
#[cfg(target_os = "ios")]
async fn ios_blocked(
    app: &AppHandle,
    watch: IosWatch,
    refused_for: Option<Duration>,
) -> Option<Option<Blocked>> {
    match watch {
        IosWatch::Tunnel => {
            let blocked = ios_host::blocked();
            // Ratspeak's gate reads the group, where no tunnel says this itself.
            if blocked == Some(Blocked::NotAdded) {
                ios_host::publish_not_added();
            }
            Some(blocked)
        }
        IosWatch::Group => {
            let installed = ios_group::network_app_installed(app).await?;
            let paths = ios_group::paths();
            let published = paths
                .as_ref()
                .map_or(
                    ios_group::Published::Missing,
                    ios_group::GroupPaths::published,
                )
                .unanswered(refused_for);
            let profile = paths
                .as_ref()
                .is_some_and(ios_group::GroupPaths::has_profile);
            Some(ios_group::client_blocked(installed, &published, profile))
        }
        IosWatch::Nothing => None,
    }
}

/// How often an unattached app looks at the profile's owner lock.
const LOCK_CHECK: Duration = Duration::from_secs(2);

impl Shell {
    /// The profile this app's host serves.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// The link's state as the page reads it, with what blocks a host.
    pub fn state_json(&self) -> serde_json::Value {
        let state = self.link.state();
        let mut value = serde_json::to_value(&state).unwrap_or_default();
        value["window_shown"] = self.link.is_visible().into();
        if !state.is_attached()
            && let Some(blocked) = *self
                .blocked
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        {
            value["blocked"] = blocked.name().into();
            // The host's own failure record, beside the profile it could not open.
            #[cfg(target_os = "ios")]
            if matches!(
                blocked,
                Blocked::AdoptFailed | Blocked::LegacyProfile | Blocked::NewerDatabase
            ) && let Some(failure) = ratspeak_ipc_client::owner::read_failure(&self.data_root)
            {
                value["failure"] = serde_json::json!({
                    "reason": failure.reason,
                    "short_by": failure.short_by,
                    "detail": failure.detail,
                });
            }
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            match blocked {
                Blocked::Adopting => {
                    if let Some(owner) = ratspeak_ipc_client::owner::read_owner(&self.data_root) {
                        value["adopting"] = serde_json::json!({
                            "stage": owner.stage,
                            "bytes": owner.bytes,
                        });
                    }
                }
                Blocked::ProfileInUse => {
                    value["can_quit_old"] = old_app::CAN_QUIT.into();
                }
                Blocked::AdoptFailed | Blocked::LegacyProfile | Blocked::NewerDatabase => {
                    if let Some(failure) = ratspeak_ipc_client::owner::read_failure(&self.data_root)
                    {
                        value["failure"] = serde_json::json!({
                            "reason": failure.reason,
                            "short_by": failure.short_by,
                            "detail": failure.detail,
                        });
                    }
                }
                _ => {}
            }
            // The hand-over's space check and the one-time update say what they need.
            #[cfg(target_os = "android")]
            if blocked == Blocked::AdoptFailed
                && let Some((reason, short_by)) = android_host::failure()
            {
                value["failure"] = serde_json::json!({ "reason": reason, "short_by": short_by });
            }
            // Ratspeak Core's own window reads what its service recorded, for Copy details.
            #[cfg(target_os = "android")]
            if matches!(blocked, Blocked::Storage | Blocked::Handover)
                && let Some(failure) = ratspeak_ipc_client::owner::read_failure(&self.data_root)
            {
                value["failure"] = serde_json::json!({
                    "reason": failure.reason,
                    "detail": failure.detail,
                });
            }
        }
        if let Some(object) = value.as_object_mut() {
            let extra = self.extra.lock().unwrap_or_else(|error| error.into_inner());
            for (key, field) in extra.iter() {
                object.insert(key.clone(), field.clone());
            }
        }
        value
    }

    /// Add `key` to the host state the page reads, or take it away; the page
    /// hears of a change.
    pub fn set_state_extra(&self, key: &str, field: Option<serde_json::Value>) {
        let mut extra = self.extra.lock().unwrap_or_else(|error| error.into_inner());
        let changed = match field {
            Some(field) => extra.insert(key.to_owned(), field.clone()) != Some(field),
            None => extra.remove(key).is_some(),
        };
        drop(extra);
        if changed {
            let _ = self.app.emit(HOST_STATE_EVENT, self.state_json());
        }
    }

    pub fn app_handle(&self) -> AppHandle {
        self.app.clone()
    }

    /// What blocks a host now, if anything.
    pub fn blocked(&self) -> Option<Blocked> {
        *self
            .blocked
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Records what blocks a host (or clears it), and tells the page.
    pub fn set_blocked(&self, blocked: Option<Blocked>) {
        let mut current = self
            .blocked
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *current == blocked {
            return;
        }
        *current = blocked;
        drop(current);
        let _ = self.app.emit(HOST_STATE_EVENT, self.state_json());
    }
}

/// What the profile's lock and records say while no host answers.
#[cfg(any(not(target_os = "ios"), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Android reads no owner record: its service says why it does not serve.
#[cfg_attr(target_os = "android", allow(dead_code))]
enum Seen {
    /// Nobody holds the lock; the last host's failure, if it left one.
    Free(Option<Blocked>),
    /// A Ratspeak 2 host holds it and is still starting.
    HostStarting,
    Adopting,
    /// A process with no live owner record: Ratspeak 1.x.
    OldApp,
}

/// What an owner-lock check changes, if anything. An old app needs two checks
/// in a row, so a host between its lock and its record is not mistaken for one.
#[cfg(any(not(target_os = "ios"), test))]
fn lock_verdict(current: Option<Blocked>, seen: Seen, old_before: bool) -> Option<Option<Blocked>> {
    const FROM_THE_PROFILE: [Blocked; 8] = [
        Blocked::ProfileInUse,
        Blocked::Adopting,
        Blocked::AdoptFailed,
        Blocked::LegacyProfile,
        Blocked::NewerDatabase,
        Blocked::KeyLost,
        Blocked::PasscodeNeeded,
        Blocked::KeystoreUnavailable,
    ];
    // A computer's off marker is the profile's too; a phone's Stop is its service's.
    let from_the_profile = |blocked: Blocked| {
        FROM_THE_PROFILE.contains(&blocked)
            || (cfg!(not(any(target_os = "android", target_os = "ios")))
                && blocked == Blocked::Stopped)
    };
    let next = match seen {
        Seen::Adopting => Some(Blocked::Adopting),
        Seen::OldApp if old_before => Some(Blocked::ProfileInUse),
        Seen::OldApp => return None,
        Seen::HostStarting => None,
        Seen::Free(failure) => failure,
    };
    if next == current {
        return None;
    }
    match current {
        Some(other) if !from_the_profile(other) => None,
        _ => Some(next),
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn seen(data_root: &Path) -> Seen {
    use ratspeak_ipc_client::owner::{self, Holder, Phase};
    match owner::holder(data_root) {
        Ok(Holder::Nobody) | Err(_) => Seen::Free(
            owner::read_failure(data_root)
                .and_then(|failure| match failure.reason.as_str() {
                    "newer_schema" => Some(Blocked::NewerDatabase),
                    "legacy_profile" => Some(Blocked::LegacyProfile),
                    "key_lost" => Some(Blocked::KeyLost),
                    "passcode_needed" => Some(Blocked::PasscodeNeeded),
                    "keystore_unavailable" => Some(Blocked::KeystoreUnavailable),
                    "no_space" | "adoption_failed" => Some(Blocked::AdoptFailed),
                    _ => None,
                })
                .or_else(|| owner::turned_off(data_root).then_some(Blocked::Stopped)),
        ),
        Ok(Holder::Host(record))
            if record.phase == Phase::Adopting || record.stage.as_deref() == Some("encrypt") =>
        {
            Seen::Adopting
        }
        Ok(Holder::Host(_)) => Seen::HostStarting,
        Ok(Holder::OldApp) => Seen::OldApp,
    }
}

/// While no host answers, a held owner lock means another copy owns the
/// profile. Two checks in a row, so a host that is still binding its endpoint
/// is not mistaken for one.
fn watch_owner_lock(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        #[cfg(not(target_os = "ios"))]
        let mut held_before = false;
        loop {
            // Attached, there is nothing to watch until the link changes. Subscribed
            // before reading, so a change in between still wakes it.
            if let Some(shell) = app.try_state::<Shell>() {
                let mut states = shell.link.subscribe_state();
                if states.borrow_and_update().is_attached() {
                    let _ = states.changed().await;
                } else {
                    tokio::time::sleep(LOCK_CHECK).await;
                }
            } else {
                tokio::time::sleep(LOCK_CHECK).await;
            }
            let Some(shell) = app.try_state::<Shell>() else {
                continue;
            };
            let attached = shell.link.state().is_attached();
            // On iOS the tunnel says why it does not serve, and the app never
            // locks a file in the shared container: iOS ends a suspended app
            // that holds one.
            #[cfg(target_os = "ios")]
            if !attached
                && let Some(blocked) =
                    ios_blocked(&app, shell.watch, shell.link.refused_for()).await
                && !shell.link.state().is_attached()
            {
                // A tunnel on its way up (Turn on, opening Core, the Settings switch) is reached as
                // soon as it serves, not after the backoff the link built while it was down.
                if blocked.is_none() && shell.blocked().is_some() {
                    shell.link.reconnect_now();
                }
                shell.set_blocked(blocked);
                if shell.watch == IosWatch::Tunnel
                    && blocked == Some(Blocked::KeyLost)
                    && shell.link.is_visible()
                    && recovery::key_arrived(&shell.data_root).await
                {
                    ios_host::restart();
                }
            }
            #[cfg(not(target_os = "ios"))]
            check_owner_lock(&shell, attached, &mut held_before);
        }
    });
}

#[cfg(not(target_os = "ios"))]
fn check_owner_lock(shell: &Shell, attached: bool, held_before: &mut bool) {
    let current = *shell
        .blocked
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // On Android the service says why it does not serve, or the app does.
    #[cfg(target_os = "android")]
    {
        if android_host::app_watches() {
            return;
        }
        let held = !attached
            && shell
                .link
                .endpoint()
                .host_running(&shell.data_root)
                .unwrap_or(false);
        if !attached {
            let reported = android_host::blocked();
            if reported.is_some()
                || matches!(
                    current,
                    Some(
                        Blocked::Stopped
                            | Blocked::Storage
                            | Blocked::Handover
                            | Blocked::Moving
                            | Blocked::Incomplete
                            | Blocked::UpdateMessenger
                    )
                )
            {
                shell.set_blocked(reported);
                *held_before = held;
                return;
            }
        }
        let seen = if held { Seen::OldApp } else { Seen::Free(None) };
        if let Some(next) = lock_verdict(current, seen, *held_before) {
            shell.set_blocked(next);
        }
        *held_before = held;
    }
    #[cfg(not(target_os = "android"))]
    {
        // A handed-over connection's host keeps its lock in another app's data.
        #[cfg(unix)]
        let handoff = matches!(shell.link.endpoint(), Endpoint::Handoff);
        #[cfg(not(unix))]
        let handoff = false;
        if attached || handoff {
            *held_before = false;
            return;
        }
        let seen = seen(&shell.data_root);
        if let Some(next) = lock_verdict(current, seen, *held_before) {
            shell.set_blocked(next);
        }
        *held_before = seen == Seen::OldApp;
    }
}

type Observer = Box<dyn Fn(&AppHandle, &EventEnvelope) + Send + Sync>;
type StreamHandler = Box<dyn Fn(&AppHandle, u32, Vec<u8>) + Send + Sync>;
type VisibilityObserver = Box<dyn Fn(&AppHandle, bool) + Send + Sync>;

/// The profile this app attaches to: the platform default, on Android the
/// package's data directory, where the host service runs, and on iOS the App
/// Group's, where the tunnel runs it (Ratspeak Core's tunnel control names
/// it; any other app finds it from its own Info.plist).
pub fn data_root(app: &AppHandle) -> PathBuf {
    #[cfg(target_os = "android")]
    let root = app.path().app_data_dir().map_err(std::io::Error::other);
    #[cfg(target_os = "ios")]
    let root = {
        let _ = app;
        ios_host::data_root()
            .or_else(|| ios_group::paths().map(|paths| paths.data_root()))
            .ok_or_else(|| std::io::Error::other("no App Group container"))
    };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let root = {
        let _ = app;
        default_data_root()
    };
    root.unwrap_or_else(|error| {
        tracing::error!(
            reason = "no_profile_directory",
            kind = ?error.kind(),
            "no profile directory; the host cannot be reached"
        );
        PathBuf::new()
    })
}

/// Link this app, at its own display `version`, to the host serving
/// `data_root`. Call from `setup`; the link keeps retrying until a host appears.
pub fn install(app: &AppHandle, kind: ClientKind, data_root: &Path, version: &'static str) {
    #[cfg(target_os = "android")]
    let endpoint: Endpoint = android_host::endpoint(data_root);
    #[cfg(target_os = "ios")]
    let endpoint: Endpoint = match kind {
        ClientKind::NetworkApp => ios_host::endpoint(data_root),
        _ => ios_group::paths().map_or_else(
            || Endpoint::for_data_root(data_root),
            |paths| paths.endpoint(),
        ),
    };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let endpoint = Endpoint::for_data_root(data_root);
    install_at(app, kind, endpoint, data_root, version);
}

/// [`install`] at a chosen `endpoint`: on iOS, a client of the tunnel's host
/// at the group's socket, or of a host of its own over a hand-off.
pub fn install_at(
    app: &AppHandle,
    kind: ClientKind,
    endpoint: Endpoint,
    data_root: &Path,
    version: &'static str,
) {
    #[cfg(target_os = "ios")]
    let watch = ios_watch(kind, &endpoint);
    #[cfg(target_os = "ios")]
    let token = presents_token(kind).then(ios_host::token_provider);
    #[cfg(not(target_os = "ios"))]
    let token: Option<ratspeak_ipc_client::TokenProvider> = None;
    let (link, mut events) = tauri::async_runtime::block_on(async move {
        #[cfg(target_os = "ios")]
        let capabilities = vec![ratspeak_ipc_client::STRETCHES.to_owned()];
        #[cfg(not(target_os = "ios"))]
        let capabilities = Vec::new();
        HostLink::start_with(endpoint, kind, version, token, capabilities)
    });
    // iOS suspends a background process within seconds, before any grace ends.
    #[cfg(target_os = "ios")]
    link.set_pause_grace(std::time::Duration::ZERO);
    app.manage(Shell {
        link,
        kind,
        version,
        app: app.clone(),
        data_root: data_root.to_path_buf(),
        #[cfg(target_os = "ios")]
        watch,
        blocked: Mutex::new(None),
        extra: std::sync::Mutex::new(serde_json::Map::new()),
        observers: std::sync::Mutex::new(Vec::new()),
        visibility: std::sync::Mutex::new(Vec::new()),
        streams: Mutex::new(None),
    });
    #[cfg(target_os = "android")]
    android_window::installed(app);
    #[cfg(target_os = "ios")]
    {
        ratspeak_ipc_client::ignore_broken_pipes();
        lifecycle::observe(app);
    }
    watch_owner_lock(app.clone());

    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                LinkEvent::State(state) => {
                    tracing::info!(state = state.name(), "host link");
                    let shell = handle.state::<Shell>();
                    if state.is_attached() {
                        shell.set_blocked(None);
                    }
                    let _ = handle.emit(HOST_STATE_EVENT, shell.state_json());
                }
                LinkEvent::Resync => {
                    let _ = handle.emit(HOST_RESYNC_EVENT, ());
                }
                LinkEvent::Event(event) => {
                    if let Some(shell) = handle.try_state::<Shell>() {
                        let observers = shell
                            .observers
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        for observer in observers.iter() {
                            observer(&handle, &event);
                        }
                    }
                    let _ = handle.emit(&event.name, event.payload);
                }
                LinkEvent::Stream { stream, data } => {
                    if let Some(shell) = handle.try_state::<Shell>()
                        && let Some(handler) = shell
                            .streams
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_ref()
                    {
                        handler(&handle, stream, data);
                    }
                }
            }
        }
    });
}

/// Hand this app the frames of streams the host opens on its connection, such
/// as an attached audio device's (`audio_open`); the latest handler wins. Runs
/// on the link's event task, so keep it short.
pub fn on_stream(
    app: &AppHandle,
    handler: impl Fn(&AppHandle, u32, Vec<u8>) + Send + Sync + 'static,
) {
    if let Some(shell) = app.try_state::<Shell>() {
        *shell
            .streams
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(handler));
    }
}

/// Send one frame of a stream the host opened; best effort, false while not
/// connected or to a host without streams.
pub fn send_stream(app: &AppHandle, stream: u32, data: Vec<u8>) -> bool {
    app.try_state::<Shell>()
        .is_some_and(|shell| shell.link.send_stream(stream, data))
}

/// Call `observer` with every event the host sends, before the page gets it,
/// e.g. so the messenger can alert while its window is closed.
pub fn observe(
    app: &AppHandle,
    observer: impl Fn(&AppHandle, &EventEnvelope) + Send + Sync + 'static,
) {
    if let Some(shell) = app.try_state::<Shell>() {
        shell
            .observers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Box::new(observer));
    }
}

/// Tell the host whether this app's window is on screen. On iOS the shell
/// reports it itself, from the app's lifecycle (`lifecycle`).
pub fn set_visible(app: &AppHandle, visible: bool) {
    if let Some(shell) = app.try_state::<Shell>() {
        apply_visibility(&shell, visible);
        let _ = app.emit(WINDOW_SHOWN_EVENT, serde_json::json!({ "shown": visible }));
        let observers = shell
            .visibility
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for observer in observers.iter() {
            observer(app, visible);
        }
    }
}

/// Call `observer` whenever this app reports its window seen or hidden, e.g.
/// so a host of the app's own runs only while it is seen.
pub fn on_visibility(app: &AppHandle, observer: impl Fn(&AppHandle, bool) + Send + Sync + 'static) {
    if let Some(shell) = app.try_state::<Shell>() {
        shell
            .visibility
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Box::new(observer));
    }
}

/// Android: a window is on screen from its activity's start to its stop, so a
/// permission dialog over it (a pause) neither hides it nor pauses its link.
/// Tauri reports only resume and pause, so the activity reports these itself
/// through `RatspeakUiBridge`, possibly before the shell is installed.
#[cfg(target_os = "android")]
mod android_window {
    use std::sync::{Mutex, OnceLock};

    use tauri::AppHandle;

    static APP: OnceLock<AppHandle> = OnceLock::new();
    static EARLY: Mutex<Option<bool>> = Mutex::new(None);

    pub(super) fn installed(app: &AppHandle) {
        let mut early = EARLY.lock().unwrap_or_else(|error| error.into_inner());
        let _ = APP.set(app.clone());
        if let Some(visible) = early.take() {
            super::set_visible(app, visible);
        }
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_ratspeak_android_RatspeakUiBridge_nativeWindowVisible(
        _env: jni::JNIEnv,
        _class: jni::objects::JClass,
        visible: jni::sys::jboolean,
    ) {
        let visible = visible != 0;
        // The UI thread: no lock is held while the observers run.
        let app = {
            let mut early = EARLY.lock().unwrap_or_else(|error| error.into_inner());
            let app = APP.get();
            if app.is_none() {
                *early = Some(visible);
            }
            app
        };
        if let Some(app) = app {
            super::set_visible(app, visible);
        }
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_ratspeak_android_RatspeakUiBridge_nativePicking(
        _env: jni::JNIEnv,
        _class: jni::objects::JClass,
        picking: jni::sys::jboolean,
    ) {
        if let Some(app) = APP.get() {
            super::set_picking(app, picking != 0);
        }
    }
}

/// Whether the window, when it next goes, goes to a file picker or camera it
/// opened itself.
#[cfg(target_os = "android")]
fn set_picking(app: &AppHandle, picking: bool) {
    if let Some(shell) = app.try_state::<Shell>() {
        shell.link.set_picking(picking);
    }
}

fn apply_visibility(shell: &Shell, visible: bool) {
    // Android and iOS freeze a background window's process.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    lifecycle::show(&shell.link, visible);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    shell.link.set_visibility(visible);
}

#[cfg(test)]
mod tests {
    use super::{
        Blocked, ClientKind, Endpoint, IosWatch, host_token, ios_watch, lock_verdict,
        presents_token,
    };

    #[test]
    fn on_ios_only_ratspeak_core_presents_the_runs_token() {
        assert!(presents_token(ClientKind::NetworkApp));
        for kind in [
            ClientKind::Messenger,
            ClientKind::Cli,
            ClientKind::Browser,
            ClientKind::ThirdParty,
        ] {
            assert!(!presents_token(kind), "{kind:?}");
        }
    }

    #[test]
    fn only_a_token_the_host_makes_is_presented() {
        let token = "0123456789abcdef".repeat(4);
        assert_eq!(host_token(Some(token.clone())).unwrap().expose(), token);
        for wrong in [
            String::new(),
            "0123456789abcdef".repeat(4)[1..].to_owned(),
            format!("{token}0"),
            "0123456789ABCDEF".repeat(4),
            "g".repeat(64),
        ] {
            assert!(host_token(Some(wrong.clone())).is_none(), "{wrong}");
        }
        assert!(host_token(None).is_none());
    }

    #[test]
    fn on_ios_only_ratspeak_core_asks_its_tunnel_and_a_client_reads_the_group() {
        let socket = Endpoint::Socket("/group/h.sock".into());
        assert_eq!(ios_watch(ClientKind::NetworkApp, &socket), IosWatch::Tunnel);
        // Hand-offs exist on Unix only, iOS included.
        #[cfg(unix)]
        assert_eq!(
            ios_watch(ClientKind::NetworkApp, &Endpoint::Handoff),
            IosWatch::Tunnel
        );
        for kind in [
            ClientKind::Messenger,
            ClientKind::ThirdParty,
            ClientKind::Cli,
        ] {
            assert_eq!(ios_watch(kind, &socket), IosWatch::Group, "{kind:?}");
            #[cfg(unix)]
            assert_eq!(
                ios_watch(kind, &Endpoint::Handoff),
                IosWatch::Nothing,
                "an app's own host over a hand-off: {kind:?}"
            );
        }
    }

    #[test]
    fn a_clients_reasons_have_names_of_their_own() {
        let names = [
            Blocked::ProfileInUse,
            Blocked::NewerDatabase,
            Blocked::KeyLost,
            Blocked::KeystoreUnavailable,
            Blocked::Stopped,
            Blocked::NotAdded,
            Blocked::Storage,
            Blocked::Incomplete,
            Blocked::UpdateMessenger,
            Blocked::NotSetUp,
            Blocked::Starting,
            Blocked::Failed,
            Blocked::Removed,
            Blocked::NotInstalled,
            Blocked::Adopting,
            Blocked::AdoptFailed,
            Blocked::LegacyProfile,
            Blocked::Restored,
            Blocked::Superseded,
            Blocked::PasscodeNeeded,
        ]
        .map(Blocked::name);
        assert_eq!(names[2..4], ["key_lost", "keystore_unavailable"]);
        assert_eq!(names[17], "restored");
        assert_eq!(
            names[9..14],
            [
                "not_set_up",
                "starting",
                "failed",
                "removed",
                "not_installed"
            ]
        );
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
    }

    #[test]
    fn a_lock_held_by_a_silent_process_twice_in_a_row_means_the_profile_is_in_use() {
        use super::Seen;
        assert_eq!(
            lock_verdict(None, Seen::OldApp, false),
            None,
            "a host may still be writing its record"
        );
        assert_eq!(
            lock_verdict(None, Seen::OldApp, true),
            Some(Some(Blocked::ProfileInUse))
        );
        assert_eq!(
            lock_verdict(Some(Blocked::ProfileInUse), Seen::OldApp, true),
            None
        );
        assert_eq!(
            lock_verdict(Some(Blocked::ProfileInUse), Seen::Free(None), true),
            Some(None),
            "1.1 quit"
        );
        assert_eq!(lock_verdict(None, Seen::Free(None), false), None);
        assert_eq!(
            lock_verdict(Some(Blocked::ProfileInUse), Seen::HostStarting, true),
            Some(None),
            "a 2.x host took over"
        );
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn a_computer_turned_off_reads_as_stopped_until_turn_on_clears_it() {
        use super::Seen;
        let root = tempfile::tempdir().unwrap();
        assert_eq!(super::seen(root.path()), Seen::Free(None));
        ratspeak_ipc_client::owner::mark_turned_off(root.path()).unwrap();
        assert_eq!(super::seen(root.path()), Seen::Free(Some(Blocked::Stopped)));
        assert_eq!(
            lock_verdict(None, super::seen(root.path()), false),
            Some(Some(Blocked::Stopped))
        );
        ratspeak_ipc_client::owner::clear_turned_off(root.path()).unwrap();
        assert_eq!(
            lock_verdict(Some(Blocked::Stopped), super::seen(root.path()), false),
            Some(None),
            "Turn on cleared the marker"
        );
        assert_eq!(
            lock_verdict(Some(Blocked::Stopped), Seen::HostStarting, false),
            Some(None),
            "a host took the profile"
        );
    }

    #[test]
    fn adoption_and_the_last_hosts_failure_come_from_the_profile() {
        use super::Seen;
        assert_eq!(
            lock_verdict(None, Seen::Adopting, false),
            Some(Some(Blocked::Adopting)),
            "no second check: the record names the host"
        );
        assert_eq!(
            lock_verdict(
                Some(Blocked::Adopting),
                Seen::Free(Some(Blocked::AdoptFailed)),
                false
            ),
            Some(Some(Blocked::AdoptFailed))
        );
        assert_eq!(
            lock_verdict(None, Seen::Free(Some(Blocked::NewerDatabase)), false),
            Some(Some(Blocked::NewerDatabase))
        );
        assert_eq!(
            lock_verdict(Some(Blocked::AdoptFailed), Seen::HostStarting, false),
            Some(None),
            "Try again started a host"
        );
        assert_eq!(
            lock_verdict(
                Some(Blocked::Storage),
                Seen::Free(Some(Blocked::AdoptFailed)),
                false
            ),
            None,
            "a platform's own reason outranks the profile's"
        );
    }
}
