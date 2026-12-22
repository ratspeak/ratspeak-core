//! Standalone Ratspeak handing its profile to Ratspeak Core on iPhone and
//! iPad. Ratspeak stops its own host and stages its whole profile under the
//! network's data root, in `.handover-incoming/`, by renames ([`move_into`]);
//! `.complete`, written last, makes the staged profile the offer. A network
//! host with no identity takes it whole when it next starts ([`adopt`]), and
//! leaves its receipt only once it opened the profile ([`taken_whole`]); one
//! it cannot open goes back to the stage ([`put_back`]). One with identities
//! imports every staged identity beside its own ([`import_handover`]),
//! merging one it already has. Ratspeak waits for the receipt ([`receipt`])
//! before it deletes what is left of its own copy ([`release_private`]).
//! Every step is a rename or a file written whole, so a crash anywhere
//! resumes where it stopped.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratspeak_api::events;
use ratspeak_api::identity::{
    HandoverCode, HandoverImported, HandoverOffer, HandoverProgress, HandoverResult,
    OfferedIdentity,
};
use ratspeak_runtime::vault::seal::is_sealed_file;
use ratspeak_runtime::vault::stored::{self, StoredFiles};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::host::PROFILE_ENTRIES;
use crate::state::AppState;

/// Where Ratspeak stages its profile, under the network's data root.
pub const INCOMING: &str = ".handover-incoming";
/// Written last: the staged profile is complete and is the offer.
const COMPLETE: &str = ".complete";
/// Written once a network host commits to taking the profile whole: the
/// entries it takes.
const ADOPTING: &str = ".adopting";
/// A finished stage, renamed out of the way before it is deleted.
const FINISHED: &str = ".handover-finished";
/// The network's own empty profile, set aside while one is taken whole.
const REPLACED: &str = ".replaced";
/// Identities an import has taken so far.
const IMPORTED: &str = ".imported";
/// What a network host took, for Ratspeak's gate; in the network's data root.
pub const RECEIPT: &str = ".handover-received";
/// Written in the stage by a network host that cannot take it, for Ratspeak's gate.
const REFUSED: &str = ".refused";
/// Settings an identity keeps under its own key.
const IDENTITY_SETTINGS: [&str; 4] = [
    "identity_backup:",
    "trusted_link_hosts:",
    "used_propagation_nodes:",
    "pending_network_lifts:",
];

/// What a network host took from Ratspeak.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// The whole profile, settings included.
    pub whole: bool,
    /// The identities imported beside the network's own.
    #[serde(default)]
    pub identities: Vec<String>,
}

/// Stage `private`'s profile in `network_root` for Ratspeak Core to take.
/// Ratspeak's own host must have stopped. False when there is nothing to
/// move; true once the offer is complete, including when it already was.
pub fn move_into(private: &Path, network_root: &Path) -> io::Result<bool> {
    let incoming = network_root.join(INCOMING);
    if exists(&incoming.join(COMPLETE))? {
        return Ok(true);
    }
    let _lock = ProfileLock::take(private)?;
    let present = crate::host::profile_entries(private)?;
    let staged = staged_entries(&incoming)?;
    if present.is_empty() && staged.is_empty() {
        remove_empty(&incoming)?;
        return Ok(false);
    }
    fs::create_dir_all(&incoming)?;
    clear_partials(&incoming)?;
    for entry in PROFILE_ENTRIES {
        let source = private.join(entry);
        let target = incoming.join(entry);
        // A staged entry is whole: renamed, or copied under another name first.
        if exists(&target)? || !exists(&source)? {
            continue;
        }
        if let Err(error) = fs::rename(&source, &target) {
            if error.kind() != io::ErrorKind::CrossesDevices {
                return Err(error);
            }
            // Across volumes the copy is staged and the original stays until
            // the receipt.
            let partial = incoming.join(format!(".partial-{entry}"));
            copy_tree(&source, &partial, Keys::Same, &|_| true)?;
            fs::rename(&partial, &target)?;
        }
    }
    sync_dir(&incoming)?;
    write_durably(&incoming.join(COMPLETE), b"")?;
    Ok(true)
}

/// The staged profile's root, once its offer is complete.
pub fn staged_root(network_root: &Path) -> io::Result<Option<PathBuf>> {
    let incoming = network_root.join(INCOMING);
    Ok(exists(&incoming.join(COMPLETE))?.then_some(incoming))
}

/// Take a complete offer whole into `network_root`, which holds no identity;
/// before storage opens, under the profile's owner lock. True when it is
/// taken: once the host opened it, [`taken_whole`] leaves the receipt, and if
/// it cannot, [`put_back`] returns it to the stage. False when there is no
/// offer, or the network has identities and imports instead.
pub fn adopt(network_root: &Path) -> io::Result<bool> {
    remove_any(&network_root.join(FINISHED))?;
    let incoming = network_root.join(INCOMING);
    if !exists(&incoming.join(COMPLETE))? {
        return Ok(false);
    }
    let adopting = incoming.join(ADOPTING);
    let own_identities =
        || ratspeak_runtime::has_identity_material(&network_root.join(".ratspeak"));
    if exists(&adopting)? {
        // A host opened it and stopped before the stage went.
        if receipt(network_root)
            .ok()
            .flatten()
            .is_some_and(|taken| taken.whole)
        {
            let mut left = Vec::new();
            for entry in taking(&adopting)?.unwrap_or_default() {
                if exists(&incoming.join(entry))? {
                    left.push(entry);
                }
            }
            // A stage still holding what the take recorded is not the one the receipt is for.
            if left.is_empty() {
                finish_stage(network_root)?;
            } else {
                tracing::warn!(
                    reason = "receipt_beside_stage",
                    entries = left.len(),
                    "a staged profile waits beside a receipt; it is left as it is"
                );
            }
            return Ok(false);
        }
        // Whatever is left of an earlier take, the profile here with
        // identities is never set aside for a staged one.
        if exists(&incoming.join(".ratspeak"))? && own_identities() {
            tracing::warn!(
                reason = "stale_adoption",
                "a staged profile waits beside identities; it is imported instead"
            );
            fs::remove_file(&adopting)?;
            sync_dir(&incoming)?;
            return Ok(false);
        }
    } else {
        if own_identities() {
            return Ok(false);
        }
        // A profile a newer build wrote waits for an update, and this host
        // keeps serving its own.
        if let Err(error) = crate::db::refuse_newer_database(&incoming)
            && crate::host::is_newer_schema(&error)
        {
            tracing::warn!(
                reason = "newer_schema",
                "the handed-over profile needs an update"
            );
            let refusal = Refusal {
                reason: "newer_schema".into(),
                schema: crate::db::adoption::stored_schema(&incoming).ok().flatten(),
                supported: Some(crate::db::adoption::CURRENT_SCHEMA),
            };
            let bytes = serde_json::to_vec(&refusal).map_err(io::Error::other)?;
            write_durably(&incoming.join(REFUSED), &bytes)?;
            return Ok(false);
        }
        let taking = serde_json::to_vec(&staged_entries(&incoming)?).map_err(io::Error::other)?;
        write_durably(&adopting, &taking)?;
    }
    forget_keys(network_root, &incoming);
    let replaced = incoming.join(REPLACED);
    fs::create_dir_all(&replaced)?;
    for entry in PROFILE_ENTRIES {
        let staged = incoming.join(entry);
        if !exists(&staged)? {
            continue;
        }
        let target = network_root.join(entry);
        if exists(&target)? {
            let aside = replaced.join(entry);
            remove_any(&aside)?;
            fs::rename(&target, &aside)?;
        }
        fs::rename(&staged, &target)?;
    }
    sync_dir(network_root)?;
    sync_dir(&incoming)?;
    Ok(true)
}

