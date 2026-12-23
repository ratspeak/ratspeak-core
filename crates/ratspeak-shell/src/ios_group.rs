//! iOS: the App Group Ratspeak Core shares with its packet tunnel and with
//! the apps that use its host, as any of them sees it without Swift: the group
//! its Info.plist names (`RatspeakAppGroup`), the host's profile and socket in
//! it, and the state the tunnel publishes there, at the paths Ratspeak
//! Network's `Shared/RatspeakShared.swift` uses. A client only reads here: it
//! never locks a file in the shared container, since iOS ends a suspended app
//! that holds one.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ratspeak_ipc_client::Endpoint;
use serde::{Deserialize, Serialize};

use crate::Blocked;

/// The Info.plist key that names a bundle's App Group.
pub const INFO_KEY: &str = "RatspeakAppGroup";
/// Ratspeak Core's URL, which only opens the app.
pub const NETWORK_APP_URL: &str = "ratspeak-core:";
/// Ratspeak's own URL, which opens it where it was.
pub const MESSENGER_URL: &str = "ratspeak:";
/// Declared by Ratspeak 2.0 and later only, so an installed Ratspeak without
/// it is 1.x, which keeps its identities where Ratspeak Core cannot read them.
pub const MESSENGER_TWO_URL: &str = "ratspeak-2:";
/// The tunnel's stop failure when another VPN took the slot
/// (`RatspeakShared.superseded`).
pub const SUPERSEDED: &str = "superseded";

/// Where Ratspeak stages its profile in the host's data root, complete once
/// its marker is there; and what the host leaves once it took it
/// (`ratspeak_host::profile_move::{INCOMING, RECEIPT}`).
const HANDOVER_INCOMING: &str = ".handover-incoming";
const HANDOVER_COMPLETE: &str = ".complete";
const HANDOVER_RECEIPT: &str = ".handover-received";

/// The host's storage folder at the top of its data root
/// (`ratspeak_runtime::lxmf::STORAGE_ROOT_ENTRIES`).
const PROFILE_DIR: &str = ".ratspeak";

/// Where the tunnel's host keeps its profile, its socket and its published
/// state in a group container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPaths {
    container: PathBuf,
}

impl GroupPaths {
    pub fn new(container: impl Into<PathBuf>) -> Self {
        Self {
            container: container.into(),
        }
    }

    pub fn container(&self) -> &Path {
        &self.container
    }

    fn library(&self) -> PathBuf {
        self.container.join("Library")
    }

    /// The host's profile.
    pub fn data_root(&self) -> PathBuf {
        self.library().join("Ratspeak")
    }

    /// Outside the data root, so the path fits `sockaddr_un`.
    pub fn socket(&self) -> PathBuf {
        self.container.join("h.sock")
    }

    /// What the tunnel writes on every change of its host's phase. It is
    /// this iPhone's alone: excluded from backups, so a phone set up from one
    /// has none until its tunnel runs.
    pub fn host_state(&self) -> PathBuf {
        self.library().join("host-state.json")
    }

    /// What Ratspeak writes on each launch about the profile it holds.
    pub fn messenger_state(&self) -> PathBuf {
        self.library().join("ratspeak-state.json")
    }

    /// Ratspeak's last summary of its own profile.
    pub fn read_messenger_state(&self) -> Option<MessengerState> {
        let bytes = std::fs::read(self.messenger_state()).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Written whole, by rename.
    pub fn write_messenger_state(&self, state: &MessengerState) -> io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
        std::fs::create_dir_all(self.library())?;
        let staged = self.library().join(".ratspeak-state.json.app");
        std::fs::write(&staged, bytes)?;
        std::fs::rename(&staged, self.messenger_state())
    }

    /// The first-run agreement accepted in Ratspeak Core (`core`) or in Ratspeak.
    fn agreement(&self, core: bool) -> PathBuf {
        let app = if core { "core" } else { "ratspeak" };
        self.library().join(format!("{app}-agreement.json"))
    }

