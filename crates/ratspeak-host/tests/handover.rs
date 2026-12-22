//! Standalone Ratspeak's profile handed to Ratspeak Core: staged by
//! renames, taken whole by a network with no identity, or imported beside the
//! network's own identities with a duplicate merged; every step resumable.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::time::Duration;

use lxmf_core::state_store::{SqliteStateStore, StateStore};
use ratspeak_api::identity::{GetHandover, HandoverCode, ImportHandover};
use ratspeak_host::embedded::{self, EmbeddedHost, Phase};
use ratspeak_host::host::{Host, PROFILE_ENTRIES};
use ratspeak_host::profile_move::{self, INCOMING, RECEIPT};
use ratspeak_host::vault::opened;
use ratspeak_host::vault::stored::{self, StoredFiles};
use ratspeak_host::{HostLimits, HostOptions};
use ratspeak_ipc::Endpoint;
use ratspeak_ipc_client::{ClientKind, HostClient, Incoming, codes};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(60);

/// The runtime and the vault are process-wide, so hosts with identities take turns.
static RUNTIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A profile as a host leaves it, without starting one: an identity's key.
fn fake_profile(root: &Path, identity: &str) {
    let dir = root.join(".ratspeak/identities").join(identity);
    fs::create_dir_all(dir.join("lxmf")).unwrap();
    fs::write(dir.join("identity"), [7u8; 64]).unwrap();
    fs::write(root.join(".ratspeak/ratspeak.db"), b"db").unwrap();
    fs::write(root.join(".ratspeak-namespace-ready"), b"ready").unwrap();
    fs::write(root.join(".ratspeak-namespace-witness"), b"witness").unwrap();
    fs::create_dir_all(root.join("browser-access")).unwrap();
    fs::write(root.join("browser-access/cert.pem"), b"cert").unwrap();
}

fn entries(root: &Path) -> Vec<&'static str> {
    ratspeak_host::host::profile_entries(root).unwrap()
}

#[test]
fn staging_resumes_after_a_crash_at_any_step_and_refuses_a_served_profile() {
    let private = tempfile::tempdir().unwrap();
    let network = tempfile::tempdir().unwrap();
    let incoming = network.path().join(INCOMING);
    assert!(!profile_move::move_into(private.path(), network.path()).unwrap());
    assert!(!incoming.exists(), "nothing to move stages nothing");

    fake_profile(private.path(), &"aa".repeat(16));
    // A host serving the profile, in this process or another, holds its lock.
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(private.path().join(ratspeak_ipc::OWNER_LOCK_FILE))
        .unwrap();
    held.try_lock().unwrap();
    let busy = profile_move::move_into(private.path(), network.path()).unwrap_err();
    assert_eq!(busy.kind(), std::io::ErrorKind::ResourceBusy);
    assert_eq!(entries(private.path()).len(), PROFILE_ENTRIES.len());
    held.unlock().unwrap();

    // A crash after one entry was renamed and while a copy was half made.
    fs::create_dir_all(&incoming).unwrap();
    fs::rename(private.path().join(".ratspeak"), incoming.join(".ratspeak")).unwrap();
    fs::create_dir_all(incoming.join(".partial-browser-access")).unwrap();
    assert!(profile_move::staged_root(network.path()).unwrap().is_none());
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    assert!(entries(private.path()).is_empty(), "every entry moved");
    assert_eq!(entries(&incoming).len(), PROFILE_ENTRIES.len());
    assert!(!incoming.join(".partial-browser-access").exists());
    assert_eq!(
        profile_move::staged_root(network.path()).unwrap(),
        Some(incoming.clone())
    );
    assert_eq!(
        fs::read(incoming.join("browser-access/cert.pem")).unwrap(),
        b"cert"
    );
    // Moving again changes nothing.
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    // Nothing is released before the network has taken it.
    assert!(profile_move::release_private(private.path(), network.path()).is_err());
}

