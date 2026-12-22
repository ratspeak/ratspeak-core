//! Your devices against upstream Reticulum, both ways, on throwaway profiles
//! over loopback TCP. An upstream phone pairs with a `ratspeakd` computer
//! through `/pair` and the owner's approval and loads its page; this
//! process's tunnel-profile host pairs with an upstream computer and loads,
//! through Safari's packets, a page larger than the Link's MDU, which
//! upstream sends as a Resource.
//!
//! The peers are `tests/fixtures/bridge_upstream/*.py` on
//! `../upstream/Reticulum` only (`RATSPEAK_UPSTREAM_RETICULUM_DIR`
//! overrides, `PYTHON` picks the interpreter). Without it they fail;
//! `SKIP_PYTHON_INTEROP=1` skips them.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use ratspeak_bridge::addr::device_address;
use ratspeak_bridge::page::{LoginCode, login_url};
use ratspeak_bridge::pairing::{PairingCode, comparison_code, format_comparison_code};
use ratspeak_host::host::Host;
use ratspeak_host::profile::Profile;
use ratspeak_host::{HostLimits, HostOptions};
use ratspeak_ipc::Endpoint;
use ratspeak_ipc_client::{CallReply, ClientKind, HostClient, Incoming};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

#[path = "support/hosts.rs"]
#[allow(dead_code)]
mod hosts;
use hosts::{call, connect, daemon_logging, free_port, host_log, set_up};

#[path = "support/safari.rs"]
#[allow(dead_code)]
mod safari;

const START: Duration = Duration::from_secs(45);
const STEP: Duration = Duration::from_secs(60);
const PAGE: Duration = Duration::from_secs(40);
/// The computer's log for a failure: the host and runtime (the bridge among them) in detail.
const HOST_LOG: &str = "warn,ratspeak_runtime=debug,ratspeak_host=debug";

fn upstream_reticulum() -> PathBuf {
    std::env::var_os("RATSPEAK_UPSTREAM_RETICULUM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../upstream/Reticulum")
        })
}

/// The interpreter, once `import RNS` loads upstream's (an installed RNS
/// does not count); `None` only under `SKIP_PYTHON_INTEROP=1`.
fn python() -> Option<String> {
    if std::env::var("SKIP_PYTHON_INTEROP").as_deref() == Ok("1") {
        eprintln!("SKIP_PYTHON_INTEROP=1: the upstream bridge checks did not run");
        return None;
    }
    let python = std::env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    let upstream = upstream_reticulum();
    let fix = "Check out upstream Reticulum there (or set RATSPEAK_UPSTREAM_RETICULUM_DIR), \
               or set SKIP_PYTHON_INTEROP=1 to skip";
    let root = upstream
        .canonicalize()
        .unwrap_or_else(|error| panic!("{}: {error}. {fix}", upstream.display()));
    let output = Command::new(&python)
        .args([
            "-c",
            "import os, RNS; print(os.path.realpath(RNS.__file__))",
        ])
        .env("PYTHONPATH", &root)
        .output()
        .unwrap_or_else(|error| {
            panic!("{python} did not run ({error}); set PYTHON, or SKIP_PYTHON_INTEROP=1 to skip")
        });
    let loaded = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && Path::new(loaded.trim()).starts_with(&root),
        "`import RNS` with {python} and PYTHONPATH={} loaded {:?}: {}\n{fix}",
        root.display(),
        loaded.trim(),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(python)
}

/// An upstream peer speaking one JSON line per step.
struct Upstream {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::UnboundedReceiver<String>,
    /// The `ratspeakd` profile it talks to, whose log a failure shows too.
    host: Option<PathBuf>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Upstream {
    fn start(python: &str, script: &str, args: &[String]) -> Self {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/bridge_upstream")
            .join(script);
        let mut child = Command::new(python)
            .arg(script)
            .args(args)
            .env("PYTHONPATH", upstream_reticulum())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the upstream peer");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            host: None,
        }
    }

