//! The offline host: Ratspeak Core's host on `Profile::Offline`, serving a
//! profile's storage while Ratspeak Core is off. It starts no runtime, writes
//! only database rows and staged files, keeps sends in the outbox for the
//! next full host, and refuses what needs the network with `core_off`.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratspeak_host::host::{Host, is_schema_mismatch};
use ratspeak_host::offline::{self, Class};
use ratspeak_host::profile::Profile;
use ratspeak_host::{HostLimits, HostOptions};
use ratspeak_ipc_client::{CallReply, ClientKind, Endpoint, HostClient, Incoming, codes};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

#[path = "support/hosts.rs"]
mod hosts;
use hosts::{CALL, Daemon, call, connect, link_over_loopback, set_up};

const EXIT: Duration = Duration::from_secs(20);
const DELIVERY: Duration = Duration::from_secs(120);
const DESTINATION: &str = "0123456789abcdef0123456789abcdef";

/// A HOME whose Ratspeak Core app folder holds an accepted agreement.
fn agreed_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let app_dir = if cfg!(target_os = "macos") {
        home.path().join("Library/Application Support")
    } else {
        home.path().join(".local/share")
    }
    .join(ratspeak_ipc::CORE_IDENTIFIER);
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("preferences.json"),
        br#"{"agreement":{"documents":{"terms":"2026-11-22"},"at":1}}"#,
    )
    .unwrap();
    home
}

/// A profile with no interfaces yet whose announces take a cheap stamp.
fn quiet_root(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    let config = root.join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    root
}

fn ratspeakd(home: &Path, root: &Path, extra: &[&str]) -> Daemon {
    let name = root.file_name().unwrap_or_default().to_string_lossy();
    let log =
        std::fs::File::create(std::env::temp_dir().join(format!("ratspeakd-{name}.log"))).unwrap();
    Daemon(
        Command::new(env!("CARGO_BIN_EXE_ratspeakd"))
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env_remove("RATSPEAK_DATA_DIR")
            .env("RATSPEAK_DIAGNOSTICS", "1")
            .env("RUST_LOG", "warn")
            .arg("--data-dir")
            .arg(root)
            .args(extra)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    )
}

/// Its exit code within [`EXIT`].
fn exited(daemon: &mut Daemon) -> Option<i32> {
    let deadline = Instant::now() + EXIT;
    while Instant::now() < deadline {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            return Some(status.code().unwrap_or(-1));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// A full host sets up an identity on a quiet profile and stops; its address.
async fn prepared(home: &Path, root: &Path) -> String {
    let mut full = ratspeakd(home, root, &[]);
    let (network, _events) = connect(root, ClientKind::NetworkApp).await;
    let address = set_up(&network, "Alice").await;
    network.shutdown_host("test").await.unwrap();
    assert_eq!(
        tokio::task::spawn_blocking(move || exited(&mut full))
            .await
            .unwrap(),
        Some(0)
    );
    address
}

/// Every file under `dir` but those `skip` names, with a digest of its bytes.
fn tree(dir: &Path, skip: &dyn Fn(&Path) -> bool) -> BTreeMap<PathBuf, u64> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            if skip(&path) {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else {
                use std::hash::{Hash, Hasher};
                let mut digest = std::collections::hash_map::DefaultHasher::new();
                std::fs::read(&path).unwrap().hash(&mut digest);
                files.insert(path.clone(), digest.finish());
            }
        }
    }
    files
}

/// The paths that differ between two trees, for a readable failure.
fn changed(before: &BTreeMap<PathBuf, u64>, after: &BTreeMap<PathBuf, u64>) -> Vec<PathBuf> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn is_database(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("ratspeak.db"))
}

async fn refusal(client: &HostClient, name: &str) -> String {
    match timeout(CALL, client.call(name, json!({}))).await {
        Ok(Ok(_)) => panic!("{name} ran on the offline host"),
        Ok(Err(error)) => {
            if error.code == codes::CORE_OFF {
                assert_eq!(error.message, offline::REFUSAL, "{name}");
            }
            error.code
        }
        Err(_) => panic!("{name} did not answer"),
    }
}