// A receipt that a stage still holding its entries cannot be for: the
// stage is never removed on its word.
#[test]
fn a_receipt_beside_a_full_stage_leaves_the_stage_alone() {
    let identity = "aa".repeat(16);
    let private = tempfile::tempdir().unwrap();
    let network = tempfile::tempdir().unwrap();
    fake_profile(private.path(), &identity);
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    let incoming = network.path().join(INCOMING);
    fs::write(incoming.join(".adopting"), br#"[".ratspeak"]"#).unwrap();
    fs::write(network.path().join(RECEIPT), br#"{"whole":true}"#).unwrap();
    let offered = tree(&incoming);
    assert!(!profile_move::adopt(network.path()).unwrap());
    assert_eq!(tree(&incoming), offered, "the offer is as Ratspeak left it");
    assert!(incoming.join(".ratspeak").is_dir());
}

#[test]
fn an_empty_network_takes_the_whole_profile_and_resumes_a_crashed_adoption() {
    let identity = "aa".repeat(16);
    for crash in [
        "none",
        "after_commit",
        "mid_rename",
        "before_receipt",
        "after_receipt",
    ] {
        let private = tempfile::tempdir().unwrap();
        let network = tempfile::tempdir().unwrap();
        fake_profile(private.path(), &identity);
        // The network's own profile, which has no identity yet.
        fs::create_dir_all(network.path().join(".ratspeak")).unwrap();
        fs::write(network.path().join(".ratspeak/ratspeak.db"), b"empty").unwrap();
        assert!(profile_move::move_into(private.path(), network.path()).unwrap());
        let incoming = network.path().join(INCOMING);
        let replaced = incoming.join(".replaced");
        match crash {
            "after_commit" => fs::write(incoming.join(".adopting"), b"").unwrap(),
            "mid_rename" => {
                fs::write(incoming.join(".adopting"), b"").unwrap();
                fs::create_dir_all(&replaced).unwrap();
                fs::rename(network.path().join(".ratspeak"), replaced.join(".ratspeak")).unwrap();
                fs::rename(incoming.join(".ratspeak"), network.path().join(".ratspeak")).unwrap();
            }
            "before_receipt" | "after_receipt" => {
                fs::write(incoming.join(".adopting"), b"").unwrap();
                fs::create_dir_all(&replaced).unwrap();
                fs::rename(network.path().join(".ratspeak"), replaced.join(".ratspeak")).unwrap();
                for entry in PROFILE_ENTRIES {
                    fs::rename(incoming.join(entry), network.path().join(entry)).unwrap();
                }
            }
            _ => {}
        }
        if crash == "after_receipt" {
            // The host had opened it and stopped before the stage went.
            fs::write(network.path().join(RECEIPT), br#"{"whole":true}"#).unwrap();
            assert!(!profile_move::adopt(network.path()).unwrap());
        } else {
            assert!(profile_move::adopt(network.path()).unwrap(), "{crash}");
            // Taken, but unreceipted until the host opened it: Ratspeak keeps waiting.
            assert!(profile_move::receipt(network.path()).unwrap().is_none());
            assert!(profile_move::staged_root(network.path()).unwrap().is_some());
            assert!(profile_move::release_private(private.path(), network.path()).is_err());
            profile_move::taken_whole(network.path()).unwrap();
        }
        assert!(
            ratspeak_runtime::has_identity_material(&network.path().join(".ratspeak")),
            "{crash}"
        );
        assert_eq!(
            fs::read(network.path().join(".ratspeak/ratspeak.db")).unwrap(),
            b"db",
            "{crash}: Ratspeak's database replaced the empty one"
        );
        assert_eq!(
            entries(network.path()).len(),
            PROFILE_ENTRIES.len(),
            "{crash}"
        );
        assert!(!incoming.exists(), "{crash}");
        assert!(!network.path().join(".handover-finished").exists());
        let receipt = profile_move::receipt(network.path()).unwrap().unwrap();
        assert!(receipt.whole, "{crash}");
        assert!(!profile_move::adopt(network.path()).unwrap());
        profile_move::release_private(private.path(), network.path()).unwrap();
        profile_move::clear_receipt(network.path()).unwrap();
        assert!(profile_move::receipt(network.path()).unwrap().is_none());
    }

    // A profile a newer build wrote is not taken.
    let private = tempfile::tempdir().unwrap();
    let network = tempfile::tempdir().unwrap();
    fake_profile(private.path(), &identity);
    fs::remove_file(private.path().join(".ratspeak/ratspeak.db")).unwrap();
    ratspeak_host::db::cipher::open(private.path().join(".ratspeak/ratspeak.db"))
        .unwrap()
        .execute_batch("CREATE TABLE schema_version (version INTEGER); INSERT INTO schema_version VALUES (100000);")
        .unwrap();
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    assert_eq!(profile_move::refusal(network.path()), None);
    assert!(!profile_move::adopt(network.path()).unwrap());
    assert!(profile_move::staged_root(network.path()).unwrap().is_some());
    assert!(!network.path().join(".ratspeak").exists());
    // And says so, for Ratspeak's gate.
    assert_eq!(
        profile_move::refusal(network.path()),
        Some(profile_move::Refusal {
            reason: "newer_schema".into(),
            schema: Some(100000),
            supported: Some(ratspeak_host::db::adoption::CURRENT_SCHEMA),
        })
    );

    // A network that has identities imports instead, and keeps the offer.
    let private = tempfile::tempdir().unwrap();
    let network = tempfile::tempdir().unwrap();
    fake_profile(private.path(), &identity);
    fake_profile(network.path(), &"bb".repeat(16));
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    assert!(!profile_move::adopt(network.path()).unwrap());
    assert!(profile_move::staged_root(network.path()).unwrap().is_some());
    assert!(
        network
            .path()
            .join(".ratspeak/identities")
            .join("bb".repeat(16))
            .exists()
    );
}

/// What `root` holds under each profile entry, file by file.
fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if path.is_dir() {
                out.push((format!("{name}/"), Vec::new()));
                walk(base, &path, out);
            } else {
                out.push((name, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    for entry in PROFILE_ENTRIES {
        let path = root.join(entry);
        if path.is_dir() {
            out.push((format!("{entry}/"), Vec::new()));
            walk(root, &path, &mut out);
        } else if path.exists() {
            out.push((entry.to_owned(), fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

// A profile the host could not open goes back to the stage as Ratspeak left
// it, the network's own back in place, from any step of the way back.
#[test]
fn a_taken_profile_that_does_not_open_goes_back_to_the_stage() {
    for crash in ["none", "mid_entries", "mid_replaced"] {
        let private = tempfile::tempdir().unwrap();
        let network = tempfile::tempdir().unwrap();
        fake_profile(private.path(), &"aa".repeat(16));
        // An empty folder is kept too.
        fs::create_dir_all(private.path().join(".ratspeak/identities/empty")).unwrap();
        fs::create_dir_all(network.path().join(".ratspeak")).unwrap();
        fs::write(network.path().join(".ratspeak/ratspeak.db"), b"empty").unwrap();
        let own = tree(network.path());
        assert!(profile_move::move_into(private.path(), network.path()).unwrap());
        let incoming = network.path().join(INCOMING);
        let offered = tree(&incoming);
        assert!(profile_move::adopt(network.path()).unwrap());
        match crash {
            "mid_entries" => {
                fs::rename(network.path().join(".ratspeak"), incoming.join(".ratspeak")).unwrap();
            }
            "mid_replaced" => {
                for entry in PROFILE_ENTRIES {
                    fs::rename(network.path().join(entry), incoming.join(entry)).unwrap();
                }
                fs::rename(
                    incoming.join(".replaced/.ratspeak"),
                    network.path().join(".ratspeak"),
                )
                .unwrap();
            }
            _ => {}
        }
        if crash != "none" {
            // The next start takes it again first, then puts it back again.
            assert!(profile_move::adopt(network.path()).unwrap(), "{crash}");
            assert_eq!(tree(network.path()), offered, "{crash}");
        }
        profile_move::put_back(network.path()).unwrap();
        assert_eq!(tree(&incoming), offered, "{crash}");
        assert_eq!(tree(network.path()), own, "{crash}");
        assert!(!incoming.join(".adopting").exists());
        assert!(!incoming.join(".replaced").exists());
        assert!(profile_move::receipt(network.path()).unwrap().is_none());
        assert!(profile_move::release_private(private.path(), network.path()).is_err());
        // Again changes nothing; the offer stands for the next start.
        profile_move::put_back(network.path()).unwrap();
        assert_eq!(tree(&incoming), offered);
        assert!(profile_move::adopt(network.path()).unwrap());
        assert_eq!(tree(network.path()), offered);
    }
}

// Whatever an earlier take left in the stage, a profile here with identities
// is never set aside for the staged one.
#[test]
fn a_stale_take_never_replaces_a_profile_with_identities() {
    let private = tempfile::tempdir().unwrap();
    let network = tempfile::tempdir().unwrap();
    fake_profile(private.path(), &"aa".repeat(16));
    fake_profile(network.path(), &"bb".repeat(16));
    let own = tree(network.path());
    assert!(profile_move::move_into(private.path(), network.path()).unwrap());
    let incoming = network.path().join(INCOMING);
    let offered = tree(&incoming);
    fs::write(incoming.join(".adopting"), b"").unwrap();
    assert!(!profile_move::adopt(network.path()).unwrap());
    assert_eq!(tree(network.path()), own);
    assert_eq!(tree(&incoming), offered);
    assert!(!incoming.join(".adopting").exists());
    assert!(profile_move::staged_root(network.path()).unwrap().is_some());
    assert!(profile_move::receipt(network.path()).unwrap().is_none());
}

/// A profile with no interfaces and cheap announce stamps.
fn quiet_profile() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    root
}

async fn start(root: &Path, adopt_handover: bool) -> Host {
    Host::start_with_options(
        root.to_path_buf(),
        "test",
        HostLimits::desktop(),
        HostOptions {
            adopt_handover,
            ..HostOptions::at(Endpoint::for_data_root(root))
        },
    )
    .await
    .unwrap()
}

async fn call(client: &HostClient, name: &str, payload: Value) -> Value {
    match client.call(name, payload).await.unwrap() {
        ratspeak_ipc_client::CallReply::Json(value) => value,
        ratspeak_ipc_client::CallReply::Binary(_) => panic!("{name} replied with bytes"),
    }
}

async fn ready(events: &mut Receiver<Incoming>) {
    timeout(WAIT, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event))
                    if event.name == "system_status" && event.payload["status"] == "ready" =>
                {
                    return;
                }
                Some(Incoming::Closed) | None => panic!("events ended before ready"),
                Some(_) => {}
            }
        }
    })
    .await
    .expect("the runtime never became ready");
}

/// A host on `root` with its first identity, `name`; returns its hash.
async fn with_identity(root: &Path, name: &str) -> (Host, String) {
    let host = start(root, false).await;
    let (network, mut events) =
        HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
            .await
            .unwrap();
    network.subscribe(None).await.unwrap();
    let created = call(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": name } }),
    )
    .await;
    call(&network, "api_setup_restart", json!({})).await;
    ready(&mut events).await;
    call(&network, "set_auto_announce", json!({ "interval": 0 })).await;
    (host, created["identity_hash"].as_str().unwrap().to_owned())
}

/// The process's one hand-off connector, to whichever embedded host runs.
fn handoff_connector() {
    static CONNECTOR: std::sync::Once = std::sync::Once::new();
    CONNECTOR.call_once(|| {
        assert!(ratspeak_ipc::transport::set_handoff_connector(
            embedded::connector()
        ))
    });
}

/// Standalone Ratspeak's profile, as its own host leaves it once stopped:
/// `name`, with a message and a contact.
async fn ratspeak_profile(name: &str) -> (tempfile::TempDir, String) {
    handoff_connector();
    let root = quiet_profile();
    let host = EmbeddedHost::start(
        root.path().to_path_buf(),
        "test",
        HostLimits::desktop(),
        HostOptions {
            profile: ratspeak_host::profile::Profile::Embedded,
            ..HostOptions::default()
        },
    )
    .unwrap();
    assert_eq!(host.wait(WAIT), Phase::Serving);
    let (messenger, mut events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    messenger.subscribe(None).await.unwrap();
    let created = call(
        &messenger,
        "api_setup_create",
        json!({ "displayName": name }),
    )
    .await;
    let hash = created["identity_hash"].as_str().unwrap().to_owned();
    call(&messenger, "api_setup_restart", json!({})).await;
    ready(&mut events).await;
    let state = host.serving().unwrap().state.upgrade().unwrap();
    add_message(&state.db, &hash, &"01".repeat(32), "from Ratspeak");
    ratspeak_host::db::save_contact(&state.db, &"ee".repeat(16), Some("Jo"), "trusted", &hash);
    ratspeak_host::db::set_setting(&state.db, "notification_preview", "neither");
    ratspeak_host::db::set_setting(
        &state.db,
        &format!("trusted_link_hosts:{hash}"),
        "[\"example.org\"]",
    );
    ratspeak_host::db::set_setting(&state.db, &format!("identity_backup:{hash}"), "saved");
    channel_history(&state.db, &hash, 2, 1);
    let archive = root
        .path()
        .join(".ratspeak/identities")
        .join(&hash)
        .join("propagation-admissions/held.lxm");
    state
        .db
        .get()
        .unwrap()
        .execute(
            "INSERT INTO lxmf_inbound_effects (identity_id, message_id, stored_wire_hash, archive_path, effect_kind, committed_at)
             VALUES (?1, ?2, ?3, ?4, 'message', 1)",
            rusqlite::params![hash, [9u8; 32], [8u8; 32], archive.to_string_lossy()],
        )
        .unwrap();
    drop((state, messenger, events));
    let stopped = tokio::task::spawn_blocking(move || host.stop())
        .await
        .unwrap();
    assert!(stopped.is_some(), "Ratspeak's host did not stop");
    (root, hash)
}

/// `count` lines in one room, read up to the `read`th. Recorded now: the host's retention prune
/// deletes older lines whenever it next runs.
fn channel_history(db: &ratspeak_host::db::DbPool, identity: &str, count: usize, read: usize) {
    let connection = db.get().unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut sequences = Vec::new();
    for n in 0..count {
        connection
            .execute(
                "INSERT INTO channel_history (identity_id, hub_destination_hash, room_name, event_id, kind, timestamp_ms, recorded_at_ms, text, ours)
                 VALUES (?1, 'hub', 'room', ?2, 'message', ?3, ?3, 'line', 0)",
                rusqlite::params![identity, format!("event-{n}"), now_ms],
            )
            .unwrap();
        sequences.push(connection.last_insert_rowid());
    }
    let last_read = if read == 0 { 0 } else { sequences[read - 1] };
    connection
        .execute(
            "INSERT INTO channel_room_state (identity_id, hub_destination_hash, room_name, last_read_sequence, updated_at_ms)
             VALUES (?1, 'hub', 'room', ?2, 1)",
            rusqlite::params![identity, last_read],
        )
        .unwrap();
}

fn add_message(db: &ratspeak_host::db::DbPool, identity: &str, id: &str, content: &str) {
    db.get()
        .unwrap()
        .execute(
            "INSERT INTO messages (id, source, destination, content, timestamp, direction, identity_id)
             VALUES (?1, ?2, ?3, ?4, 1.0, 'inbound', ?5)",
            rusqlite::params![id, "cc".repeat(16), "dd".repeat(16), content, identity],
        )
        .unwrap();
}

fn rows(host: &Host, sql: &str, identity: &str) -> Vec<String> {
    let connection = host.state.db.get().unwrap();
    let mut statement = connection.prepare(sql).unwrap();
    statement
        .query_map([identity], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn messages(host: &Host, identity: &str) -> Vec<String> {
    rows(
        host,
        "SELECT id || ':' || content FROM messages WHERE identity_id = ?1 ORDER BY id",
        identity,
    )
}

fn contacts(host: &Host, identity: &str) -> Vec<String> {
    rows(
        host,
        "SELECT dest_hash || ':' || COALESCE(display_name, '') FROM contacts WHERE identity_id = ?1 ORDER BY dest_hash",
        identity,
    )
}

fn store(root: &Path, identity: &str) -> SqliteStateStore {
    SqliteStateStore::open(
        &root
            .join(".ratspeak/identities")
            .join(identity)
            .join("lxmf/state.db"),
    )
    .unwrap()
}

fn copy_profile(from: &Path, to: &Path) {
    for entry in PROFILE_ENTRIES {
        let source = from.join(entry);
        if source.exists() {
            let status = std::process::Command::new("cp")
                .arg("-R")
                .arg(&source)
                .arg(to.join(entry))
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ratspeaks_identities_join_the_networks_and_a_duplicate_merges() {
    let _runtime = RUNTIME.lock().await;
    let ticketed = [0x51u8; 16];
    let later = [0x52u8; 16];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();

    // Ratspeak's profile: Sam, with a message, a contact and stamp state.
    let (ratspeak, sam) = ratspeak_profile("Sam").await;
    store(ratspeak.path(), &sam)
        .remember_ticket(&ticketed, now + 3_600.0, &[1; 16])
        .unwrap();
    let ring = ratspeak
        .path()
        .join(".ratspeak/identities")
        .join(&sam)
        .join("ratchets/ring");
    assert!(ring.is_file(), "Ratspeak's identity keeps a ratchet ring");
    // Kept for the duplicate below: the same identity, as Ratspeak saw it later.
    let later_copy = tempfile::tempdir().unwrap();
    copy_profile(ratspeak.path(), later_copy.path());

    // Ratspeak Core's profile: River, already in use.
    let network_root = quiet_profile();
    let (host, river) = with_identity(network_root.path(), "River").await;
    add_message(&host.state.db, &river, &"02".repeat(32), "River's own");
    // River's history takes the sequence numbers Sam's had in Ratspeak.
    channel_history(&host.state.db, &river, 3, 3);
    let river_messages = messages(&host, &river);
    let (network, mut events) =
        HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
            .await
            .unwrap();
    network.subscribe(None).await.unwrap();
    // In place once a reply on this connection is back.
    network
        .call("host_info", serde_json::json!({}))
        .await
        .unwrap();
    let (messenger, _messenger_events) =
        HostClient::connect(host.endpoint(), ClientKind::Messenger, "test")
            .await
            .unwrap();
    assert!(!network.invoke(&GetHandover {}).await.unwrap().staged);

    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let offer = network.invoke(&GetHandover {}).await.unwrap();
    assert!(offer.staged && !offer.takes_whole);
    let [offered] = &offer.identities[..] else {
        panic!("one identity offered: {offer:?}");
    };
    assert_eq!(offered.identity_hash, sam);
    assert_eq!(offered.display_name, "Sam");
    assert_eq!((offered.messages, offered.contacts), (1, 1));
    assert!(offered.in_use && !offered.here && !offered.protected && !offered.imported);
    // Only Ratspeak Core reads or takes it.
    for refused in [
        messenger.invoke(&GetHandover {}).await.unwrap_err(),
        messenger
            .invoke(&ImportHandover { switch_to: false })
            .await
            .unwrap_err(),
    ] {
        assert_eq!(refused.code, codes::FORBIDDEN);
    }

    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results.len(), 1);
    assert_eq!(imported.results[0].result, HandoverCode::Added);
    assert!(imported.received && imported.switched.is_none());
    let mut progress = Vec::new();
    while progress.len() < 2 {
        match timeout(WAIT, events.recv()).await.unwrap() {
            Some(Incoming::Event(event)) if event.name == "handover_progress" => {
                progress.push(event.payload)
            }
            Some(_) => {}
            None => panic!("events ended"),
        }
    }
    assert_eq!(progress[0]["done"], 0);
    assert_eq!(progress[1]["result"], "added");
    assert_eq!(progress[1]["done"], progress[1]["total"]);

    // Sam arrived with its rows and stamp state; River is as it was.
    assert_eq!(
        messages(&host, &sam),
        [format!("{}:from Ratspeak", "01".repeat(32))]
    );
    assert_eq!(contacts(&host, &sam), [format!("{}:Jo", "ee".repeat(16))]);
    assert_eq!(messages(&host, &river), river_messages);
    assert_eq!(
        ratspeak_host::helpers::active_identity_id(&host.state),
        river
    );
    // Sam's room read up to its first line, under that line's new number.
    let history = rows(
        &host,
        "SELECT sequence || ':' || event_id FROM channel_history WHERE identity_id = ?1 ORDER BY sequence",
        &sam,
    );
    assert_eq!(history.len(), 2);
    assert_eq!(
        rows(
            &host,
            "SELECT CAST(last_read_sequence AS TEXT) FROM channel_room_state WHERE identity_id = ?1",
            &sam,
        ),
        [history[0].split(':').next().unwrap().to_owned()]
    );
    assert!(history[0].ends_with(":event-0"));
    assert_eq!(
        ratspeak_host::db::get_setting(&host.state.db, &format!("trusted_link_hosts:{sam}"))
            .as_deref(),
        Some("[\"example.org\"]")
    );
    assert_eq!(
        ratspeak_host::db::get_setting(&host.state.db, &format!("identity_backup:{sam}"))
            .as_deref(),
        Some("saved")
    );
    let held = rows(
        &host,
        "SELECT archive_path FROM lxmf_inbound_effects WHERE identity_id = ?1",
        &sam,
    );
    assert_eq!(
        held,
        [network_root
            .path()
            .join(".ratspeak/identities")
            .join(&sam)
            .join("propagation-admissions/held.lxm")
            .to_string_lossy()
            .into_owned()]
    );
    let listed = call(&network, "api_list_identities", json!({})).await;
    assert_eq!(listed.as_array().unwrap().len(), 2, "{listed}");
    assert_eq!(
        store(network_root.path(), &sam)
            .get_outbound_ticket(&ticketed)
            .unwrap(),
        Some([1; 16])
    );
    let sams = network_root.path().join(".ratspeak/identities").join(&sam);
    let ring = |dir: &Path| {
        let ring = ratspeak_runtime::lxmf::read_ratchets(dir).unwrap().unwrap();
        ring.private_keys().to_vec()
    };
    assert_eq!(
        ring(&sams),
        ring(&later_copy.path().join(".ratspeak/identities").join(&sam))
    );
    assert!(
        network_root
            .path()
            .join(".ratspeak/identities")
            .join(format!("{sam}.namespace-ready"))
            .exists()
    );
    assert!(!network_root.path().join(INCOMING).exists());
    assert!(network_root.path().join(RECEIPT).exists());
    profile_move::release_private(ratspeak.path(), network_root.path()).unwrap();
    profile_move::clear_receipt(network_root.path()).unwrap();

    // Ratspeak's later copy of Sam: a message the network lacks, Jo renamed
    // (the network's row wins), a later ticket, and its ratchet keys.
    {
        let connection =
            ratspeak_host::db::cipher::open(later_copy.path().join(".ratspeak/ratspeak.db"))
                .unwrap();
        connection
            .execute(
                "INSERT INTO messages (id, source, destination, content, timestamp, direction, identity_id)
                 VALUES (?1, 'x', 'y', 'only in the copy', 2.0, 'inbound', ?2)",
                rusqlite::params!["03".repeat(32), sam],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE contacts SET display_name = 'Joanna' WHERE identity_id = ?1",
                [&sam],
            )
            .unwrap();
    }
    let mut copy_store = store(later_copy.path(), &sam);
    copy_store
        .remember_ticket(&ticketed, now + 7_200.0, &[2; 16])
        .unwrap();
    copy_store
        .remember_ticket(&later, now + 60.0, &[3; 16])
        .unwrap();
    drop(copy_store);
    store(network_root.path(), &sam)
        .remember_ticket(&later, now + 600.0, &[4; 16])
        .unwrap();
    let copy_ring = ratspeak_runtime::lxmf::read_ratchets(
        &later_copy.path().join(".ratspeak/identities").join(&sam),
    )
    .unwrap()
    .unwrap();
    let copy_keys = copy_ring.private_keys().to_vec();
    assert!(!copy_keys.is_empty());

    assert!(profile_move::move_into(later_copy.path(), network_root.path()).unwrap());
    let offer = network.invoke(&GetHandover {}).await.unwrap();
    let offered = &offer.identities[0];
    assert!(offered.here);
    assert_eq!((offered.adds_messages, offered.adds_contacts), (1, 0));
    let imported = network
        .invoke(&ImportHandover { switch_to: true })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Merged);
    assert!(imported.received);
    assert_eq!(
        imported.switched.as_deref(),
        Some(sam.as_str()),
        "switch_to"
    );
    assert_eq!(
        messages(&host, &sam),
        [
            format!("{}:from Ratspeak", "01".repeat(32)),
            format!("{}:only in the copy", "03".repeat(32)),
        ]
    );
    assert_eq!(contacts(&host, &sam), [format!("{}:Jo", "ee".repeat(16))]);
    assert_eq!(messages(&host, &river), river_messages);
    drop((network, messenger, events));
    host.stop().await;
    let mut merged = store(network_root.path(), &sam);
    assert_eq!(
        merged.get_outbound_ticket(&ticketed).unwrap(),
        Some([2; 16]),
        "later expiry wins"
    );
    assert_eq!(
        merged.get_outbound_ticket(&later).unwrap(),
        Some([4; 16]),
        "ours was later"
    );
    let imported_keys =
        ratspeak_host::vault::stored::read_small(&sams.join("ratchets/imported"), 64 * 1024)
            .unwrap()
            .unwrap();
    for key in &copy_keys {
        assert!(
            imported_keys.chunks_exact(32).any(|kept| kept == key),
            "a key of the copy's ring is missing"
        );
    }
}

// A failed identity stays staged and the offer comes back for another try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_identity_stays_staged_for_a_retry() {
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, sam) = ratspeak_profile("Sam").await;
    let network_root = quiet_profile();
    let (host, _river) = with_identity(network_root.path(), "River").await;
    let (network, _events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let staged = network_root
        .path()
        .join(INCOMING)
        .join(".ratspeak/identities")
        .join(&sam);
    let aside = network_root.path().join("sam-aside");
    fs::rename(&staged, &aside).unwrap();
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Unreadable);
    assert!(imported.results[0].detail.is_some());
    assert!(!imported.received);
    assert!(!network_root.path().join(RECEIPT).exists());
    assert!(network.invoke(&GetHandover {}).await.unwrap().staged);
    assert!(
        !network_root
            .path()
            .join(".ratspeak/identities")
            .join(&sam)
            .exists()
    );

    fs::rename(&aside, &staged).unwrap();
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Added);
    assert!(imported.received);
    drop(network);
    host.stop().await;
}

// A stage from a newer Ratspeak is refused as newer, so the sheet asks for an
// update of Ratspeak Core, and stays for after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_stage_says_to_update_ratspeak_core() {
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, _sam) = ratspeak_profile("Sam").await;
    let network_root = quiet_profile();
    let (host, _river) = with_identity(network_root.path(), "River").await;
    let (network, _events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let staged = network_root
        .path()
        .join(INCOMING)
        .join(".ratspeak/ratspeak.db");
    ratspeak_host::db::cipher::open(&staged)
        .unwrap()
        .execute("UPDATE schema_version SET version = version + 1", [])
        .unwrap();
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Newer);
    assert!(!imported.received);
    assert!(network.invoke(&GetHandover {}).await.unwrap().staged);
    drop(network);
    host.stop().await;
}

// A network host with no identity takes Ratspeak's whole profile when it
// starts, settings and all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_network_host_takes_the_staged_profile_when_it_starts() {
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, sam) = ratspeak_profile("Sam").await;

    let network_root = tempfile::tempdir().unwrap();
    let host = start(network_root.path(), true).await;
    let (network, _events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let offer = network.invoke(&GetHandover {}).await.unwrap();
    assert!(offer.takes_whole);
    let refused = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::CONFLICT);
    drop(network);
    host.stop().await;

    let host = start(network_root.path(), true).await;
    assert!(
        profile_move::receipt(network_root.path())
            .unwrap()
            .unwrap()
            .whole
    );
    assert_eq!(
        messages(&host, &sam),
        [format!("{}:from Ratspeak", "01".repeat(32))]
    );
    assert_eq!(
        ratspeak_host::db::get_setting(&host.state.db, "notification_preview").as_deref(),
        Some("neither")
    );
    let (network, _events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    assert!(!network.invoke(&GetHandover {}).await.unwrap().staged);
    drop(network);
    host.stop().await;
}

// The receipt waits until the host has opened what it took: one it cannot
// open goes back to the stage, so Ratspeak keeps its copy, and is taken once
// it opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handed_over_profile_that_does_not_open_leaves_no_receipt() {
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, sam) = ratspeak_profile("Sam").await;
    let network_root = tempfile::tempdir().unwrap();
    start(network_root.path(), true).await.stop().await;
    let own = tree(network_root.path());
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let incoming = network_root.path().join(INCOMING);
    let databases: Vec<_> = ["ratspeak.db", "ratspeak.db-wal", "ratspeak.db-shm"]
        .into_iter()
        .map(|name| incoming.join(".ratspeak").join(name))
        .filter(|path| path.exists())
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            (path, bytes)
        })
        .collect();
    fs::write(&databases[0].0, b"not a database").unwrap();
    let offered = tree(&incoming);

    let failed = Host::start_with_options(
        network_root.path().to_path_buf(),
        "test",
        HostLimits::phone_extension(),
        HostOptions {
            adopt_handover: true,
            adopt_legacy: true,
            ..HostOptions::at(Endpoint::for_data_root(network_root.path()))
        },
    )
    .await;
    assert!(failed.is_err(), "a profile that is not a database opened");
    // What failed is described as it was offered, not the network's own put back.
    let detail = ratspeak_ipc::owner::read_failure(network_root.path())
        .and_then(|failure| failure.detail)
        .expect("a detail");
    assert!(detail.contains("identities=1 "), "{detail}");
    assert!(
        profile_move::receipt(network_root.path())
            .unwrap()
            .is_none()
    );
    assert!(profile_move::release_private(ratspeak.path(), network_root.path()).is_err());
    assert_eq!(
        profile_move::staged_root(network_root.path()).unwrap(),
        Some(incoming.clone())
    );
    assert_eq!(tree(&incoming), offered, "the offer is as Ratspeak left it");
    assert_eq!(tree(network_root.path()), own, "the network's own is back");

    fs::remove_file(&databases[0].0).unwrap();
    for (path, bytes) in &databases {
        fs::write(path, bytes).unwrap();
    }
    let host = start(network_root.path(), true).await;
    assert!(
        profile_move::receipt(network_root.path())
            .unwrap()
            .unwrap()
            .whole
    );
    assert!(!incoming.exists());
    assert_eq!(
        messages(&host, &sam),
        [format!("{}:from Ratspeak", "01".repeat(32))]
    );
    host.stop().await;
}

