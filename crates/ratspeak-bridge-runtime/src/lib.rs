//! Your devices over Reticulum: a computer shares its device page with paired
//! phones over `ratspeak.bridge`, and the iPhone's tunnel opens those pages for
//! Safari.
//!
//! The bridge belongs to the device, not to an identity: its own Reticulum
//! identity (`storage/identities/bridge`, never shared or exported) and one
//! settings key, [`SETTINGS_KEY`], outlive identity switches and runtime
//! restarts; a factory reset clears both. `serve` is the computer's side,
//! `phone` the tunnel's; [`TunnelPort`] carries the tunnel's packets.
//!
//! The host supplies everything outside the bridge through [`BridgeHost`]:
//! its profile, Reticulum, storage and events.

mod phone;
mod serve;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use ratspeak_api::bridge::{
    BridgeDevice, BridgeDevicePairing, BridgePairRequest, BridgePairingWindow, BridgePhone,
    BridgePhoneAction, BridgeStatus,
};
use ratspeak_api::network::{NetworkStatus, WayItem};
use ratspeak_bridge::PhoneId;
use ratspeak_bridge::limits::{MAX_DEVICE_NAME, MAX_PHONE_NAME};
use ratspeak_bridge::page::{ActionLimits, MemoryLoginCodes, MemorySessions, SessionRecord};
use ratspeak_bridge::pairing::{
    PairingCode, PairingWindow, comparison_code, format_comparison_code,
};
use rns_identity::identity::Identity;
use rns_runtime::reticulum::ReticulumHandle;
use serde::{Deserialize, Serialize};

pub use phone::TunnelPort;

/// Device-scoped settings: the share switch and both paired lists.
pub const SETTINGS_KEY: &str = "bridge.v1";
/// The computer's destination: `ratspeak.bridge`, IN SINGLE.
pub const APP_NAME: &str = "ratspeak.bridge";

/// Where a profile keeps its bridge identity, sealed like its other keys.
pub fn identity_path(rns_config_dir: &Path) -> PathBuf {
    rns_config_dir
        .join("storage")
        .join("identities")
        .join("bridge")
}

/// What the bridge asks of the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeFeature {
    /// Sharing this device's page with paired phones.
    Serve,
    /// Opening paired devices' pages.
    Client,
    /// The page's Local Network switch.
    LocalNetwork,
    /// The page's Bluetooth Peer switch.
    BluetoothPeer,
}

/// Reticulum while it runs.
pub struct RunningReticulum {
    pub handle: ReticulumHandle,
    /// How long this run has been up.
    pub uptime: Duration,
}

/// What the host gives the bridge. The bridge keeps its own state in [`Bridge`]; everything
/// else (the profile, Reticulum, storage and the apps' events) is the host's.
pub trait BridgeHost: Send + Sync + 'static {
    fn bridge(&self) -> &Bridge;
    /// Whether the profile allows it, and what to tell the user when not.
    fn require(&self, feature: BridgeFeature) -> Result<(), &'static str>;
    fn allows(&self, feature: BridgeFeature) -> bool {
        self.require(feature).is_ok()
    }
    fn reticulum(&self) -> Option<RunningReticulum>;
    /// Where the profile keeps its Reticulum identities.
    fn rns_config_dir(&self) -> PathBuf;
    /// Stores [`SETTINGS_KEY`].
    fn save_settings(&self, json: String) -> HostFuture<Result<(), ()>>;
    fn bridge_changed(&self, status: &BridgeStatus);
    fn pair_requested(&self, request: &BridgePairRequest);
    /// A public server's own name, by its id.
    fn public_server_name(&self, id: &str) -> Option<&'static str>;
}

