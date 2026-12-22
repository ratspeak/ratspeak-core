//! Identity-switch isolation cases that need whole hosts: after a switch the
//! first identity is gone from everything the host answers and from the
//! wire, and a host killed anywhere in a switch comes back consistent. Each host is its own `ratspeakd`, driven only over IPC.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use ratspeak_ipc_client::{CallReply, ClientKind, HostClient, Incoming};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};

#[path = "support/hosts.rs"]
#[allow(dead_code)]
mod hosts;
use hosts::{CALL, SETUP, call, connect, create_identity, daemon, free_port, ready, set_up};

const PASSCODE: &str = "correct horse";

/// A contact card for a fresh identity, with that identity's LXMF address.
fn contact_card(name: &str) -> (String, String) {
    let identity = rns_identity::identity::Identity::new();
    let lxmf = hex::encode(
        rns_identity::destination::Destination::hash_from_name_and_identity(
            ratspeak_common::LXMF_DELIVERY_APP_NAME,
            Some(&identity.hash),
        ),
    );
    let card = format!(
        "RSCP1:{}:{lxmf}:{}:{}",
        B64URL.encode(name),
        hex::encode(identity.hash),
        B64URL.encode(identity.get_public_key()),
    );
    (card, lxmf)
}

/// What the active identity is known by: its hash, LXMF address and key.
async fn fingerprints(network: &HostClient) -> Vec<String> {
    let identity = call(network, "api_identity", json!({})).await;
    let card = call(network, "api_contact_card", json!({})).await;
    let mut marks = vec![
        identity["hash"].as_str().unwrap().to_owned(),
        identity["lxmf_destination"].as_str().unwrap().to_owned(),
        card["public_key"].as_str().unwrap().to_owned(),
        card["public_key_base64"].as_str().unwrap().to_owned(),
    ];
    let key = hex::decode(&marks[2]).unwrap();
    marks.push(B64URL.encode(&key));
    assert_eq!(marks[3], B64.encode(&key));
    marks
}