    pub fn read_agreement(&self, core: bool) -> Option<serde_json::Value> {
        let bytes = std::fs::read(self.agreement(core)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Written whole, by rename, and only when it changed.
    pub fn write_agreement(&self, core: bool, accepted: &serde_json::Value) -> io::Result<()> {
        if self.read_agreement(core).unwrap_or_default() == *accepted {
            return Ok(());
        }
        std::fs::create_dir_all(self.library())?;
        let path = self.agreement(core);
        let staged = path.with_extension("json.app");
        std::fs::write(&staged, accepted.to_string())?;
        std::fs::rename(&staged, path)
    }

    /// The build the tunnel's host was, as it last published it.
    pub fn published_build(&self) -> PublishedBuild {
        std::fs::read(self.host_state())
            .map(|bytes| PublishedBuild::parse(&bytes))
            .unwrap_or_default()
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Socket(self.socket())
    }

    /// The group holds a host's profile, whether or not Ratspeak Core is
    /// still installed (iOS keeps the container while any app holds the group).
    pub fn has_profile(&self) -> bool {
        self.data_root().join(PROFILE_DIR).is_dir()
    }

    /// What the tunnel last published, read as stopped once its process is gone.
    pub fn published(&self) -> Published {
        Published::read(&self.host_state())
    }

    /// The network app found no VPN configuration for the tunnel at
    /// `confirmed_at`: publish a stopped host that was never added, as the
    /// tunnel writes its own state, unless the file already says so or the
    /// tunnel wrote it since. True when written.
    pub fn publish_not_added(&self, confirmed_at: SystemTime) -> io::Result<bool> {
        let path = self.host_state();
        let modified = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok();
        if !publishes_not_added(&self.published(), modified, confirmed_at) {
            return Ok(false);
        }
        let mut record = serde_json::json!({
            "state": 3,
            "pid": std::process::id(),
            "failure": "not_added",
        });
        // The tunnel's build stays known for Ratspeak's version check.
        let build = self.published_build();
        for (key, value) in [
            ("version", build.version.map(serde_json::Value::from)),
            ("schema_max", build.schema_max.map(serde_json::Value::from)),
            ("api", build.api.map(serde_json::Value::from)),
            ("encrypted", build.encrypted.then_some(true.into())),
        ] {
            if let Some(value) = value {
                record[key] = value;
            }
        }
        std::fs::create_dir_all(self.library())?;
        let staged = self.library().join(".host-state.json.app");
        std::fs::write(&staged, record.to_string())?;
        std::fs::rename(&staged, &path)?;
        #[cfg(target_os = "ios")]
        apple::exclude_from_backup(&path);
        Ok(true)
    }

    /// Removes a stage Ratspeak started and never finished once Ratspeak is
    /// gone and it has sat for [`ORPHANED_STAGE`]; true when it did.
    pub fn clear_orphaned_stage(
        &self,
        messenger_installed: bool,
        now: SystemTime,
    ) -> io::Result<bool> {
        let incoming = self.data_root().join(HANDOVER_INCOMING);
        if messenger_installed || incoming.join(HANDOVER_COMPLETE).exists() {
            return Ok(false);
        }
        let modified = match std::fs::metadata(&incoming).and_then(|meta| meta.modified()) {
            Ok(modified) => modified,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if now.duration_since(modified).unwrap_or_default() < ORPHANED_STAGE {
            return Ok(false);
        }
        std::fs::remove_dir_all(&incoming)?;
        Ok(true)
    }
}

/// How long a stage Ratspeak left unfinished waits before Ratspeak Core
/// clears it, once Ratspeak was deleted mid-move.
pub const ORPHANED_STAGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// What Ratspeak tells Ratspeak Core of the profile it holds: names,
/// addresses and counts, never keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessengerState {
    pub version: String,
    /// Ratspeak holds a profile with an identity of its own.
    pub has_profile: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<i64>,
    #[serde(default)]
    pub identities: Vec<MessengerIdentity>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessengerIdentity {
    pub name: String,
    /// The LXMF address, public as any announce makes it.
    pub address: String,
    pub messages: u64,
    pub contacts: u64,
    pub in_use: bool,
}

/// The tunnel host's build, from `host-state.json`; each part `None` when
/// it is not there (a record from before Ratspeak Core 1.0.0, or none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishedBuild {
    pub version: Option<String>,
    /// The newest profile schema it opens.
    pub schema_max: Option<i64>,
    pub api: Option<String>,
    /// It opens an encrypted profile.
    pub encrypted: bool,
}

impl PublishedBuild {
    pub fn parse(bytes: &[u8]) -> Self {
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Self::default();
        };
        Self {
            version: record["version"].as_str().map(str::to_owned),
            schema_max: record["schema_max"].as_i64(),
            api: record["api"].as_str().map(str::to_owned),
            encrypted: record["encrypted"].as_bool() == Some(true),
        }
    }

    /// Whether it opens a profile at `schema`, `encrypted` or not; true when
    /// it has published nothing yet.
    pub fn opens(&self, schema: Option<i64>, encrypted: bool) -> bool {
        let Some(max) = self.schema_max else {
            return true;
        };
        schema.is_none_or(|schema| schema <= max) && (self.encrypted || !encrypted)
    }
}

/// Whether the app's "not added" goes over what `host-state.json` holds now,
/// last written at `modified`: never over itself, and over anything else only
/// when it is older than the app's finding.
pub fn publishes_not_added(
    current: &Published,
    modified: Option<SystemTime>,
    confirmed_at: SystemTime,
) -> bool {
    match current {
        Published::Host {
            phase: Phase::Stopped,
            failure,
        } if failure.as_deref() == Some("not_added") => false,
        Published::Missing => true,
        _ => modified.is_some_and(|modified| modified < confirmed_at),
    }
}

/// What Ratspeak handed over, as a host's data root shows it with or without
/// a host: its staged profile, and the receipt the host leaves for Ratspeak.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Handover {
    /// Ratspeak's profile is staged whole and waits for the host.
    pub staged: bool,
    /// What the host took last, until Ratspeak clears it.
    pub received: Option<Received>,
}

/// `profile_move::Receipt`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    /// The whole profile: this host had no identity of its own.
    #[serde(default)]
    pub whole: bool,
    /// The identities imported beside this host's own.
    #[serde(default)]
    pub identities: Vec<String>,
}

