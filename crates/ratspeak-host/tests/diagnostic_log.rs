//! Ratspeak Core's diagnostic log, from the network app: off until the
//! user turns it on, readable back, on again after the host restarts, and
//! never on without the choice saved.

use ratspeak_host::host::Host;
use ratspeak_ipc_client::{CallReply, ClientKind, HostClient};
use serde_json::{Value, json};

async fn json(client: &HostClient, name: &str, payload: Value) -> Value {
    match client.call(name, payload).await.unwrap() {
        CallReply::Json(value) => value,
        CallReply::Binary(_) => panic!("{name} replied with bytes"),
    }
}

async fn network_app(host: &Host) -> HostClient {
    HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap()
        .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_diagnostic_log_is_the_users_choice_and_resumes_with_the_host() {
    let logs = tempfile::tempdir().unwrap();
    let mut guard = ratspeak_diagnostics::init_in(logs.path(), "host");
    let root = tempfile::tempdir().unwrap();

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let app = network_app(&host).await;
    assert_eq!(
        json(&app, "api_diagnostic_log", json!({})).await,
        json!({ "enabled": false, "available": true })
    );
    assert_eq!(
        json(&app, "set_diagnostic_log", json!({ "enabled": true })).await["enabled"],
        true
    );
    tracing::info!(target: "ratspeak_host", "a line for the viewer");
    let tail = json(&app, "api_diagnostic_log_tail", json!({})).await;
    assert!(
        tail["text"]
            .as_str()
            .unwrap()
            .contains("a line for the viewer")
    );
    drop(app);
    host.stop().await;
    ratspeak_diagnostics::set_file_log(false).unwrap();

    // A new host run picks the choice up again.
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let app = network_app(&host).await;
    assert_eq!(
        json(&app, "api_diagnostic_log", json!({})).await["enabled"],
        true
    );
    json(&app, "set_diagnostic_log", json!({ "enabled": false })).await;
    assert!(!ratspeak_diagnostics::file_log_enabled());
    drop(app);
    host.stop().await;

    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let app = network_app(&host).await;
    assert_eq!(
        json(&app, "api_diagnostic_log", json!({})).await["enabled"],
        false
    );

    // A choice the host cannot save does not take effect.
    ratspeak_host::db::cipher::open(root.path().join(".ratspeak").join("ratspeak.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_diagnostic_log BEFORE INSERT ON settings \
             WHEN NEW.key = 'diagnostic_log' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    let refused = app
        .call("set_diagnostic_log", json!({ "enabled": true }))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "database_unavailable");
    assert!(!ratspeak_diagnostics::file_log_enabled());
    assert_eq!(
        json(&app, "api_diagnostic_log", json!({})).await["enabled"],
        false
    );
    drop(app);
    host.stop().await;
    guard.shutdown();
}
