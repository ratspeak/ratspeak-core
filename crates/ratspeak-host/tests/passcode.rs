//! The app's one passcode over a real `ratspeakd`: what a locked app answers,
//! what a restart of the host and of the device ask for, and how a PIN of an
//! identity's own becomes it.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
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
    call(&client, "set_app_lock_minutes", json!({ "minutes": 0 })).await;
    drop(client);
    drop(host);

    let (host, client) = started(root.path()).await;
    reaches(&client, "ready").await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["locked"], false, "{lock}");
    drop(client);
    drop(host);

    // Locked by hand, which only the passcode ends.
    let (host, client) = started(root.path()).await;
    call(&client, "lock_app", json!({})).await;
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
    // Typed once: the host it starts does not ask again, and the next one goes
    // by how that was left.
    let (host, client) = started(root.path()).await;
    reaches(&client, "ready").await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["locked"], false, "{lock}");
    call(&client, "lock_app", json!({})).await;
    drop(client);
    drop(host);
    let (_host, client) = started(root.path()).await;
    reaches(&client, "hw_locked").await;
    unlock(&client, PASSCODE).await;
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

/// An app's key, as its device's secure hardware holds one.
struct AppKey(ring::signature::EcdsaKeyPair);

impl AppKey {
    fn new() -> Self {
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        Self(
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                .unwrap(),
        )
    }

    fn public(&self) -> String {
        use ring::signature::KeyPair;
        BASE64.encode(self.0.public_key().as_ref())
    }

    /// What `unlock_app` takes for the host's next challenge.
    async fn proof(&self, client: &HostClient) -> Value {
        let asked = call(client, "app_lock_challenge", json!({})).await;
        let challenge = BASE64.decode(asked["challenge"].as_str().unwrap()).unwrap();
        let message = [ratspeak_common::APP_LOCK_PROOF, &challenge].concat();
        let signature = self
            .0
            .sign(&ring::rand::SystemRandom::new(), &message)
            .unwrap();
        json!({ "key": self.public(), "signature": BASE64.encode(signature.as_ref()) })
    }
}

/// Leave the app until it locks by itself.
async fn left_alone(client: &HostClient) {
    call(
        client,
        "api_set_foreground",
        json!({ "args": { "foreground": false } }),
    )
    .await;
    reaches(client, "hw_locked").await;
}

/// On an iPhone without Ratspeak Core the host stops as its window goes, and
/// starts again with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_stops_with_its_window_counts_the_time_away() {
    let root = quiet_root();
    let (host, client) = started(root.path()).await;
    set_up(&client, "Sam").await;
    let seen = |seen: bool| json!({ "args": { "foreground": seen } });
    call(&client, "api_set_foreground", seen(true)).await;
    call(&client, "set_app_passcode", json!({ "passcode": PASSCODE })).await;
    call(&client, "set_app_lock_minutes", json!({ "minutes": 0 })).await;
    call(&client, "api_set_foreground", seen(false)).await;
    drop(client);
    drop(host);
    tokio::time::sleep(std::time::Duration::from_secs(12)).await;

    // Twice: the first start keeps what it found.
    for _ in 0..2 {
        let (host, client) = started(root.path()).await;
        call(&client, "api_set_foreground", seen(true)).await;
        reaches(&client, "hw_locked").await;
        call(&client, "api_set_foreground", seen(false)).await;
        drop(client);
        drop(host);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apps_key_opens_what_locked_by_itself() {
    let root = quiet_root();
    let (host, client) = started(root.path()).await;
    set_up(&client, "Sam").await;
    let early = refused(
        &client,
        "set_app_lock_biometrics",
        json!({ "enabled": true }),
    )
    .await;
    assert_eq!(early.message, "Set a passcode first");
    call(&client, "set_app_passcode", json!({ "passcode": PASSCODE })).await;
    call(&client, "set_app_lock_minutes", json!({ "minutes": 0 })).await;
    let (app, stranger) = (AppKey::new(), AppKey::new());
    let add = json!({ "key": app.public() });
    let off = refused(&client, "add_app_lock_key", add.clone()).await;
    assert_eq!(off.message, "Biometrics are off");
    call(
        &client,
        "set_app_lock_biometrics",
        json!({ "enabled": true }),
    )
    .await;
    let lock = call(&client, "add_app_lock_key", add.clone()).await;
    assert_eq!(lock["biometrics"], true, "{lock}");

    left_alone(&client).await;
    let lock = call(&client, "api_app_lock", json!({})).await;
    assert_eq!(lock["biometrics_ready"], true, "{lock}");
    // No key is added to a locked app, and only a known one opens it, once.
    let more = json!({ "key": stranger.public() });
    assert_eq!(
        refused(&client, "add_app_lock_key", more).await.code,
        "locked"
    );
    let proof = stranger.proof(&client).await;
    assert_eq!(
        refused(&client, "unlock_app", proof).await.code,
        "unauthorized"
    );
    let proof = app.proof(&client).await;
    let lock = call(&client, "unlock_app", proof.clone()).await;
    assert_eq!(lock["locked"], false, "{lock}");
    reaches(&client, "ready").await;
    left_alone(&client).await;
    assert_eq!(
        refused(&client, "unlock_app", proof).await.code,
        "unauthorized",
        "a proof is for one challenge"
    );

    // It opens a host that restarted while locked; Lock now takes the passcode.
    drop(client);
    drop(host);
    let (host, client) = started(root.path()).await;
    reaches(&client, "hw_locked").await;
    call(&client, "unlock_app", app.proof(&client).await).await;
    let lock = call(&client, "lock_app", json!({})).await;
    assert_eq!(lock["biometrics_ready"], false, "{lock}");
    let proof = app.proof(&client).await;
    assert_eq!(
        refused(&client, "unlock_app", proof).await.code,
        "unauthorized"
    );
    assert_eq!(unlock(&client, PASSCODE).await["ok"], true);

    // Turned off, it opens nothing any more.
    call(
        &client,
        "set_app_lock_biometrics",
        json!({ "enabled": false }),
    )
    .await;
    left_alone(&client).await;
    let proof = app.proof(&client).await;
    assert_eq!(
        refused(&client, "unlock_app", proof).await.code,
        "unauthorized"
    );
    drop(client);
    drop(host);
}