impl<T: BridgeHost + ?Sized> BridgeHost for Arc<T> {
    fn bridge(&self) -> &Bridge {
        (**self).bridge()
    }
    fn require(&self, feature: BridgeFeature) -> Result<(), &'static str> {
        (**self).require(feature)
    }
    fn reticulum(&self) -> Option<RunningReticulum> {
        (**self).reticulum()
    }
    fn rns_config_dir(&self) -> PathBuf {
        (**self).rns_config_dir()
    }
    fn save_settings(&self, json: String) -> HostFuture<Result<(), ()>> {
        (**self).save_settings(json)
    }
    fn bridge_changed(&self, status: &BridgeStatus) {
        (**self).bridge_changed(status);
    }
    fn pair_requested(&self, request: &BridgePairRequest) {
        (**self).pair_requested(request);
    }
    fn public_server_name(&self, id: &str) -> Option<&'static str> {
        (**self).public_server_name(id)
    }
}

/// What went wrong, for the host to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    /// This host may not do it, with what to tell the user.
    Unavailable(&'static str),
    Invalid(String),
    NotFound(&'static str),
    /// The network or the other device is not ready.
    Unreachable(String),
    Storage,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) | Self::NotFound(message) => f.write_str(message),
            Self::Invalid(message) | Self::Unreachable(message) => f.write_str(message),
            Self::Storage => f.write_str("The bridge settings could not be saved"),
        }
    }
}

pub type BridgeResult<T> = Result<T, BridgeError>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    share: bool,
    phones: Vec<StoredPhone>,
    devices: Vec<StoredDevice>,
    /// Page sessions, by hash only.
    sessions: Vec<SessionRecord>,
    window: Option<StoredWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredPhone {
    id: PhoneId,
    name: String,
    paired_at: u64,
    /// "Can change settings": off until the owner turns it on.
    #[serde(default)]
    can_change: bool,
    #[serde(default)]
    last_action: Option<BridgePhoneAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredDevice {
    /// The computer's `ratspeak.bridge` destination hash, hex.
    id: String,
    name: String,
    paired_at: u64,
}

impl StoredDevice {
    fn dest(&self) -> Option<[u8; 16]> {
        parse_hash(&self.id)
    }
}

/// An open pairing window, so an unattended host keeps it across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredWindow {
    secret: String,
    expires_at: u64,
    approve_automatically: bool,
}

struct Inner {
    stored: Stored,
    sessions: MemorySessions,
    codes: MemoryLoginCodes,
    window: Option<PairingWindow>,
    /// Public keys of phones that presented the window's secret.
    pending_keys: HashMap<PhoneId, [u8; 64]>,
    identity: Option<Identity>,
    serving: Option<serve::Serving>,
    phone: Option<phone::Running>,
    device_pairing: Option<phone::DevicePairing>,
    /// Page actions each phone took this minute.
    limits: ActionLimits,
}

/// A boxed future, for [`PageHost`].
pub type HostFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What the host gives the device page: Ratspeak Core's own connection list, and the commands
/// behind the page's buttons. The bridge keeps the page's rules (permission, tokens, the rate
/// limit, and never cutting the phone's own connection); the host carries an action out.
pub trait PageHost: Send + Sync {
    /// The connections as Ratspeak Core's Network tab lists them.
    fn snapshot(&self) -> HostFuture<PageSnapshot>;
    /// Carries out a checked action; `RestartNetwork` only starts it, a moment later.
    fn act(&self, action: HostAction) -> HostFuture<Result<(), HostRefusal>>;
}

/// The Network tab's model: `api_network_status`, and the servers this computer hosts, which
/// its Host card lists.
#[derive(Debug, Clone, Default)]
pub struct PageSnapshot {
    pub status: NetworkStatus,
    pub servers: Vec<WayItem>,
}

/// A page action the host carries out. Connections are named as `pause_interface` takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAction {
    Announce,
    Pause { name: String, iface_type: String },
    Resume { name: String, iface_type: String },
    Reconnect { name: String, iface_type: String },
    LocalNetwork(bool),
    BluetoothPeer(bool),
    RestartNetwork,
}

/// Why the host did not do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRefusal {
    /// Switching identity, locked, or the network is not running: try again.
    Busy,
    Failed,
}

