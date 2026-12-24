//! The host over its real socket: handshake rules, calls by name, events per
//! client kind, replay, visibility, ownership and stop. A fresh profile stays
//! in setup mode, so no network interface starts.

use std::time::Duration;

use ratspeak_host::host::{Host, is_profile_busy};
use ratspeak_ipc::transport::{FrameReader, connect, write_frame};
use ratspeak_ipc::{
    API_VERSION, ApiRange, ApiVersion, ClientMessage, Frame, HostMessage, MAX_FRAME_LEN, PROTOCOL,
    ProtocolVersion, Update,
};
use ratspeak_ipc_client::{CallReply, ClientError, ClientKind, HostClient, Incoming, codes};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

#[path = "support/events.rs"]
mod support;

const WAIT: Duration = Duration::from_secs(10);

/// The runtime and the vault's one job permit are process-wide, so tests that
/// start a runtime or use the vault take turns. Creating an identity uses the
/// vault: its recovery phrase is stored first.
static RUNTIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Cheap announce stamps: the default value keeps every core busy for minutes
/// in a debug build, which starves the other tests on a small runner.
async fn start() -> (Host, tempfile::TempDir) {
    let root = quiet_profile();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    (host, root)
}

async fn client(host: &Host, kind: ClientKind) -> (HostClient, Receiver<Incoming>) {
    HostClient::connect(host.endpoint(), kind, "test")
        .await
        .unwrap()
}

async fn json(client: &HostClient, name: &str, payload: Value) -> Value {
    match client.call(name, payload).await.unwrap() {
        CallReply::Json(value) => value,
        CallReply::Binary(_) => panic!("{name} replied with bytes"),
    }
}

async fn create_identity(client: &HostClient, args: Value) -> Value {
    json(client, "api_create_identity", args).await
}

/// Subscribes and waits until the host has the subscription: a reply on the
/// same connection comes after it, while another connection's calls are not
/// ordered with it.
async fn subscribed(client: &HostClient) {
    client.subscribe(None).await.unwrap();
    json(client, "host_info", json!({})).await;
}

