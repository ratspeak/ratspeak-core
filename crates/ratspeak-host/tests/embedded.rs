//! Standalone Ratspeak's own host: on a thread of its own, with no listener
//! and no socket file, reached only as the messenger through connections it
//! adopts, and giving its profile back when it stops.
#![cfg(unix)]

use std::time::Duration;

use ratspeak_host::embedded::{self, EmbeddedHost, Outcome, Phase};
use ratspeak_host::profile::Profile;
use ratspeak_host::{HostLimits, HostOptions, MemoryPressure};
use ratspeak_ipc::transport::set_handoff_connector;
use ratspeak_ipc_client::{CallReply, ClientError, ClientKind, Endpoint, HostClient, codes};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(20);

/// Embedded hosts share the process's one handoff connector, so tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn start(root: &std::path::Path) -> EmbeddedHost {
    static CONNECTOR: std::sync::Once = std::sync::Once::new();
    CONNECTOR.call_once(|| assert!(set_handoff_connector(embedded::connector())));
    let host = EmbeddedHost::start(
        root.to_path_buf(),
        "test",
        HostLimits::phone_extension(),
        HostOptions {
            profile: Profile::Embedded,
            ..HostOptions::default()
        },
    )
    .unwrap();
    assert_eq!(host.wait(WAIT), Phase::Serving);
    host
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_messenger_reaches_its_own_host_with_no_socket_and_the_profile_frees_on_stop() {
    let _turn = TURN.lock().await;
    let root = tempfile::tempdir().unwrap();
    let host = start(root.path());
    let Endpoint::Socket(socket) = Endpoint::for_data_root(root.path()) else {
        unreachable!("unix roots have sockets")
    };
    assert!(!socket.exists(), "an embedded host bound {socket:?}");
    assert!(ratspeak_ipc::host_running(root.path()).unwrap());

    let (messenger, _events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    let CallReply::Json(info) = messenger.call("host_info", json!({})).await.unwrap() else {
        panic!("host_info replied with bytes");
    };
    assert_eq!(info["host_version"], "test");
    // Every connection is handed over as the messenger's.
    for wrong in [ClientKind::NetworkApp, ClientKind::Cli] {
        match HostClient::connect(&Endpoint::Handoff, wrong, "test").await {
            Err(ClientError::Rejected(error)) => assert_eq!(error.code, codes::FORBIDDEN),
            other => panic!("{wrong:?} admitted: {:?}", other.map(|_| ())),
        }
    }
    // Its own host shows it a phrase, and still no key.
    for (name, refused) in [
        ("reveal_identity_mnemonic", false),
        ("api_export_identity_backup_base64", true),
    ] {
        let error = messenger.call(name, json!({})).await.unwrap_err();
        assert_eq!(error.code == codes::FORBIDDEN, refused, "{name}");
    }
    assert!(host.connect().is_ok());
    for pressure in [MemoryPressure::Critical, MemoryPressure::Normal] {
        host.memory_pressure(pressure);
    }
    assert!(!socket.exists());

    drop(messenger);
    let stopped = tokio::task::spawn_blocking(move || host.stop())
        .await
        .unwrap();
    assert_eq!(stopped, Some(Outcome::Stopped));
    assert!(
        !ratspeak_ipc::host_running(root.path()).unwrap(),
        "a stopped embedded host kept its profile locked"
    );
    // The profile can be served again, by this process or another.
    let again = start(root.path());
    let stopped = tokio::task::spawn_blocking(move || again.stop())
        .await
        .unwrap();
    assert_eq!(stopped, Some(Outcome::Stopped));
}

// Standalone Ratspeak's host runs no radios, Local Network or Activity, and
// says what they need.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_embedded_host_refuses_what_only_ratspeak_core_runs() {
    let _turn = TURN.lock().await;
    let root = tempfile::tempdir().unwrap();
    let host = start(root.path());
    let state = host.serving().unwrap().state.upgrade().unwrap();
    assert_eq!(state.profile(), Profile::Embedded);
    for name in [
        "enable_auto_interface",
        "scan_ble_devices",
        "activity_start",
        "activity_resume",
    ] {
        let Err(refused) = ratspeak_host::dispatch(state.clone(), name, json!({})).await else {
            panic!("{name} ran on an embedded host");
        };
        assert_eq!(refused.message, "This needs Ratspeak Core", "{name}");
    }
    // Nor does it offer a Local Network switch that could only refuse.
    let Ok(ratspeak_host::Reply::Json(status)) =
        ratspeak_host::dispatch(state.clone(), "api_network_status", json!({})).await
    else {
        panic!("api_network_status gave no JSON");
    };
    assert_eq!(status["local"]["available"], false, "{status}");
    drop(state);
    let (messenger, _events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    messenger.shutdown_host("test").await.unwrap();
    let ended = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + WAIT;
        while host.phase() == Phase::Serving && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        host.phase()
    })
    .await
    .unwrap();
    assert_eq!(ended, Phase::Ended(Outcome::ClientStop));
}

// A contract field's default holds over IPC: Ratspeak's welcome joins Ruby and
// Emerald without `acceptLimits`, so Diamond without it reaches its own rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_omitted_argument_takes_its_contract_default() {
    let _turn = TURN.lock().await;
    let root = tempfile::tempdir().unwrap();
    let host = start(root.path());
    let (messenger, _events) =
        HostClient::connect(&Endpoint::Handoff, ClientKind::Messenger, "test")
            .await
            .unwrap();
    messenger
        .call("api_setup_create", json!({ "displayName": "Sam" }))
        .await
        .unwrap();
    let refused = messenger
        .call("join_official_server", json!({ "id": "ratspeak-diamond" }))
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::BAD_REQUEST);
    assert_eq!(refused.message, "Show Diamond's limits before joining it.");
    messenger.shutdown_host("test").await.unwrap();
    drop(host);
}
