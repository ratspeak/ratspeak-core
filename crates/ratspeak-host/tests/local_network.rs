//! Turning Local Network on from Ratspeak, on a throwaway `ratspeakd`: the
//! status Ratspeak reads says it is starting until it is up, and never that it
//! could not start (phones showed "Can't start" for the seconds between the
//! switch and the next stats poll).

use std::time::Duration;

use ratspeak_ipc_client::ClientKind;
use serde_json::{Value, json};
use tokio::time::Instant;

#[path = "support/hosts.rs"]
#[allow(dead_code)]
mod hosts;
use hosts::{call, connect, daemon, free_port, set_up};

const WAIT: Duration = Duration::from_secs(60);

fn local_item(status: &Value) -> Option<Value> {
    status["ways"]
        .as_array()?
        .iter()
        .find(|way| way["kind"] == "local")?["items"]
        .as_array()?
        .first()
        .cloned()
}

/// Polls what Ratspeak reads until Local Network is up, failing on any trouble on the way.
async fn up_without_trouble(client: &ratspeak_ipc_client::HostClient, what: &str) {
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    loop {
        let status = call(client, "api_network_status", json!({})).await;
        if let Some(item) = local_item(&status) {
            assert_eq!(
                item.get("trouble_code"),
                None,
                "{what}: a start under way is no trouble: {item} after {seen:?}"
            );
            if item["state"] == "up" {
                return;
            }
            seen.push(item["state"].clone());
        }
        assert!(
            Instant::now() < deadline,
            "{what}: Local Network never came up: {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_network_starting_is_never_reported_as_a_failure() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    let _host = daemon(root.path());
    let (network, _) = connect(root.path(), ClientKind::NetworkApp).await;
    set_up(&network, "Sam").await;
    let (messenger, _) = connect(root.path(), ClientKind::Messenger).await;

    // A group and ports of its own, on loopback only, so it reaches no other machine.
    // Ratspeak may not set options, so Ratspeak Core turns it on the first time.
    let options = json!({
        "group_id": format!("rslocaltest{}", std::process::id()),
        "devices": ["lo0", "lo"],
        "discovery_port": free_port(),
        "data_port": free_port(),
    });
    call(
        &network,
        "enable_auto_interface",
        json!({ "options": options.clone() }),
    )
    .await;
    up_without_trouble(&messenger, "turned on").await;

    // Ratspeak's switch: off pauses it, on resumes it.
    let args = json!({ "args": { "name": "Local Network", "iface_type": "auto" } });
    call(&messenger, "pause_interface", args.clone()).await;
    let deadline = Instant::now() + WAIT;
    while local_item(&call(&messenger, "api_network_status", json!({})).await)
        .is_some_and(|item| item["state"] != "paused")
    {
        assert!(Instant::now() < deadline, "Local Network never paused");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    call(&messenger, "resume_interface", args).await;
    up_without_trouble(&messenger, "resumed").await;

    // New options keep a passphrase set by hand.
    let file = std::fs::read_dir(root.path().join(".ratspeak/identities"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("reticulum/config"))
        .find(|file| file.exists())
        .expect("the identity's own config");
    let by_hand = std::fs::read_to_string(&file).unwrap().replace(
        "type = AutoInterface\n",
        "type = AutoInterface\n    passphrase = orchard\n",
    );
    std::fs::write(&file, by_hand).unwrap();
    let mut changed = options.clone();
    changed["configured_bitrate"] = json!(5_000_000);
    call(
        &network,
        "update_auto_interface",
        json!({ "oldName": "Local Network", "name": "Home", "options": changed }),
    )
    .await;
    up_without_trouble(&network, "changed").await;
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("[[Home]]") && !saved.contains("[[Local Network]]"));
    assert!(
        saved.contains("passphrase = orchard") && saved.contains("configured_bitrate = 5000000")
    );
}