impl Handover {
    pub fn read(data_root: &Path) -> Self {
        let staged = data_root
            .join(HANDOVER_INCOMING)
            .join(HANDOVER_COMPLETE)
            .exists();
        let received = std::fs::read(data_root.join(HANDOVER_RECEIPT))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Self { staged, received }
    }
}

/// The tunnel host's phase, `ratspeak_host_ios_state`'s codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Serving,
    Failed,
    Stopped,
}

impl Phase {
    fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            0 => Self::Starting,
            1 => Self::Serving,
            2 => Self::Failed,
            3 => Self::Stopped,
            _ => return None,
        })
    }
}

/// `host-state.json` as the tunnel last wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// The tunnel never ran.
    Missing,
    /// There but unreadable; a host may still serve.
    Unreadable,
    Host {
        phase: Phase,
        failure: Option<String>,
    },
}

impl Published {
    pub fn read(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => Self::parse_with(
                &bytes,
                boot_time(),
                ratspeak_ipc_client::owner::process_alive,
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Unreadable,
        }
    }

    /// `{"state": <phase>, "pid": <pid>, "failure"?: <name>, "boot"?: <secs>}`.
    pub fn parse(bytes: &[u8]) -> Self {
        Self::parse_in_boot(bytes, boot_time())
    }

    /// As [`Self::parse`] in the boot that began at `boot` (Unix seconds).
    /// With no Connect On Demand, nothing restarts a tunnel after a reboot,
    /// so one that was starting or serving in an earlier boot is off.
    fn parse_in_boot(bytes: &[u8], boot: Option<i64>) -> Self {
        Self::parse_with(bytes, boot, |_| true)
    }

    /// As [`Self::parse_in_boot`], where `alive` says whether the tunnel's
    /// process runs. With no Connect On Demand nothing relaunches a tunnel
    /// iOS ended (memory, a crash), so its starting or serving record is off.
    fn parse_with(bytes: &[u8], boot: Option<i64>, alive: impl FnOnce(u32) -> bool) -> Self {
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Self::Unreadable;
        };
        let Some(mut phase) = record["state"].as_i64().and_then(Phase::from_code) else {
            return Self::Unreadable;
        };
        let earlier_boot = matches!(
            (record["boot"].as_i64(), boot),
            (Some(written), Some(now)) if (written - now).abs() > BOOT_SLACK_SECS
        );
        let running = matches!(phase, Phase::Starting | Phase::Serving);
        let gone = || {
            record["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| !alive(pid))
        };
        if running && (earlier_boot || gone()) {
            phase = Phase::Stopped;
        }
        Self::Host {
            phase,
            failure: record["failure"].as_str().map(str::to_owned),
        }
    }
}

/// How far `kern.boottime` may move within one boot as the clock is set; a
/// reboot moves it by the whole previous uptime. `RatspeakShared.swift` uses the same.
const BOOT_SLACK_SECS: i64 = 30;

/// When this boot began (Unix seconds), as the tunnel records it.
#[cfg(any(target_os = "ios", target_os = "macos"))]
fn boot_time() -> Option<i64> {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: `kern.boottime` fills one timeval of `size` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut boot).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (read == 0 && boot.tv_sec > 0).then_some(boot.tv_sec)
}

/// Only Apple's tunnel records a boot.
#[cfg(not(any(target_os = "ios", target_os = "macos")))]
fn boot_time() -> Option<i64> {
    None
}

/// How long a serving record's socket must refuse the link before the tunnel
/// counts as gone: a live host accepts at once, so two refused tries mean none
/// listens, whatever the process check could see.
pub const REFUSED_GONE: std::time::Duration = std::time::Duration::from_secs(1);

impl Published {
    /// A serving record whose socket has refused the link for
    /// [`REFUSED_GONE`] (`HostLink::refused_for`) is off.
    pub fn unanswered(self, refused_for: Option<std::time::Duration>) -> Self {
        match self {
            Self::Host {
                phase: Phase::Serving,
                failure,
            } if refused_for.is_some_and(|refused| refused >= REFUSED_GONE) => Self::Host {
                phase: Phase::Stopped,
                failure,
            },
            other => other,
        }
    }
}

/// Why no host serves a client of the tunnel's host, from what that client
/// can see: whether Ratspeak Core is installed, what its tunnel last
/// published, and whether the group holds its profile. `None` while a host
/// may still answer, which the link shows as connecting.
pub fn client_blocked(
    installed: bool,
    published: &Published,
    group_profile: bool,
) -> Option<Blocked> {
    if !installed {
        return Some(if group_profile {
            Blocked::Removed
        } else {
            Blocked::NotInstalled
        });
    }
    let (phase, failure) = match published {
        // Ratspeak Core's data with no state of this iPhone's: restored from a backup.
        Published::Missing if group_profile => return Some(Blocked::Restored),
        Published::Missing => return Some(Blocked::NotSetUp),
        Published::Unreadable => return None,
        Published::Host { phase, failure } => (*phase, failure.as_deref()),
    };
    match phase {
        Phase::Starting => Some(Blocked::Starting),
        // Serving this boot while the socket does not answer yet; one from
        // an earlier boot reads as stopped (`Published::parse`).
        Phase::Serving => None,
        Phase::Stopped if failure == Some("not_added") => Some(Blocked::NotAdded),
        Phase::Stopped if failure == Some(SUPERSEDED) => Some(Blocked::Superseded),
        Phase::Stopped => Some(Blocked::Stopped),
        Phase::Failed => Some(failed(failure)),
    }
}