// Restored without its device key and then handed over: it stays with the
// network, where its recovery phrase opens it, and only then is received.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_profile_is_taken_and_received_once_its_phrase_opens_it() {
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, sam) = ratspeak_profile("Sam").await;
    let app_dir = ratspeak.path().join(".ratspeak");
    let seed = app_dir.join("identities").join(&sam).join("identity.seed");
    let phrase = stored::read_small(&seed, 4096).unwrap().expect("a phrase");
    let phrase = String::from_utf8(phrase.to_vec()).unwrap();
    fs::remove_file(app_dir.join("device.key")).unwrap();
    opened::forget(&app_dir);

    let network_root = tempfile::tempdir().unwrap();
    start(network_root.path(), true).await.stop().await;
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    // Every start fails the same way until the phrase is typed.
    for _ in 0..2 {
        let failed = Host::start_with_options(
            network_root.path().to_path_buf(),
            "test",
            HostLimits::desktop(),
            HostOptions {
                adopt_handover: true,
                ..HostOptions::at(Endpoint::for_data_root(network_root.path()))
            },
        )
        .await;
        assert!(failed.is_err());
        let failure = ratspeak_ipc::owner::read_failure(network_root.path()).unwrap();
        assert_eq!(failure.reason, "key_lost");
        assert!(
            profile_move::receipt(network_root.path())
                .unwrap()
                .is_none()
        );
    }
    // As an app's own host does once a start has failed.
    ratspeak_host::embedded::release_once_gone(network_root.path(), &std::sync::Weak::new());
    let recover = |phrase: &str| {
        ratspeak_host::recovery::recover(
            network_root.path(),
            phrase,
            None,
            ratspeak_host::KeystoreChoice::File,
        )
    };
    let other = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    assert_eq!(
        recover(other),
        Err(ratspeak_host::recovery::RecoverError::NoSuchIdentity)
    );
    recover(&phrase).unwrap();
    let host = start(network_root.path(), true).await;
    assert!(
        profile_move::receipt(network_root.path())
            .unwrap()
            .unwrap()
            .whole
    );
    assert!(!network_root.path().join(INCOMING).exists());
    assert_eq!(
        messages(&host, &sam),
        [format!("{}:from Ratspeak", "01".repeat(32))]
    );
    host.stop().await;
}