async fn step_for(events: &mut Receiver<Incoming>, client_msg_id: &str) -> Value {
    timeout(CALL, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event))
                    if event.name == "lxmf_step"
                        && event.payload["client_msg_id"] == client_msg_id =>
                {
                    return event.payload;
                }
                Some(_) => {}
                None => panic!("the event stream ended"),
            }
        }
    })
    .await
    .expect("no lxmf_step for the send")
}

fn outbox(root: &Path) -> Vec<(String, String)> {
    let conn = ratspeak_host::db::cipher::open_with_flags(
        root.join(".ratspeak/ratspeak.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut rows = conn
        .prepare("SELECT message_id, profile, length(message) FROM lxmf_outbox ORDER BY queued_at")
        .unwrap();
    rows.query_map([], |row| {
        let length: i64 = row.get(2)?;
        assert!(length > 0, "an outbox record with nothing to send");
        Ok((row.get(0)?, row.get(1)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// The name `stored` has in its identity's folder.
fn fs_name(identities: &Path, stored: &str) -> String {
    let path = ratspeak_vault::stored::StoredFiles::at(identities)
        .unwrap()
        .path(stored);
    path.file_name().unwrap().to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offline_session_writes_only_storage_and_refuses_the_network() {
    let home = agreed_home();
    let root = quiet_root(home.path(), "offline-session");
    prepared(home.path(), &root).await;
    // Everything but the database and the files a send stores stays as it was.
    let skip = |path: &Path| is_database(path) || path.ends_with("files");
    let before = tree(&root.join(".ratspeak"), &skip);

    let mut host = ratspeakd(home.path(), &root, &["--offline"]);
    let (messenger, mut events) = connect(&root, ClientKind::Messenger).await;
    hosts::subscribed(&messenger).await;
    let CallReply::Json(info) = messenger.call("host_info", json!({})).await.unwrap() else {
        panic!("host_info replied with bytes");
    };
    assert_eq!(info["mode"], "offline");
    assert_eq!(info["stage"], "offline");
    assert_eq!(
        ratspeak_ipc::owner::read_owner(&root).unwrap().phase,
        ratspeak_ipc::owner::Phase::Offline
    );
    let status = call(&messenger, "api_network_status", json!({})).await;
    assert_eq!(status["core"], "off");
    assert_eq!(status["connected"], false);
    let progress = call(&messenger, "api_startup_progress", json!({})).await;
    assert_eq!(progress["stage"], "offline");

    // Reads, marks read and sends.
    call(&messenger, "api_lxmf_conversations", json!({})).await;
    call(&messenger, "api_identity", json!({})).await;
    call(&messenger, "api_contacts", json!({})).await;
    call(&messenger, "mark_read", json!({ "hash": DESTINATION })).await;
    let client_msg_id = "out_0123456789abcdef0123456789abcdef";
    let send = json!({ "args": { "dest_hash": DESTINATION, "content": "written while off", "client_msg_id": client_msg_id } });
    let sent = call(&messenger, "send_lxmf_message", send.clone()).await;
    let msg_id = sent["msg_id"].as_str().unwrap().to_owned();
    let step = step_for(&mut events, client_msg_id).await;
    assert_eq!(step["step"], "waiting");
    assert_eq!(step["reason"], "core_off");
    assert_eq!(step["msg_id"], msg_id.as_str());
    // The same send again answers with the message the first made.
    let again = call(&messenger, "send_lxmf_message", send).await;
    assert_eq!(again["msg_id"], msg_id.as_str());
    let conversation = call(
        &messenger,
        "api_conversation",
        json!({ "destHash": DESTINATION }),
    )
    .await;
    assert!(
        conversation.to_string().contains("written while off"),
        "{conversation}"
    );
    let stored = send_photo(&messenger).await;
    // History's files read without a runtime.
    let metadata = call(
        &messenger,
        "api_file_metadata",
        json!({ "storedName": stored }),
    )
    .await;
    assert_eq!(metadata["inline_image"], true, "{metadata}");

    // What needs the network says so, to every client.
    for name in offline::NETWORK {
        let messenger_may = ratspeak_api::MESSENGER_COMMANDS.contains(name);
        if messenger_may {
            assert_eq!(refusal(&messenger, name).await, codes::CORE_OFF, "{name}");
        }
    }
    let (cli, _cli_events) = connect(&root, ClientKind::Cli).await;
    for name in offline::NETWORK {
        assert_eq!(refusal(&cli, name).await, codes::CORE_OFF, "{name}");
    }
    // Every registered command the messenger may call is classified on purpose.
    for name in ratspeak_api::MESSENGER_COMMANDS {
        if ratspeak_host::registry::handler(name).is_none()
            || offline::class(name) == Class::Storage
        {
            continue;
        }
        assert!(offline::NETWORK.contains(name), "{name} is not classified");
    }

    messenger.shutdown_host("test").await.unwrap();
    assert_eq!(
        tokio::task::spawn_blocking(move || exited(&mut host))
            .await
            .unwrap(),
        Some(0)
    );
    assert!(!ratspeak_ipc::host_running(&root).unwrap());
    assert!(
        !ratspeak_ipc::owner::turned_off(&root),
        "a test stop is no Turn off"
    );
    let after = tree(&root.join(".ratspeak"), &skip);
    assert!(after == before, "changed: {:?}", changed(&before, &after));

    // The message and the photo wait in the outbox, the photo by reference to its stored file.
    let rows = outbox(&root);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], (msg_id, "message".to_owned()));
    assert_eq!(rows[1].1, "attachment");
    let files = root.join(".ratspeak/identities");
    let kept = tree(&files, &|_| false);
    let on_disk = fs_name(&files, &stored);
    assert!(
        kept.keys().any(|path| path.ends_with(&on_disk)),
        "{stored} is not in the identity's files: {:?}",
        kept.keys()
            .filter(|path| path.to_string_lossy().contains("/files/"))
            .collect::<Vec<_>>()
    );
}

/// Stage and send a small photo; its stored name.
async fn send_photo(messenger: &HostClient) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD as B64};
    let (width, height) = (64u32, 48u32);
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&(54 + width * height * 3).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&width.to_le_bytes());
    bmp.extend_from_slice(&height.to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&[0; 24]);
    bmp.extend((0..width * height * 3).map(|index| (index % 251) as u8));
    let begun = call(
        messenger,
        "begin_attachment_stage",
        json!({ "args": { "file_name": "photo.bmp", "mime": "image/bmp", "declared_size": bmp.len(), "is_image": true } }),
    )
    .await;
    let token = begun["token"].as_str().unwrap().to_owned();
    call(
        messenger,
        "append_attachment_stage",
        json!({ "args": { "token": token, "offset": 0, "data_base64": B64.encode(&bmp) } }),
    )
    .await;
    call(
        messenger,
        "prepare_image_attachment_stage",
        json!({ "args": { "token": token, "profile": "medium" } }),
    )
    .await;
    let sent = call(
        messenger,
        "send_lxmf_with_staged_attachment",
        json!({ "args": { "dest_hash": DESTINATION, "staging_token": token, "client_msg_id": "out_fedcba9876543210fedcba9876543210" } }),
    )
    .await;
    sent["file"]["stored_name"]
        .as_str()
        .unwrap_or_else(|| panic!("the send names no stored file: {sent}"))
        .to_owned()
}

// Read and write: a message written while Core is off goes out once a full
// host serves the profile again, signed there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_written_while_core_is_off_is_delivered_once_it_is_on() {
    let home = agreed_home();
    let alice_root = quiet_root(home.path(), "offline-alice");
    let bob_root = quiet_root(home.path(), "offline-bob");
    let _bob = ratspeakd(home.path(), &bob_root, &[]);
    let mut alice = ratspeakd(home.path(), &alice_root, &[]);
    let (alice_network, _a) = connect(&alice_root, ClientKind::NetworkApp).await;
    let (bob_network, _b) = connect(&bob_root, ClientKind::NetworkApp).await;
    let (bob_messenger, mut bob_events) = connect(&bob_root, ClientKind::Messenger).await;
    hosts::subscribed(&bob_messenger).await;
    set_up(&alice_network, "Alice").await;
    let bob_lxmf = set_up(&bob_network, "Bob").await;
    link_over_loopback(&alice_network, &bob_network).await;
    alice_network.shutdown_host("test").await.unwrap();
    assert_eq!(
        tokio::task::spawn_blocking(move || exited(&mut alice))
            .await
            .unwrap(),
        Some(0)
    );

    let mut offline_host = ratspeakd(home.path(), &alice_root, &["--offline"]);
    let (messenger, _events) = connect(&alice_root, ClientKind::Messenger).await;
    let text = "written while Ratspeak Core was off";
    call(
        &messenger,
        "send_lxmf_message",
        json!({ "args": { "dest_hash": bob_lxmf, "content": text } }),
    )
    .await;
    messenger.shutdown_host("test").await.unwrap();
    assert_eq!(
        tokio::task::spawn_blocking(move || exited(&mut offline_host))
            .await
            .unwrap(),
        Some(0)
    );
    assert_eq!(outbox(&alice_root).len(), 1);

    let _alice = ratspeakd(home.path(), &alice_root, &[]);
    let (alice_network, _a) = connect(&alice_root, ClientKind::NetworkApp).await;
    hosts::ready(&alice_network, "Alice").await;
    timeout(DELIVERY, async {
        let mut announced: Option<Instant> = None;
        loop {
            if announced.is_none_or(|at| at.elapsed() > Duration::from_secs(10)) {
                call(&bob_network, "trigger_announce", json!({})).await;
                announced = Some(Instant::now());
            }
            match timeout(Duration::from_secs(1), bob_events.recv()).await {
                Ok(Some(Incoming::Event(event)))
                    if event.name == "lxmf_message" && event.payload.to_string().contains(text) =>
                {
                    return;
                }
                Ok(None) => panic!("Bob's event stream ended"),
                _ => {}
            }
        }
    })
    .await
    .expect("Bob never received the message written while Core was off");
}

fn schema(root: &Path, change: i64) {
    let conn = ratspeak_host::db::cipher::open(root.join(".ratspeak/ratspeak.db")).unwrap();
    conn.execute("UPDATE schema_version SET version = version + ?1", [change])
        .unwrap();
}

fn offline_options(root: &Path) -> HostOptions {
    HostOptions {
        profile: Profile::Offline,
        exact_schema: true,
        ..HostOptions::at(Endpoint::for_data_root(root))
    }
}

// It never migrates: one schema older or newer is refused, every file as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offline_host_opens_only_this_builds_schema() {
    let home = agreed_home();
    let root = quiet_root(home.path(), "offline-schema");
    prepared(home.path(), &root).await;
    for change in [-1, 1] {
        schema(&root, change);
        let before = tree(&root, &|_| false);
        assert_eq!(
            offline::probe(&root, true),
            offline::Probe {
                ok: false,
                reason: "schema"
            }
        );
        let Err(error) = Host::start_with_options(
            root.clone(),
            "test",
            HostLimits::offline(),
            offline_options(&root),
        )
        .await
        else {
            panic!("an offline host opened schema {change:+}");
        };
        assert!(is_schema_mismatch(&error), "{error}");
        // A failed start in this process keeps its lock until the process ends.
        ratspeak_runtime::owner_lock::release_owner_lock(&root);
        let mut daemon = ratspeakd(home.path(), &root, &["--offline"]);
        assert_eq!(
            tokio::task::spawn_blocking(move || exited(&mut daemon))
                .await
                .unwrap(),
            Some(9)
        );
        let after = tree(&root, &|_| false);
        assert!(
            after == before,
            "schema {change:+} was touched: {:?}",
            changed(&before, &after)
        );
        schema(&root, -change);
    }
}

// A PIN keeps the identity's data behind the unlock, which needs Core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_identity_stays_locked_offline() {
    let home = agreed_home();
    let root = quiet_root(home.path(), "offline-locked");
    prepared(home.path(), &root).await;
    let identities = root.join(".ratspeak/identities");
    let active = std::fs::read_dir(&identities)
        .unwrap()
        .flatten()
        .find(|entry| entry.path().is_dir())
        .unwrap()
        .path();
    std::fs::write(active.join("identity.enc"), b"sealed").unwrap();
    assert_eq!(offline::probe(&root, true).reason, "locked");

    let host = Host::start_with_options(
        root.clone(),
        "test",
        HostLimits::offline(),
        offline_options(&root),
    )
    .await
    .unwrap();
    let (messenger, _events) = HostClient::connect(host.endpoint(), ClientKind::Messenger, "test")
        .await
        .unwrap();
    let CallReply::Json(info) = messenger.call("host_info", json!({})).await.unwrap() else {
        panic!("host_info replied with bytes");
    };
    assert_eq!(info["identity"]["locked"], true);
    let refused = messenger
        .call("api_lxmf_conversations", json!({}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::LOCKED);
    let unlock = messenger
        .call("unlock_identity", json!({}))
        .await
        .unwrap_err();
    assert_eq!(unlock.code, codes::CORE_OFF);
    drop(messenger);
    host.stop().await;
}

// The probe answers from what is there and writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_says_why_and_writes_nothing() {
    let home = agreed_home();
    let empty = home.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(offline::probe(&empty, true).reason, "no_identity");
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);

    let root = quiet_root(home.path(), "offline-probe");
    prepared(home.path(), &root).await;
    let before = tree(&root, &|_| false);
    assert_eq!(offline::probe(&root, false).reason, "agreement");
    assert_eq!(
        offline::probe(&root, true),
        offline::Probe {
            ok: true,
            reason: "ok"
        }
    );
    let printed = Command::new(env!("CARGO_BIN_EXE_ratspeakd"))
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .args(["--offline", "--probe", "--data-dir"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(printed.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&printed.stdout).unwrap(),
        json!({ "ok": true, "reason": "ok" })
    );
    let after = tree(&root, &|_| false);
    assert!(
        after == before,
        "the probe wrote: {:?}",
        changed(&before, &after)
    );

    let mut full = ratspeakd(home.path(), &root, &[]);
    let (network, _events) = connect(&root, ClientKind::NetworkApp).await;
    assert_eq!(offline::probe(&root, true).reason, "busy");
    network.shutdown_host("test").await.unwrap();
    tokio::task::spawn_blocking(move || exited(&mut full))
        .await
        .unwrap();
}