/// The bridge's state in a host; see the [module docs](self).
pub struct Bridge {
    inner: Mutex<Inner>,
    page_host: OnceLock<Arc<dyn PageHost>>,
    /// Keys the page's interface ids, so they say nothing of a connection's name.
    page_key: [u8; 16],
    /// Serializes starting and stopping either side.
    control: tokio::sync::Mutex<()>,
    /// Keeps writes of [`SETTINGS_KEY`] in order.
    persist: tokio::sync::Mutex<()>,
    tunnel: TunnelPort,
}

impl Bridge {
    /// The bridge as [`SETTINGS_KEY`] left it, or a fresh one.
    pub fn from_stored(stored: Option<&str>) -> Self {
        let mut stored: Stored = stored
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        let now = now();
        let sessions = MemorySessions::from_records(std::mem::take(&mut stored.sessions), now);
        let window = stored.window.as_ref().and_then(|window| {
            let secret = hex::decode(&window.secret).ok()?.try_into().ok()?;
            let code = PairingCode {
                dest_hash: [0; 16],
                secret,
            };
            Some(PairingWindow::new(
                &code,
                device_name(),
                now,
                window.expires_at,
                window.approve_automatically,
            ))
        });
        Self {
            inner: Mutex::new(Inner {
                stored,
                sessions,
                codes: MemoryLoginCodes::new(),
                window,
                pending_keys: HashMap::new(),
                identity: None,
                serving: None,
                phone: None,
                device_pairing: None,
                limits: ActionLimits::new(),
            }),
            page_host: OnceLock::new(),
            page_key: rns_crypto::random::random_16(),
            control: tokio::sync::Mutex::new(()),
            persist: tokio::sync::Mutex::new(()),
            tunnel: TunnelPort::default(),
        }
    }

    /// The tunnel's packets, in and out.
    pub fn tunnel(&self) -> &TunnelPort {
        &self.tunnel
    }