/// The interfaces in `config_dir`'s config by name, and whether each is on.
fn saved_interfaces(config_dir: &Path) -> Vec<(String, bool)> {
    let ifaces = ratspeak_host::rns_config::get_all_interfaces(config_dir);
    ["tcp_client", "tcp_server", "auto"]
        .iter()
        .flat_map(|group| ifaces[*group].as_array().cloned().unwrap_or_default())
        .map(|entry| {
            (
                entry["name"].as_str().unwrap_or_default().to_owned(),
                ratspeak_host::rns_config::interface_entry_enabled(&entry),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_holds_what_it_cannot_run_and_ratspeak_core_finds_it_on() {
    let _runtime = RUNTIME.lock().await;
    handoff_connector();
    let root = tempfile::tempdir().unwrap();
    let app_config = root.path().join(".ratspeak/reticulum");
    fs::create_dir_all(&app_config).unwrap();
    let server_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fs::write(
        app_config.join("config"),
        format!(
            "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n\
             [[Ruby]]\n  type = TCPClientInterface\n  enabled = Yes\n  target_host = 127.0.0.1\n  target_port = 9\n\
             [[Home]]\n  type = TCPServerInterface\n  enabled = Yes\n  listen_ip = 127.0.0.1\n  listen_port = {server_port}\n\
             [[Local]]\n  type = AutoInterface\n  enabled = Yes\n"
        ),
    )
    .unwrap();
    let host = EmbeddedHost::start(
        root.path().to_path_buf(),
        "test",
        HostLimits::desktop(),
        HostOptions {
            profile: ratspeak_host::profile::Profile::Embedded,
            ..HostOptions::default()
        },
    )
    .unwrap();
    assert_eq!(host.wait(WAIT), Phase::Serving);
    let (messenger, mut events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    messenger.subscribe(None).await.unwrap();
    let created = call(
        &messenger,
        "api_setup_create",
        json!({ "displayName": "Sam" }),
    )
    .await;
    let sam = created["identity_hash"].as_str().unwrap().to_owned();
    call(&messenger, "api_setup_restart", json!({})).await;
    ready(&mut events).await;
    let identity_config = root
        .path()
        .join(".ratspeak/identities")
        .join(&sam)
        .join("reticulum");
    let all_on = vec![
        ("Ruby".to_owned(), true),
        ("Home".to_owned(), true),
        ("Local".to_owned(), true),
    ];
    assert_eq!(saved_interfaces(&identity_config), all_on);
    // Held at run time: the server never listens, and both read as paused.
    assert!(std::net::TcpStream::connect(("127.0.0.1", server_port)).is_err());
    let status = call(&messenger, "api_network_status", json!({})).await;
    let local = status["ways"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|way| way["items"].as_array().cloned().unwrap_or_default())
        .find(|item| item["name"] == "Local")
        .expect("Local Network is listed");
    assert_eq!(local["state"], "paused", "{status}");
    let resumed = messenger
        .call("resume_interface", json!({ "args": { "name": "Local" } }))
        .await
        .unwrap_err();
    assert_eq!(resumed.message, "This needs Ratspeak Core");
    call(
        &messenger,
        "pause_all_interfaces",
        json!({ "keepHosted": true }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(messenger);
    drop(events);
    tokio::task::spawn_blocking(move || host.stop())
        .await
        .unwrap();
    let after = saved_interfaces(&identity_config);
    assert!(
        after.contains(&("Home".to_owned(), true)) && after.contains(&("Local".to_owned(), true)),
        "standalone turned off what it held: {after:?}"
    );

    // Moved to Ratspeak Core, which runs them.
    let network_root = quiet_profile();
    assert!(profile_move::move_into(root.path(), network_root.path()).unwrap());
    let core = start(network_root.path(), true).await;
    let moved = network_root
        .path()
        .join(".ratspeak/identities")
        .join(&sam)
        .join("reticulum");
    let held = saved_interfaces(&moved);
    assert!(
        held.contains(&("Home".to_owned(), true)) && held.contains(&("Local".to_owned(), true)),
        "{held:?}"
    );
    core.stop().await;
}

#[test]
fn ratspeaks_summary_reads_a_1x_profile_without_writing_and_names_no_keys() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(".ratspeak");
    fs::create_dir_all(&dir).unwrap();
    let conn = ratspeak_host::db::cipher::open(dir.join("ratspeak.db")).unwrap();
    conn.execute_batch(include_str!(
        "../../ratspeak-db/tests/fixtures/production-1.0.36.sql"
    ))
    .unwrap();
    let count =
        |sql: &str| -> u64 { conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap() as u64 };
    let ada_messages = count(
        "SELECT COUNT(*) FROM messages WHERE identity_id = 'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1'",
    );
    let ada_contacts = count(
        "SELECT COUNT(*) FROM contacts WHERE identity_id = 'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1'",
    );
    drop(conn);
    let bytes = fs::read(dir.join("ratspeak.db")).unwrap();
    let summary = profile_move::summary(root.path()).unwrap();
    assert_eq!(
        fs::read(dir.join("ratspeak.db")).unwrap(),
        bytes,
        "read without writing"
    );
    assert!(
        summary.schema.is_some_and(|schema| schema < 100),
        "{:?}",
        summary.schema
    );
    let names: Vec<_> = summary
        .identities
        .iter()
        .map(|i| (i.name.as_str(), i.in_use))
        .collect();
    assert_eq!(names, [("Ada", true), ("Bea", false)], "in use first");
    let ada = &summary.identities[0];
    assert_eq!((ada.messages, ada.contacts), (ada_messages, ada_contacts));
    assert!(ada_messages > 0 && ada_contacts > 0);
    assert_eq!(ada.lxmf_address, "a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2");
    assert!(summary.paused.is_empty() && summary.staying.is_empty());
    // An empty folder has nothing to tell.
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        profile_move::summary(empty.path()).unwrap(),
        profile_move::Summary::default()
    );
}

fn stored(dir: &Path, name: &str) -> Vec<u8> {
    StoredFiles::at(dir).unwrap().read(name).unwrap()
}

/// A merge brings what an add would: the files its messages name (never
/// replacing one here), a thread numbered after the network's own, a call, a
/// mute and a queued send, and nothing twice. One whose file cannot arrive
/// stays staged, and Ratspeak's copy may not go while a file is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_keeps_files_threads_calls_and_queued_sends() {
    use ratspeak_host::handover_check;
    let _runtime = RUNTIME.lock().await;
    let (ratspeak, sam) = ratspeak_profile("Sam").await;
    let later_copy = tempfile::tempdir().unwrap();
    copy_profile(ratspeak.path(), later_copy.path());
    let network_root = quiet_profile();
    let (host, _river) = with_identity(network_root.path(), "River").await;
    let (network, _events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    assert!(profile_move::move_into(ratspeak.path(), network_root.path()).unwrap());
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Added);
    profile_move::release_private(ratspeak.path(), network_root.path()).unwrap();
    profile_move::clear_receipt(network_root.path()).unwrap();

    let peer = "ab".repeat(16);
    let ours = network_root.path().join(".ratspeak/identities").join(&sam);
    {
        let connection = host.state.db.get().unwrap();
        connection
            .execute(
                "INSERT INTO conversation_threads (identity_id, peer_hash, thread, number, started_by, created_at)
                 VALUES (?1, ?2, 'here', 1, 'self', 1.0)",
                rusqlite::params![sam, peer],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO conversation_thread_counters (identity_id, peer_hash, last_number) VALUES (?1, ?2, 1)",
                rusqlite::params![sam, peer],
            )
            .unwrap();
    }
    fs::create_dir_all(ours.join("files")).unwrap();
    fs::write(ours.join("files/kept.bin"), b"ours").unwrap();

    // Ratspeak's later copy of Sam.
    let theirs = later_copy.path().join(".ratspeak/identities").join(&sam);
    fs::create_dir_all(theirs.join("files")).unwrap();
    for (name, bytes) in [
        ("doc.bin", &b"document"[..]),
        ("photo.jpg", b"photo"),
        ("memo.ogg", b"memo"),
        ("kept.bin", b"theirs"),
    ] {
        fs::write(theirs.join("files").join(name), bytes).unwrap();
    }
    fs::create_dir_all(later_copy.path().join(".ratspeak/files")).unwrap();
    fs::write(
        later_copy.path().join(".ratspeak/files/legacy.bin"),
        b"legacy",
    )
    .unwrap();
    let queued = "0a".repeat(32);
    {
        let connection =
            ratspeak_host::db::cipher::open(later_copy.path().join(".ratspeak/ratspeak.db"))
                .unwrap();
        for (id, column, name) in [
            ("04", "attachment_stored_name", "doc.bin"),
            ("05", "image_stored_name", "photo.jpg"),
            ("06", "audio_stored_name", "memo.ogg"),
            ("07", "attachment_stored_name", "kept.bin"),
            ("08", "attachment_stored_name", "legacy.bin"),
        ] {
            connection
                .execute(
                    &format!(
                        "INSERT INTO messages (id, source, destination, content, timestamp, direction, identity_id, {column})
                         VALUES (?1, ?2, ?3, '', 3.0, 'inbound', ?4, ?5)"
                    ),
                    rusqlite::params![id.repeat(32), peer, "dd".repeat(16), sam, name],
                )
                .unwrap();
        }
        connection
            .execute_batch(&format!(
                "INSERT INTO conversation_threads (identity_id, peer_hash, thread, number, started_by, created_at)
                   VALUES ('{sam}', '{peer}', 'there', 1, 'contact', 2.0);
                 INSERT INTO conversation_thread_counters (identity_id, peer_hash, last_number)
                   VALUES ('{sam}', '{peer}', 1);
                 INSERT INTO messages (id, source, destination, content, timestamp, direction, identity_id, thread)
                   VALUES ('{}', '{peer}', 'dd', 'in a thread', 4.0, 'inbound', '{sam}', 'there');
                 INSERT INTO call_log (identity_id, peer, direction, outcome, started_at)
                   VALUES ('{sam}', '{peer}', 'incoming', 'missed', 5.0);
                 INSERT INTO muted_conversations (dest_hash, identity_id, muted_at) VALUES ('{peer}', '{sam}', 6.0);
                 INSERT INTO messages (id, source, destination, content, timestamp, direction, state, identity_id)
                   VALUES ('{queued}', 'dd', '{peer}', 'queued', 7.0, 'outbound', 'outbound', '{sam}');
                 INSERT INTO lxmf_outbox (identity_id, message_id, preference, profile, message, queued_at)
                   VALUES ('{sam}', '{queued}', 'direct', 'default', x'00', 7.0);
                 INSERT INTO lxmf_outbox (identity_id, message_id, preference, profile, message, queued_at)
                   VALUES ('{sam}', '{}', 'direct', 'default', x'00', 7.0);",
                "09".repeat(32),
                "01".repeat(32),
            ))
            .unwrap();
    }
    let again = tempfile::tempdir().unwrap();
    copy_profile(later_copy.path(), again.path());
    let copy = handover_check::summarize(later_copy.path(), false).unwrap();
    assert_eq!(copy.files.len(), 5, "{copy:?}");

    // A file that cannot arrive keeps the identity staged.
    let blocked = StoredFiles::at(&ours.join("files"))
        .unwrap()
        .path("doc.bin");
    fs::create_dir_all(&blocked).unwrap();
    assert!(profile_move::move_into(later_copy.path(), network_root.path()).unwrap());
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Failed);
    assert!(!imported.received);
    assert!(!network_root.path().join(RECEIPT).exists());
    fs::remove_dir(&blocked).unwrap();
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Merged);
    assert!(imported.received);

    assert_eq!(stored(&ours.join("files"), "doc.bin"), b"document");
    assert_eq!(stored(&ours.join("files"), "photo.jpg"), b"photo");
    assert_eq!(stored(&ours.join("files"), "memo.ogg"), b"memo");
    assert_eq!(
        stored(&ours.join("files"), "kept.bin"),
        b"ours",
        "never replaced"
    );
    assert_eq!(
        stored(&network_root.path().join(".ratspeak/files"), "legacy.bin"),
        b"legacy"
    );
    let merged = |host: &Host| {
        (
            rows(
                host,
                "SELECT thread || ':' || number FROM conversation_threads WHERE identity_id = ?1 ORDER BY thread",
                &sam,
            ),
            rows(
                host,
                "SELECT CAST(last_number AS TEXT) FROM conversation_thread_counters WHERE identity_id = ?1",
                &sam,
            ),
            rows(
                host,
                "SELECT peer || ':' || outcome FROM call_log WHERE identity_id = ?1",
                &sam,
            ),
            rows(
                host,
                "SELECT dest_hash FROM muted_conversations WHERE identity_id = ?1",
                &sam,
            ),
            rows(
                host,
                "SELECT message_id FROM lxmf_outbox WHERE identity_id = ?1",
                &sam,
            ),
            rows(
                host,
                "SELECT thread FROM messages WHERE identity_id = ?1 AND content = 'in a thread'",
                &sam,
            ),
            messages(host, &sam).len(),
        )
    };
    let after = merged(&host);
    assert_eq!(after.0, ["here:1", "there:2"], "numbered after ours");
    assert_eq!(after.1, ["2"]);
    assert_eq!(after.2, [format!("{peer}:missed")]);
    assert_eq!(after.3, [peer]);
    assert_eq!(after.4, [queued], "a send only for a message new here");
    assert_eq!(after.5, ["there"]);
    assert_eq!(after.6, 1 + 5 + 2);

    // The same copy again adds nothing.
    assert!(profile_move::move_into(again.path(), network_root.path()).unwrap());
    let imported = network
        .invoke(&ImportHandover { switch_to: false })
        .await
        .unwrap();
    assert_eq!(imported.results[0].result, HandoverCode::Merged);
    assert_eq!(merged(&host), after);

    // Ratspeak's copy goes only while every file it held is here.
    let served = handover_check::summarize(network_root.path(), false).unwrap();
    assert!(handover_check::kept(&copy, &served, network_root.path()));
    StoredFiles::at(&ours.join("files"))
        .unwrap()
        .remove("photo.jpg")
        .unwrap();
    assert!(!handover_check::kept(&copy, &served, network_root.path()));
    drop(network);
    host.stop().await;
}