/// The host opened and serves the profile [`adopt`] took: the receipt, for
/// Ratspeak to release its copy, then the stage goes.
pub fn taken_whole(network_root: &Path) -> io::Result<()> {
    finish(
        network_root,
        &Receipt {
            whole: true,
            identities: Vec::new(),
        },
    )
}

/// The host could not open the profile [`adopt`] took: it goes back to the
/// stage and the network's own entries back in place, so the offer stands as
/// Ratspeak left it, with no receipt, for the next start to try again.
pub fn put_back(network_root: &Path) -> io::Result<()> {
    let incoming = network_root.join(INCOMING);
    let adopting = incoming.join(ADOPTING);
    let Some(taken) = taking(&adopting)? else {
        return Ok(());
    };
    forget_keys(network_root, &incoming);
    for entry in taken {
        let (live, staged) = (network_root.join(entry), incoming.join(entry));
        if exists(&live)? && !exists(&staged)? {
            fs::rename(&live, &staged)?;
        }
    }
    let replaced = incoming.join(REPLACED);
    for entry in PROFILE_ENTRIES {
        let (aside, live) = (replaced.join(entry), network_root.join(entry));
        if exists(&aside)? && !exists(&live)? {
            fs::rename(&aside, &live)?;
        }
    }
    sync_dir(network_root)?;
    remove_any(&replaced)?;
    fs::remove_file(&adopting)?;
    sync_dir(&incoming)
}

/// The profiles under these roots are about to change places.
fn forget_keys(network_root: &Path, incoming: &Path) {
    for root in [network_root, incoming] {
        ratspeak_vault::opened::forget(&root.join(".ratspeak"));
    }
}