async fn active(network: &HostClient) -> String {
    call(network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn switch_to(network: &HostClient, hash: &str, name: &str) {
    call(network, "switch_identity", json!({ "hash": hash })).await;
    assert_eq!(active(network).await, hash);
    ready(network, name).await;
}

/// The next event named `name`, skipping the rest.
async fn next_event(events: &mut tokio::sync::mpsc::Receiver<Incoming>, name: &str) -> Value {
    timeout(SETUP, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) if event.name == name => return event.payload,
                Some(Incoming::Closed) | None => panic!("events ended before {name}"),
                Some(_) => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {name}"))
}

/// Every read the host answers without arguments, from the wire contract.
/// Left out: what changes state, what lists identities on purpose (the
/// switcher), and the opt-in diagnostic log, which is the user's own file.
fn reads_without_arguments() -> Vec<String> {
    const LEFT_OUT: &[&str] = &[
        "api_clear_announces",
        "api_clear_contacts",
        "api_clear_messages",
        "api_clear_paths",
        "api_factory_reset",
        "api_reset_database",
        "api_setup_restart",
        "api_list_identities",
        "api_diagnostic_log",
        "api_diagnostic_log_tail",
    ];
    let contract: Value = serde_json::from_str(include_str!("../../../api/wire-contract.json"))
        .expect("the wire contract parses");
    let mut reads = Vec::new();
    for (name, command) in contract["commands"].as_object().unwrap() {
        let input = command["args"]["$ref"]
            .as_str()
            .and_then(|r| r.rsplit('/').next())
            .map(|r| &contract["inputs"][r]);
        let required = input
            .and_then(|i| i["required"].as_array())
            .is_some_and(|r| !r.is_empty());
        if name.starts_with("api_") && !required && !LEFT_OUT.contains(&name.as_str()) {
            reads.push(name.clone());
        }
    }
    assert!(reads.len() > 30, "the contract lists the reads: {reads:?}");
    reads
}

async fn answer(client: &HostClient, name: &str, payload: Value) -> String {
    match timeout(CALL, client.call(name, payload)).await {
        Ok(Ok(CallReply::Json(value))) => value.to_string(),
        Ok(Ok(CallReply::Binary(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Err(error)) => format!("{} {}", error.code, error.message),
        Err(_) => panic!("{name} did not answer within {CALL:?}"),
    }
}

/// No hash or key from A remains in host state after the switch to
/// B. Every read any app can make, and every event a client subscribing
/// afresh receives, is searched for A's hash, address, key, name, contact and
/// message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_of_the_previous_identity_is_left_to_read() {
    let root = tempfile::tempdir().unwrap();
    let _host = daemon(root.path());
    let (network, _n) = connect(root.path(), ClientKind::NetworkApp).await;
    set_up(&network, "Alderwood").await;
    let mut marks = fingerprints(&network).await;
    let (card, contact) = contact_card("Quillon Marsh");
    call(&network, "import_contact_card", json!({ "payload": card })).await;
    let (messenger, _m) = connect(root.path(), ClientKind::Messenger).await;
    call(
        &messenger,
        "send_lxmf_message",
        json!({ "args": { "dest_hash": contact, "content": "alderwood-private-note" } }),
    )
    .await;
    let conversations = call(&messenger, "api_lxmf_conversations", json!({})).await;
    assert!(
        conversations.to_string().contains(&contact),
        "the search finds A's data while A is active: {conversations}"
    );
    // A server A connected to: its connection history is A's own.
    call(
        &network,
        "add_tcp_connection",
        json!({ "args": { "name": "Alderwood Hub", "host": "alderwood-hub.invalid", "port": 4242 } }),
    )
    .await;
    let history = call(&network, "api_connection_history", json!({})).await;
    assert!(
        history.to_string().contains("alderwood-hub.invalid"),
        "A's server is in A's history: {history}"
    );
    marks.extend([
        "Alderwood".into(),
        "alderwood-private-note".into(),
        "alderwood-hub.invalid".into(),
    ]);
    // A's contact, too, everywhere: the peers A met and imported are A's own.
    // Only the reads that ask by the contact echo it back.
    let contact_marks = [contact.clone(), "Quillon".to_owned()];
    const NO_CONTACT_CHECK: &[&str] = &["api_conversation", "get_conversation"];

    let birch = create_identity(&network, "Birch").await["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    switch_to(&network, &birch, "Birch").await;

    let (cli, _c) = connect(root.path(), ClientKind::Cli).await;
    let (fresh, mut fresh_events) = connect(root.path(), ClientKind::Messenger).await;
    hosts::subscribed(&fresh).await;
    let mut answers = Vec::new();
    for read in reads_without_arguments() {
        for client in [&network, &messenger, &cli] {
            answers.push((read.clone(), answer(client, &read, json!({})).await));
        }
    }
    for (read, payload) in [
        ("api_conversation", json!({ "destHash": contact })),
        ("get_conversation", json!({ "hash": contact })),
        ("api_search_messages", json!({ "q": "alderwood" })),
        ("host_info", json!({})),
        ("host_clients", json!({})),
    ] {
        answers.push((read.to_owned(), answer(&network, read, payload).await));
    }
    // What a client subscribing now is sent: snapshots and anything queued.
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Ok(Some(incoming)) = timeout(
        deadline.saturating_duration_since(Instant::now()),
        fresh_events.recv(),
    )
    .await
    {
        if let Incoming::Event(event) = incoming {
            answers.push((format!("event {}", event.name), event.payload.to_string()));
        }
    }
    for (read, text) in &answers {
        let shared = NO_CONTACT_CHECK.contains(&read.as_str());
        let contact = contact_marks.iter().filter(|_| !shared);
        for mark in marks.iter().chain(contact) {
            assert!(
                !text
                    .to_ascii_lowercase()
                    .contains(&mark.to_ascii_lowercase()),
                "{read} still carries A's {mark:?}: {text}"
            );
        }
    }
}

async fn connect_to(client: &HostClient, port: u16) {
    call(
        client,
        "add_tcp_connection",
        json!({ "args": { "name": "Loopback", "host": "127.0.0.1", "port": port } }),
    )
    .await;
}

/// After the switch the host says nothing as A. Bob, linked to Alice
/// over loopback, hears A before the switch; after it he hears B and nothing
/// signed by A, even when he goes looking for A's address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_previous_identity_is_silent_on_the_wire() {
    let (alice_root, bob_root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Announces are always stamped; a debug build makes the default value slowly.
    for root in [&alice_root, &bob_root] {
        let dir = root.path().join(".ratspeak/reticulum");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config"),
            "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[logging]\nloglevel = 4\n\n[interfaces]\n",
        )
        .unwrap();
    }
    let (_alice, _bob) = (daemon(alice_root.path()), daemon(bob_root.path()));
    let (alice, _a) = connect(alice_root.path(), ClientKind::NetworkApp).await;
    let (bob, _b) = connect(bob_root.path(), ClientKind::NetworkApp).await;
    // On screen, as a window is: a host nobody shows polls its network slowly.
    for client in [&alice, &bob] {
        client.set_visibility(true).await.unwrap();
    }
    let a_lxmf = set_up(&alice, "Ash").await;
    let a_hash = active(&alice).await;
    set_up(&bob, "Bob").await;
    let port = free_port();
    call(
        &bob,
        "add_tcp_server",
        json!({ "args": { "name": "Loopback", "listen_ip": "127.0.0.1", "listen_port": port } }),
    )
    .await;
    // Interfaces belong to an identity, so each of Alice's connects on its own.
    connect_to(&alice, port).await;

    let heard = |hash: String| {
        let bob = &bob;
        async move {
            call(bob, "api_announces", json!({}))
                .await
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["hash"] == hash.as_str())
        }
    };
    let deadline = Instant::now() + SETUP;
    while !heard(a_lxmf.clone()).await {
        assert!(Instant::now() < deadline, "Bob never heard A");
        call(&alice, "trigger_announce", json!({})).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let b_hash = create_identity(&alice, "Elm").await["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    switch_to(&alice, &b_hash, "Elm").await;
    connect_to(&alice, port).await;
    let b_lxmf = call(&alice, "api_identity", json!({})).await["lxmf_destination"]
        .as_str()
        .unwrap()
        .to_owned();
    call(&bob, "api_clear_announces", json!({})).await;

    // Bob writes to A, which needs a path to A: only A could answer it.
    let (bob_messenger, _m) = connect(bob_root.path(), ClientKind::Messenger).await;
    call(
        &bob_messenger,
        "send_lxmf_message",
        json!({ "args": { "dest_hash": a_lxmf, "content": "anyone there?" } }),
    )
    .await;
    let deadline = Instant::now() + SETUP;
    while !heard(b_lxmf.clone()).await {
        assert!(Instant::now() < deadline, "Bob never heard B");
        call(&alice, "trigger_announce", json!({})).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Room for anything still on its way: path answers, announce rebroadcasts.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let announces = call(&bob, "api_announces", json!({})).await;
    for mark in [&a_lxmf, &a_hash] {
        assert!(
            !announces.to_string().contains(mark.as_str()),
            "Bob heard A ({mark}) after the switch: {announces}"
        );
    }
    let conversations = call(&alice, "api_lxmf_conversations", json!({})).await;
    assert!(
        !conversations.to_string().contains("anyone there?"),
        "B received A's mail: {conversations}"
    );
}

/// Cubic toward zero: kills cluster early in the switch, where its steps are.
struct Moments(u64);

impl Moments {
    fn millis(&mut self, max: f64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let unit = (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64;
        (unit.powi(3) * max) as u64
    }
}

async fn contacts(messenger: &HostClient) -> String {
    call(messenger, "api_contacts", json!({})).await.to_string()
}

/// Kill the host at each step of a switch. When it comes back exactly
/// one identity is active, it is the one the switch left or the one it was
/// going to, no switch is half done, the event epoch is new, a passcode
/// identity is locked again, and each identity sees only its own contact.
/// `RATSPEAK_SWITCH_KILL_ROUNDS` sets the kills; `RATSPEAK_SWITCH_SEED` replays a run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_killed_in_a_switch_comes_back_whole() {
    let rounds: u64 = std::env::var("RATSPEAK_SWITCH_KILL_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let seed: u64 = std::env::var("RATSPEAK_SWITCH_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
                | 1
        });
    eprintln!("identity switch: {rounds} kills, RATSPEAK_SWITCH_SEED={seed}");
    let mut moments = Moments(seed);

    let root = tempfile::tempdir().unwrap();
    let mut host = daemon(root.path());
    let (network, _n) = connect(root.path(), ClientKind::NetworkApp).await;
    set_up(&network, "Ash").await;
    let ash = active(&network).await;
    let (ash_card, ash_contact) = contact_card("Contact of Ash");
    call(
        &network,
        "import_contact_card",
        json!({ "payload": ash_card }),
    )
    .await;
    let elm = create_identity(&network, "Elm").await["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    switch_to(&network, &elm, "Elm").await;
    let (elm_card, elm_contact) = contact_card("Contact of Elm");
    call(
        &network,
        "import_contact_card",
        json!({ "payload": elm_card }),
    )
    .await;
    call(
        &network,
        "set_identity_passcode",
        json!({ "args": { "hash": elm, "passcode": PASSCODE } }),
    )
    .await;
    switch_to(&network, &ash, "Ash").await;
    drop(network);

    let own = |hash: &str| {
        if hash == ash {
            (&ash_contact, &elm_contact)
        } else {
            (&elm_contact, &ash_contact)
        }
    };
    let mut target = elm.clone();
    for round in 0..rounds {
        let (network, mut events) = connect(root.path(), ClientKind::NetworkApp).await;
        hosts::subscribed(&network).await;
        let before = call(&network, "host_info", json!({})).await;
        let from = before["identity"]["active"].as_str().unwrap().to_owned();
        let switch = {
            let target = target.clone();
            tokio::spawn(async move {
                network
                    .call("switch_identity", json!({ "hash": target }))
                    .await
            })
        };
        next_event(&mut events, "identity_switching").await;
        tokio::time::sleep(Duration::from_millis(moments.millis(1500.0))).await;
        host.0.kill().unwrap();
        host.0.wait().unwrap();
        let _ = switch.await;
        host = daemon(root.path());

        let (network, _n) = connect(root.path(), ClientKind::NetworkApp).await;
        let deadline = Instant::now() + SETUP;
        let info = loop {
            let info = call(&network, "host_info", json!({})).await;
            let settled = info["switching"] == false
                && (info["stage"] == "ready" || info["identity"]["locked"] == true);
            if settled {
                break info;
            }
            assert!(
                Instant::now() < deadline,
                "round {round}: never settled: {info}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert_ne!(info["epoch"], before["epoch"], "round {round}: same epoch");
        let now = info["identity"]["active"].as_str().unwrap().to_owned();
        assert!(
            now == from || now == target,
            "round {round}: {now} is neither {from} nor {target}"
        );
        let listed = call(&network, "api_list_identities", json!({})).await;
        let actives: Vec<_> = listed
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["is_active"] == 1 || i["is_active"] == true)
            .map(|i| i["hash"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            actives,
            std::slice::from_ref(&now),
            "round {round}: {listed}"
        );
        if now == elm {
            assert_eq!(
                info["identity"]["locked"], false,
                "round {round}: only the host restarted"
            );
        }
        ready(&network, "the active identity").await;
        let (messenger, _m) = connect(root.path(), ClientKind::Messenger).await;
        let list = contacts(&messenger).await;
        let (mine, theirs) = own(&now);
        assert!(
            list.contains(mine.as_str()),
            "round {round}: lost its contact: {list}"
        );
        assert!(
            !list.contains(theirs.as_str()),
            "round {round}: the other identity's contact: {list}"
        );
        target = if now == ash { elm.clone() } else { ash.clone() };
    }
}