/// A failed tunnel host's reason, `ratspeak_host_ios_failure`'s names.
pub fn failed(failure: Option<&str>) -> Blocked {
    match failure {
        Some("storage") => Blocked::Storage,
        Some("newer_schema") => Blocked::NewerDatabase,
        Some("no_space" | "adoption_failed") => Blocked::AdoptFailed,
        Some("legacy_profile") => Blocked::LegacyProfile,
        Some("key_lost") => Blocked::KeyLost,
        Some("passcode_needed") => Blocked::PasscodeNeeded,
        Some("keystore_unavailable") => Blocked::KeystoreUnavailable,
        _ => Blocked::Failed,
    }
}

#[cfg(target_os = "ios")]
pub(crate) use apple::network_app_installed;
#[cfg(target_os = "ios")]
pub use apple::{group, messenger_installed, messenger_two_installed, paths};

#[cfg(target_os = "ios")]
mod apple {
    use std::path::PathBuf;
    use std::time::Duration;

    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    use tauri::AppHandle;

    use super::{GroupPaths, INFO_KEY, MESSENGER_TWO_URL, MESSENGER_URL, NETWORK_APP_URL};

    /// How long a check waits for the main thread.
    const MAIN_THREAD_WAIT: Duration = Duration::from_secs(2);