    /// The next line for `step`; any other step is skipped, an error fails.
    async fn expect(&mut self, step: &str, within: Duration) -> Value {
        let (lines, host) = (&mut self.lines, self.host.as_deref());
        timeout(within, async {
            loop {
                let line = lines.recv().await.unwrap_or_else(|| {
                    panic!(
                        "the upstream peer exited before {step}{}",
                        computer_log(host)
                    )
                });
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match value["step"].as_str() {
                    Some("error") => {
                        let log: Vec<&str> = value["log"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        panic!(
                            "upstream peer failed before {step}: {}\nits log:\n{}{}",
                            value["detail"],
                            log.join("\n"),
                            computer_log(host)
                        )
                    }
                    Some(name) if name == step => return value,
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "no {step} from the upstream peer within {within:?}{}",
                computer_log(host)
            )
        })
    }

    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }
}

fn computer_log(host: Option<&Path>) -> String {
    host.map_or_else(String::new, |root| {
        format!("\nthe computer's log:\n{}", host_log(root, 300))
    })
}

/// A profile with no interfaces yet whose announces take a cheap stamp.
fn quiet_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(".ratspeak/reticulum");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config"),
        "[reticulum]\nenable_transport = False\nshare_instance = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 8\npr_value = 8\npr_cost = 8\n\n[interfaces]\n",
    )
    .unwrap();
    root
}