    /// Installs what carries out the page's actions; the first one stays.
    pub fn set_page_host(&self, host: Arc<dyn PageHost>) {
        let _ = self.page_host.set(host);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// What Your devices and Share this device show.
    pub fn status<H: BridgeHost + ?Sized>(&self, host: &H) -> BridgeStatus {
        let now = now();
        let mut inner = self.lock();
        let device_key = inner.identity.as_ref().map(Identity::get_public_key);
        let pairing = match (&inner.window, &inner.stored.window) {
            (Some(window), _) if !window.is_expired(now) => Some(BridgePairingWindow {
                expires_in_seconds: window.expires_at().saturating_sub(now),
                approve_automatically: window.approves_automatically(),
                pending: window.pending(now).map(|(phone, name)| {
                    pair_request(
                        phone,
                        name,
                        device_key.as_ref(),
                        inner.pending_keys.get(&phone),
                        window,
                        now,
                    )
                }),
            }),
            _ => None,
        };
        inner.sessions.prune(now);
        let phones = inner
            .stored
            .phones
            .iter()
            .map(|phone| BridgePhone {
                phone_id: ratspeak_hex(&phone.id.0),
                name: phone.name.clone(),
                paired_at: phone.paired_at,
                sessions: inner
                    .sessions
                    .records()
                    .iter()
                    .filter(|record| record.phone == phone.id)
                    .count(),
                can_change: phone.can_change,
                last_action: phone.last_action.clone(),
            })
            .collect();
        let devices = inner
            .stored
            .devices
            .iter()
            .map(|device| BridgeDevice {
                device_id: device.id.clone(),
                name: device.name.clone(),
                paired_at: device.paired_at,
                state: device
                    .dest()
                    .and_then(|dest| inner.phone.as_ref().map(|run| run.links.state(&dest)))
                    .unwrap_or("ready")
                    .to_owned(),
                route: device
                    .dest()
                    .and_then(|dest| inner.phone.as_ref().and_then(|run| run.links.route(&dest))),
            })
            .collect();
        BridgeStatus {
            serve_available: host.allows(BridgeFeature::Serve),
            client_available: host.allows(BridgeFeature::Client),
            sharing: inner.stored.share,
            serving: inner.serving.is_some(),
            device_name: device_name(),
            pairing,
            phones,
            devices,
            device_pairing: inner
                .device_pairing
                .as_ref()
                .map(|pairing| BridgeDevicePairing {
                    request_id: pairing.request_id.clone(),
                    name: pairing.name.clone(),
                    comparison_code: pairing.comparison_code.clone(),
                    state: pairing.state.to_owned(),
                    error: pairing.error.clone(),
                }),
        }
    }

    fn changed<H: BridgeHost + ?Sized>(&self, host: &H) {
        host.bridge_changed(&self.status(host));
    }

    /// Writes [`SETTINGS_KEY`] as it is when the write runs, so the last
    /// write is always the newest state.
    async fn save<H: BridgeHost + ?Sized>(&self, host: &H) -> BridgeResult<()> {
        let _order = self.persist.lock().await;
        let json = {
            let inner = self.lock();
            let mut stored = inner.stored.clone();
            stored.sessions = inner.sessions.records().to_vec();
            serde_json::to_string(&stored).map_err(|_| BridgeError::Storage)?
        };
        host.save_settings(json)
            .await
            .map_err(|()| BridgeError::Storage)
    }

    /// [`save`](Self::save) from work that cannot wait for it.
    fn save_soon<H: BridgeHost>(host: &Arc<H>) {
        let host = Arc::clone(host);
        ratspeak_common::session::spawn(async move {
            if host.bridge().save(&*host).await.is_err() {
                tracing::warn!(reason = "save_failed", "bridge settings were not saved");
            }
        });
    }

    /// This device's bridge identity, created on first use.
    fn identity<H: BridgeHost + ?Sized>(&self, host: &H) -> BridgeResult<Identity> {
        if let Some(identity) = self.lock().identity.clone() {
            return Ok(identity);
        }
        let identity = load_or_create_identity(&identity_path(&host.rns_config_dir()))
            .map_err(|_| BridgeError::Storage)?;
        Ok(self.lock().identity.get_or_insert(identity).clone())
    }

    /// After a factory reset wiped the settings and the identity file.
    pub fn forget(&self) {
        let mut inner = self.lock();
        inner.stored = Stored::default();
        inner.sessions = MemorySessions::new();
        inner.codes = MemoryLoginCodes::new();
        inner.window = None;
        inner.pending_keys.clear();
        inner.identity = None;
        inner.device_pairing = None;
        inner.limits = ActionLimits::new();
    }
}

fn pair_request(
    phone: PhoneId,
    name: &str,
    device_key: Option<&[u8; 64]>,
    phone_key: Option<&[u8; 64]>,
    window: &PairingWindow,
    now: u64,
) -> BridgePairRequest {
    let code = device_key
        .zip(phone_key)
        .map(|(device, phone)| {
            format_comparison_code(comparison_code(device, phone, window.secret()))
        })
        .unwrap_or_default();
    BridgePairRequest {
        request_id: ratspeak_hex(&phone.0),
        name: name.to_owned(),
        comparison_code: code,
        expires_in_seconds: window.expires_at().saturating_sub(now),
    }
}

/// Starts what the stored settings and the profile allow, as a runtime run
/// starts: the shared page and the tunnel's side.
pub async fn on_runtime_start<H: BridgeHost>(state: &Arc<H>) {
    serve::refresh(state).await;
    phone::start(state).await;
}

/// Stops both sides before Reticulum goes.
pub async fn on_runtime_stop<H: BridgeHost>(state: &Arc<H>) {
    let _control = state.bridge().control.lock().await;
    serve::stop(state).await;
    phone::stop(state).await;
}

/// Memory pressure: the bridge's connections and Links go first.
pub fn shed<H: BridgeHost + ?Sized>(state: &H) {
    phone::shed(state);
}

/// Shares the page or stops.
pub async fn set_share<H: BridgeHost>(state: &Arc<H>, enabled: bool) -> BridgeResult<BridgeStatus> {
    if enabled {
        state
            .require(BridgeFeature::Serve)
            .map_err(BridgeError::Unavailable)?;
    }
    {
        let mut inner = state.bridge().lock();
        inner.stored.share = enabled;
        if !enabled {
            inner.window = None;
            inner.stored.window = None;
            inner.pending_keys.clear();
        }
    }
    state.bridge().save(state).await?;
    serve::refresh(state).await;
    state.bridge().changed(state);
    Ok(state.bridge().status(state))
}

/// A QR code's text and the window it opens.
pub struct OpenedWindow {
    pub text: String,
    pub expires_in_seconds: u64,
    pub approve_automatically: bool,
}

/// Opens a pairing window for `minutes` (default 5, at most 30 days), sharing
/// the page if it was not.
pub async fn open_pairing<H: BridgeHost>(
    state: &Arc<H>,
    minutes: Option<u32>,
    approve_automatically: bool,
) -> BridgeResult<OpenedWindow> {
    state
        .require(BridgeFeature::Serve)
        .map_err(BridgeError::Unavailable)?;
    let minutes = minutes.unwrap_or(5);
    if minutes == 0 || u64::from(minutes) * 60 > ratspeak_bridge::limits::MAX_PAIRING_WINDOW_SECS {
        return Err(BridgeError::Invalid(
            "A pairing window lasts from 1 to 43,200 minutes".into(),
        ));
    }
    let identity = state.bridge().identity(state)?;
    let dest = serve::destination_hash(&identity);
    let code = PairingCode::generate(dest);
    let now = now();
    let window = PairingWindow::new(
        &code,
        device_name(),
        now,
        now.saturating_add(u64::from(minutes) * 60),
        approve_automatically,
    );
    let opened = OpenedWindow {
        text: code.to_text(),
        expires_in_seconds: window.expires_at() - now,
        approve_automatically,
    };
    {
        let mut inner = state.bridge().lock();
        inner.stored.share = true;
        inner.stored.window = Some(StoredWindow {
            secret: ratspeak_hex(&code.secret),
            expires_at: window.expires_at(),
            approve_automatically,
        });
        inner.window = Some(window);
        inner.pending_keys.clear();
    }
    state.bridge().save(state).await?;
    serve::refresh(state).await;
    state.bridge().changed(state);
    Ok(opened)
}

pub async fn close_pairing<H: BridgeHost>(state: &Arc<H>) -> BridgeResult<BridgeStatus> {
    {
        let mut inner = state.bridge().lock();
        inner.window = None;
        inner.stored.window = None;
        inner.pending_keys.clear();
    }
    state.bridge().save(state).await?;
    state.bridge().changed(state);
    Ok(state.bridge().status(state))
}

/// The owner approves or refuses the waiting phone.
pub async fn answer_pairing<H: BridgeHost>(
    state: &Arc<H>,
    request_id: &str,
    approve: bool,
) -> BridgeResult<BridgeStatus> {
    let phone = parse_hash(request_id)
        .map(PhoneId)
        .ok_or_else(|| BridgeError::Invalid("Unknown pairing request".into()))?;
    let now = now();
    {
        let mut inner = state.bridge().lock();
        let Some(window) = inner.window.as_mut() else {
            return Err(BridgeError::NotFound("No phone is waiting to pair"));
        };
        let name = match window.pending(now) {
            Some((waiting, name)) if waiting == phone => name.to_owned(),
            _ => return Err(BridgeError::NotFound("No phone is waiting to pair")),
        };
        window.answer(&phone, approve, now);
        inner.pending_keys.remove(&phone);
        if approve {
            add_phone(&mut inner.stored, phone, name, now);
        }
    }
    state.bridge().save(state).await?;
    state.bridge().changed(state);
    Ok(state.bridge().status(state))
}

fn add_phone(stored: &mut Stored, phone: PhoneId, name: String, now: u64) {
    stored.phones.retain(|stored| stored.id != phone);
    stored.phones.push(StoredPhone {
        id: phone,
        name,
        paired_at: now,
        can_change: false,
        last_action: None,
    });
}

/// Turns "Can change settings" on or off for a paired phone.
pub async fn set_phone_access<H: BridgeHost>(
    state: &Arc<H>,
    phone_id: &str,
    can_change: bool,
) -> BridgeResult<BridgeStatus> {
    let phone = parse_hash(phone_id)
        .map(PhoneId)
        .ok_or(BridgeError::NotFound("That phone is not paired"))?;
    {
        let mut inner = state.bridge().lock();
        let stored = inner
            .stored
            .phones
            .iter_mut()
            .find(|stored| stored.id == phone)
            .ok_or(BridgeError::NotFound("That phone is not paired"))?;
        stored.can_change = can_change;
    }
    tracing::info!(can_change, "page changes for a phone set");
    state.bridge().save(state).await?;
    state.bridge().changed(state);
    Ok(state.bridge().status(state))
}

/// Unpairs a phone: its sessions and login codes end, and its Links close.
pub async fn remove_phone<H: BridgeHost>(
    state: &Arc<H>,
    phone_id: &str,
) -> BridgeResult<BridgeStatus> {
    let phone = parse_hash(phone_id)
        .map(PhoneId)
        .ok_or(BridgeError::NotFound("That phone is not paired"))?;
    {
        let mut inner = state.bridge().lock();
        let before = inner.stored.phones.len();
        inner.stored.phones.retain(|stored| stored.id != phone);
        if inner.stored.phones.len() == before {
            return Err(BridgeError::NotFound("That phone is not paired"));
        }
        use ratspeak_bridge::page::SessionStore;
        inner.sessions.revoke_phone(&phone);
        inner.codes.revoke_phone(&phone);
        inner.limits.forget(&phone);
        if let Some(window) = inner.window.as_mut() {
            window.forget(&phone);
        }
    }
    serve::close_links_of(state, &phone).await;
    state.bridge().save(state).await?;
    state.bridge().changed(state);
    Ok(state.bridge().status(state))
}

pub use phone::{cancel_pairing, page_login, pair_device, remove_device, rename_device};

/// The name phones see for this device: the computer's own, without a domain.
pub fn device_name() -> String {
    let name = host_name()
        .map(|name| name.split('.').next().unwrap_or_default().replace('-', " "))
        .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control))
        .unwrap_or_else(|| "This computer".to_owned());
    truncate(name.trim(), MAX_DEVICE_NAME)
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    String::from_utf8(buffer[..end].to_vec()).ok()
}

#[cfg(not(unix))]
fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// A display name cut to `max` bytes on a character boundary.
fn truncate(name: &str, max: usize) -> String {
    let mut end = name.len().min(max);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].trim_end().to_owned()
}

/// A name a person gave: trimmed, nonempty, no control characters.
fn clean_name(name: &str, max: usize) -> BridgeResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(BridgeError::Invalid("Enter a name".into()));
    }
    Ok(truncate(name, max))
}

fn phone_name(name: Option<&str>) -> String {
    name.and_then(|name| clean_name(name, MAX_PHONE_NAME).ok())
        .unwrap_or_else(|| "iPhone".to_owned())
}

fn load_or_create_identity(path: &Path) -> std::io::Result<Identity> {
    if path.exists() {
        return ratspeak_vault::read_identity(path).map_err(std::io::Error::other);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let identity = Identity::new();
    ratspeak_vault::write_identity_key(path, &identity).map_err(std::io::Error::other)?;
    Ok(identity)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn ratspeak_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

fn parse_hash(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || text.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    hex::decode(text).ok()?.try_into().ok()
}