    /// This bundle's App Group, from its Info.plist; none when unset or empty.
    pub fn group() -> Option<String> {
        let bundle_class = AnyClass::get(c"NSBundle")?;
        autoreleasepool(|_| {
            // SAFETY: `mainBundle` takes nothing and returns the main bundle;
            // `objectForInfoDictionaryKey:` takes an NSString and returns an object or nil.
            let bundle: Option<Retained<AnyObject>> =
                unsafe { msg_send![bundle_class, mainBundle] };
            let key = NSString::from_str(INFO_KEY);
            let value: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*bundle?, objectForInfoDictionaryKey: &*key] };
            Some(value?.downcast::<NSString>().ok()?.to_string())
        })
        .filter(|group| !group.is_empty())
    }

    /// The group's container, as `containerURLForSecurityApplicationGroupIdentifier:` gives it.
    pub fn paths() -> Option<GroupPaths> {
        let group = group()?;
        let manager_class = AnyClass::get(c"NSFileManager")?;
        let container = autoreleasepool(|_| {
            let identifier = NSString::from_str(&group);
            // SAFETY: `defaultManager` takes nothing; the container call takes an NSString and
            // returns an NSURL or nil, whose `path` is an NSString or nil.
            let manager: Option<Retained<AnyObject>> =
                unsafe { msg_send![manager_class, defaultManager] };
            let url: Option<Retained<AnyObject>> = unsafe {
                msg_send![&*manager?, containerURLForSecurityApplicationGroupIdentifier: &*identifier]
            };
            let path: Option<Retained<NSString>> = unsafe { msg_send![&*url?, path] };
            Some(PathBuf::from(path?.to_string()))
        })?;
        container.is_absolute().then(|| GroupPaths::new(container))
    }

    /// Whether Ratspeak Core is installed (`canOpenURL`, which needs
    /// `LSApplicationQueriesSchemes`); `None` when the main thread did not answer.
    pub(crate) async fn network_app_installed(app: &AppHandle) -> Option<bool> {
        installed(app, NETWORK_APP_URL).await
    }

    /// Whether Ratspeak is installed, as [`network_app_installed`] asks.
    pub async fn messenger_installed(app: &AppHandle) -> Option<bool> {
        installed(app, MESSENGER_URL).await
    }

    /// Whether the installed Ratspeak is 2.0 or later, which declares `ratspeak-2:`
    /// whether or not it has run yet.
    pub async fn messenger_two_installed(app: &AppHandle) -> Option<bool> {
        installed(app, MESSENGER_TWO_URL).await
    }

    async fn installed(app: &AppHandle, url: &'static str) -> Option<bool> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let _ = answer.send(can_open(url));
        })
        .ok()?;
        tokio::time::timeout(MAIN_THREAD_WAIT, answered)
            .await
            .ok()?
            .ok()
    }

    /// Keeps `path` out of backups (`NSURLIsExcludedFromBackupKey`).
    pub(super) fn exclude_from_backup(path: &std::path::Path) {
        let (Some(url_class), Some(number_class)) =
            (AnyClass::get(c"NSURL"), AnyClass::get(c"NSNumber"))
        else {
            return;
        };
        autoreleasepool(|_| {
            let path = NSString::from_str(&path.to_string_lossy());
            let key = NSString::from_str("NSURLIsExcludedFromBackupKey");
            // SAFETY: `fileURLWithPath:` takes an NSString and returns an NSURL;
            // `numberWithBool:` returns an NSNumber; `setResourceValue:forKey:error:`
            // takes an object, an NSString key and a nullable NSError out-pointer.
            let url: Option<Retained<AnyObject>> =
                unsafe { msg_send![url_class, fileURLWithPath: &*path] };
            let yes: Option<Retained<AnyObject>> =
                unsafe { msg_send![number_class, numberWithBool: true] };
            if let (Some(url), Some(yes)) = (url, yes) {
                let error: *mut *mut AnyObject = std::ptr::null_mut();
                let _: bool = unsafe {
                    msg_send![&*url, setResourceValue: &*yes, forKey: &*key, error: error]
                };
            }
        });
    }

    /// On the main thread: UIApplication is main-thread only.
    fn can_open(url: &str) -> bool {
        let (Some(url_class), Some(application_class)) =
            (AnyClass::get(c"NSURL"), AnyClass::get(c"UIApplication"))
        else {
            return false;
        };
        autoreleasepool(|_| {
            let string = NSString::from_str(url);
            // SAFETY: `URLWithString:` takes an NSString and returns an NSURL or nil;
            // `sharedApplication` takes nothing; `canOpenURL:` takes an NSURL, returns BOOL.
            let url: Option<Retained<AnyObject>> =
                unsafe { msg_send![url_class, URLWithString: &*string] };
            let application: Option<Retained<AnyObject>> =
                unsafe { msg_send![application_class, sharedApplication] };
            match (url, application) {
                (Some(url), Some(application)) => unsafe {
                    msg_send![&*application, canOpenURL: &*url]
                },
                _ => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(phase: Phase, failure: Option<&str>) -> Published {
        Published::Host {
            phase,
            failure: failure.map(str::to_owned),
        }
    }

    #[test]
    fn the_group_holds_the_tunnels_profile_socket_and_state_where_its_swift_puts_them() {
        let paths = GroupPaths::new("/private/var/mobile/Containers/Shared/AppGroup/ABCD");
        assert_eq!(
            paths.data_root(),
            Path::new("/private/var/mobile/Containers/Shared/AppGroup/ABCD/Library/Ratspeak")
        );
        assert_eq!(
            paths.socket(),
            Path::new("/private/var/mobile/Containers/Shared/AppGroup/ABCD/h.sock")
        );
        assert_eq!(
            paths.host_state(),
            Path::new(
                "/private/var/mobile/Containers/Shared/AppGroup/ABCD/Library/host-state.json"
            )
        );
        assert_eq!(paths.endpoint(), Endpoint::Socket(paths.socket()));
        // A real container (a UUID) keeps the socket inside sockaddr_un's 104 bytes.
        let real = GroupPaths::new(
            "/private/var/mobile/Containers/Shared/AppGroup/0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0",
        );
        assert!(real.socket().as_os_str().len() < 104);
        assert!(real.endpoint().usable().is_ok());
    }

    #[test]
    fn the_published_state_reads_as_the_tunnel_writes_it() {
        assert_eq!(
            Published::parse(br#"{"state":1,"pid":412}"#),
            host(Phase::Serving, None)
        );
        assert_eq!(
            Published::parse(br#"{"pid":412,"state":3,"failure":"not_added"}"#),
            host(Phase::Stopped, Some("not_added"))
        );
        assert_eq!(
            Published::parse(br#"{"state":2,"failure":"profile_busy","pid":9}"#),
            host(Phase::Failed, Some("profile_busy"))
        );
        assert_eq!(
            Published::parse(br#"{"state":0}"#),
            host(Phase::Starting, None)
        );
        for unreadable in [
            &b""[..],
            b"not json",
            b"[]",
            b"{}",
            br#"{"state":"1"}"#,
            br#"{"state":4}"#,
            br#"{"state":-1}"#,
        ] {
            assert_eq!(Published::parse(unreadable), Published::Unreadable);
        }
        assert_eq!(
            Published::parse(br#"{"state":3,"failure":7}"#),
            host(Phase::Stopped, None),
            "a failure that is not a name is none"
        );
    }

    #[test]
    fn a_tunnel_ios_ended_within_its_boot_is_off() {
        let boot = Some(1_800_000_000);
        let record =
            |state: i64| format!(r#"{{"state":{state},"pid":4,"boot":1800000000}}"#).into_bytes();
        for (state, phase) in [(0, Phase::Starting), (1, Phase::Serving)] {
            assert_eq!(
                Published::parse_with(&record(state), boot, |pid| pid != 4),
                host(Phase::Stopped, None),
                "{phase:?} with its process gone"
            );
            assert_eq!(
                Published::parse_with(&record(state), boot, |_| true),
                host(phase, None)
            );
        }
        for state in [2, 3] {
            let kept = Published::parse_with(&record(state), boot, |_| false);
            assert_eq!(kept, Published::parse_in_boot(&record(state), boot));
        }
        assert_eq!(
            Published::parse_with(br#"{"state":1}"#, boot, |_| false),
            host(Phase::Serving, None),
            "no pid says nothing"
        );

        // The socket: a serving host accepts at once, so a second of refusals is no host.
        let serving = host(Phase::Serving, None);
        let refused = |secs: f64| Some(std::time::Duration::from_secs_f64(secs));
        assert_eq!(serving.clone().unanswered(None), serving);
        assert_eq!(serving.clone().unanswered(refused(0.5)), serving);
        assert_eq!(
            serving.clone().unanswered(refused(1.0)),
            host(Phase::Stopped, None)
        );
        let starting = host(Phase::Starting, None);
        assert_eq!(starting.clone().unanswered(refused(30.0)), starting);
        assert_eq!(
            client_blocked(true, &serving.unanswered(refused(2.0)), true),
            Some(Blocked::Stopped)
        );
    }

    #[test]
    fn a_dead_tunnels_record_on_disk_reads_as_off() {
        let dir = tempfile::tempdir().unwrap();
        let paths = GroupPaths::new(dir.path());
        std::fs::create_dir_all(paths.host_state().parent().unwrap()).unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        std::fs::write(paths.host_state(), format!(r#"{{"state":1,"pid":{gone}}}"#)).unwrap();
        assert_eq!(paths.published(), host(Phase::Stopped, None));
        std::fs::write(
            paths.host_state(),
            format!(r#"{{"state":1,"pid":{}}}"#, std::process::id()),
        )
        .unwrap();
        assert_eq!(paths.published(), host(Phase::Serving, None));
    }

    #[test]
    fn a_tunnel_that_ran_before_this_boot_is_off() {
        let boot = Some(1_800_000_000);
        let record = |state: i64, written: i64| {
            format!(r#"{{"state":{state},"pid":4,"boot":{written}}}"#).into_bytes()
        };
        let earlier = 1_799_000_000;
        // Serving or starting before a reboot: nothing brings the tunnel back.
        assert_eq!(
            Published::parse_in_boot(&record(1, earlier), boot),
            host(Phase::Stopped, None)
        );
        assert_eq!(
            Published::parse_in_boot(&record(0, earlier), boot),
            host(Phase::Stopped, None)
        );
        // A failure keeps its reason.
        assert_eq!(
            Published::parse_in_boot(
                br#"{"state":2,"failure":"storage","boot":1799000000}"#,
                boot
            ),
            host(Phase::Failed, Some("storage"))
        );
        // This boot, a clock set a little since, or a record without one: as written.
        assert_eq!(
            Published::parse_in_boot(&record(1, 1_800_000_000), boot),
            host(Phase::Serving, None)
        );
        assert_eq!(
            Published::parse_in_boot(&record(1, 1_800_000_020), boot),
            host(Phase::Serving, None)
        );
        assert_eq!(
            Published::parse_in_boot(br#"{"state":1,"pid":4}"#, boot),
            host(Phase::Serving, None)
        );
        assert_eq!(
            client_blocked(
                true,
                &Published::parse_in_boot(&record(1, earlier), boot),
                true
            ),
            Some(Blocked::Stopped)
        );
        // Only Apple's tunnel records a boot; elsewhere there is none to read.
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        assert!(boot_time().is_some_and(|now| now > 1_600_000_000));
        #[cfg(not(any(target_os = "ios", target_os = "macos")))]
        assert_eq!(boot_time(), None);
    }

    #[test]
    fn a_group_reads_its_file_and_its_profile_from_disk() {
        let dir = std::env::temp_dir().join(format!("ratspeak-shell-group-{}", std::process::id()));
        let paths = GroupPaths::new(&dir);
        assert_eq!(paths.published(), Published::Missing);
        assert!(!paths.has_profile());

        std::fs::create_dir_all(paths.data_root()).unwrap();
        assert!(!paths.has_profile(), "an empty data root holds no profile");
        std::fs::create_dir_all(paths.data_root().join(".ratspeak")).unwrap();
        assert!(paths.has_profile());

        std::fs::write(paths.host_state(), br#"{"state":3,"pid":1}"#).unwrap();
        assert_eq!(paths.published(), host(Phase::Stopped, None));
        std::fs::write(paths.host_state(), b"{").unwrap();
        assert_eq!(paths.published(), Published::Unreadable);
        std::fs::remove_file(paths.host_state()).unwrap();
        std::fs::create_dir(paths.host_state()).unwrap();
        assert_eq!(paths.published(), Published::Unreadable);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn not_added_goes_only_over_an_older_record_and_never_over_itself() {
        use std::time::{Duration, UNIX_EPOCH};
        let found = UNIX_EPOCH + Duration::from_secs(1_000);
        let before = Some(found - Duration::from_millis(1));
        let after = Some(found + Duration::from_millis(1));
        #[rustfmt::skip]
        let rows: [(&str, Published, Option<SystemTime>, bool); 9] = [
            ("never written", Published::Missing, None, true),
            ("serving, from before", host(Phase::Serving, None), before, true),
            ("starting, from before", host(Phase::Starting, None), before, true),
            ("turned off, from before", host(Phase::Stopped, None), before, true),
            ("unreadable, from before", Published::Unreadable, before, true),
            ("a tunnel started since", host(Phase::Starting, None), after, false),
            ("a tunnel failed since", host(Phase::Failed, Some("storage")), after, false),
            ("already said", host(Phase::Stopped, Some("not_added")), before, false),
            ("no time to compare", host(Phase::Serving, None), None, false),
        ];
        for (name, current, modified, expected) in rows {
            assert_eq!(
                publishes_not_added(&current, modified, found),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn the_app_publishes_not_added_as_the_tunnel_writes_its_state() {
        use std::time::Duration;
        let dir =
            std::env::temp_dir().join(format!("ratspeak-shell-not-added-{}", std::process::id()));
        let paths = GroupPaths::new(&dir);
        let found = SystemTime::now();
        assert!(paths.publish_not_added(found).unwrap(), "no file yet");
        assert_eq!(paths.published(), host(Phase::Stopped, Some("not_added")));
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(paths.host_state()).unwrap()).unwrap();
        assert_eq!(record["pid"], std::process::id());
        assert!(!paths.publish_not_added(found).unwrap(), "said once");

        // A tunnel that wrote after the finding keeps its record.
        let live = format!(r#"{{"state":0,"pid":{}}}"#, std::process::id());
        std::fs::write(paths.host_state(), live).unwrap();
        assert!(
            !paths
                .publish_not_added(found - Duration::from_secs(5))
                .unwrap()
        );
        assert_eq!(paths.published(), host(Phase::Starting, None));
        // One older than the finding is stale: no configuration means no tunnel runs.
        assert!(
            paths
                .publish_not_added(SystemTime::now() + Duration::from_secs(5))
                .unwrap()
        );
        assert_eq!(paths.published(), host(Phase::Stopped, Some("not_added")));
        assert!(!paths.library().join(".host-state.json.app").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_hand_over_reads_as_ratspeak_stages_it_and_the_host_receipts_it() {
        let dir =
            std::env::temp_dir().join(format!("ratspeak-shell-handover-{}", std::process::id()));
        let root = GroupPaths::new(&dir).data_root();
        assert_eq!(Handover::read(&root), Handover::default());

        // A stage is an offer only once its marker is written, last.
        std::fs::create_dir_all(root.join(".handover-incoming/.ratspeak")).unwrap();
        assert!(!Handover::read(&root).staged);
        std::fs::write(root.join(".handover-incoming/.complete"), b"").unwrap();
        assert!(Handover::read(&root).staged);

        std::fs::write(
            root.join(".handover-received"),
            br#"{"whole":true,"identities":[]}"#,
        )
        .unwrap();
        assert_eq!(
            Handover::read(&root).received,
            Some(Received {
                whole: true,
                identities: Vec::new()
            })
        );
        std::fs::write(
            root.join(".handover-received"),
            br#"{"whole":false,"identities":["ab"]}"#,
        )
        .unwrap();
        assert_eq!(Handover::read(&root).received.unwrap().identities, ["ab"]);
        std::fs::write(root.join(".handover-received"), b"{").unwrap();
        assert_eq!(
            Handover::read(&root).received,
            None,
            "unreadable reads as none"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_tunnels_build_is_read_and_kept_over_an_apps_not_added() {
        assert_eq!(
            PublishedBuild::parse(
                br#"{"state":1,"pid":4,"version":"1.0.0","schema_max":100,"api":"1.0"}"#
            ),
            PublishedBuild {
                version: Some("1.0.0".into()),
                schema_max: Some(100),
                api: Some("1.0".into()),
                encrypted: false,
            }
        );
        assert_eq!(
            PublishedBuild::parse(br#"{"state":1}"#),
            PublishedBuild::default()
        );
        assert_eq!(PublishedBuild::parse(b"{"), PublishedBuild::default());
        let core = PublishedBuild::parse(br#"{"schema_max":100}"#);
        assert!(core.opens(Some(100), false) && core.opens(Some(54), false));
        assert!(!core.opens(Some(101), false), "a newer Ratspeak's data");
        assert!(!core.opens(Some(100), true) && !core.opens(None, true));
        assert!(core.opens(None, false) && PublishedBuild::default().opens(Some(101), true));
        let core = PublishedBuild::parse(br#"{"schema_max":100,"encrypted":true}"#);
        assert!(core.opens(Some(100), true) && core.opens(None, true));
        assert!(!core.opens(Some(101), true));

        let dir = tempfile::tempdir().unwrap();
        let paths = GroupPaths::new(dir.path());
        std::fs::create_dir_all(paths.library()).unwrap();
        std::fs::write(
            paths.host_state(),
            br#"{"state":1,"pid":7,"version":"1.0.0","schema_max":100,"api":"1.0","encrypted":true}"#,
        )
        .unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        assert!(paths.publish_not_added(later).unwrap());
        assert_eq!(paths.published(), host(Phase::Stopped, Some("not_added")));
        assert_eq!(paths.published_build().schema_max, Some(100));
        assert!(paths.published_build().encrypted);
        assert_eq!(paths.published_build().version.as_deref(), Some("1.0.0"));
    }

    #[test]
    fn each_app_leaves_its_own_agreement_in_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let paths = GroupPaths::new(dir.path());
        let accepted = serde_json::json!({ "documents": { "terms": "2026-08-15" }, "at": 1 });
        paths
            .write_agreement(true, &serde_json::Value::Null)
            .unwrap();
        assert_eq!(
            paths.read_agreement(true),
            None,
            "nothing to say writes nothing"
        );
        paths.write_agreement(true, &accepted).unwrap();
        assert_eq!(paths.read_agreement(true), Some(accepted));
        assert_eq!(paths.read_agreement(false), None);
        paths
            .write_agreement(true, &serde_json::Value::Null)
            .unwrap();
        assert_eq!(paths.read_agreement(true), Some(serde_json::Value::Null));
    }

    #[test]
    fn ratspeaks_summary_round_trips_through_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let paths = GroupPaths::new(dir.path());
        assert_eq!(paths.read_messenger_state(), None);
        let state = MessengerState {
            version: "2.0.0".into(),
            has_profile: true,
            schema: Some(100),
            identities: vec![MessengerIdentity {
                name: "Sam".into(),
                address: "1a2b3c4d5e6f708192a3b4c5d6e7f809".into(),
                messages: 412,
                contacts: 23,
                in_use: true,
            }],
        };
        paths.write_messenger_state(&state).unwrap();
        assert_eq!(paths.read_messenger_state(), Some(state));
        let text = std::fs::read_to_string(paths.messenger_state()).unwrap();
        assert!(!text.contains("key") && !text.contains("phrase"), "{text}");
        std::fs::write(paths.messenger_state(), b"{").unwrap();
        assert_eq!(paths.read_messenger_state(), None);
    }

    #[test]
    fn an_orphaned_stage_goes_only_once_ratspeak_is_gone_and_a_week_has_passed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = GroupPaths::new(dir.path());
        let now = SystemTime::now();
        let week = now + ORPHANED_STAGE + std::time::Duration::from_secs(60);
        assert!(
            !paths.clear_orphaned_stage(false, week).unwrap(),
            "nothing staged"
        );
        let incoming = paths.data_root().join(".handover-incoming");
        std::fs::create_dir_all(incoming.join(".ratspeak")).unwrap();
        assert!(!paths.clear_orphaned_stage(false, now).unwrap(), "too soon");
        assert!(
            !paths.clear_orphaned_stage(true, week).unwrap(),
            "Ratspeak resumes it"
        );
        std::fs::write(incoming.join(".complete"), b"").unwrap();
        assert!(
            !paths.clear_orphaned_stage(false, week).unwrap(),
            "a complete offer waits"
        );
        std::fs::remove_file(incoming.join(".complete")).unwrap();
        assert!(paths.clear_orphaned_stage(false, week).unwrap());
        assert!(!incoming.exists());
    }

    #[test]
    fn a_client_is_told_why_no_host_serves_it() {
        use Blocked::*;
        #[rustfmt::skip]
        let rows: [(&str, bool, Published, bool, Option<Blocked>); 21] = [
            // Ratspeak Core deleted: its data may still be in the group.
            ("removed", false, host(Phase::Serving, None), true, Some(Removed)),
            ("removed, never ran", false, Published::Missing, true, Some(Removed)),
            ("not installed", false, Published::Missing, false, Some(NotInstalled)),
            ("not installed, stale", false, host(Phase::Stopped, None), false, Some(NotInstalled)),
            // Installed.
            ("never turned on", true, Published::Missing, false, Some(NotSetUp)),
            ("restored from a backup", true, Published::Missing, true, Some(Restored)),
            ("unreadable", true, Published::Unreadable, true, None),
            ("starting", true, host(Phase::Starting, None), true, Some(Starting)),
            ("serving", true, host(Phase::Serving, None), true, None),
            ("vpn removed", true, host(Phase::Stopped, Some("not_added")), true, Some(NotAdded)),
            ("turned off", true, host(Phase::Stopped, None), true, Some(Stopped)),
            ("another vpn took the slot", true, host(Phase::Stopped, Some("superseded")), true, Some(Superseded)),
            ("a client stopped it", true, host(Phase::Stopped, Some("client_stop")), true, Some(Stopped)),
            ("storage", true, host(Phase::Failed, Some("storage")), true, Some(Storage)),
            ("newer schema", true, host(Phase::Failed, Some("newer_schema")), true, Some(NewerDatabase)),
            ("profile busy", true, host(Phase::Failed, Some("profile_busy")), true, Some(Failed)),
            ("socket path", true, host(Phase::Failed, Some("socket_path")), true, Some(Failed)),
            ("failed, no reason", true, host(Phase::Failed, None), true, Some(Failed)),
            ("no space to update", true, host(Phase::Failed, Some("no_space")), true, Some(AdoptFailed)),
            ("update failed", true, host(Phase::Failed, Some("adoption_failed")), true, Some(AdoptFailed)),
            ("1.x data left alone", true, host(Phase::Failed, Some("legacy_profile")), true, Some(LegacyProfile)),
        ];
        for (name, installed, published, profile, expected) in rows {
            assert_eq!(
                client_blocked(installed, &published, profile),
                expected,
                "{name}"
            );
        }
        // Ratspeak's gate reads it by this name (`host_state.js`).
        assert_eq!(Superseded.name(), SUPERSEDED);
    }
}