async fn next_event(events: &mut mpsc::Receiver<Incoming>, name: &str, within: Duration) -> Value {
    timeout(within, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) if event.name == name => return event.payload,
                Some(_) => {}
                None => panic!("the event stream ended"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {name} within {within:?}"))
}

async fn bridge_until(client: &HostClient, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + STEP;
    loop {
        let status = call(client, "api_bridge", json!({})).await;
        if done(&status) {
            return status;
        }
        assert!(Instant::now() < deadline, "never {what}: {status}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn bytes<const N: usize>(value: &Value) -> [u8; N] {
    hex::decode(value.as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upstream_phone_pairs_with_a_computer_and_loads_its_page() {
    let Some(python) = python() else { return };
    let computer_root = quiet_root();
    let _computer = daemon_logging(computer_root.path(), HOST_LOG);
    let (app, mut events) = connect(computer_root.path(), ClientKind::NetworkApp).await;
    hosts::subscribed(&app).await;
    app.set_visibility(true).await.unwrap();
    set_up(&app, "Computer").await;
    let port = free_port();
    call(
        &app,
        "add_tcp_server",
        json!({ "args": { "name": "Upstream", "listen_ip": "127.0.0.1", "listen_port": port } }),
    )
    .await;
    let opened = call(&app, "open_bridge_pairing", json!({})).await;
    let code = PairingCode::parse(opened["text"].as_str().unwrap()).unwrap();
    let address = device_address(&code.dest_hash);
    bridge_until(&app, "serving", |status| status["serving"] == true).await;

    let work = tempfile::tempdir().unwrap();
    let mut phone = Upstream::start(
        &python,
        "phone.py",
        &[
            work.path().join("rns").display().to_string(),
            port.to_string(),
            hex::encode(code.dest_hash),
            hex::encode(code.secret),
            format!("[{address}]"),
        ],
    );
    phone.host = Some(computer_root.path().to_path_buf());
    let path = phone.expect("path", START).await;
    let device_key: [u8; 64] = bytes(&path["device_key"]);

    // A Link that never identified, then one whose identity is not paired.
    for step in ["anonymous_login", "unpaired_login", "unpaired_page"] {
        let refused = phone.expect(step, STEP).await;
        assert_eq!(refused["reply"], json!({ "e": "unpaired" }), "{step}");
    }

    // Polled pairing: pending until the owner approves the same six digits.
    let pair = phone.expect("pair", STEP).await;
    assert_eq!(pair["reply"]["r"], "pending");
    let phone_key: [u8; 64] = bytes(&pair["phone_key"]);
    let request = next_event(&mut events, "bridge_pair_request", STEP).await;
    assert_eq!(request["name"], "Upstream phone");
    assert_eq!(request["request_id"], pair["phone"]);
    assert_eq!(
        request["comparison_code"],
        format_comparison_code(comparison_code(&device_key, &phone_key, &code.secret))
    );
    call(
        &app,
        "answer_bridge_pairing",
        json!({ "requestId": request["request_id"], "approve": true }),
    )
    .await;
    let paired = phone.expect("paired", STEP).await;
    assert_eq!(paired["reply"]["r"], "approved");
    let status = call(&app, "api_bridge", json!({})).await;
    assert_eq!(paired["reply"]["n"], status["device_name"]);
    assert_eq!(status["phones"][0]["phone_id"], pair["phone"]);
    assert_eq!(status["phones"][0]["name"], "Upstream phone");

    let page = phone.expect("page_without_session", STEP).await;
    assert_eq!(page["status"], 401, "{page}");

    // A one-time code from /login, exchanged on /page for a cookie.
    let login = phone.expect("login", STEP).await;
    assert_eq!(login["reply"]["t"], 60);
    let url = login_url(&address, &LoginCode(bytes(&login["reply"]["c"])));
    let target = url.strip_prefix(&format!("http://[{address}]")).unwrap();
    phone.send(&format!("target {target}"));
    let redirect = phone.expect("redirect", STEP).await;
    assert_eq!(redirect["status"], 303, "{redirect}");
    assert_eq!(redirect["headers"]["location"], "/");
    assert!(
        redirect["headers"]["set-cookie"]
            .as_str()
            .unwrap()
            .contains("HttpOnly")
    );
    let page = phone.expect("page", STEP).await;
    assert_eq!(page["status"], 200, "{page}");
    assert!(page["body"].as_str().unwrap().contains("Online"));
    assert!(
        page["headers"]["cache-control"]
            .as_str()
            .unwrap()
            .contains("no-store")
    );
    assert!(
        page["mtu"].as_u64().unwrap() > 500,
        "TCP Links confirm a larger MTU: {page}"
    );
    phone.expect("done", STEP).await;
    let status = call(&app, "api_bridge", json!({})).await;
    assert_eq!(status["phones"][0]["sessions"], 1);
}

async fn phone_host(root: &Path) -> Host {
    Host::start_with_options(
        root.to_path_buf(),
        "test",
        HostLimits::desktop(),
        HostOptions {
            profile: Profile::PacketTunnel,
            ..HostOptions::at(Endpoint::for_data_root(root))
        },
    )
    .await
    .unwrap()
}

fn get(address: &std::net::Ipv6Addr, target: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: [{address}]\r\nUser-Agent: Safari\r\n\r\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn this_phone_pairs_with_an_upstream_computer_and_loads_a_page_sent_as_a_resource() {
    let Some(python) = python() else { return };
    let phone_root = quiet_root();
    let phone = phone_host(phone_root.path()).await;
    let (app, _events) = connect(phone_root.path(), ClientKind::NetworkApp).await;
    app.set_visibility(true).await.unwrap();
    set_up(&app, "Phone").await;

    let work = tempfile::tempdir().unwrap();
    let port = free_port();
    let secret = *b"upstream10";
    let mut computer = Upstream::start(
        &python,
        "computer.py",
        &[
            work.path().join("rns").display().to_string(),
            port.to_string(),
            hex::encode(secret),
        ],
    );
    let ready = computer.expect("ready", START).await;
    let dest: [u8; 16] = bytes(&ready["dest"]);
    let device_key: [u8; 64] = bytes(&ready["key"]);
    let address = device_address(&dest);
    call(
        &app,
        "add_tcp_connection",
        json!({ "args": { "name": "Upstream", "host": "127.0.0.1", "port": port } }),
    )
    .await;

    let qr = PairingCode {
        dest_hash: dest,
        secret,
    }
    .to_text();
    let deadline = Instant::now() + STEP;
    let started = loop {
        let attempt = timeout(
            STEP,
            app.call(
                "pair_bridge_device",
                json!({ "qr": qr, "phoneName": "Test iPhone" }),
            ),
        )
        .await
        .expect("pairing answered");
        match attempt {
            Ok(CallReply::Json(value)) => break value,
            Ok(other) => panic!("{other:?}"),
            Err(error) => {
                assert!(
                    !error.message.contains("only over radio"),
                    "the upstream Link was refused as radio-only: {}",
                    error.message
                );
                // The TCP connection may still be coming up.
                assert!(
                    Instant::now() < deadline,
                    "never reached: {}",
                    error.message
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };

    // The phone identified with its own bridge identity, and both sides
    // derive the same six digits from the keys upstream saw.
    let bridge = ratspeak_host::vault::read_identity(
        &phone_root
            .path()
            .join(".ratspeak/reticulum/storage/identities/bridge"),
    )
    .unwrap();
    let first = computer.expect("pair", STEP).await;
    assert_eq!(first["state"], "pending");
    assert_eq!(first["name"], "Test iPhone");
    assert_eq!(first["phone"], hex::encode(bridge.hash));
    assert_eq!(first["phone_key"], hex::encode(bridge.get_public_key()));
    assert_eq!(
        started["comparison_code"],
        format_comparison_code(comparison_code(
            &device_key,
            &bridge.get_public_key(),
            &secret
        ))
    );
    let second = computer.expect("pair", STEP).await;
    assert_eq!(
        (second["n"].as_u64(), &second["state"]),
        (Some(2), &json!("pending"))
    );
    let status = call(&app, "api_bridge", json!({})).await;
    assert_eq!(status["device_pairing"]["state"], "pending");
    computer.send("approve");
    let status = bridge_until(&app, "paired", |status| {
        status["device_pairing"]["state"] == "approved"
    })
    .await;
    assert_eq!(status["devices"][0]["device_id"], hex::encode(dest));
    assert_eq!(status["devices"][0]["name"], "Upstream computer");

    let login = call(
        &app,
        "bridge_page_login",
        json!({ "deviceId": hex::encode(dest) }),
    )
    .await;
    let issued = computer.expect("login", STEP).await;
    assert_eq!(
        login["url"],
        login_url(&address, &LoginCode(bytes(&issued["code"])))
    );

    // Safari's request reaches upstream's /page whole, and the response,
    // larger than the Link's MDU, comes back byte for byte.
    let tunnel = phone.state.bridge.tunnel();
    let page = safari::fetch(tunnel, address, &get(&address, "/"), PAGE).await;
    let served = computer.expect("page", STEP).await;
    assert_eq!(page.status, 200, "{}", page.head);
    let head = served["head"].as_str().unwrap();
    assert!(head.starts_with("GET / HTTP/1.1\r\n"), "{head}");
    assert!(head.contains(&format!("Host: [{address}]\r\n")), "{head}");
    let (size, mdu) = (
        served["size"].as_u64().unwrap(),
        served["mdu"].as_u64().unwrap(),
    );
    assert!(
        size > mdu,
        "the response must need a Resource: {size} <= {mdu}"
    );
    assert!(served["mtu"].as_u64().unwrap() > 500, "{served}");
    let whole = format!("{}\r\n\r\n{}", page.head, page.body);
    assert_eq!(whole.len() as u64, size);
    assert_eq!(
        hex::encode(rns_crypto::sha::sha256(whole.as_bytes())),
        served["sha256"]
    );

    // Upstream's refusal reaches Safari as this phone's own page.
    computer.send("unpair");
    let page = safari::fetch(tunnel, address, &get(&address, "/"), PAGE).await;
    computer.expect("page_refused", STEP).await;
    assert_eq!(page.status, 403, "{}", page.head);
    assert!(page.body.contains("isn’t paired"));

    drop(app);
    timeout(Duration::from_secs(30), phone.stop())
        .await
        .unwrap();
}