/// The entries a take recorded in `adopting`; `None` without one.
fn taking(adopting: &Path) -> io::Result<Option<Vec<&'static str>>> {
    match fs::read(adopting) {
        // Written empty by Ratspeak Core 1.0.0: it took every entry there was.
        Ok(bytes) => Ok(Some(
            serde_json::from_slice::<Vec<String>>(&bytes)
                .map(|names| {
                    PROFILE_ENTRIES
                        .into_iter()
                        .filter(|entry| names.iter().any(|name| name == entry))
                        .collect()
                })
                .unwrap_or_else(|_| PROFILE_ENTRIES.to_vec()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Why a network host left a complete offer staged: Ratspeak's profile is
/// newer than it opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub reason: String,
    #[serde(default)]
    pub schema: Option<i64>,
    #[serde(default)]
    pub supported: Option<i64>,
}

/// The refusal a network host left in the stage, if it left one.
pub fn refusal(network_root: &Path) -> Option<Refusal> {
    let bytes = fs::read(network_root.join(INCOMING).join(REFUSED)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// What Ratspeak tells Ratspeak Core of its own profile, read without a host
/// and without writing: no keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub schema: Option<i64>,
    /// In use first.
    pub identities: Vec<SummaryIdentity>,
    /// The identity in use's saved connections an embedded host holds
    /// (`kind` is the config group, or `ble_peer`), and those it keeps.
    pub paused: Vec<(String, String)>,
    pub staying: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SummaryIdentity {
    pub hash: String,
    pub name: String,
    pub lxmf_address: String,
    pub messages: u64,
    pub contacts: u64,
    pub in_use: bool,
}

/// [`Summary`] of the profile under `root`; empty without a database.
pub fn summary(root: &Path) -> io::Result<Summary> {
    let database = root.join(".ratspeak").join("ratspeak.db");
    if !exists(&database)? {
        return Ok(Summary::default());
    }
    let schema = crate::db::adoption::stored_schema(root).map_err(io::Error::other)?;
    let connection =
        crate::db::cipher::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(io::Error::other)?;
    let staged = staged_identities_in(&connection, "main").map_err(io::Error::other)?;
    // A table an older profile lacks counts nothing.
    let counted = |sql: &str, hash: &str| count(&connection, sql, hash).unwrap_or(0);
    let identities: Vec<SummaryIdentity> = staged
        .into_iter()
        .map(|staged| SummaryIdentity {
            messages: counted(
                "SELECT COUNT(*) FROM messages WHERE identity_id = ?1",
                &staged.hash,
            ),
            contacts: counted(
                "SELECT COUNT(*) FROM contacts WHERE identity_id = ?1",
                &staged.hash,
            ),
            hash: staged.hash,
            name: staged.display_name,
            lxmf_address: staged.lxmf_hash,
            in_use: staged.in_use,
        })
        .collect();
    let (paused, staying) = identities
        .iter()
        .find(|identity| identity.in_use)
        .map(|identity| connections(root, &identity.hash, &connection))
        .unwrap_or_default();
    Ok(Summary {
        schema,
        identities,
        paused,
        staying,
    })
}

/// The in-use identity's saved connections, as [`Summary`] lists them.
fn connections(
    root: &Path,
    hash: &str,
    connection: &Connection,
) -> (Vec<(String, String)>, Vec<String>) {
    let own = identity_dir(root, hash).join("reticulum");
    let config_dir = if own.join("config").exists() {
        own
    } else {
        root.join(".ratspeak").join("reticulum")
    };
    let ifaces = ratspeak_runtime::rns_config::get_all_interfaces(&config_dir);
    let profile = crate::profile::Profile::Embedded;
    let mut paused: Vec<(String, String)> = profile
        .held_interfaces()
        .into_iter()
        .flat_map(|group| {
            ratspeak_runtime::profile::held_names(&ifaces, &[group])
                .into_iter()
                .map(move |name| (group.to_owned(), name))
        })
        .collect();
    let ble_on = connection
        .query_row(
            "SELECT value FROM settings WHERE key = 'ble_peer_enabled'",
            [],
            |row| row.get::<_, String>(0),
        )
        .is_ok_and(|value| value == "1");
    if ble_on {
        paused.insert(0, ("ble_peer".to_owned(), "Bluetooth Peer".to_owned()));
    }
    let staying =
        ratspeak_runtime::profile::held_names(&ifaces, &["tcp_client", "backbone_client"]);
    (paused, staying)
}

/// What the network last took, until Ratspeak clears it.
pub fn receipt(network_root: &Path) -> io::Result<Option<Receipt>> {
    match fs::read(network_root.join(RECEIPT)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Ratspeak read the receipt and released its copy.
pub fn clear_receipt(network_root: &Path) -> io::Result<()> {
    match fs::remove_file(network_root.join(RECEIPT)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Delete what is left of Ratspeak's own profile once the network holds a
/// receipt: entries a move across volumes copied rather than renamed.
pub fn release_private(private: &Path, network_root: &Path) -> io::Result<()> {
    if receipt(network_root)?.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Ratspeak Core has not taken the profile yet",
        ));
    }
    let _lock = ProfileLock::take(private)?;
    for entry in crate::host::profile_entries(private)? {
        remove_any(&private.join(entry))?;
    }
    Ok(())
}

/// The receipt first, then the staged profile goes.
fn finish(network_root: &Path, receipt: &Receipt) -> io::Result<()> {
    let bytes = serde_json::to_vec(receipt).map_err(io::Error::other)?;
    write_durably(&network_root.join(RECEIPT), &bytes)?;
    finish_stage(network_root)
}

/// Renamed away whole first, so no part of a finished stage reads as an offer.
fn finish_stage(network_root: &Path) -> io::Result<()> {
    let finished = network_root.join(FINISHED);
    remove_any(&finished)?;
    match fs::rename(network_root.join(INCOMING), &finished) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    sync_dir(network_root)?;
    // An import leaves the staged profile here, a whole take the empty one it replaced.
    let live = network_root.join(".ratspeak");
    for left in [
        finished.join(".ratspeak"),
        finished.join(REPLACED).join(".ratspeak"),
    ] {
        ratspeak_vault::opened::discard(&left, &live);
    }
    remove_any(&finished)
}

/// The profile entries an earlier, interrupted stage already moved.
fn staged_entries(incoming: &Path) -> io::Result<Vec<&'static str>> {
    match fs::metadata(incoming) {
        Ok(_) => crate::host::profile_entries(incoming),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn clear_partials(incoming: &Path) -> io::Result<()> {
    for entry in fs::read_dir(incoming)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(".partial-") {
            remove_any(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_empty(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Windows flushes only through a handle that may write; elsewhere a copied
/// key may be read-only.
fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let file = fs::OpenOptions::new().write(true).open(path)?;
    #[cfg(not(windows))]
    let file = fs::File::open(path)?;
    file.sync_all()
}

/// Written to a sibling, synced, then renamed into place.
fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?
        .to_string_lossy();
    let temp = path.with_file_name(format!("{name}.writing"));
    let mut file = fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

/// Whose key a copied tree's sealed files are under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keys {
    /// The profile's own, which goes with it.
    Same,
    /// This profile's: each is opened and sealed again.
    Ours,
}

/// A copy of `source` at `target`, files synced, keeping only what `keep`
/// accepts (by path relative to `source`). SQLite rebuilds a WAL's index, so
/// no `-shm` is copied; links are refused.
fn copy_tree(
    source: &Path,
    target: &Path,
    keys: Keys,
    keep: &dyn Fn(&Path) -> bool,
) -> io::Result<()> {
    fn walk(
        root: &Path,
        source: &Path,
        target: &Path,
        keys: Keys,
        keep: &dyn Fn(&Path) -> bool,
    ) -> io::Result<()> {
        let meta = fs::symlink_metadata(source)?;
        let relative = source.strip_prefix(root).unwrap_or(source);
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is a link", relative.display()),
            ));
        }
        if !keep(relative) {
            return Ok(());
        }
        if meta.is_dir() {
            fs::create_dir_all(target)?;
            fs::set_permissions(target, meta.permissions())?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                walk(
                    root,
                    &entry.path(),
                    &target.join(entry.file_name()),
                    keys,
                    keep,
                )?;
            }
            sync_dir(target)
        } else if source.to_string_lossy().ends_with("-shm") {
            Ok(())
        } else if keys == Keys::Ours && is_sealed_file(source)? {
            stored::carry(source, target)
        } else {
            fs::copy(source, target)?;
            sync_file(target)
        }
    }
    remove_any(target)?;
    walk(source, source, target, keys, keep)
}

/// The profile's owner lock, for as long as this lives: a host serving the
/// profile, in this process or another, refuses the move.
struct ProfileLock(fs::File);

impl ProfileLock {
    fn take(root: &Path) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(ratspeak_ipc::OWNER_LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "a host is serving this profile",
            )),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// --- Importing beside the network's own identities ---

/// A staged identity, as the offer lists it.
struct Staged {
    hash: String,
    lxmf_hash: String,
    display_name: String,
    in_use: bool,
}

fn staged_database(incoming: &Path) -> PathBuf {
    incoming.join(".ratspeak").join("ratspeak.db")
}

fn identity_dir(root: &Path, hash: &str) -> PathBuf {
    root.join(".ratspeak").join("identities").join(hash)
}

/// The network's database with the staged one attached as `staged`, for one
/// job; it is detached again whatever the job did.
fn with_staged<T>(
    state: &AppState,
    incoming: &Path,
    job: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T, String> {
    let connection = state.db.get().map_err(|error| error.to_string())?;
    let staged = staged_database(incoming);
    crate::db::cipher::attach(&connection, &staged, "staged").map_err(|error| error.to_string())?;
    let outcome = job(&connection);
    let _ = connection.execute_batch("DETACH DATABASE staged");
    outcome.map_err(|error| error.to_string())
}

fn staged_identities(connection: &Connection) -> rusqlite::Result<Vec<Staged>> {
    staged_identities_in(connection, "staged")
}

fn staged_identities_in(connection: &Connection, schema: &str) -> rusqlite::Result<Vec<Staged>> {
    let mut statement = connection.prepare(&format!(
        "SELECT hash, COALESCE(lxmf_hash, ''), COALESCE(display_name, ''), COALESCE(is_active, 0)
         FROM {schema}.identities ORDER BY is_active DESC, last_used DESC, hash"
    ))?;
    statement
        .query_map([], |row| {
            Ok(Staged {
                hash: row.get(0)?,
                lxmf_hash: row.get(1)?,
                display_name: row.get(2)?,
                in_use: row.get::<_, i64>(3)? != 0,
            })
        })?
        .collect()
}

fn count(connection: &Connection, sql: &str, hash: &str) -> rusqlite::Result<u64> {
    connection.query_row(sql, params![hash], |row| {
        row.get::<_, i64>(0).map(|n| n as u64)
    })
}

fn imported(incoming: &Path) -> BTreeSet<String> {
    fs::read(incoming.join(IMPORTED))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// What Ratspeak staged, for the network app's confirmation.
pub fn offer(state: &AppState) -> Result<HandoverOffer, AppError> {
    let root = &state.config.data_root;
    let Some(incoming) =
        staged_root(root).map_err(|error| AppError::internal(error.to_string()))?
    else {
        return Ok(HandoverOffer::default());
    };
    let takes_whole = !ratspeak_runtime::has_identity_material(&root.join(".ratspeak"));
    let done = imported(&incoming);
    let identities = with_staged(state, &incoming, |connection| {
        let mut offered = Vec::new();
        for staged in staged_identities(connection)? {
            let hash = staged.hash.as_str();
            let here = connection
                .query_row(
                    "SELECT 1 FROM main.identities WHERE hash = ?1",
                    params![hash],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            let dir = identity_dir(&incoming, hash);
            offered.push(OfferedIdentity {
                messages: count(
                    connection,
                    "SELECT COUNT(*) FROM staged.messages WHERE identity_id = ?1",
                    hash,
                )?,
                contacts: count(
                    connection,
                    "SELECT COUNT(*) FROM staged.contacts WHERE identity_id = ?1",
                    hash,
                )?,
                adds_messages: count(
                    connection,
                    "SELECT COUNT(*) FROM staged.messages s WHERE s.identity_id = ?1 AND NOT EXISTS
                     (SELECT 1 FROM main.messages m WHERE m.identity_id = ?1 AND m.id = s.id)",
                    hash,
                )?,
                adds_contacts: count(
                    connection,
                    "SELECT COUNT(*) FROM staged.contacts s WHERE s.identity_id = ?1 AND NOT EXISTS
                     (SELECT 1 FROM main.contacts c WHERE c.identity_id = ?1 AND c.dest_hash = s.dest_hash)",
                    hash,
                )?,
                protected: dir.join("identity.enc").exists(),
                hardware: dir.join("identity.hwid").exists(),
                imported: done.contains(hash),
                identity_hash: staged.hash,
                lxmf_address: staged.lxmf_hash,
                display_name: staged.display_name,
                in_use: staged.in_use,
                here,
            });
        }
        Ok(offered)
    })
    .map_err(|error| AppError::new("unreadable", error))?;
    Ok(HandoverOffer {
        staged: true,
        takes_whole,
        identities,
    })
}

/// Import every staged identity beside this host's own, merging one already
/// here, as a transition of the identity lifecycle. A failed one stays staged
/// for another try; once all are in, the receipt is written and the staged
/// profile goes.
pub async fn import_handover(
    state: &Arc<AppState>,
    switch_to: bool,
) -> Result<HandoverImported, AppError> {
    let root = state.config.data_root.clone();
    let incoming = staged_root(&root)
        .map_err(|error| AppError::internal(error.to_string()))?
        .ok_or_else(|| AppError::not_found("Ratspeak has handed nothing over."))?;
    if !ratspeak_runtime::has_identity_material(&root.join(".ratspeak")) {
        return Err(AppError::conflict(
            "Restart Ratspeak Core to take Ratspeak's profile whole.",
        ));
    }
    let lifecycle = state.identity_switch_lock.lock_owned().await;
    // The staged database is brought to this build's schema first.
    let staged_root = incoming.clone();
    let migrated = tokio::task::spawn_blocking(move || {
        // A newer stage is refused as such; adoption would only say it failed.
        crate::db::adoption::legacy_schema(&staged_root)?;
        // A 1.x stage goes through adoption's checked transaction first.
        crate::db::adoption::adopt(&staged_root, &mut |_| {})?;
        let pool = crate::db::init_pool(&staged_root)?;
        crate::db::init_schema(&pool)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await
    .map_err(|_| AppError::internal("the staged profile's schema task panicked"))?;
    let worker = Arc::clone(state);
    let listed = {
        let incoming = incoming.clone();
        tokio::task::spawn_blocking(move || with_staged(&worker, &incoming, staged_identities))
            .await
            .map_err(|_| AppError::internal("the staged profile's read panicked"))?
            .map_err(|error| AppError::new("unreadable", error))?
    };
    let mut done = imported(&incoming);
    let active = crate::helpers::active_identity_id(state);
    let mut results = Vec::new();
    for staged in &listed {
        let hash = staged.hash.clone();
        if done.contains(&hash) {
            continue;
        }
        let (code, detail) = match &migrated {
            Err(error) if crate::host::is_newer_schema(error) => {
                (HandoverCode::Newer, Some(error.to_string()))
            }
            Err(error) => (HandoverCode::Unreadable, Some(error.to_string())),
            Ok(()) => import_one(state, &incoming, &hash, hash == active).await,
        };
        if matches!(code, HandoverCode::Added | HandoverCode::Merged) {
            done.insert(hash.clone());
            let bytes = serde_json::to_vec(&done).map_err(|e| AppError::internal(e.to_string()))?;
            write_durably(&incoming.join(IMPORTED), &bytes)
                .map_err(|error| AppError::internal(error.to_string()))?;
        }
        results.push(HandoverResult {
            identity_hash: hash,
            result: code,
            detail,
        });
    }
    let received = listed.iter().all(|staged| done.contains(&staged.hash));
    if received {
        let receipt = Receipt {
            whole: false,
            identities: listed.iter().map(|staged| staged.hash.clone()).collect(),
        };
        let root = root.clone();
        tokio::task::spawn_blocking(move || finish(&root, &receipt))
            .await
            .map_err(|_| AppError::internal("the hand-over receipt task panicked"))?
            .map_err(|error| AppError::internal(error.to_string()))?;
    }
    let mut switched = None;
    let chosen = listed
        .iter()
        .find(|staged| staged.in_use)
        .map(|staged| staged.hash.clone())
        .filter(|hash| switch_to && done.contains(hash) && *hash != active);
    if let Some(hash) = chosen {
        crate::commands::identity::switch_identity_session_held(
            Arc::clone(state),
            hash.clone(),
            &lifecycle,
        )
        .await?;
        switched = Some(hash);
    }
    Ok(HandoverImported {
        results,
        switched,
        received,
    })
}

async fn import_one(
    state: &Arc<AppState>,
    incoming: &Path,
    hash: &str,
    is_active: bool,
) -> (HandoverCode, Option<String>) {
    let lookup = hash.to_owned();
    let here = crate::db::spawn_db(state.db.clone(), move |pool| {
        crate::db::get_identity(&pool, &lookup).is_some()
    })
    .await
    .unwrap_or(false);
    let total = {
        let worker = Arc::clone(state);
        let incoming = incoming.to_owned();
        let hash = hash.to_owned();
        tokio::task::spawn_blocking(move || {
            with_staged(&worker, &incoming, |connection| {
                Ok(count(
                    connection,
                    "SELECT COUNT(*) FROM staged.messages WHERE identity_id = ?1",
                    &hash,
                )? + count(
                    connection,
                    "SELECT COUNT(*) FROM staged.contacts WHERE identity_id = ?1",
                    &hash,
                )?)
            })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0)
    };
    let progress = |done: u64, result: Option<HandoverCode>| {
        state.emit::<events::HandoverProgress>(&HandoverProgress {
            identity_hash: hash.to_owned(),
            done,
            total,
            result,
        });
    };
    progress(0, None);
    // The running identity's router holds its tickets and ratchets.
    if here
        && is_active
        && let Err(error) = crate::shutdown_rns_lxmf(state).await
    {
        progress(0, Some(HandoverCode::Failed));
        return (HandoverCode::Failed, Some(error.to_string()));
    }
    let worker = Arc::clone(state);
    let staged = incoming.to_owned();
    let identity = hash.to_owned();
    let outcome = tokio::task::spawn_blocking(move || {
        if here {
            merge_identity(&worker, &staged, &identity).map(|()| HandoverCode::Merged)
        } else {
            add_identity(&worker, &staged, &identity).map(|()| HandoverCode::Added)
        }
    })
    .await
    .unwrap_or_else(|_| Err(Failed::Other("the import task panicked".into())));
    if here && is_active {
        let _ = ratspeak_runtime::restart_rns_lxmf_locked(state).await;
    }
    let (code, detail) = match outcome {
        Ok(code) => (code, None),
        Err(failed) => {
            tracing::warn!(reason = failed.reason(), "an identity was not imported");
            (failed.code(), Some(failed.detail()))
        }
    };
    progress(total, Some(code));
    (code, detail)
}

/// Why one identity's import stopped.
enum Failed {
    Io(io::Error),
    Staged(String),
    Other(String),
}

impl Failed {
    fn code(&self) -> HandoverCode {
        match self {
            Self::Io(error) if is_no_space(error) => HandoverCode::NoSpace,
            Self::Staged(_) => HandoverCode::Unreadable,
            Self::Io(_) | Self::Other(_) => HandoverCode::Failed,
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Io(error) => error.to_string(),
            Self::Staged(detail) | Self::Other(detail) => detail.clone(),
        }
    }

    fn reason(&self) -> &'static str {
        match self.code() {
            HandoverCode::NoSpace => "no_space",
            HandoverCode::Unreadable => "unreadable",
            _ => "failed",
        }
    }
}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn is_no_space(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull
        || error
            .raw_os_error()
            .is_some_and(|code| code == 28 /* ENOSPC */)
}

/// A new identity: its folder, its hub key, its shared attachments, then its
/// rows in one transaction.
fn add_identity(state: &AppState, incoming: &Path, hash: &str) -> Result<(), Failed> {
    let root = &state.config.data_root;
    let ratspeak = root.join(".ratspeak");
    let identities = ratspeak.join("identities");
    let target = identities.join(hash);
    let pending = identities.join(format!("{hash}.import-pending"));
    if exists(&target)? {
        if !exists(&pending)? {
            return Err(Failed::Other("an identity folder is already here".into()));
        }
        // An earlier import of it stopped before its rows were written.
        remove_any(&target)?;
        remove_any(&identities.join(format!("{hash}.namespace-ready")))?;
    }
    let source = identity_dir(incoming, hash);
    if !source.is_dir() {
        return Err(Failed::Staged("its folder is missing".into()));
    }
    let copying = identities.join(format!(".import-{hash}"));
    copy_tree(&source, &copying, Keys::Ours, &|relative| {
        relative.components().next().is_none_or(|first| {
            // Attachments follow by name, below.
            first.as_os_str() != "cache" && first.as_os_str() != "files"
        })
    })?;
    write_durably(&pending, b"")?;
    fs::rename(&copying, &target)?;
    ratspeak_runtime::lxmf::adopt_identity_namespace(&ratspeak, hash)?;
    let hub_key = format!("hub_identity_{hash}");
    let staged_hub = incoming.join(".ratspeak/channel_hub").join(&hub_key);
    if staged_hub.is_file() {
        let hubs = ratspeak.join("channel_hub");
        fs::create_dir_all(&hubs)?;
        stored::carry(&staged_hub, &hubs.join(&hub_key))?;
    }
    copy_rows(state, incoming, hash)?;
    files_arrived(state, incoming, hash)?;
    remove_any(&pending)?;
    Ok(())
}

/// Where an identity's stored files can be: its own folder, or the shared one
/// from before identities kept their own.
fn file_homes(root: &Path, hash: &str) -> [PathBuf; 2] {
    [
        identity_dir(root, hash).join("files"),
        root.join(".ratspeak/files"),
    ]
}

pub(crate) fn has_file(root: &Path, hash: &str, name: &str) -> bool {
    file_homes(root, hash)
        .iter()
        .any(|dir| StoredFiles::at(dir).is_ok_and(|files| files.contains(name)))
}

pub(crate) fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != ".." && name != "."
}

/// The stored names the staged messages of `hash` give their files.
fn staged_file_names(connection: &Connection, hash: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT attachment_stored_name, image_stored_name, audio_stored_name
         FROM staged.messages WHERE identity_id = ?1",
    )?;
    let names = statement
        .query_map(params![hash], |row| {
            Ok([
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ])
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names
        .into_iter()
        .flatten()
        .flatten()
        .filter(|name| plain_name(name))
        .collect())
}

/// A private file from the staged profile, kept as this one keeps its own.
fn copy_file(source: &Path, target: &Path) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    stored::carry(source, target)
}

/// Each named file the copy holds and this profile lacks, to the same home;
/// none of this profile's own is replaced.
fn copy_missing_files(
    state: &AppState,
    incoming: &Path,
    hash: &str,
    names: &[String],
) -> io::Result<()> {
    let root = &state.config.data_root;
    for name in names {
        if has_file(root, hash, name) {
            continue;
        }
        for (source, target) in file_homes(incoming, hash)
            .iter()
            .zip(file_homes(root, hash))
        {
            let mut held = match StoredFiles::at(source)?.open(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                held => held?,
            };
            fs::create_dir_all(&target)?;
            StoredFiles::at(&target)?.write(name, &mut held)?;
            break;
        }
    }
    Ok(())
}

/// Every file the copy's messages name and it holds is here too; Ratspeak
/// deletes its copy on the strength of this.
fn files_arrived(state: &AppState, incoming: &Path, hash: &str) -> Result<(), Failed> {
    let names = with_staged(state, incoming, |connection| {
        staged_file_names(connection, hash)
    })
    .map_err(Failed::Staged)?;
    let root = &state.config.data_root;
    let missing = names
        .iter()
        .filter(|name| has_file(incoming, hash, name) && !has_file(root, hash, name))
        .count();
    if missing > 0 {
        return Err(Failed::Other(format!(
            "{missing} attachment files did not arrive"
        )));
    }
    Ok(())
}

fn copy_rows(state: &AppState, incoming: &Path, hash: &str) -> Result<(), Failed> {
    let shared_files = with_staged(state, incoming, |connection| {
        connection.execute_batch("BEGIN IMMEDIATE; PRAGMA defer_foreign_keys = ON;")?;
        let copied = (|| {
            copy_table(connection, "identities", "hash", hash, false)?;
            connection.execute(
                "UPDATE main.identities SET is_active = 0 WHERE hash = ?1",
                params![hash],
            )?;
            for table in identity_tables(connection)? {
                match table.as_str() {
                    // Kept by a trigger on history; remapped below.
                    "channel_history_room_usage" | "channel_history" | "channel_room_state" => {}
                    _ => {
                        copy_table(connection, &table, "identity_id", hash, false)?;
                    }
                }
            }
            copy_channel_history(connection, hash, false)?;
            rehome_archive_paths(connection, state, hash)?;
            copy_identity_settings(connection, hash)?;
            staged_file_names(connection, hash)
        })();
        match copied {
            Ok(names) => connection.execute_batch("COMMIT").map(|()| names),
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
    .map_err(Failed::Other)?;
    crate::db::note_identity_tables_changed();
    // Attachments from before identities kept their own files.
    copy_missing_files(state, incoming, hash, &shared_files)?;
    Ok(())
}

/// Archive paths the copy recorded, moved under this profile's identity folder.
fn rehome_archive_paths(
    connection: &Connection,
    state: &AppState,
    hash: &str,
) -> rusqlite::Result<()> {
    let ours = format!(
        "{}/",
        identity_dir(&state.config.data_root, hash).to_string_lossy()
    );
    let marker = format!("/.ratspeak/identities/{hash}/");
    for (table, column) in [
        ("lxmf_inbound_effects", "archive_path"),
        ("lxmf_deleted_artifacts", "path"),
    ] {
        connection.execute(
            &format!(
                "UPDATE main.{table} SET {column} = ?2 || substr({column}, instr({column}, ?3) + length(?3))
                 WHERE identity_id = ?1 AND instr({column}, ?3) > 0"
            ),
            params![hash, ours, marker],
        )?;
    }
    Ok(())
}

fn copy_identity_settings(connection: &Connection, hash: &str) -> rusqlite::Result<()> {
    for prefix in IDENTITY_SETTINGS {
        connection.execute(
            "INSERT OR IGNORE INTO main.settings (key, value)
             SELECT key, value FROM staged.settings WHERE key = ?1",
            params![format!("{prefix}{hash}")],
        )?;
    }
    Ok(())
}

/// Tables that keep an identity's rows, by their `identity_id` column.
fn identity_tables(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT name FROM main.sqlite_master WHERE type = 'table'
         AND name NOT LIKE 'sqlite_%' AND sql NOT LIKE 'CREATE VIRTUAL%' ORDER BY name",
    )?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut tables = Vec::new();
    for name in names {
        if columns(connection, "main", &name)?
            .iter()
            .any(|(column, _)| column == "identity_id")
        {
            tables.push(name);
        }
    }
    Ok(tables)
}

/// A table's columns, and whether each is its rowid (renumbered on copy).
fn columns(
    connection: &Connection,
    schema: &str,
    table: &str,
) -> rusqlite::Result<Vec<(String, bool)>> {
    let mut statement = connection.prepare(&format!("PRAGMA {schema}.table_info(\"{table}\")"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let keys = rows.iter().filter(|(_, _, pk)| *pk > 0).count();
    Ok(rows
        .into_iter()
        .map(|(name, kind, pk)| {
            let rowid = keys == 1 && pk == 1 && kind.eq_ignore_ascii_case("INTEGER");
            (name, rowid)
        })
        .collect())
}

/// The columns both databases have, but the rowid.
fn shared_columns(connection: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let staged: BTreeSet<String> = columns(connection, "staged", table)?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    Ok(columns(connection, "main", table)?
        .into_iter()
        .filter(|(name, rowid)| !rowid && staged.contains(name))
        .map(|(name, _)| format!("\"{name}\""))
        .collect())
}

/// Copy `table`'s rows whose `key` is `hash`; with `or_ignore`, rows already
/// here stay as they are. Returns how many were copied.
fn copy_table(
    connection: &Connection,
    table: &str,
    key: &str,
    hash: &str,
    or_ignore: bool,
) -> rusqlite::Result<usize> {
    let columns = shared_columns(connection, table)?;
    if columns.is_empty() {
        return Ok(0);
    }
    let columns = columns.join(", ");
    let verb = if or_ignore {
        "INSERT OR IGNORE"
    } else {
        "INSERT"
    };
    connection.execute(
        &format!(
            "{verb} INTO main.\"{table}\" ({columns}) SELECT {columns} FROM staged.\"{table}\" WHERE \"{key}\" = ?1"
        ),
        params![hash],
    )
}

/// History takes new sequence numbers here, so each room's read position is
/// carried over to the matching one. A merge keeps the lines and rooms already
/// here as they are.
fn copy_channel_history(connection: &Connection, hash: &str, merge: bool) -> rusqlite::Result<()> {
    let columns: Vec<String> = shared_columns(connection, "channel_history")?;
    let list = columns.join(", ");
    let mut read = connection.prepare(&format!(
        "SELECT sequence, {list} FROM staged.channel_history WHERE identity_id = ?1 ORDER BY sequence"
    ))?;
    let placeholders = vec!["?"; columns.len()].join(", ");
    let verb = if merge { "INSERT OR IGNORE" } else { "INSERT" };
    let mut write = connection.prepare(&format!(
        "{verb} INTO main.channel_history ({list}) VALUES ({placeholders})"
    ))?;
    let mut sequences = Vec::new();
    let mut rows = read.query(params![hash])?;
    while let Some(row) = rows.next()? {
        let old: i64 = row.get(0)?;
        let values = (1..=columns.len())
            .map(|index| row.get::<_, rusqlite::types::Value>(index))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if write.execute(params_from_iter(values))? > 0 {
            sequences.push((old, connection.last_insert_rowid()));
        }
    }
    let mut new_rooms = connection.prepare(
        "SELECT hub_destination_hash, room_name, last_read_sequence FROM staged.channel_room_state s
         WHERE identity_id = ?1 AND NOT EXISTS (SELECT 1 FROM main.channel_room_state m
           WHERE m.identity_id = s.identity_id AND m.hub_destination_hash = s.hub_destination_hash
             AND m.room_name = s.room_name)",
    )?;
    let rooms = new_rooms
        .query_map(params![hash], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    copy_table(connection, "channel_room_state", "identity_id", hash, merge)?;
    for (hub, room, last_read) in rooms {
        let here = sequences
            .iter()
            .take_while(|(old, _)| *old <= last_read)
            .last()
            .map_or(0, |(_, new)| *new);
        connection.execute(
            "UPDATE main.channel_room_state SET last_read_sequence = ?4
             WHERE identity_id = ?1 AND hub_destination_hash = ?2 AND room_name = ?3",
            params![hash, hub, room, here],
        )?;
    }
    Ok(())
}

/// Threads new here keep their ids, which messages name, and take numbers
/// after this identity's own with that peer, since a number is never reused.
fn merge_threads(connection: &Connection, hash: &str) -> rusqlite::Result<()> {
    let columns = shared_columns(connection, "conversation_threads")?;
    let list = columns.join(", ");
    let picked = columns
        .iter()
        .map(|column| {
            if column == "\"number\"" {
                "?4"
            } else {
                column.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut new_threads = connection.prepare(
        "SELECT peer_hash, thread FROM staged.conversation_threads s
         WHERE identity_id = ?1 AND NOT EXISTS (SELECT 1 FROM main.conversation_threads m
           WHERE m.identity_id = s.identity_id AND m.peer_hash = s.peer_hash AND m.thread = s.thread)
         ORDER BY peer_hash, number",
    )?;
    let threads = new_threads
        .query_map(params![hash], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (peer, thread) in threads {
        let next: i64 = connection.query_row(
            "SELECT MAX(
               COALESCE((SELECT last_number FROM main.conversation_thread_counters
                 WHERE identity_id = ?1 AND peer_hash = ?2), 0),
               COALESCE((SELECT MAX(number) FROM main.conversation_threads
                 WHERE identity_id = ?1 AND peer_hash = ?2), 0)) + 1",
            params![hash, peer],
            |row| row.get(0),
        )?;
        connection.execute(
            &format!(
                "INSERT INTO main.conversation_threads ({list}) SELECT {picked}
                 FROM staged.conversation_threads WHERE identity_id = ?1 AND peer_hash = ?2 AND thread = ?3"
            ),
            params![hash, peer, thread, next],
        )?;
        connection.execute(
            "INSERT INTO main.conversation_thread_counters (identity_id, peer_hash, last_number)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (identity_id, peer_hash) DO UPDATE SET last_number = MAX(last_number, excluded.last_number)",
            params![hash, peer, next],
        )?;
    }
    Ok(())
}

/// Rows of `table` the copy has and this profile lacks, by the table's own
/// keys; a table keyed only by a rowid also by its `same` columns (every
/// shared one when empty), so a retry adds nothing twice.
fn merge_table(
    connection: &Connection,
    table: &str,
    hash: &str,
    only: &str,
    same: &[&str],
) -> rusqlite::Result<usize> {
    let shared = shared_columns(connection, table)?;
    if shared.is_empty() {
        return Ok(0);
    }
    let list = shared.join(", ");
    let rowid = columns(connection, "main", table)?
        .iter()
        .any(|(_, rowid)| *rowid);
    let unseen = if rowid {
        let matching = if same.is_empty() {
            shared.clone()
        } else {
            same.iter().map(|column| format!("\"{column}\"")).collect()
        };
        let equal = matching
            .iter()
            .map(|column| format!("m.{column} IS s.{column}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        format!(" AND NOT EXISTS (SELECT 1 FROM main.\"{table}\" m WHERE {equal})")
    } else {
        String::new()
    };
    connection.execute(
        &format!(
            "INSERT OR IGNORE INTO main.\"{table}\" ({list}) SELECT {list} FROM staged.\"{table}\" s
             WHERE s.identity_id = ?1{only}{unseen}"
        ),
        params![hash],
    )
}

/// An identity already here takes what its copy has and it lacks, as an add
/// would bring it, and never replaces a row or file of its own: the files its
/// messages name, its hub key, every identity table's rows by their keys
/// (history and threads renumbered), identity settings, outbound tickets with
/// the later expiry, and the copy's ratchet keys for decryption. Its keys,
/// PIN, name and stamp cost stay. The copy's pending deletions are not
/// carried: they would act on this profile's files.
fn merge_identity(state: &AppState, incoming: &Path, hash: &str) -> Result<(), Failed> {
    let ours = identity_dir(&state.config.data_root, hash);
    let theirs = identity_dir(incoming, hash);
    let marker = format!("/.ratspeak/identities/{hash}/");
    let (names, archives) = with_staged(state, incoming, |connection| {
        let mut statement = connection.prepare(
            "SELECT archive_path FROM staged.lxmf_inbound_effects s WHERE identity_id = ?1
             AND NOT EXISTS (SELECT 1 FROM main.lxmf_inbound_effects m
               WHERE m.identity_id = s.identity_id AND m.message_id = s.message_id)",
        )?;
        let archives = statement
            .query_map(params![hash], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((staged_file_names(connection, hash)?, archives))
    })
    .map_err(Failed::Staged)?;
    // Files first: a crash before the rows leaves only files nothing names.
    copy_missing_files(state, incoming, hash, &names)?;
    for archive in archives {
        let Some((_, relative)) = archive.split_once(&marker) else {
            continue;
        };
        let relative = Path::new(relative);
        let plain = relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        let (source, target) = (theirs.join(relative), ours.join(relative));
        if plain && source.is_file() && !exists(&target)? {
            copy_file(&source, &target)?;
        }
    }
    let hub_key = format!("hub_identity_{hash}");
    let staged_hub = incoming.join(".ratspeak/channel_hub").join(&hub_key);
    let hub = state
        .config
        .data_root
        .join(".ratspeak/channel_hub")
        .join(&hub_key);
    if staged_hub.is_file() && !exists(&hub)? {
        copy_file(&staged_hub, &hub)?;
    }
    with_staged(state, incoming, |connection| {
        connection.execute_batch("BEGIN IMMEDIATE; PRAGMA defer_foreign_keys = ON;")?;
        let merged = (|| {
            // A queued send only for a message new here: this copy of it may have settled.
            merge_table(
                connection,
                "lxmf_outbox",
                hash,
                " AND NOT EXISTS (SELECT 1 FROM main.messages m
                   WHERE m.identity_id = s.identity_id AND m.id = s.message_id)",
                &[],
            )?;
            for table in identity_tables(connection)? {
                match table.as_str() {
                    "lxmf_outbox" | "lxmf_deleted_artifacts" => {}
                    "channel_history_room_usage" | "channel_history" | "channel_room_state" => {}
                    "conversation_threads" | "conversation_thread_counters" => {}
                    "call_log" => {
                        merge_table(
                            connection,
                            &table,
                            hash,
                            "",
                            &["identity_id", "peer", "direction", "started_at"],
                        )?;
                    }
                    _ => {
                        merge_table(connection, &table, hash, "", &[])?;
                    }
                }
            }
            copy_channel_history(connection, hash, true)?;
            merge_threads(connection, hash)?;
            rehome_archive_paths(connection, state, hash)?;
            copy_identity_settings(connection, hash)
        })();
        match merged {
            Ok(()) => connection.execute_batch("COMMIT"),
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    })
    .map_err(Failed::Other)?;
    crate::db::note_identity_tables_changed();
    merge_tickets(
        &theirs.join("lxmf").join(lxmf_core::state_store::FILE_NAME),
        &ours.join("lxmf").join(lxmf_core::state_store::FILE_NAME),
    )?;
    if let Some(ring) = ratspeak_runtime::lxmf::read_ratchets(&theirs)
        .map_err(|error| Failed::Staged(error.to_string()))?
    {
        ratspeak_runtime::lxmf::merge_imported_ratchets(&ours, ring.private_keys())?;
    }
    files_arrived(state, incoming, hash)
}

fn merge_tickets(theirs: &Path, ours: &Path) -> Result<(), Failed> {
    use lxmf_core::state_store::{SqliteStateStore, StateStore};
    if !theirs.is_file() {
        return Ok(());
    }
    let staged = Connection::open_with_flags(theirs, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| Failed::Staged(error.to_string()))?;
    let tickets = staged
        .prepare("SELECT destination_hash, expires, ticket FROM tickets_outbound")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| Failed::Staged(error.to_string()))?;
    if let Some(parent) = ours.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut store =
        SqliteStateStore::open(ours).map_err(|error| Failed::Other(error.to_string()))?;
    for (destination, expires, ticket) in tickets {
        let (Ok(destination), Ok(ticket)) = (
            <[u8; 16]>::try_from(destination.as_slice()),
            <[u8; 16]>::try_from(ticket.as_slice()),
        ) else {
            continue;
        };
        let later = store
            .get_outbound_ticket_expiry(&destination)
            .map_err(|error| Failed::Other(error.to_string()))?
            .is_none_or(|kept| expires > kept);
        if later {
            store
                .remember_ticket(&destination, expires, &ticket)
                .map_err(|error| Failed::Other(error.to_string()))?;
        }
    }
    Ok(())
}