/// The next event named `name`, skipping others.
async fn next_event(events: &mut Receiver<Incoming>, name: &str) -> Value {
    timeout(WAIT, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) if event.name == name => return event.payload,
                Some(Incoming::Event(_)) => {}
                other => panic!("expected {name}, got {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {name} event"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_run_by_name_and_errors_keep_their_codes() {
    let (host, _root) = start().await;
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    assert_eq!(messenger.welcome().protocol.major, 1);
    assert!(!messenger.welcome().identity.locked);

    let version = json(&messenger, "api_version", json!({})).await;
    assert_eq!(version["name"], "Ratspeak Core");

    let unknown = messenger
        .call("no_such_command", json!({}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, "unknown_command");

    // Arguments use Tauri's camelCase keys and are type-checked.
    let scaled = json(&messenger, "set_text_scale", json!({ "percent": 118 })).await;
    assert_eq!(scaled["percent"], 120);
    let invalid = messenger
        .call("set_text_scale", json!({ "percent": "large" }))
        .await
        .unwrap_err();
    assert_eq!(invalid.code, codes::BAD_REQUEST);
    let missing = messenger
        .call("set_text_scale", json!({}))
        .await
        .unwrap_err();
    assert!(missing.message.contains("percent"));

    host.stop().await;
}

/// The messenger's conversation background: none on a fresh profile, saved once on
/// the host and pushed to every app like the theme, and only the four it knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_conversation_background_defaults_to_none_and_syncs_like_the_theme() {
    let (host, _root) = start().await;
    let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    subscribed(&network).await;

    let fresh = json(&messenger, "api_app_settings", json!({})).await;
    assert_eq!(fresh["conversation_background"], "none");

    let saved = json(
        &messenger,
        "set_conversation_background",
        json!({ "background": "radio" }),
    )
    .await;
    assert_eq!(saved, json!({ "background": "radio" }));
    let pushed = next_event(&mut network_events, "app_settings_updated").await;
    assert_eq!(pushed, json!({ "conversation_background": "radio" }));
    let read = json(&network, "api_app_settings", json!({})).await;
    assert_eq!(read["conversation_background"], "radio");

    for refused in ["stripes", "Radio", ""] {
        let error = messenger
            .call(
                "set_conversation_background",
                json!({ "background": refused }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, codes::BAD_REQUEST, "{refused}");
    }
    let kept = json(&messenger, "api_app_settings", json!({})).await;
    assert_eq!(kept["conversation_background"], "radio");

    json(
        &messenger,
        "set_conversation_background",
        json!({ "background": "none" }),
    )
    .await;
    let cleared = json(&messenger, "api_app_settings", json!({})).await;
    assert_eq!(cleared["conversation_background"], "none");

    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_follow_client_kind_and_replay_from_a_cursor() {
    let (host, _root) = start().await;
    let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
    subscribed(&network).await;
    subscribed(&messenger).await;

    json(&messenger, "set_text_scale", json!({ "percent": 130 })).await;
    let settings = next_event(&mut network_events, "app_settings_updated").await;
    assert_eq!(settings["text_scale_percent"], 130);
    // Where the late subscriber starts: just before this change.
    let changed_at = timeout(WAIT, async {
        loop {
            if let Some(Incoming::Event(event)) = messenger_events.recv().await
                && event.name == "app_settings_updated"
            {
                assert_eq!(event.payload["text_scale_percent"], 130);
                return event.seq;
            }
        }
    })
    .await
    .expect("no app_settings_updated");

    // Only the network app follows attached clients.
    messenger.set_visibility(true).await.unwrap();
    let clients = next_event(&mut network_events, "host_clients").await;
    let shown = clients
        .as_array()
        .unwrap()
        .iter()
        .find(|client| client["kind"] == "messenger")
        .unwrap();
    assert_eq!(shown["visible"], true);
    json(&messenger, "set_text_scale", json!({ "percent": 110 })).await;
    next_event(&mut messenger_events, "app_settings_updated").await;

    // A late subscriber catches up from its cursor without reloading.
    let cursor = ratspeak_ipc::Cursor {
        epoch: messenger.welcome().epoch.clone(),
        igen: messenger.welcome().igen,
        seq: changed_at - 1,
    };
    let (late, mut late_events) = client(&host, ClientKind::Messenger).await;
    late.subscribe(Some(cursor)).await.unwrap();
    let first = next_event(&mut late_events, "app_settings_updated").await;
    assert_eq!(first["text_scale_percent"], 130);

    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn developer_mode_reaches_every_open_window() {
    let (host, _root) = start().await;
    let (network, _network_events) = client(&host, ClientKind::NetworkApp).await;
    let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;

    json(&network, "set_developer_mode", json!({ "enabled": true })).await;
    let settings = next_event(&mut messenger_events, "app_settings_updated").await;
    assert_eq!(settings["developer_mode"], true);

    host.stop().await;
}

// Any window on screen keeps the runtime in the foreground, but only the
// messenger's windows count as the messenger being seen: its resident alerts
// client posts while none is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_window_foregrounds_the_host_and_only_the_messenger_counts_as_seen() {
    let (host, _root) = start().await;
    let (network, _n) = client(&host, ClientKind::NetworkApp).await;
    let (messenger, _m) = client(&host, ClientKind::Messenger).await;
    let (alerts, mut alert_events) = client(&host, ClientKind::Messenger).await;
    subscribed(&alerts).await;
    let seen = |info: &Value| info["messenger_visible"].as_bool();

    let foreground = json(
        &network,
        "api_set_foreground",
        json!({ "args": { "foreground": true } }),
    )
    .await;
    assert_eq!(foreground["foreground"], true);
    assert_eq!(
        seen(&json(&alerts, "host_info", json!({})).await),
        Some(false)
    );

    let foreground = json(
        &messenger,
        "api_set_foreground",
        json!({ "args": { "foreground": true } }),
    )
    .await;
    assert_eq!(foreground["foreground"], true);
    assert_eq!(
        next_event(&mut alert_events, "messenger_visible").await["visible"],
        true
    );
    assert_eq!(
        seen(&json(&alerts, "host_info", json!({})).await),
        Some(true)
    );

    drop(messenger);
    assert_eq!(
        next_event(&mut alert_events, "messenger_visible").await["visible"],
        false,
        "a vanished messenger must not count as seen"
    );
    assert!(
        host.state.is_foreground(),
        "the network app is still on screen"
    );

    drop(network);
    timeout(WAIT, async {
        while host.state.is_foreground() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no window left, so the host is in the background");

    host.stop().await;
}

/// A profile whose network has no interfaces and makes cheap announce stamps.
fn quiet_profile() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    root
}

/// How many polls of its network the host makes within `window`.
async fn polls_within(host: &Host, window: Duration) -> usize {
    let polled = || {
        host.state
            .last_stats
            .read()
            .unwrap()
            .as_ref()
            .map(|stats| stats.timestamp.to_bits())
    };
    let mut seen = std::collections::HashSet::new();
    let before = polled();
    let end = tokio::time::Instant::now() + window;
    while tokio::time::Instant::now() < end {
        if let Some(at) = polled().filter(|at| Some(*at) != before) {
            seen.insert(at);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    seen.len()
}

/// A host starts with no window: with no client at all it polls its network
/// at the quiet pace, and the first client to report a window speeds it up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_host_polls_quietly_until_a_window_shows() {
    let _runtime = RUNTIME.lock().await;
    let root = quiet_profile();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Lark" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    // A startup announce waiting for an interface asks for a poll every 2 s.
    json(&network, "set_auto_announce", json!({ "interval": 0 })).await;
    drop((network, events));
    host.stop().await;

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    assert!(!host.state.is_foreground(), "a host starts with no window");
    timeout(WAIT, async {
        while host.state.get_startup_stage() != "ready"
            || host.state.last_stats.read().unwrap().is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the runtime never made its first poll");
    // Past the start's own eager polls; one late one is allowed.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let quiet = polls_within(&host, Duration::from_secs(8)).await;
    assert!(
        quiet <= 1,
        "with no client the host polls every 15 s, not {quiet} in 8 s"
    );

    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    messenger.set_visibility(true).await.unwrap();
    let live = polls_within(&host, Duration::from_secs(8)).await;
    assert!(
        live >= 3,
        "a window on screen polls every 2.5 s, not {live} in 8 s"
    );
    host.stop().await;
}

/// Waits until the host's stats pace is `wanted`.
async fn stats_wanted_becomes(host: &Host, wanted: bool) {
    timeout(WAIT, async {
        while host.state.stats_wanted() != wanted {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stats never became wanted={wanted}"));
}

/// A terminal reading events gets live stats and reach with no window on
/// screen; one that only calls, or no client at all, leaves the poll quiet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_reading_events_gets_live_stats_with_no_window() {
    let _runtime = RUNTIME.lock().await;
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Tern" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    network.set_visibility(false).await.unwrap();
    stats_wanted_becomes(&host, false).await;

    let (caller, _) = client(&host, ClientKind::Cli).await;
    json(&caller, "host_info", json!({})).await;
    assert!(!host.state.stats_wanted(), "a call alone reads no stats");
    drop(caller);

    let (cli, mut cli_events) = client(&host, ClientKind::Cli).await;
    subscribed(&cli).await;
    // A replay holds one at most: a second is live.
    timeout(WAIT, async {
        let mut seen = 0;
        while seen < 2 {
            match cli_events.recv().await {
                Some(Incoming::Event(event)) if event.name == "stats_update" => seen += 1,
                Some(Incoming::Closed) | None => panic!("events ended"),
                Some(_) => {}
            }
        }
    })
    .await
    .expect("no live stats for a terminal reading events");

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    json(
        &network,
        "add_tcp_server",
        json!({ "args": { "name": "Loopback", "listen_ip": "127.0.0.1", "listen_port": port } }),
    )
    .await;
    event_where(&mut cli_events, "network_reach", |reach| {
        reach["connected"] == true
    })
    .await;

    drop((cli, cli_events));
    stats_wanted_becomes(&host, false).await;
    host.stop().await;
}

/// Ratspeak hears the network in brief: its connections and their states,
/// with a server this device hosts left out, again whenever they change, and
/// never the full statistics or configuration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_messenger_hears_the_network_in_brief() {
    use ratspeak_api::network::{NetworkStatus, WayKind, WayState};
    let _runtime = RUNTIME.lock().await;
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n  [[Hosted]]\n    type = TCPServerInterface\n    enabled = no\n    listen_ip = 127.0.0.1\n    listen_port = 4242\n  [[Ruby]]\n    type = TCPClientInterface\n    enabled = no\n    target_host = 1.ratspeak.org\n    target_port = 4141\n",
    )
    .unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Juno" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;

    let (messenger, mut heard) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    let status: NetworkStatus =
        serde_json::from_value(json(&messenger, "api_network_status", json!({})).await).unwrap();
    let tcp = status
        .ways
        .iter()
        .find(|way| way.kind == WayKind::Tcp)
        .expect("the Internet way");
    assert_eq!(tcp.items.len(), 1, "a hosted server is not Ratspeak's");
    let ruby = &tcp.items[0];
    assert_eq!(
        (ruby.name.as_str(), ruby.iface_type.as_str(), ruby.state),
        ("Ruby", "tcp_client", WayState::Paused)
    );
    assert_eq!(ruby.public_server_id.as_deref(), Some("ratspeak-ruby"));
    assert!(status.ways.iter().any(|way| way.kind == WayKind::Local));
    assert!(!status.connected);

    // The welcome's servers are Ratspeak's own, and Diamond's limits come first.
    for (id, accept_limits) in [("rmap", true), ("ratspeak-diamond", false)] {
        let refused = messenger
            .call(
                "join_official_server",
                json!({ "id": id, "acceptLimits": accept_limits }),
            )
            .await
            .expect_err(id);
        assert_eq!(
            refused.code,
            codes::BAD_REQUEST,
            "{id}: {}",
            refused.message
        );
    }
    // A server this device hosts is no way, but a path's interface still names its type.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    json(
        &network,
        "add_tcp_server",
        json!({ "args": { "name": "Loopback", "listen_ip": "127.0.0.1", "listen_port": port } }),
    )
    .await;
    let hosted = event_where(&mut heard, "network_status", |status| {
        status["interface_types"]["Loopback"] == "tcp_server"
    })
    .await;
    assert!(
        !hosted.to_string().contains("\"id\":\"Loopback\""),
        "a hosted server is no way of Ratspeak's"
    );
    json(&network, "remove_tcp_connection", json!({ "name": "Ruby" })).await;
    let changed = event_where(&mut heard, "network_status", |status| {
        status["ways"]
            .as_array()
            .is_some_and(|ways| !ways.iter().any(|way| way["kind"] == "tcp"))
    })
    .await;
    serde_json::from_value::<NetworkStatus>(changed).expect("the event decodes as the read");
    while let Ok(Some(incoming)) = timeout(Duration::from_millis(500), heard.recv()).await {
        if let Incoming::Event(event) = incoming {
            assert!(
                !["stats_update", "hub_interfaces_update"].contains(&event.name.as_str()),
                "Ratspeak heard {}",
                event.name
            );
        }
    }
    host.stop().await;
}

/// Profile saves the name and status together and announces once; a save
/// that changes nothing announces nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_save_announces_once() {
    let _runtime = RUNTIME.lock().await;
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
    )
    .unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Kit" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    json(&network, "set_auto_announce", json!({ "interval": 0 })).await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    json(
        &network,
        "add_tcp_server",
        json!({ "args": { "name": "Loopback", "listen_ip": "127.0.0.1", "listen_port": port } }),
    )
    .await;
    // A connection to itself gives an announce somewhere to go.
    json(
        &network,
        "add_tcp_connection",
        json!({ "args": { "name": "Self", "host": "127.0.0.1", "port": port } }),
    )
    .await;
    let (messenger, _m) = client(&host, ClientKind::Messenger).await;
    // An announce goes out once the server is up.
    timeout(Duration::from_secs(60), async {
        loop {
            json(&messenger, "trigger_announce", json!({})).await;
            if timeout(
                Duration::from_secs(3),
                event_where(&mut events, "announce_sent", |_| true),
            )
            .await
            .is_ok()
            {
                return;
            }
        }
    })
    .await
    .expect("no announce went out");
    let announces = |events: &mut Receiver<Incoming>| {
        let mut count = 0;
        while let Ok(incoming) = events.try_recv() {
            if let Incoming::Event(event) = incoming {
                count += usize::from(event.name == "announce_sent");
            }
        }
        count
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    announces(&mut events);

    let saved = json(
        &messenger,
        "set_profile",
        json!({ "displayName": "Kit Fox", "status": "Out walking" }),
    )
    .await;
    assert_eq!(saved["announced"], true);
    assert_eq!(
        (saved["display_name"].as_str(), saved["status"].as_str()),
        (Some("Kit Fox"), Some("Out walking"))
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(announces(&mut events), 1, "one save, one announce");
    let identity = json(&messenger, "api_identity", json!({})).await;
    assert_eq!(identity["display_name"], "Kit Fox");
    assert_eq!(identity["status"], "Out walking");

    let unchanged = json(
        &messenger,
        "set_profile",
        json!({ "displayName": "Kit Fox", "status": "Out walking" }),
    )
    .await;
    assert_eq!(unchanged["announced"], false);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(announces(&mut events), 0, "nothing changed");
    host.stop().await;
}

/// Turn off names the apps that go offline: those attached, and those that
/// attached before, each by its name. The terminal is never remembered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_client_list_names_attached_and_known_apps() {
    let (host, root) = start().await;
    let (cli, _c) = client(&host, ClientKind::Cli).await;
    let entries = |clients: &Value, kind: &str| -> Vec<Value> {
        clients
            .as_array()
            .unwrap()
            .iter()
            .filter(|client| client["kind"] == kind)
            .cloned()
            .collect()
    };
    {
        let (_messenger, _m) = client(&host, ClientKind::Messenger).await;
        let clients = json(&cli, "host_clients", json!({})).await;
        let messenger = entries(&clients, "messenger");
        assert_eq!(messenger.len(), 1);
        assert_eq!(
            (&messenger[0]["name"], &messenger[0]["attached"]),
            (&json!("Ratspeak"), &json!(true))
        );
        assert_eq!(entries(&clients, "cli")[0]["name"], "Terminal");
    }
    let gone = timeout(WAIT, async {
        loop {
            let clients = json(&cli, "host_clients", json!({})).await;
            if let Some(known) = entries(&clients, "messenger").pop()
                && known["attached"] == false
            {
                return clients;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the messenger is not remembered");
    assert_eq!(entries(&gone, "messenger").len(), 1);
    assert!(
        entries(&gone, "cli")
            .iter()
            .all(|cli| cli["attached"] == true),
        "the terminal is never remembered"
    );
    timeout(WAIT, async {
        while !ratspeak_host::db::get_setting(&host.state.db, "known_apps.v1")
            .is_some_and(|saved| saved.contains("messenger"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the messenger was not saved");
    host.stop().await;

    // Remembered across a restart.
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, _n) = client(&host, ClientKind::NetworkApp).await;
    let clients = json(&network, "host_clients", json!({})).await;
    let known = entries(&clients, "messenger");
    assert_eq!(known.len(), 1);
    assert_eq!(
        (&known[0]["name"], &known[0]["attached"]),
        (&json!("Ratspeak"), &json!(false))
    );
    assert!(entries(&clients, "cli").is_empty());
    host.stop().await;
}

/// Delivery details read the active identity's own sent message from its
/// outbox and history, with Activity off: its tries, its last error, and what
/// keeps it from sending. Anyone else's message is not there to read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_details_read_only_this_identitys_sent_messages() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _n) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Mo" } }),
    )
    .await;
    let me = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sent, received, theirs) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
    let peer = "d4".repeat(16);
    let pool = &host.state.db;
    for (id, direction, identity) in [
        (&sent, "outbound", me.as_str()),
        (&received, "inbound", me.as_str()),
        (&theirs, "outbound", "someone-else"),
    ] {
        ratspeak_host::db::save_message(
            pool,
            id,
            "me",
            &peer,
            "hi",
            "",
            1.0,
            "failed",
            direction,
            identity,
            "",
            "",
            "",
            "",
            "",
            "",
            Some("direct"),
        );
    }
    ratspeak_host::db::record_delivery_failure(pool, &me, &sent, Some("no_path"), 10.0).unwrap();
    ratspeak_host::db::record_delivery_failure(pool, &me, &sent, None, 20.0).unwrap();

    let (messenger, _m) = client(&host, ClientKind::Messenger).await;
    let delivery = json(&messenger, "api_message_delivery", json!({ "msgId": sent })).await;
    assert_eq!(delivery["state"], "failed");
    assert_eq!(delivery["method"], "direct");
    assert_eq!(delivery["attempts"], 2);
    assert_eq!(delivery["last_error_code"], "no_path");
    assert_eq!(delivery["last_try_at"], 20.0);
    assert_eq!(delivery["network"]["can_send"], false);
    assert_eq!(delivery["network"]["reason"], "not_connected");
    serde_json::from_value::<ratspeak_api::messaging::MessageDelivery>(delivery).unwrap();
    for other in [&received, &theirs] {
        let refused = messenger
            .call("api_message_delivery", json!({ "msgId": other }))
            .await
            .unwrap_err();
        assert_eq!(refused.code, codes::NOT_FOUND, "{other}");
    }
    host.stop().await;
}

/// The Calls tab reads the active identity's calls, newest first with their
/// names, and clears its missed count by marking them seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_call_log_is_the_active_identitys_and_its_missed_count_clears() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _n) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Lux" } }),
    )
    .await;
    let me = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let alice = "a1".repeat(16);
    ratspeak_host::db::save_contact(&host.state.db, &alice, Some("Alice"), "trusted", &me);
    for (peer, identity, outcome, at) in [
        (alice.as_str(), me.as_str(), "missed", 100.0),
        (alice.as_str(), me.as_str(), "answered", 200.0),
        ("b2".repeat(16).as_str(), "someone-else", "missed", 300.0),
    ] {
        ratspeak_host::db::record_call(&host.state.db, identity, peer, "incoming", outcome, at, 30)
            .unwrap();
    }

    let (messenger, mut events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    let history = json(&messenger, "api_call_history", json!({})).await;
    let calls = history["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2, "another identity's call is not this one's");
    assert_eq!(calls[0]["outcome"], "answered");
    assert_eq!(calls[0]["name"], "Alice");
    assert_eq!(calls[1]["outcome"], "missed");
    assert_eq!(history["missed_unseen"], 1);

    let summary = json(&messenger, "call_log_mark_seen", json!({ "until": 150.0 })).await;
    assert_eq!(summary["missed_unseen"], 0);
    assert_eq!(
        next_event(&mut events, "call_log_changed").await["missed_unseen"],
        0
    );
    let history = json(
        &messenger,
        "api_call_history",
        json!({ "limit": 1, "before": 200.0 }),
    )
    .await;
    assert_eq!(history["calls"][0]["seen"], true);
    host.stop().await;
}

/// Ratspeak may switch connections, pause them, set Bluetooth Peer's time,
/// turn Local Network on with its defaults, and announce; every other network
/// command, and anything else not on its list, is Ratspeak Core's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_messenger_is_refused_every_command_off_its_list() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[interfaces]\n  [[Hosted]]\n    type = TCPServerInterface\n    enabled = no\n    listen_ip = 127.0.0.1\n    listen_port = 4242\n  [[Ruby]]\n    type = TCPClientInterface\n    enabled = no\n    target_host = 1.ratspeak.org\n    target_port = 4141\n",
    )
    .unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    let forbidden = |reply: Result<CallReply, ratspeak_ipc::ErrorBody>| matches!(reply, Err(ref error) if error.code == codes::FORBIDDEN);

    let contract: Value = serde_json::from_str(include_str!("../../../api/wire-contract.json"))
        .expect("the wire contract parses");
    let commands: Vec<String> = contract["commands"]
        .as_object()
        .expect("commands")
        .keys()
        .cloned()
        .collect();
    // Only calls with nothing to change are made for the allowed side.
    for read in [
        "api_version",
        "api_contacts",
        "api_lxmf_conversations",
        "host_info",
    ] {
        assert!(!forbidden(messenger.call(read, json!({})).await), "{read}");
    }
    let mut refused = 0;
    for name in commands
        .iter()
        .filter(|name| !ratspeak_api::MESSENGER_COMMANDS.contains(&name.as_str()))
    {
        let reply = messenger.call(name, json!({})).await;
        assert!(forbidden(reply), "{name} reached the host from Ratspeak");
        refused += 1;
    }
    for configuration in [
        "add_tcp_connection",
        "update_auto_interface",
        "update_tcp_connection",
        "remove_tcp_connection",
        "add_tcp_server",
        "add_backbone_server",
        "add_lora_interface",
        "set_transport_mode",
        "set_network_settings",
        "set_network_ownership",
        "set_interface_publishing",
        "set_propagation_hosting",
        "set_channel_hosting_enabled",
        "create_network_identity",
        "switch_identity",
        "api_create_identity",
    ] {
        assert!(
            commands.iter().any(|name| name == configuration),
            "{configuration}"
        );
        assert!(!ratspeak_api::MESSENGER_COMMANDS.contains(&configuration));
    }
    assert!(refused > 100, "only {refused} refused");

    // A server this device hosts is left alone, whatever type the call claims.
    for command in ["pause_interface", "resume_interface"] {
        let hosted = messenger
            .call(
                command,
                json!({ "args": { "name": "Hosted", "iface_type": "tcp_client" } }),
            )
            .await;
        assert!(forbidden(hosted), "{command} reached a hosted server");
        let joined = messenger
            .call(
                command,
                json!({ "args": { "name": "Ruby", "iface_type": "tcp_client" } }),
            )
            .await;
        assert!(!forbidden(joined), "{command} refused a joined server");
    }
    let options = messenger
        .call(
            "enable_auto_interface",
            json!({ "options": { "group_id": "lab" } }),
        )
        .await;
    assert!(
        forbidden(options),
        "Local Network took options from Ratspeak"
    );
    host.stop().await;
}

/// The next `app_route`, decoded as clients decode it.
async fn next_route(events: &mut Receiver<Incoming>) -> ratspeak_ipc_client::api::system::AppRoute {
    use ratspeak_ipc_client::api::events::AppRoute;
    timeout(WAIT, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) => {
                    if let Some(route) = ratspeak_ipc_client::event_payload::<AppRoute>(&event) {
                        return route.unwrap();
                    }
                }
                other => panic!("expected app_route, got {other:?}"),
            }
        }
    })
    .await
    .expect("no app_route event")
}

// One app asks the other to open a place; only clients of the named kind
// (and the CLI) receive it, and the reply says whether one was attached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_route_reaches_only_the_app_it_names() {
    use ratspeak_ipc_client::api::system::{AppRoute, AppRouteArgs, RequestAppRoute};
    let request = |app: &str, route: &str, arg: Option<&str>| RequestAppRoute {
        args: AppRouteArgs {
            app: app.into(),
            route: route.into(),
            arg: arg.map(str::to_owned),
        },
    };
    let hash = "ab".repeat(16);
    let conversation = request("messenger", "conversation", Some(&hash));

    let (host, _root) = start().await;
    let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    let (cli, mut cli_events) = client(&host, ClientKind::Cli).await;
    subscribed(&network).await;
    subscribed(&cli).await;
    // A reply on the same connection follows its subscription: none misses a route.
    json(&network, "host_info", json!({})).await;
    json(&cli, "host_info", json!({})).await;
    let alone = network.invoke(&conversation).await.unwrap();
    assert!(!alone.delivered, "no messenger is attached");

    // Before it subscribes, a route would reach nobody (an Android window
    // reattaching as Ratspeak hands off), so it is not delivered.
    let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
    json(&messenger, "host_info", json!({})).await;
    assert!(
        !network.invoke(&conversation).await.unwrap().delivered,
        "attached but not subscribed"
    );
    // Attached, not visible, still counts.
    subscribed(&messenger).await;
    json(&messenger, "host_info", json!({})).await;
    assert!(network.invoke(&conversation).await.unwrap().delivered);
    let expected = AppRoute {
        app: "messenger".into(),
        route: "conversation".into(),
        arg: Some(hash.clone()),
    };
    assert_eq!(next_route(&mut messenger_events).await, expected);

    // Each stream is ordered, so the first route each app sees is its own.
    let identity = request("network_app", "identity", None);
    assert!(messenger.invoke(&identity).await.unwrap().delivered);
    assert_eq!(next_route(&mut network_events).await.route, "identity");
    let own = request("messenger", "settings", Some("a\u{7}b\nc"));
    messenger.invoke(&own).await.unwrap();
    let cleaned = next_route(&mut messenger_events).await;
    assert_eq!(
        (cleaned.route.as_str(), cleaned.arg.as_deref()),
        ("settings", Some("abc"))
    );
    let seen: Vec<_> = [
        next_route(&mut cli_events).await,
        next_route(&mut cli_events).await,
        next_route(&mut cli_events).await,
        next_route(&mut cli_events).await,
        next_route(&mut cli_events).await,
    ]
    .into_iter()
    .map(|route| route.route)
    .collect();
    assert_eq!(
        seen,
        [
            "conversation",
            "conversation",
            "conversation",
            "identity",
            "settings"
        ]
    );

    for (bad, why) in [
        (request("browser", "conversation", None), "unknown app"),
        (
            request("messenger", "Conversation", None),
            "uppercase route",
        ),
        (request("messenger", "", None), "empty route"),
        (request("messenger", &"a".repeat(33), None), "long route"),
        (
            request("messenger", "conversation", Some(&"a".repeat(257))),
            "long arg",
        ),
    ] {
        let refused = network.invoke(&bad).await.unwrap_err();
        assert_eq!(refused.code, codes::BAD_REQUEST, "{why}");
    }

    drop(messenger);
    timeout(WAIT, async {
        while network.invoke(&conversation).await.unwrap().delivered {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a messenger that left no longer counts");

    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_host_per_profile() {
    let (host, root) = start().await;
    let second = Host::start(root.path().to_path_buf(), "test").await;
    assert!(is_profile_busy(&second.err().unwrap()));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_refuses_other_majors_and_unscoped_kinds() {
    let (host, _root) = start().await;
    let browser = HostClient::connect(host.endpoint(), ClientKind::Browser, "test").await;
    match browser {
        Err(ClientError::Rejected(error)) => assert_eq!(error.code, codes::FORBIDDEN),
        other => panic!("browser admitted: {:?}", other.map(|_| ())),
    }

    let future = hello(
        &host,
        ProtocolVersion { major: 9, minor: 0 },
        Some(ApiRange::CURRENT),
    )
    .await;
    match future {
        HostMessage::Rejected { error } => {
            assert_eq!(error.code, codes::VERSION_MISMATCH);
            assert_eq!(error.update, Some(Update::Network));
        }
        other => panic!("future major admitted: {other:?}"),
    }

    host.stop().await;
}

/// The host's first reply to a hello at `protocol` from a messenger working with `api`.
async fn hello(host: &Host, protocol: ProtocolVersion, api: Option<ApiRange>) -> HostMessage {
    let connection = connect(host.endpoint()).await.unwrap();
    let mut writer = connection.writer;
    let hello = ClientMessage::Hello {
        protocol,
        app_version: "test".into(),
        client: ClientKind::Messenger,
        api,
        capabilities: vec![],
        token: None,
    };
    write_frame(&mut writer, &Frame::message(&hello).unwrap(), MAX_FRAME_LEN)
        .await
        .unwrap();
    let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
    let reply = frames.next().await.unwrap().unwrap();
    reply.parse::<HostMessage>().unwrap()
}

fn minor(minor: u16) -> ApiVersion {
    ApiVersion {
        major: API_VERSION.major,
        minor,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_outside_the_hosts_api_learns_which_app_to_update() {
    let (host, _root) = start().await;
    let ahead = ApiRange {
        min: minor(API_VERSION.minor + 1),
        max: minor(API_VERSION.minor + 1),
    };
    // The last 0.x promised nothing; 1.x apps of the previous minor are served.
    let behind = ApiRange {
        min: ApiVersion { major: 0, minor: 8 },
        max: ApiVersion { major: 0, minor: 8 },
    };
    let wide = ApiRange {
        min: ApiVersion { major: 0, minor: 8 },
        max: minor(API_VERSION.minor + 1),
    };
    for (api, update) in [
        (Some(ahead), Update::Network),
        (Some(behind), Update::App),
        (None, Update::App),
    ] {
        match hello(&host, PROTOCOL, api).await {
            HostMessage::Rejected { error } => {
                assert_eq!(error.code, codes::VERSION_MISMATCH, "{api:?}");
                assert_eq!(error.update, Some(update), "{api:?}");
                assert!(error.message.contains(&format!("speaks API {API_VERSION}")));
            }
            other => panic!("{api:?} admitted: {other:?}"),
        }
    }
    match hello(&host, PROTOCOL, Some(wide)).await {
        HostMessage::Welcome { api, .. } => assert_eq!(api, Some(API_VERSION)),
        other => panic!("a range holding the host's API was refused: {other:?}"),
    }

    match HostClient::connect_supporting(host.endpoint(), ClientKind::Messenger, "test", ahead)
        .await
    {
        Err(ClientError::Rejected(error)) => assert_eq!(error.update, Some(Update::Network)),
        other => panic!("an app ahead was admitted: {:?}", other.map(|_| ())),
    }
    let (client, _events) = client(&host, ClientKind::NetworkApp).await;
    assert_eq!(client.welcome().api, API_VERSION);
    let info = json(&client, "host_info", json!({})).await;
    assert_eq!(info["api"], API_VERSION.to_string());

    // A command the host lacks means the host is behind the app.
    let missing = client
        .call("api_from_a_newer_contract", json!({}))
        .await
        .unwrap_err();
    assert_eq!(missing.code, codes::UNKNOWN_COMMAND);
    assert_eq!(missing.update, Some(Update::Network));
    host.stop().await;
}

/// Answers every hello as a host from before API versions did.
async fn host_without_api_versions(
    endpoint: &ratspeak_ipc::Endpoint,
) -> tokio::task::JoinHandle<()> {
    let mut listener = ratspeak_ipc::transport::Listener::bind(endpoint)
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(connection) = listener.accept().await {
            let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
            let mut writer = connection.writer;
            if frames.next().await.ok().flatten().is_none() {
                continue;
            }
            let welcome = json!({
                "type": "welcome",
                "protocol": {"major": PROTOCOL.major, "minor": PROTOCOL.minor},
                "host_version": "0.9.0",
                "epoch": "old",
                "igen": 0,
                "rgen": 0,
                "identity": {"locked": false}
            });
            let frame = Frame::message(&welcome).unwrap();
            let _ = write_frame(&mut writer, &frame, MAX_FRAME_LEN).await;
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_predates_api_versions_is_the_one_to_update() {
    use ratspeak_ipc_client::{HostLink, HostState, LinkEvent};

    let root = tempfile::tempdir().unwrap();
    let endpoint = ratspeak_ipc::Endpoint::for_data_root(root.path());
    let old_host = host_without_api_versions(&endpoint).await;

    match HostClient::connect(&endpoint, ClientKind::Messenger, "test").await {
        Err(ClientError::Rejected(error)) => {
            assert_eq!(error.code, codes::VERSION_MISMATCH);
            assert_eq!(error.update, Some(Update::Network));
            assert!(error.message.starts_with("Ratspeak Core 0.9.0 predates"));
        }
        other => panic!("an old host was accepted: {:?}", other.map(|_| ())),
    }

    let (_link, mut events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
    timeout(WAIT, async {
        loop {
            match events.recv().await.expect("link ended") {
                LinkEvent::State(HostState::VersionMismatch { update, .. }) => {
                    assert_eq!(update, Update::Network);
                    return;
                }
                LinkEvent::State(HostState::Ready { .. }) => panic!("ready on an old host"),
                _ => {}
            }
        }
    })
    .await
    .expect("the link never reported the mismatch");
    old_host.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_network_app_or_the_messenger_stops_the_host_and_clients_see_it_go() {
    for stopper in [ClientKind::NetworkApp, ClientKind::Messenger] {
        let (host, _root) = start().await;
        let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
        let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;

        // The messenger's Shut down stops the network for every app.
        let asking = if stopper == ClientKind::Messenger {
            &messenger
        } else {
            &network
        };
        asking.shutdown_host("test").await.unwrap();
        timeout(WAIT, host.server.shutdown_requested())
            .await
            .unwrap_or_else(|_| panic!("{stopper:?} did not stop the host"));
        host.stop().await;

        for events in [&mut messenger_events, &mut network_events] {
            let gone = timeout(WAIT, async {
                loop {
                    if let Some(Incoming::Closed) | None = events.recv().await {
                        return;
                    }
                }
            });
            gone.await.expect("every client learns the host stopped");
        }
        let error = messenger.call("api_version", json!({})).await.unwrap_err();
        assert_eq!(error.code, codes::HOST_UNAVAILABLE);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ratspeakd_owns_its_profile_until_the_network_app_stops_it() {
    use std::process::{Command, Stdio};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    let daemon = move |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ratspeakd"))
            .arg("--data-dir")
            .arg(&path)
            .args(extra)
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut first = daemon(&[]);
    let endpoint = ratspeak_ipc::Endpoint::for_data_root(root.path());
    let (network, _events) = timeout(WAIT, async {
        loop {
            if let Ok(connected) =
                HostClient::connect(&endpoint, ClientKind::NetworkApp, "test").await
            {
                return connected;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("ratspeakd never came up");

    let (second, supervised) = tokio::task::spawn_blocking(move || {
        let second = daemon(&[]).wait().unwrap();
        (second, daemon(&["--supervised"]).wait().unwrap())
    })
    .await
    .unwrap();
    assert_eq!(
        second.code(),
        Some(3),
        "a second host must report the profile busy"
    );
    // launchd restarts a host that fails; one that finds the profile served
    // has not failed, or launchd would restart it for as long as this one runs.
    assert_eq!(supervised.code(), Some(0));

    json(&network, "api_version", json!({})).await;
    network.shutdown_host("test").await.unwrap();
    let status = tokio::task::spawn_blocking(move || first.wait().unwrap())
        .await
        .unwrap();
    assert!(status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_follows_the_host_through_absence_restarts_and_new_runs() {
    use ratspeak_ipc_client::{HostLink, HostState, LinkEvent};

    let root = tempfile::tempdir().unwrap();
    let endpoint = ratspeak_ipc::Endpoint::for_data_root(root.path());
    let (link, mut link_events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
    async fn wait(events: &mut Receiver<LinkEvent>, want: fn(&LinkEvent) -> bool) {
        timeout(WAIT, async {
            while !want(&events.recv().await.expect("link ended")) {}
        })
        .await
        .expect("link event never came")
    }

    wait(&mut link_events, |event| {
        matches!(event, LinkEvent::State(HostState::Absent))
    })
    .await;
    let unavailable = link.call("api_version", json!({})).await.unwrap_err();
    assert_eq!(unavailable.code, codes::HOST_UNAVAILABLE);

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    link.reconnect_now();
    wait(&mut link_events, |event| {
        matches!(event, LinkEvent::State(HostState::Ready { .. }))
    })
    .await;
    // Reports arrive in order, so the last one stands.
    for visible in [true, false, true, false, true] {
        link.set_visibility(visible);
    }
    timeout(WAIT, async {
        while !host.state.is_foreground() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the last visibility report must stand");
    assert!(link.call("api_version", json!({})).await.is_ok());

    // Events advance the link's cursor.
    link.call("set_text_scale", json!({ "percent": 120 }))
        .await
        .unwrap();
    wait(
        &mut link_events,
        |event| matches!(event, LinkEvent::Event(e) if e.name == "app_settings_updated"),
    )
    .await;

    host.stop().await;
    wait(&mut link_events, |event| {
        matches!(
            event,
            LinkEvent::State(HostState::Connecting | HostState::Absent)
        )
    })
    .await;

    // A new host run cannot replay the old one's events, and learns visibility again.
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    link.reconnect_now();
    wait(&mut link_events, |event| matches!(event, LinkEvent::Resync)).await;
    wait(&mut link_events, |event| {
        matches!(event, LinkEvent::State(HostState::Ready { .. }))
    })
    .await;
    timeout(WAIT, async {
        while !host.state.is_foreground() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("visibility must survive a host restart");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_links_ready_state_follows_the_active_identity() {
    let _runtime = RUNTIME.lock().await;
    use ratspeak_ipc_client::{HostLink, HostState};

    fn active(state: &HostState) -> Option<Option<String>> {
        match state {
            HostState::Ready { identity, .. } => Some(identity.active.clone()),
            _ => None,
        }
    }

    let (host, root) = start().await;
    let endpoint = ratspeak_ipc::Endpoint::for_data_root(root.path());
    let (link, _link_events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
    let mut state = link.subscribe_state();
    timeout(WAIT, state.wait_for(|state| active(state) == Some(None)))
        .await
        .expect("the link never became ready")
        .unwrap();

    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Dana" } }),
    )
    .await;
    // Setup's own events come before its identity is active, so the link
    // hears of it from the start that follows, as the network app makes one.
    json(&network, "api_setup_restart", json!({})).await;
    timeout(
        WAIT,
        state.wait_for(|state| matches!(active(state), Some(Some(_)))),
    )
    .await
    .expect("the link kept the identity it was welcomed with")
    .unwrap();
    host.stop().await;
}

/// A typed reply decodes the host's own JSON and encodes it back unchanged.
async fn round_trips<C>(client: &HostClient, command: C)
where
    C: ratspeak_ipc_client::api::Command,
    C::Reply: serde::Serialize,
{
    let raw = json(client, C::NAME, serde_json::to_value(&command).unwrap()).await;
    let typed: C::Reply = serde_json::from_value(raw.clone())
        .unwrap_or_else(|error| panic!("{} does not decode: {error}", C::NAME));
    assert_eq!(
        serde_json::to_value(&typed).unwrap(),
        raw,
        "{} encodes differently",
        C::NAME
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_replies_and_events_carry_the_host_json_unchanged() {
    let _runtime = RUNTIME.lock().await;
    use ratspeak_ipc_client::api::{
        activity, channel_hub, channels, contacts, games, identity, interfaces, messaging, network,
        settings, system, voice,
    };
    let (host, _root) = start().await;
    let (network_app, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network_app).await;
    json(
        &network_app,
        "api_setup_complete",
        json!({ "args": { "display_name": "Fay" } }),
    )
    .await;
    let (app, _m) = client(&host, ClientKind::Messenger).await;
    round_trips(&app, system::GetVersion {}).await;
    round_trips(&app, system::GetStartupProgress {}).await;
    round_trips(&app, identity::GetIdentity {}).await;
    round_trips(&app, identity::ListIdentities {}).await;
    round_trips(&app, contacts::ListContacts {}).await;
    round_trips(&app, contacts::ListBlockedContacts {}).await;
    round_trips(&app, contacts::CheckContactStatus {}).await;
    round_trips(&app, contacts::GetPeersSnapshot {}).await;
    round_trips(&app, contacts::GetContactCard { hash_hex: None }).await;
    round_trips(&app, games::GetAvailableGames {}).await;
    round_trips(&app, games::ListGameSessions {}).await;
    round_trips(&app, channels::GetChannels {}).await;
    round_trips(&app, channel_hub::GetChannelHub {}).await;
    round_trips(&app, channels::ListSavedChannelHubs {}).await;
    round_trips(&app, channels::GetChannelRoomIndex {}).await;
    round_trips(&app, channels::GetChannelUnread {}).await;
    round_trips(&app, settings::GetAppSettings {}).await;
    round_trips(&app, settings::GetNotificationSettings {}).await;
    round_trips(&app, network::GetPropagation {}).await;
    round_trips(&app, network::ListPropagationNodes {}).await;
    round_trips(&app, voice::GetVoiceStatus {}).await;
    round_trips(&app, voice::GetVoiceMemoStatus {}).await;
    round_trips(&app, messaging::ListConversations {}).await;
    round_trips(&app, messaging::GetMessageLimits {}).await;
    round_trips(&app, messaging::ListFiles {}).await;
    round_trips(
        &app,
        messaging::SearchMessages {
            q: Some("hello".into()),
        },
    )
    .await;
    round_trips(
        &app,
        messaging::ConversationByDestination {
            dest_hash: "ab".repeat(16),
        },
    )
    .await;

    // The network app's own reads.
    round_trips(&network_app, system::GetSetupStatus {}).await;
    round_trips(&network_app, activity::GetActivityStatus {}).await;
    round_trips(&network_app, network::GetAnnounces {}).await;
    round_trips(&network_app, network::ListBlackholes {}).await;
    round_trips(&network_app, network::GetNetworkOwnership {}).await;
    round_trips(&network_app, interfaces::GetHubInterfaces {}).await;
    round_trips(&network_app, interfaces::GetRadioCatalog {}).await;
    round_trips(&network_app, interfaces::ListSerialPorts {}).await;
    round_trips(&network_app, interfaces::ListNetworkInterfaces {}).await;
    round_trips(&network_app, interfaces::ListConnectionHistory {}).await;
    round_trips(&network_app, interfaces::GetBleAvailability {}).await;
    round_trips(&network_app, interfaces::GetBlePeerAvailability {}).await;
    round_trips(&network_app, interfaces::GetBlePeerOverview {}).await;
    let card = network_app
        .invoke(&contacts::GetContactCard { hash_hex: None })
        .await
        .unwrap();
    round_trips(
        &network_app,
        contacts::PreviewContactCard {
            payload: card.payload,
        },
    )
    .await;

    // Every event the network app saw meanwhile.
    let mut seen = std::collections::BTreeSet::new();
    while let Ok(Some(incoming)) = timeout(Duration::from_secs(1), network_events.recv()).await {
        if let Incoming::Event(event) = incoming {
            support::round_trips(&event);
            seen.insert(event.name);
        }
    }
    for name in ["host_clients", "system_status", "activity_status_v1"] {
        assert!(seen.contains(name), "no {name} among {seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_calls_reach_the_same_commands_as_calls_by_name() {
    let _runtime = RUNTIME.lock().await;
    use ratspeak_ipc_client::api::messaging::{
        GetMessageLimits, ListConversations, ReadFileChunk, SearchMessages,
    };

    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Fay" } }),
    )
    .await;
    let (messenger, _m) = client(&host, ClientKind::Messenger).await;
    assert_eq!(
        serde_json::to_value(messenger.invoke(&ListConversations {}).await.unwrap()).unwrap(),
        json(&messenger, "api_lxmf_conversations", json!({})).await
    );
    assert_eq!(
        serde_json::to_value(messenger.invoke(&GetMessageLimits {}).await.unwrap()).unwrap(),
        json(&messenger, "api_lxmf_limits", json!({})).await
    );
    messenger.invoke(&SearchMessages { q: None }).await.unwrap();
    let missing = messenger
        .invoke_bytes(&ReadFileChunk {
            stored_name: "missing.bin".into(),
            offset: 0,
            length: 16,
        })
        .await
        .unwrap_err();
    assert_eq!(missing.code, codes::NOT_FOUND, "{}", missing.message);
    host.stop().await;
}

/// The messenger's forget controls, as it sends them: a forgotten hub takes
/// its saved rooms along, and rooms without history leave the index.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_messenger_forgets_saved_channel_hubs_and_rooms() {
    let _runtime = RUNTIME.lock().await;
    use ratspeak_ipc_client::api::channels::{
        ChannelHubRemoved, ChannelRoomRemoved, GetChannelRoomIndex, ListSavedChannelHubs,
        ListSavedChannelRooms, SavedChannelRoomsArgs,
    };

    async fn saved_rooms(client: &HostClient, hub: &str) -> Vec<String> {
        let args = SavedChannelRoomsArgs {
            hub_destination_hash: hub.into(),
        };
        let rooms = client
            .invoke(&ListSavedChannelRooms { args })
            .await
            .unwrap();
        rooms.into_iter().map(|room| room.room_name).collect()
    }

    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Gus" } }),
    )
    .await;
    let (messenger, _m) = client(&host, ClientKind::Messenger).await;
    let hub = "ab".repeat(16);
    let save_hub = json!({ "args": {
        "destination_hash": hub, "label": "Field", "nickname": "gus", "connected": true
    } });
    json(&messenger, "save_channel_hub", save_hub).await;
    for room in ["ops", "general"] {
        let save_room = json!({ "args": {
            "hub_destination_hash": hub, "room": room, "topic": null, "joined": true
        } });
        json(&messenger, "save_channel_room", save_room).await;
    }

    // The host normalizes the room as it did when saving.
    let forget_room = json!({ "args": { "hub_destination_hash": hub, "room": " OPS " } });
    let removed: ChannelRoomRemoved = serde_json::from_value(
        json(&messenger, "remove_saved_channel_room", forget_room.clone()).await,
    )
    .unwrap();
    assert_eq!(
        removed,
        ChannelRoomRemoved {
            room: "ops".into(),
            removed: true
        }
    );
    assert_eq!(saved_rooms(&messenger, &hub).await, ["general"]);
    let again: ChannelRoomRemoved =
        serde_json::from_value(json(&messenger, "remove_saved_channel_room", forget_room).await)
            .unwrap();
    assert!(!again.removed, "nothing left to forget");

    let removed: ChannelHubRemoved = serde_json::from_value(
        json(
            &messenger,
            "remove_saved_channel_hub",
            json!({ "args": { "destination_hash": hub } }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        removed,
        ChannelHubRemoved {
            destination_hash: hub.clone(),
            removed: true
        }
    );
    assert!(
        messenger
            .invoke(&ListSavedChannelHubs {})
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        saved_rooms(&messenger, &hub).await.is_empty(),
        "a forgotten hub takes its saved rooms along"
    );
    assert!(
        messenger
            .invoke(&GetChannelRoomIndex {})
            .await
            .unwrap()
            .is_empty(),
        "rooms without history leave the index"
    );
    host.stop().await;
}

/// Every attached app receives the interface list, so IFAC credentials stay
/// out of it and come only from their own command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_interface_list_never_carries_ifac_credentials() {
    let _runtime = RUNTIME.lock().await;
    use ratspeak_ipc_client::api::interfaces::{GetHubInterfaces, GetInterfacePrivateOptions};

    let (host, _root) = start().await;
    let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ivy" } }),
    )
    .await;
    let (messenger, _messenger_events) = client(&host, ClientKind::Messenger).await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let add = json!({ "args": {
        "name": "Shared", "listen_ip": "127.0.0.1", "listen_port": port,
        "ifac_enabled": true, "ifac_network_name": "mesh", "ifac_passphrase": "hunter22"
    } });
    json(&network, "add_tcp_server", add).await;

    let update = next_event(&mut network_events, "hub_interfaces_update").await;
    assert!(!update.to_string().contains("hunter22"));
    let listed = messenger.invoke(&GetHubInterfaces {}).await.unwrap();
    let server = listed
        .tcp_server
        .iter()
        .find(|entry| entry.name == "Shared")
        .expect("the server is listed");
    assert!(!server.options.contains_key("passphrase"));
    assert!(!server.options.contains_key("network_name"));
    let refused = messenger
        .invoke(&GetInterfacePrivateOptions {
            name: "Shared".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::FORBIDDEN, "{}", refused.message);

    let private = network
        .invoke(&GetInterfacePrivateOptions {
            name: "Shared".into(),
        })
        .await
        .unwrap();
    assert_eq!(private.options["passphrase"].expose(), "hunter22");
    assert_eq!(private.options["network_name"].expose(), "mesh");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_deletes_refresh_every_attached_app() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Erin" } }),
    )
    .await;
    let (messenger, mut events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    for (command, cleared) in [
        (
            "api_clear_messages",
            json!({ "messages": true, "contacts": false }),
        ),
        (
            "api_clear_contacts",
            json!({ "messages": false, "contacts": true }),
        ),
        (
            "api_reset_database",
            json!({ "messages": true, "contacts": true }),
        ),
    ] {
        json(&network, command, json!({})).await;
        // Announced before the lists, so an app drops only what it held before.
        assert_eq!(
            next_event(&mut events, "identity_data_cleared").await,
            cleared
        );
        assert_eq!(next_event(&mut events, "contacts_update").await, json!([]));
        assert_eq!(
            next_event(&mut events, "unread_total").await,
            json!({ "count": 0 })
        );
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rsnode_update_commands_answer_the_messenger() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _network_events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ivy" } }),
    )
    .await;
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    let node = "ab".repeat(16);
    let idle = json(
        &messenger,
        "rsnode_update_state",
        json!({ "destHash": node }),
    )
    .await;
    assert!(idle.is_null());
    let cancelled = json(
        &messenger,
        "rsnode_update_cancel",
        json!({ "destHash": node }),
    )
    .await;
    assert_eq!(cancelled, json!({ "cancelled": false }));
    let unstaged = messenger
        .call(
            "rsnode_update_start",
            json!({ "args": { "dest_hash": node, "stage_token": "missing" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(unstaged.code, codes::NOT_FOUND);
    let bad = messenger
        .call("rsnode_update_state", json!({ "destHash": "node" }))
        .await
        .unwrap_err();
    assert_eq!(bad.code, codes::BAD_REQUEST);
    host.stop().await;
}

/// An RSCP2 card when `kind_caps` is given, else RSCP1; with its LXMF address.
fn contact_card(kind_caps: Option<(&str, &str)>) -> (String, String) {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
    let identity = rns_identity::identity::Identity::new();
    let lxmf = hex::encode(
        rns_identity::destination::Destination::hash_from_name_and_identity(
            ratspeak_common::LXMF_DELIVERY_APP_NAME,
            Some(&identity.hash),
        ),
    );
    let fields = format!(
        "{}:{lxmf}:{}:{}",
        B64URL.encode("rsNode 1A2B"),
        hex::encode(identity.hash),
        B64URL.encode(identity.get_public_key()),
    );
    let payload = match kind_caps {
        None => format!("RSCP1:{fields}"),
        Some((kind, caps)) => format!("RSCP2:{kind}:{fields}:{caps}"),
    };
    (payload, lxmf)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_imports_record_kind_and_caps() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _network_events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ivy" } }),
    )
    .await;
    let (messenger, mut events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;

    let own = json(&messenger, "api_contact_card", json!({})).await;
    assert!(
        own["payload"]
            .as_str()
            .unwrap()
            .starts_with("RSCP2:person:")
    );
    assert_eq!(own["is_device"], false);
    assert_eq!(own["legacy"], false);
    // The share sheet's Legacy QR reads as the same contact, over the wire.
    let legacy_payload = own["legacy_payload"].as_str().unwrap();
    assert!(legacy_payload.starts_with(&format!("lxma://{}:", own["lxmf_hash"].as_str().unwrap())));
    let legacy = json(
        &messenger,
        "api_preview_contact_card",
        json!({ "payload": legacy_payload }),
    )
    .await;
    assert_eq!(legacy["legacy"], true);
    assert_eq!(legacy["format"], "lxma.contact");
    assert_eq!(legacy["display_name"], "");
    assert_eq!(legacy["identity_hash"], own["identity_hash"]);
    assert!(legacy.get("legacy_payload").is_none());

    let (device, device_hash) = contact_card(Some(("device", "rsnode,rsnode.update")));
    let preview = json(
        &messenger,
        "api_preview_contact_card",
        json!({ "payload": device }),
    )
    .await;
    assert_eq!(preview["kind"], "device");
    assert_eq!(preview["is_device"], true);
    json(
        &messenger,
        "import_contact_card",
        json!({ "payload": device }),
    )
    .await;
    let contacts = next_event(&mut events, "contacts_update").await;
    let node = contacts
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["hash"] == device_hash.as_str())
        .cloned()
        .unwrap();
    assert_eq!(node["kind"], "device");
    assert_eq!(node["caps"], json!(["rsnode", "rsnode.update"]));

    let (person, person_hash) = contact_card(None);
    json(
        &messenger,
        "import_contact_card",
        json!({ "payload": person }),
    )
    .await;
    let listed = json(&messenger, "api_contacts", json!({})).await;
    let old = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["hash"] == person_hash.as_str())
        .cloned()
        .unwrap();
    assert_eq!(old["kind"], "person");
    assert_eq!(old["caps"], json!([]));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_messages_removes_only_the_selected_messages() {
    use ratspeak_host::db;
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _network_events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ivy" } }),
    )
    .await;
    let me = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let peer = "cd".repeat(16);
    let pool = host.state.db.clone();
    let [selected, kept] = ["01", "02"].map(|byte| byte.repeat(32));
    let [sent, sending] = ["05", "03"].map(|byte| format!("out_{}", byte.repeat(16)));
    for (id, state, stored) in [
        (&selected, "received", "selected.bin"),
        (&kept, "received", ""),
        (&sent, "delivered", "sent.bin"),
        (&sending, "sending", ""),
    ] {
        let (source, destination, direction) = if state == "received" {
            (peer.as_str(), me.as_str(), "inbound")
        } else {
            (me.as_str(), peer.as_str(), "outbound")
        };
        db::try_save_message(
            &pool,
            id,
            source,
            destination,
            "hi",
            "",
            2.0,
            state,
            direction,
            &me,
            stored,
            stored,
            "",
            "",
            "",
            "",
            None,
        )
        .unwrap();
        db::save_reaction(&pool, id, &peer, "+1", &me);
    }
    let files = host.state.config.identity_files_dir(&me);
    std::fs::create_dir_all(&files).unwrap();
    for name in ["selected.bin", "sent.bin"] {
        std::fs::write(files.join(name), b"media").unwrap();
    }

    let (messenger, mut events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    let missing = "04".repeat(32);
    let result = json(
        &messenger,
        "delete_messages",
        json!({ "hash": peer, "ids": [selected.to_uppercase(), &selected, &sent, missing] }),
    )
    .await;
    let unread: i64 = db::get_all_unread_counts(&pool, &me).values().sum();
    assert_eq!(
        result,
        json!({ "hash": peer, "deleted": 2, "unread_total": unread })
    );
    assert_eq!(
        next_event(&mut events, "messages_deleted").await,
        json!({ "hash": peer, "ids": [&selected, &sent] })
    );
    for (id, name) in [(&selected, "selected.bin"), (&sent, "sent.bin")] {
        assert!(!files.join(name).exists(), "{name}");
        assert!(
            db::get_reactions_for_message(&pool, id, &me).is_empty(),
            "{id}"
        );
    }
    assert_eq!(db::get_reactions_for_message(&pool, &kept, &me).len(), 1);
    assert_eq!(db::get_conversation(&pool, &peer, &me, 10).len(), 2);

    let refused = messenger
        .call(
            "delete_messages",
            json!({ "hash": peer, "ids": [&kept, &sending] }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::CONFLICT, "{}", refused.message);
    assert_eq!(db::get_conversation(&pool, &peer, &me, 10).len(), 2);

    let too_many = vec![kept.clone(); 501];
    for ids in [
        json!([]),
        json!(["not-hex"]),
        json!(["out_xyz"]),
        json!(too_many),
    ] {
        let refused = messenger
            .call("delete_messages", json!({ "hash": peer, "ids": ids }))
            .await
            .unwrap_err();
        assert_eq!(refused.code, codes::BAD_REQUEST, "{}", refused.message);
    }
    assert_eq!(db::get_conversation(&pool, &peer, &me, 10).len(), 2);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_decorations_persist_in_the_host_for_every_app() {
    let (host, _root) = start().await;
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    let saved = json(
        &messenger,
        "set_window_decorations_setting",
        json!({ "mode": " Off " }),
    )
    .await;
    assert_eq!(saved["window_decorations"], "off");
    let settings = json(&messenger, "api_app_settings", json!({})).await;
    assert_eq!(settings["window_decorations"], "off");
    let invalid = messenger
        .call(
            "set_window_decorations_setting",
            json!({ "mode": "sometimes" }),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.code, codes::BAD_REQUEST);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_identity_activation_starts_a_new_session() {
    use base64::Engine;
    use ratspeak_ipc_client::ResyncReason;

    async fn generation(client: &HostClient) -> u64 {
        json(client, "host_info", json!({})).await["igen"]
            .as_u64()
            .unwrap()
    }

    let _runtime = RUNTIME.lock().await;
    // Setup activates the first identity.
    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    let before = generation(&network).await;
    let stale = ratspeak_ipc::Cursor {
        epoch: network.welcome().epoch.clone(),
        igen: before,
        seq: 0,
    };
    let created = json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Carol" } }),
    )
    .await;
    assert_eq!(created["ok"], true);
    assert!(generation(&network).await > before);

    // A cursor from the earlier session resyncs instead of replaying into this one.
    let (late, mut late_events) = client(&host, ClientKind::Messenger).await;
    late.subscribe(Some(stale)).await.unwrap();
    match timeout(WAIT, late_events.recv()).await.unwrap() {
        Some(Incoming::Resync { reason, .. }) => assert_eq!(reason, ResyncReason::IdentityChanged),
        other => panic!("stale cursor was not resynced: {other:?}"),
    }
    host.stop().await;

    // Importing into an empty profile activates the import.
    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    let before = generation(&network).await;
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 64]);
    let imported = json(
        &network,
        "api_import_identity_base64",
        json!({ "args": { "key": key } }),
    )
    .await;
    assert_eq!(imported["activated"], true);
    assert!(generation(&network).await > before);
    host.stop().await;
}

/// The next event named `name` whose payload satisfies `want`, skipping the rest.
async fn event_where(
    events: &mut Receiver<Incoming>,
    name: &str,
    want: impl Fn(&Value) -> bool,
) -> Value {
    timeout(Duration::from_secs(60), async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) if event.name == name && want(&event.payload) => {
                    return event.payload;
                }
                Some(Incoming::Closed) | None => panic!("events ended before {name}"),
                Some(_) => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {name}"))
}

/// Waits until the link reports a ready host with `active` in use.
async fn link_ready_on(events: &mut Receiver<ratspeak_ipc_client::LinkEvent>, active: &str) {
    use ratspeak_ipc_client::{HostState, LinkEvent};
    timeout(Duration::from_secs(60), async {
        loop {
            if let LinkEvent::State(HostState::Ready { identity, .. }) =
                events.recv().await.expect("link ended")
                && identity.active.as_deref() == Some(active)
            {
                return;
            }
        }
    })
    .await
    .expect("the link never came back ready")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_identity_switch_always_ends_and_links_show_it() {
    use ratspeak_ipc_client::{HostLink, HostState, LinkEvent};

    let _runtime = RUNTIME.lock().await;
    let (host, root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Wren" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    // The runtime says when it starts, so apps wait instead of reading empty lists.
    event_where(&mut events, "system_status", |s| s["status"] == "starting").await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let info = json(&network, "host_info", json!({})).await;
    assert_eq!(info["stage"], "ready");
    assert_eq!(info["switching"], false);
    let first = info["identity"]["active"].as_str().unwrap().to_owned();

    // A second identity whose key cannot load.
    let created = create_identity(&network, json!({ "args": { "nickname": "Broken" } })).await;
    let target = created["hash"].as_str().unwrap().to_owned();
    std::fs::write(
        root.path()
            .join(".ratspeak/identities")
            .join(&target)
            .join("identity"),
        b"not a key",
    )
    .unwrap();

    let endpoint = ratspeak_ipc::Endpoint::for_data_root(root.path());
    let (_link, mut link_events) = HostLink::start(endpoint, ClientKind::Messenger, "test");
    link_ready_on(&mut link_events, &first).await;

    let refused = network
        .call("switch_identity", json!({ "hash": target }))
        .await;
    assert!(refused.is_err(), "a key that cannot load must not switch");
    event_where(&mut events, "identity_switching", |s| s["hash"] == target).await;
    event_where(&mut events, "identity_switch_failed", |s| {
        s["hash"] == target
    })
    .await;
    let info = json(&network, "host_info", json!({})).await;
    assert_eq!(info["switching"], false);
    assert_eq!(info["identity"]["active"], first.as_str());

    // The messenger's link showed the switch, then the first identity again.
    timeout(Duration::from_secs(60), async {
        loop {
            if let LinkEvent::State(HostState::Switching { .. }) =
                link_events.recv().await.expect("link ended")
            {
                return;
            }
        }
    })
    .await
    .expect("the link never showed the switch");
    link_ready_on(&mut link_events, &first).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_from_an_ended_session_never_reaches_the_next() {
    use ratspeak_api::events::UnreadTotal;
    use ratspeak_api::messaging::UnreadCount;
    use std::sync::Arc;

    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ash" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let first = json(&network, "host_info", json!({})).await;
    let second =
        create_identity(&network, json!({ "args": { "nickname": "Birch" } })).await["hash"]
            .as_str()
            .unwrap()
            .to_owned();

    // One of the first identity's producers, paused mid-await.
    let release = Arc::new(tokio::sync::Notify::new());
    let producer = {
        let state = Arc::clone(&host.state);
        let release = Arc::clone(&release);
        let session = host.state.current_session();
        tokio::spawn(ratspeak_common::session::scope(session, async move {
            release.notified().await;
            state.emit::<UnreadTotal>(&UnreadCount { count: 4242 });
        }))
    };
    let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    // A cursor from the first identity's session.
    json(&network, "set_text_scale", json!({ "percent": 110 })).await;
    let old = timeout(WAIT, async {
        loop {
            if let Some(Incoming::Event(event)) = messenger_events.recv().await
                && event.name == "app_settings_updated"
            {
                return ratspeak_ipc::Cursor {
                    epoch: event.epoch,
                    igen: event.igen,
                    seq: event.seq,
                };
            }
        }
    })
    .await
    .expect("no settings event");

    json(&network, "switch_identity", json!({ "hash": second })).await;
    event_where(&mut messenger_events, "identity_switched", |s| {
        s["hash"] == second.as_str()
    })
    .await;
    let info = json(&network, "host_info", json!({})).await;
    assert_eq!(info["identity"]["active"], second.as_str());
    assert!(info["igen"].as_u64() > first["igen"].as_u64());
    assert!(info["rgen"].as_u64() > first["rgen"].as_u64());

    // The paused producer resumes; nothing it emits reaches anyone.
    release.notify_one();
    producer.await.unwrap();
    json(&network, "set_text_scale", json!({ "percent": 120 })).await;
    timeout(WAIT, async {
        loop {
            match messenger_events.recv().await {
                Some(Incoming::Event(event)) if event.name == "unread_total" => {
                    assert_ne!(
                        event.payload["count"], 4242,
                        "the first identity's event leaked"
                    );
                }
                Some(Incoming::Event(event))
                    if event.name == "app_settings_updated"
                        && event.payload.to_string().contains("120") =>
                {
                    return;
                }
                Some(_) => {}
                None => panic!("events ended"),
            }
        }
    })
    .await
    .expect("no later settings event");

    // A cursor from the ended session is never replayed into the new one.
    let (late, mut late_events) = client(&host, ClientKind::Messenger).await;
    late.subscribe(Some(old)).await.unwrap();
    match timeout(WAIT, late_events.recv())
        .await
        .expect("no reply to the old cursor")
    {
        Some(Incoming::Resync { reason, .. }) => {
            assert_eq!(reason, ratspeak_ipc::ResyncReason::IdentityChanged)
        }
        other => panic!("an old cursor replayed: {other:?}"),
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_from_an_ended_session_get_conflict_and_change_nothing() {
    let _runtime = RUNTIME.lock().await;
    use std::sync::atomic::Ordering;

    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Elm" } }),
    )
    .await;
    let ended = json(&network, "host_info", json!({})).await["igen"]
        .as_u64()
        .unwrap();
    // A new session begins while this client still holds the old one.
    host.state.bump_identity_session_generation();
    let peer = "00112233445566778899aabbccddeeff";
    let stale = network
        .call_at(
            "add_contact",
            json!({ "args": { "hash": peer, "display_name": "Old" } }),
            Some(ended),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code, codes::CONFLICT, "{}", stale.message);
    // An attachment streamed in the old session stops there too.
    let chunk = network
        .call_at(
            "api_file_read_chunk",
            json!({ "storedName": "photo.jpg", "offset": 0, "length": 1 }),
            Some(ended),
        )
        .await
        .unwrap_err();
    assert_eq!(chunk.code, codes::CONFLICT, "{}", chunk.message);
    // The refusal told the client the new session; its next call works, and
    // the stale one changed nothing.
    let contacts = json(&network, "api_contacts", json!({})).await;
    assert_eq!(contacts, json!([]), "a stale call must not write");

    // While a switch is under way, identity-scoped calls wait it out.
    host.state.identity_switching.store(true, Ordering::SeqCst);
    let gated = network.call("api_contacts", json!({})).await.unwrap_err();
    assert_eq!(gated.code, codes::CONFLICT);
    assert_eq!(gated.message, "switching identity");
    assert!(
        network.call("api_version", json!({})).await.is_ok(),
        "host-level calls answer during a switch"
    );
    host.state.identity_switching.store(false, Ordering::SeqCst);
    assert!(network.call("api_contacts", json!({})).await.is_ok());
    host.stop().await;
}

/// A block lands on the identity it was asked for: one that waited out a
/// switch is refused instead of applying to the next identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_that_waits_out_a_switch_is_refused() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Elm" } }),
    )
    .await;
    let switching = host.state.identity_switch_lock.lock_owned().await;
    let block = network.call(
        "block_contact",
        json!({ "args": { "hash": "ab".repeat(16) } }),
    );
    let switch = async {
        // The block is waiting on the switch by now.
        tokio::time::sleep(Duration::from_millis(500)).await;
        host.state.bump_identity_session_generation();
        drop(switching);
    };
    let (refused, ()) = tokio::join!(block, switch);
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, codes::CONFLICT, "{}", refused.message);
    let blocked = json(&network, "api_blocked_contacts", json!({})).await;
    assert_eq!(blocked, json!([]), "the refused block wrote nothing");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_an_ended_session_left_queued_are_never_delivered() {
    use ratspeak_api::events::SystemStatus;
    use ratspeak_api::system::SystemStatus as Status;

    let (host, _root) = start().await;
    // A messenger that subscribes, then reads nothing for a while.
    let connection = connect(host.endpoint()).await.unwrap();
    let mut writer = connection.writer;
    let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL,
        app_version: "test".into(),
        client: ClientKind::Messenger,
        api: Some(ApiRange::CURRENT),
        capabilities: vec![],
        token: None,
    };
    write_frame(&mut writer, &Frame::message(&hello).unwrap(), MAX_FRAME_LEN)
        .await
        .unwrap();
    frames.next().await.unwrap().unwrap();
    let subscribe = ClientMessage::Subscribe { after: None };
    write_frame(
        &mut writer,
        &Frame::message(&subscribe).unwrap(),
        MAX_FRAME_LEN,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // More than the client's queue holds, so the rest wait in the host.
    const SENT: usize = 1200;
    let filler = "x".repeat(8 * 1024);
    let ended = host.state.current_identity_session_generation();
    for _ in 0..SENT {
        host.state.emit::<SystemStatus>(&Status {
            status: filler.clone(),
            error: None,
        });
    }
    host.state.bump_identity_session_generation();
    host.state.emit::<SystemStatus>(&Status {
        status: "marker".into(),
        error: None,
    });

    let mut delivered = 0;
    timeout(Duration::from_secs(30), async {
        loop {
            let frame = frames.next().await.unwrap().unwrap();
            if let HostMessage::Event(event) = frame.parse::<HostMessage>().unwrap() {
                if event.payload["status"] == "marker" {
                    return;
                }
                assert_eq!(event.igen, ended);
                delivered += 1;
            }
        }
    })
    .await
    .expect("the marker never came");
    assert!(
        delivered < SENT,
        "every event the ended session left queued was delivered"
    );
    host.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_profile_directory_is_closed_to_other_users() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let mode = std::fs::metadata(root.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_and_phrases_need_the_passcode_or_a_confirmation() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Fir" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let hash = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let export = |extra: Value| {
        let mut args = json!({ "hashHex": hash });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };

    // An open identity needs an explicit confirmation.
    let refused = network
        .call("api_export_identity_reticulum_base64", export(json!({})))
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::BAD_REQUEST, "{}", refused.message);
    json(
        &network,
        "api_export_identity_reticulum_base64",
        export(json!({ "confirmed": true })),
    )
    .await;
    let unconfirmed = network
        .call(
            "reveal_identity_mnemonic",
            json!({ "args": { "hash": hash } }),
        )
        .await
        .unwrap_err();
    assert_eq!(unconfirmed.code, codes::BAD_REQUEST);
    let phrase = json(
        &network,
        "reveal_identity_mnemonic",
        json!({ "args": { "hash": hash, "confirmed": true } }),
    )
    .await;
    assert!(
        phrase["mnemonic"]
            .as_str()
            .is_some_and(|words| words.split(' ').count() == 12)
    );
    // The shared instance's access file too, under the active identity.
    json(&network, "set_developer_mode", json!({ "enabled": true })).await;
    let unconfirmed = network
        .call("export_shared_access", json!({}))
        .await
        .unwrap_err();
    assert!(
        unconfirmed.message.contains("Confirm"),
        "{}",
        unconfirmed.message
    );
    let past_the_check = network
        .call("export_shared_access", json!({ "confirmed": true }))
        .await
        .unwrap_err();
    assert!(
        past_the_check.message.contains("Enable sharing"),
        "{}",
        past_the_check.message
    );

    // A protected one needs its passcode, even while unlocked.
    json(
        &network,
        "set_identity_passcode",
        json!({ "args": { "hash": hash, "passcode": "correct horse" } }),
    )
    .await;
    for args in [
        json!({ "confirmed": true }),
        json!({ "passcode": "wrong horse" }),
    ] {
        let refused = network
            .call("api_export_identity_reticulum_base32", export(args.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code,
            codes::UNAUTHORIZED,
            "{args}: {}",
            refused.message
        );
    }
    let access = network
        .call("export_shared_access", json!({ "confirmed": true }))
        .await
        .unwrap_err();
    assert_eq!(access.code, codes::UNAUTHORIZED, "{}", access.message);
    let access = network
        .call(
            "export_shared_access",
            json!({ "passcode": "correct horse" }),
        )
        .await
        .unwrap_err();
    assert!(
        access.message.contains("Enable sharing"),
        "{}",
        access.message
    );
    let backup = network
        .call(
            "api_export_identity_backup_base64",
            export(json!({ "passcode": "backup pin", "confirmed": true })),
        )
        .await
        .unwrap_err();
    assert_eq!(
        backup.code,
        codes::UNAUTHORIZED,
        "a backup takes the identity's passcode too"
    );
    json(
        &network,
        "api_export_identity_reticulum_base32",
        export(json!({ "passcode": "correct horse" })),
    )
    .await;
    // A wrong PIN reads as one wherever the vault is opened, never as the
    // vault's own words.
    for (command, args) in [
        (
            "reveal_identity_mnemonic",
            json!({ "args": { "hash": hash, "passcode": "wrong horse" } }),
        ),
        (
            "set_identity_passcode",
            json!({ "args": { "hash": hash, "passcode": "new horse", "current": "wrong horse" } }),
        ),
        (
            "remove_identity_passcode",
            json!({ "args": { "hash": hash, "passcode": "wrong horse" } }),
        ),
    ] {
        let refused = network.call(command, args).await.unwrap_err();
        assert_eq!(refused.code, codes::UNAUTHORIZED, "{command}");
        assert_eq!(refused.message, "Wrong passcode.", "{command}");
    }
    // A path is not an identity hash, even one that leads to a vault.
    let path = network
        .call(
            "api_export_identity_reticulum_base64",
            json!({ "hashHex": format!("../identities/{hash}"), "passcode": "wrong horse" }),
        )
        .await
        .unwrap_err();
    assert_eq!(path.code, codes::BAD_REQUEST, "{}", path.message);

    // A hardware key never leaves its token, but the access file still takes
    // the passcode.
    std::fs::write(
        host.state
            .config
            .data_dir
            .join("identities")
            .join(&hash)
            .join("identity.hwid"),
        b"",
    )
    .unwrap();
    let unconfirmed = network
        .call("export_shared_access", json!({}))
        .await
        .unwrap_err();
    assert!(
        unconfirmed.message.contains("passcode"),
        "{}",
        unconfirmed.message
    );
    host.stop().await;
}

/// A protected identity's phrase lives only in its vault; its backup still
/// carries it, so a restore can show it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pin_identitys_backup_keeps_its_recovery_phrase() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Fir" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let hash = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let phrase = json(
        &network,
        "reveal_identity_mnemonic",
        json!({ "args": { "hash": hash, "confirmed": true } }),
    )
    .await["mnemonic"]
        .as_str()
        .unwrap()
        .to_owned();
    // Six characters, not six bytes: two emoji are eight bytes.
    let short = network
        .call(
            "set_identity_passcode",
            json!({ "args": { "hash": hash, "passcode": "🔒🔒" } }),
        )
        .await
        .unwrap_err();
    assert!(short.message.contains("at least 6"), "{}", short.message);
    json(
        &network,
        "set_identity_passcode",
        json!({ "args": { "hash": hash, "passcode": "correct horse" } }),
    )
    .await;
    let short_backup = network
        .call(
            "api_export_identity_backup_base64",
            json!({ "hashHex": hash, "passcode": "🔒🔒", "identityPasscode": "correct horse" }),
        )
        .await
        .unwrap_err();
    assert!(
        short_backup.message.contains("at least 6"),
        "{}",
        short_backup.message
    );
    let backup = json(
        &network,
        "api_export_identity_backup_base64",
        json!({ "hashHex": hash, "passcode": "backup pin", "identityPasscode": "correct horse" }),
    )
    .await;
    host.stop().await;

    let (host, _root) = start().await;
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    let imported = json(
        &network,
        "api_import_identity_base64",
        json!({ "args": { "key": backup["backup_base64"], "passcode": "backup pin" } }),
    )
    .await;
    assert_eq!(imported["activated"], true);
    assert_eq!(imported["hash"], hash.as_str());
    let restored = json(
        &network,
        "reveal_identity_mnemonic",
        json!({ "args": { "hash": hash, "confirmed": true } }),
    )
    .await;
    assert_eq!(restored["mnemonic"], phrase.as_str());
    host.stop().await;
}

/// What message alerts show is a host setting, kept across restarts;
/// unset, it is Neither, the most private, and a change
/// tells the apps, so an iPhone app registers its alerts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_previews_are_a_kept_setting() {
    let (host, root) = start().await;
    let (messenger, mut events) = client(&host, ClientKind::Messenger).await;
    subscribed(&messenger).await;
    let settings = json(&messenger, "api_notification_settings", json!({})).await;
    assert_eq!(settings["preview"], "neither", "the default");
    let changed = json(
        &messenger,
        "set_notification_preview",
        json!({ "preview": "name_only" }),
    )
    .await;
    assert_eq!(changed["preview"], "name_only");
    let told = next_event(&mut events, "notification_preview_updated").await;
    assert_eq!(told["preview"], "name_only");
    drop(messenger);
    host.stop().await;

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;
    let settings = json(&messenger, "api_notification_settings", json!({})).await;
    assert_eq!(settings["preview"], "name_only");
    let refused = messenger
        .call(
            "set_notification_preview",
            json!({ "preview": "everything" }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::BAD_REQUEST);
    host.stop().await;
}

/// A locked app's data waits for its passcode, also after its host restarts.
#[tokio::test]
async fn a_locked_app_waits_for_its_passcode_and_locks_again() {
    let _runtime = RUNTIME.lock().await;
    let (host, root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Ash" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let hash = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    json(
        &network,
        "set_identity_passcode",
        json!({ "args": { "hash": hash, "passcode": "correct horse" } }),
    )
    .await;
    json(&network, "lock_app", json!({})).await;
    drop((network, events));
    host.stop().await;

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    timeout(WAIT, async {
        while json(&network, "host_info", json!({})).await["identity"]["locked"] != true {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the identity came up locked");
    for scoped in ["api_lxmf_conversations", "api_contacts", "api_announces"] {
        let refused = network.call(scoped, json!({})).await.unwrap_err();
        assert_eq!(refused.code, codes::LOCKED, "{scoped}: {}", refused.message);
    }
    json(&network, "api_app_settings", json!({})).await;

    let unlocked = json(
        &network,
        "unlock_identity",
        json!({ "secret": "correct horse" }),
    )
    .await;
    assert_eq!(unlocked["ok"], true, "{unlocked}");
    json(&network, "api_lxmf_conversations", json!({})).await;

    json(&network, "lock_app", json!({})).await;
    event_where(&mut events, "app_lock_changed", |e| e["locked"] == true).await;
    let refused = network
        .call("api_lxmf_conversations", json!({}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::LOCKED);
    host.stop().await;
}

/// A contact card ties its identity to this device, and keys and phrases
/// leave only for the identity in use: only the active identity's go out.
#[tokio::test]
async fn only_the_active_identity_shares_its_card_key_or_phrase() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
    subscribed(&network).await;
    json(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Oak" } }),
    )
    .await;
    json(&network, "api_setup_restart", json!({})).await;
    event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
    let active = json(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = create_identity(&network, json!({ "args": { "nickname": "Yew" } })).await["hash"]
        .as_str()
        .unwrap()
        .to_owned();

    for (command, args) in [
        ("api_contact_card", json!({ "hashHex": other })),
        (
            "reveal_identity_mnemonic",
            json!({ "args": { "hash": other, "confirmed": true } }),
        ),
        (
            "api_export_identity_reticulum_base64",
            json!({ "hashHex": other, "confirmed": true }),
        ),
        (
            "api_export_identity_reticulum_base32",
            json!({ "hashHex": other, "confirmed": true }),
        ),
        (
            "api_export_identity_backup_base64",
            json!({ "hashHex": other, "passcode": "backup pin", "confirmed": true }),
        ),
    ] {
        let refused = network.call(command, args).await.unwrap_err();
        assert_eq!(
            refused.code,
            codes::FORBIDDEN,
            "{command}: {}",
            refused.message
        );
    }
    let card = json(&network, "api_contact_card", json!({ "hashHex": active })).await;
    assert_eq!(card["identity_hash"], active.as_str());
    let card = json(&network, "api_contact_card", json!({})).await;
    assert_eq!(card["identity_hash"], active.as_str());
    host.stop().await;
}

/// A messenger's raw connection, past the handshake and subscribed.
async fn raw_subscribed_messenger(host: &Host) -> (ratspeak_ipc::transport::Writer, FrameReader) {
    let connection = connect(host.endpoint()).await.unwrap();
    let mut writer = connection.writer;
    let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL,
        app_version: "test".into(),
        client: ClientKind::Messenger,
        api: Some(ApiRange::CURRENT),
        capabilities: vec![],
        token: None,
    };
    write_frame(&mut writer, &Frame::message(&hello).unwrap(), MAX_FRAME_LEN)
        .await
        .unwrap();
    frames.next().await.unwrap().unwrap();
    let subscribe = ClientMessage::Subscribe { after: None };
    write_frame(
        &mut writer,
        &Frame::message(&subscribe).unwrap(),
        MAX_FRAME_LEN,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    (writer, frames)
}

/// Read until the host closes the connection; returns the bytes received.
async fn read_until_closed(frames: &mut FrameReader, within: Duration) -> usize {
    timeout(within, async {
        let mut received = 0;
        while let Ok(Some(frame)) = frames.next().await {
            received += frame.wire_len();
        }
        received
    })
    .await
    .expect("the host kept the connection open")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_stops_reading_is_dropped_not_buffered() {
    use ratspeak_api::events::SystemStatus;
    use ratspeak_api::system::SystemStatus as Status;

    let (host, _root) = start().await;
    let (other, _events) = client(&host, ClientKind::NetworkApp).await;
    let (_writer, mut frames) = raw_subscribed_messenger(&host).await;

    // 64 MiB of events for a client that reads nothing.
    let filler = "x".repeat(1024 * 1024);
    for _ in 0..64 {
        host.state.emit::<SystemStatus>(&Status {
            status: filler.clone(),
            error: None,
        });
    }
    let received = read_until_closed(&mut frames, Duration::from_secs(30)).await;
    assert!(
        received < 40 * 1024 * 1024,
        "the host held {received} bytes for one client"
    );
    // Everyone else carries on.
    assert!(json(&other, "api_version", json!({})).await.is_object());
    host.stop().await;
}

// A phone host's network runs with the phone's hashlist cap; a desktop's keeps upstream's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_starts_reticulum_with_its_hashlist_cap() {
    let _runtime = RUNTIME.lock().await;
    for (limits, cap) in [
        (ratspeak_host::HostLimits::phone_extension(), 45_000),
        (ratspeak_host::HostLimits::desktop(), 1_000_000),
    ] {
        let root = quiet_profile();
        let host = Host::start_with(root.path().to_path_buf(), "test", limits)
            .await
            .unwrap();
        let (network, mut events) = client(&host, ClientKind::NetworkApp).await;
        subscribed(&network).await;
        json(
            &network,
            "api_setup_complete",
            json!({ "args": { "display_name": "Wren" } }),
        )
        .await;
        json(&network, "api_setup_restart", json!({})).await;
        event_where(&mut events, "system_status", |s| s["status"] == "ready").await;
        let sizes = ratspeak_host::rns::table_sizes(&host.state)
            .await
            .expect("the network reports its tables");
        assert_eq!(sizes.packet_hashlist_max, cap);
        drop((network, events));
        host.stop().await;
    }
}

// The phone's budget, not the desktop's 32 MiB, is what a stalled client may hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_host_drops_a_stalled_client_at_the_phone_budget() {
    use ratspeak_api::events::SystemStatus;
    use ratspeak_api::system::SystemStatus as Status;

    let root = tempfile::tempdir().unwrap();
    let limits = ratspeak_host::HostLimits::phone_extension();
    let host = Host::start_with(root.path().to_path_buf(), "test", limits)
        .await
        .unwrap();
    let (_writer, mut frames) = raw_subscribed_messenger(&host).await;
    let filler = "x".repeat(1024 * 1024);
    for _ in 0..16 {
        host.state.emit::<SystemStatus>(&Status {
            status: filler.clone(),
            error: None,
        });
    }
    let received = read_until_closed(&mut frames, Duration::from_secs(30)).await;
    assert!(
        received < limits.client_byte_budget + 4 * 1024 * 1024,
        "the host held {received} bytes for one client"
    );
    host.stop().await;
}

// iOS apps reach the host at a short socket outside its data root.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_started_at_an_endpoint_listens_there_and_only_there() {
    let root = tempfile::tempdir().unwrap();
    let group = tempfile::tempdir().unwrap();
    let socket = group.path().join("h.sock");
    let endpoint = ratspeak_ipc::Endpoint::Socket(socket.clone());
    let host = Host::start_at(
        root.path().join("Ratspeak"),
        endpoint.clone(),
        "test",
        ratspeak_host::HostLimits::phone_extension(),
    )
    .await
    .unwrap();
    assert_eq!(host.endpoint(), &endpoint);
    assert!(socket.exists());
    let default = ratspeak_ipc::Endpoint::for_data_root(&root.path().join("Ratspeak"));
    assert!(
        connect(&default).await.is_err(),
        "nothing at the data root's own socket"
    );
    let (network, _events) = client(&host, ClientKind::NetworkApp).await;
    assert!(json(&network, "api_version", json!({})).await.is_object());
    drop(network);
    host.stop().await;
    assert!(!socket.exists(), "the socket goes with the host");
}

// A host that takes nothing over 1 MB says so, and refuses to be told otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_host_keeps_incoming_messages_to_1_mb() {
    for (limits, capped) in [
        (ratspeak_host::HostLimits::phone_extension(), true),
        (ratspeak_host::HostLimits::desktop(), false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let host = Host::start_with(root.path().to_path_buf(), "test", limits)
            .await
            .unwrap();
        let (network, _events) = client(&host, ClientKind::NetworkApp).await;
        let turned_off = network
            .call("set_lxmf_limit_1mb", json!({ "enabled": false }))
            .await;
        assert_eq!(turned_off.is_err(), capped, "{turned_off:?}");
        // As a profile moved from a desktop with the switch off would hold it.
        ratspeak_host::db::set_setting(&host.state.db, "lxmf_limit_1mb", "false");
        let settings = json(&network, "api_app_settings", json!({})).await;
        assert_eq!(settings["lxmf_limit_1mb"], capped, "{settings}");
        let message_limits = json(&network, "api_lxmf_limits", json!({})).await;
        assert_eq!(
            message_limits["max_attachment_bytes"].as_u64().unwrap() <= 1_000_000,
            capped
        );
        drop(network);
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_frames_close_only_their_own_connection() {
    use tokio::io::AsyncWriteExt;

    let (host, _root) = start().await;
    let (other, _events) = client(&host, ClientKind::NetworkApp).await;
    let garbage: [&[u8]; 3] = [
        // Longer than any frame may be.
        &[0xff, 0xff, 0xff, 0xff, 1],
        // A frame kind that does not exist.
        &[0, 0, 0, 3, 9, b'{', b'}'],
        // A message that is not JSON.
        &[0, 0, 0, 4, 1, b'n', b'o', b'!'],
    ];
    for bytes in garbage {
        // Before the handshake.
        let connection = connect(host.endpoint()).await.unwrap();
        let mut writer = connection.writer;
        let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
        writer.write_all(bytes).await.unwrap();
        writer.flush().await.unwrap();
        read_until_closed(&mut frames, WAIT).await;

        // After it.
        let (mut writer, mut frames) = raw_subscribed_messenger(&host).await;
        writer.write_all(bytes).await.unwrap();
        writer.flush().await.unwrap();
        read_until_closed(&mut frames, WAIT).await;
    }
    assert!(json(&other, "api_version", json!({})).await.is_object());
    host.stop().await;
}

/// Ratspeak's welcome creates the first identity; the phrase stays with
/// Ratspeak Core.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ratspeak_creates_the_first_identity_without_its_phrase() {
    let _runtime = RUNTIME.lock().await;
    let (host, _root) = start().await;
    let (messenger, _events) = client(&host, ClientKind::Messenger).await;

    let refused = messenger
        .call(
            "api_setup_complete",
            json!({ "args": { "display_name": "Ada" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, codes::FORBIDDEN, "{}", refused.message);

    // A blank name gets the address's Verb Animal, as Ratspeak 1.x's setup does.
    let created = json(
        &messenger,
        "api_setup_create",
        json!({ "displayName": "   " }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    let lxmf_hash = created["lxmf_hash"].as_str().unwrap();
    assert_eq!(
        created["display_name"],
        ratspeak_common::default_display_name(lxmf_hash)
    );
    assert!(created.get("mnemonic").is_none(), "{created}");
    // The terminal app reads it as api_setup_complete's outcome, phrase absent.
    let outcome: ratspeak_api::system::SetupOutcome =
        serde_json::from_value(created.clone()).expect("reads as a setup outcome");
    assert!(outcome.ok);
    assert!(
        outcome
            .identity
            .is_some_and(|identity| identity.mnemonic.is_none())
    );
    let hash = created["identity_hash"].as_str().unwrap().to_string();

    let (network, _network_events) = client(&host, ClientKind::NetworkApp).await;
    let phrase = json(
        &network,
        "reveal_identity_mnemonic",
        json!({ "args": { "hash": hash, "confirmed": true } }),
    )
    .await;
    let words = phrase["mnemonic"].as_str().unwrap();
    assert_eq!(words.split(' ').count(), 12);
    assert!(
        !created.to_string().contains(words),
        "the reply carries no phrase"
    );

    // Naming an existing identity is Ratspeak Core's.
    let again = messenger
        .call("api_setup_create", json!({ "displayName": "Bea" }))
        .await
        .unwrap_err();
    assert_eq!(again.code, codes::CONFLICT, "{}", again.message);
    host.stop().await;
}

/// A host started with app-token trust, at its data root's own socket.
async fn start_with_token(root: &std::path::Path) -> Host {
    Host::start_with_options(
        root.to_path_buf(),
        "test",
        ratspeak_host::HostLimits::desktop(),
        ratspeak_host::HostOptions {
            trust: ratspeak_host::ClientTrust::AppToken,
            ..ratspeak_host::HostOptions::at(ratspeak_ipc::Endpoint::for_data_root(root))
        },
    )
    .await
    .unwrap()
}

async fn connect_presenting(
    host: &Host,
    kind: ClientKind,
    token: Option<&str>,
) -> Result<HostClient, ClientError> {
    HostClient::connect_with(
        host.endpoint(),
        kind,
        "test",
        ApiRange::CURRENT,
        token.map(ratspeak_ipc_client::api::Secret::new),
    )
    .await
    .map(|(client, _events)| client)
}

fn refused_as_forbidden(outcome: Result<HostClient, ClientError>, what: &str) {
    match outcome {
        Err(ClientError::Rejected(error)) => assert_eq!(error.code, codes::FORBIDDEN, "{what}"),
        Err(other) => panic!("{what}: {other}"),
        Ok(_) => panic!("{what} was admitted"),
    }
}

// Every app runs as one user on iOS, so Ratspeak Core and the CLI prove
// themselves with the run's token; the messenger needs none and still gets no
// secret.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_token_host_admits_ratspeak_core_and_the_cli_only_with_its_token() {
    let root = tempfile::tempdir().unwrap();
    let host = start_with_token(root.path()).await;
    let token = host
        .app_token()
        .expect("an app-token host has a token")
        .clone();
    assert_eq!(token.expose().len(), 64);
    let wrong = token.expose().chars().rev().collect::<String>();
    assert_ne!(wrong, token.expose());
    for kind in [ClientKind::NetworkApp, ClientKind::Cli] {
        refused_as_forbidden(connect_presenting(&host, kind, None).await, "no token");
        refused_as_forbidden(
            connect_presenting(&host, kind, Some(&wrong)).await,
            "a wrong token",
        );
        refused_as_forbidden(
            connect_presenting(&host, kind, Some(&token.expose()[..32])).await,
            "half the token",
        );
        let admitted = connect_presenting(&host, kind, Some(token.expose()))
            .await
            .unwrap();
        let info = json(&admitted, "host_info", json!({})).await;
        assert_eq!(info["host_version"], "test");
    }

    let messenger = connect_presenting(&host, ClientKind::Messenger, None)
        .await
        .unwrap();
    assert_eq!(
        json(&messenger, "host_info", json!({})).await["host_version"],
        "test"
    );
    for secret in ["reveal_identity_mnemonic", "api_interface_private_options"] {
        let refused = messenger.call(secret, json!({})).await.unwrap_err();
        assert_eq!(refused.code, codes::FORBIDDEN, "{secret}");
    }

    // A link asks for the token before each connect.
    let provided = token.clone();
    let (link, _link_events) = ratspeak_ipc_client::HostLink::start_with_token(
        host.endpoint().clone(),
        ClientKind::NetworkApp,
        "test",
        std::sync::Arc::new(move || Some(provided.clone())),
    );
    let mut state = link.subscribe_state();
    timeout(WAIT, async {
        while !state.borrow_and_update().is_attached() {
            state.changed().await.unwrap();
        }
    })
    .await
    .expect("a link with the token never attached");
    drop(link);
    host.stop().await;

    // Each run makes its own token; the last run's opens nothing.
    let host = start_with_token(root.path()).await;
    let fresh = host.app_token().unwrap().clone();
    assert_ne!(fresh, token);
    refused_as_forbidden(
        connect_presenting(&host, ClientKind::NetworkApp, Some(token.expose())).await,
        "the last run's token",
    );
    connect_presenting(&host, ClientKind::NetworkApp, Some(fresh.expose()))
        .await
        .unwrap();
    host.stop().await;
}

// Hosts that rely on the same-user check make no token and read none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_same_user_host_needs_no_token() {
    let (host, _root) = start().await;
    assert!(host.app_token().is_none());
    for token in [None, Some("anything")] {
        connect_presenting(&host, ClientKind::NetworkApp, token)
            .await
            .unwrap();
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn your_devices_are_the_network_apps_alone() {
    let (host, _root) = start().await;
    let (messenger, mut messenger_events) = client(&host, ClientKind::Messenger).await;
    let (network, mut network_events) = client(&host, ClientKind::NetworkApp).await;
    let (cli, mut cli_events) = client(&host, ClientKind::Cli).await;
    for subscriber in [&messenger, &network, &cli] {
        subscribed(subscriber).await;
    }
    let bridge_commands: Vec<&str> = {
        struct Names(Vec<&'static str>);
        impl ratspeak_api::CommandVisitor for Names {
            fn command<C: ratspeak_api::Command>(&mut self) {
                if C::NAME.contains("bridge") {
                    self.0.push(C::NAME);
                }
            }
            fn binary<C: ratspeak_api::BinaryCommand>(&mut self) {}
        }
        let mut names = Names(Vec::new());
        ratspeak_api::visit_commands(&mut names);
        names.0
    };
    assert_eq!(bridge_commands.len(), 12);
    assert!(bridge_commands.contains(&"set_bridge_phone_access"));
    assert!(!ratspeak_api::MESSENGER_COMMANDS.contains(&"set_bridge_phone_access"));
    assert!(
        ratspeak_runtime::browser_access::policy::is_administration("set_bridge_phone_access"),
        "an admin command for browser clients"
    );
    for name in &bridge_commands {
        let reply = messenger.call(name, json!({})).await;
        assert!(
            matches!(reply, Err(ref error) if error.code == codes::FORBIDDEN),
            "{name} answered Ratspeak"
        );
    }
    for secret in ["open_bridge_pairing", "bridge_page_login"] {
        assert!(ratspeak_api::SECRET_REPLIES.contains(&secret));
    }

    // A computer shares its page from the network app or the CLI, and the
    // QR (a secret) goes to them; neither event reaches Ratspeak.
    let status = json(&network, "api_bridge", json!({})).await;
    assert_eq!(status["serve_available"], true);
    assert_eq!(status["client_available"], false);
    let opened = json(&cli, "open_bridge_pairing", json!({ "minutes": 10 })).await;
    assert!(opened["text"].as_str().unwrap().starts_with("rsbridge1:"));
    assert!(opened["expires_in_seconds"].as_u64().unwrap() > 540);
    for events in [&mut network_events, &mut cli_events] {
        let changed = next_event(events, "bridge_changed").await;
        assert_eq!(changed["sharing"], true);
    }
    let too_long = network
        .call("open_bridge_pairing", json!({ "minutes": 43_201 }))
        .await;
    assert!(matches!(too_long, Err(ref error) if error.code == codes::BAD_REQUEST));
    let refused = network
        .call("pair_bridge_device", json!({ "qr": opened["text"] }))
        .await;
    assert!(
        matches!(refused, Err(ref error) if error.code == codes::FORBIDDEN),
        "a computer opens no device's page"
    );
    // "Can change settings" is set per paired phone, from the network app.
    let unknown = network
        .call(
            "set_bridge_phone_access",
            json!({ "phoneId": "ab".repeat(16), "canChange": true }),
        )
        .await;
    assert!(matches!(unknown, Err(ref error) if error.code == codes::NOT_FOUND));
    json(&network, "set_bridge_share", json!({ "enabled": false })).await;
    let changed = next_event(&mut network_events, "bridge_changed").await;
    assert_eq!(changed["sharing"], false);
    assert_eq!(changed["pairing"], Value::Null);
    let stored: Value = serde_json::from_str(
        &ratspeak_host::db::get_setting(&host.state.db, ratspeak_host::bridge::SETTINGS_KEY)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stored["share"], false);
    assert_eq!(
        stored["window"],
        Value::Null,
        "turning sharing off closes the window"
    );

    let leaked = timeout(Duration::from_millis(500), async {
        loop {
            match messenger_events.recv().await {
                Some(Incoming::Event(event)) if event.name.starts_with("bridge_") => {
                    return event.name;
                }
                Some(_) => {}
                None => std::future::pending::<()>().await,
            }
        }
    })
    .await;
    assert!(leaked.is_err(), "Ratspeak heard {leaked:?}");

    // A factory reset forgets the bridge with the rest; nothing else does.
    json(&network, "open_bridge_pairing", json!({})).await;
    let config = &host.state.config;
    let left = [
        config.data_root.join("browser-access").join("tls"),
        config.data_dir.join("rsnode-updates").join("aa".repeat(16)),
    ];
    for dir in &left {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("key.pem"), b"private").unwrap();
    }
    json(&network, "api_factory_reset", json!({})).await;
    for dir in &left {
        assert!(!dir.exists(), "{} survived a factory reset", dir.display());
    }
    let status = json(&network, "api_bridge", json!({})).await;
    assert_eq!(
        (&status["sharing"], &status["pairing"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(
        ratspeak_host::db::get_setting(&host.state.db, ratspeak_host::bridge::SETTINGS_KEY),
        None
    );
    host.stop().await;
}

/// A large attachment an app was preparing when it died does not hold up the
/// same app's next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_apps_attachment_stage_gives_way_at_once() {
    let (host, _root) = start().await;
    let begin = json!({ "args": {
        "file_name": "photo.bin", "mime": "application/octet-stream", "declared_size": 2_000_000,
    } });
    let (core, _core_events) = client(&host, ClientKind::NetworkApp).await;
    // One key is stretched at a time in a process, and other tests do that too.
    let alice = json!({ "args": { "nickname": "Alice" } });
    while let Err(error) = core.call("api_create_identity", alice.clone()).await {
        assert_eq!(error.code, "service_unavailable", "{error:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let first = client(&host, ClientKind::Messenger).await;
    json(&first.0, "begin_attachment_stage", begin.clone()).await;
    let (second, _events) = client(&host, ClientKind::Messenger).await;
    let busy = second
        .call("begin_attachment_stage", begin.clone())
        .await
        .unwrap_err();
    assert_eq!(busy.code, "conflict", "a connected app keeps its place");
    drop(first);
    let mut last = None;
    for _ in 0..40 {
        match second.call("begin_attachment_stage", begin.clone()).await {
            Ok(_) => return host.stop().await,
            Err(error) => last = Some(error),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the dead app's stage kept its place: {last:?}");
}