// iPhone's budget: going to the background stops the host and frees the
// profile at once, a write under way included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offline_host_frees_the_profile_within_250_ms_of_a_stop() {
    use ratspeak_host::embedded::{self, EmbeddedHost, Outcome, Phase};
    let home = agreed_home();
    let root = quiet_root(home.path(), "offline-stop");
    prepared(home.path(), &root).await;
    assert!(ratspeak_ipc::transport::set_handoff_connector(
        embedded::connector()
    ));
    let host = EmbeddedHost::start(
        root.clone(),
        "test",
        HostLimits::offline(),
        HostOptions {
            profile: Profile::Offline,
            exact_schema: true,
            ..HostOptions::default()
        },
    )
    .unwrap();
    assert_eq!(host.wait(Duration::from_secs(20)), Phase::Serving);
    let (messenger, _events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    let writing = tokio::spawn(async move {
        for index in 0.. {
            let send =
                json!({ "args": { "dest_hash": DESTINATION, "content": format!("note {index}") } });
            if messenger.call("send_lxmf_message", send).await.is_err() {
                return index;
            }
        }
        unreachable!()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let stopped = tokio::task::spawn_blocking(move || host.stop())
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(stopped, Some(Outcome::Stopped));
    assert!(
        !ratspeak_ipc::host_running(&root).unwrap(),
        "the stop left the profile locked"
    );
    assert!(took <= Duration::from_millis(250), "the stop took {took:?}");
    assert!(writing.await.unwrap() > 0, "no write was under way");
}
