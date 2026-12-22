//! The app's one passcode over a real `ratspeakd`: what a locked app answers,
//! what a restart of the host and of the device ask for, and how a PIN of an
//! identity's own becomes it.

use std::path::Path;

use ratspeak_ipc_client::{CallReply, ClientKind, ErrorBody, HostClient};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};

#[path = "support/hosts.rs"]
mod hosts;
use hosts::{CALL, SETUP, call, connect, daemon, set_up};

const PASSCODE: &str = "right-pass-1";
const WRONG: &str = "wrong-pass-1";

fn quiet_root() -> tempfile::TempDir {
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

async fn refused(client: &HostClient, name: &str, payload: Value) -> ErrorBody {
    match timeout(CALL, client.call(name, payload)).await {
        Ok(Err(error)) => error,
        Ok(Ok(CallReply::Json(value))) => panic!("{name} answered {value}"),
        Ok(Ok(CallReply::Binary(_))) => panic!("{name} answered in bytes"),
        Err(_) => panic!("{name} did not answer within {CALL:?}"),
    }
}

async fn unlock(client: &HostClient, secret: &str) -> Value {
    call(client, "unlock_identity", json!({ "secret": secret })).await
}

async fn stage(client: &HostClient) -> String {
    call(client, "api_startup_progress", json!({})).await["stage"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Wait until the host is at `wanted`.
async fn reaches(client: &HostClient, wanted: &str) {
    let deadline = Instant::now() + SETUP;
    while stage(client).await != wanted {
        assert!(Instant::now() < deadline, "never {wanted}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn started(root: &Path) -> (hosts::Daemon, HostClient) {
    let host = daemon(root);
    let (client, _events) = connect(root, ClientKind::NetworkApp).await;
    (host, client)
}

/// What a launcher hears of `request`, given to a `ratspeakd` of its own.
fn recover(root: &Path, request: &Value) -> Value {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_ratspeakd"))
        .args(["--recover", "--data-dir"])
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(request.to_string().as_bytes()).unwrap();
    drop(stdin);
    serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_app_keeps_everything_until_its_passcode() {
    let root = quiet_root();
    let (host, client) = started(root.path()).await;
    set_up(&client, "Sam").await;
    let easy = refused(&client, "set_app_passcode", json!({ "passcode": "111111" })).await;
    assert_eq!(easy.code, "passcode_too_common");
    let lock = call(&client, "set_app_passcode", json!({ "passcode": PASSCODE })).await;
    assert_eq!(lock["passcode"], true, "{lock}");
    assert_eq!(lock["locked"], false);
    assert_eq!(lock["minutes"], 5);

    // Changing it takes the one there is.
    let changed = refused(
        &client,
        "set_app_passcode",
        json!({ "passcode": "new-pass-1", "current": WRONG }),
    )
    .await;
    assert_eq!(changed.code, "unauthorized", "{}", changed.message);

    let lock = call(&client, "lock_app", json!({})).await;
    assert_eq!(lock["locked"], true, "{lock}");
    for (name, args) in [
        ("api_contacts", json!({})),
        ("api_list_identities", json!({})),
        ("set_app_lock_minutes", json!({ "minutes": 60 })),
        ("remove_app_passcode", json!({ "current": PASSCODE })),
    ] {
        assert_eq!(refused(&client, name, args).await.code, "locked", "{name}");
    }
    assert_eq!(stage(&client).await, "hw_locked");

    // A host that restarts alone stays locked, and holds the wrong tries.
    let again = unlock(&client, WRONG).await;
    assert_eq!(again["misses"], 1, "the same slip counts once: {again}");
    let missed = unlock(&client, "wrong-pass-2").await;
    assert_eq!(missed["ok"], false, "{missed}");
    assert_eq!(missed["misses"], 2, "{missed}");
    drop(client);
    drop(host);
    let (host, client) = started(root.path()).await;
    reaches(&client, "hw_locked").await;
    let missed = unlock(&client, WRONG).await;
    assert_eq!(missed["wait_secs"], 600, "{missed}");
    assert_eq!(missed["error"], "Wrong passcode. Try again in 10 minutes.");
    let early = unlock(&client, PASSCODE).await;
    assert_eq!(
        early["ok"], false,
        "the wait holds for the right one: {early}"
    );
    drop(client);
    drop(host);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_restarted_device_asks_again() {
    let root = quiet_root();
    let (host, client) = started(root.path()).await;
    set_up(&client, "Sam").await;
    call(&client, "set_app_passcode", json!({ "passcode": PASSCODE })).await;
    drop(client);
    drop(host);

    let (host, client) = started(root.path()).await;
    reaches(&client, "ready").await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["locked"], false, "{lock}");
    drop(client);
    drop(host);

    // A restarted device has nothing that opens it.
    std::fs::remove_file(root.path().join(".ratspeak/passcode.opened")).unwrap();
    let mut waiting = daemon(root.path());
    let code = tokio::task::spawn_blocking(move || waiting.0.wait().unwrap().code())
        .await
        .unwrap();
    assert_eq!(code, Some(11));
    let wrong = recover(root.path(), &json!({ "passcode": WRONG }));
    assert_eq!(wrong["reason"], "wrong_passcode", "{wrong}");
    assert_eq!(wrong["message"], "Wrong passcode.");
    assert_eq!(
        recover(root.path(), &json!({ "passcode": PASSCODE })),
        json!({ "ok": true })
    );
    let (_host, client) = started(root.path()).await;
    reaches(&client, "ready").await;
    call(
        &client,
        "remove_app_passcode",
        json!({ "current": PASSCODE }),
    )
    .await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["passcode"], false, "{lock}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_identitys_own_pin_becomes_the_passcode() {
    let root = quiet_root();
    let (host, client) = started(root.path()).await;
    set_up(&client, "Sam").await;
    let hash = call(&client, "api_identity", json!({})).await["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(client);
    drop(host);
    // As Ratspeak 2.0.2 left it: a PIN over the one identity.
    let id_dir = root.path().join(".ratspeak/identities").join(&hash);
    {
        use ratspeak_host::vault;
        let job = vault::try_acquire_job().unwrap();
        let sealed = job.prepare_protection(&id_dir, PASSCODE, None).unwrap();
        job.commit_protection(sealed).unwrap();
    }
    assert!(id_dir.join("identity.enc").exists());

    let (host, client) = started(root.path()).await;
    reaches(&client, "hw_locked").await;
    let missed = unlock(&client, WRONG).await;
    assert_eq!(missed["error"], "Wrong PIN.", "{missed}");
    assert_eq!(unlock(&client, PASSCODE).await["ok"], true);
    reaches(&client, "ready").await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["passcode"], true, "{lock}");
    assert_eq!(lock["minutes"], Value::Null, "Auto-Lock was off");
    assert!(!id_dir.join("identity.enc").exists());

    // Its phrase and key take the passcode now.
    let reveal = |passcode: &str| json!({ "args": { "hash": hash, "passcode": passcode } });
    let wrong = refused(&client, "reveal_identity_mnemonic", reveal(WRONG)).await;
    assert_eq!(wrong.code, "unauthorized", "{}", wrong.message);
    call(&client, "reveal_identity_mnemonic", reveal(PASSCODE)).await;
    drop(client);
    drop(host);
}
