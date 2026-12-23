//! Secrets leave no copies behind: while a secret is known, every
//! heap block freed anywhere in the process is scanned for it, so a buffer
//! dropped without zeroizing names the code that dropped it. The secrets
//! travel the way apps send and receive them, over the host's socket.
//!
//! The scan runs without `ZeroizingAllocator`, so it holds this repository's
//! code to zeroizing on its own. Copies freed elsewhere are listed in
//! `ELSEWHERE`; the processes that handle secrets install that allocator,
//! which wipes them only in blocks up to its `WIPE_LIMIT`, so each must fit.

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::{Cell, UnsafeCell};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ratspeak_host::host::Host;
use ratspeak_ipc_client::{CallReply, ClientKind, HostClient, Incoming};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;
use zeroize::Zeroizing;

const MAX_MARKERS: usize = 32;
const MAX_MARKER_LEN: usize = 256;

struct Marker {
    bytes: [u8; MAX_MARKER_LEN],
    len: usize,
    label: &'static str,
}

struct Markers {
    slots: [UnsafeCell<Marker>; MAX_MARKERS],
    count: AtomicUsize,
}

// SAFETY: a slot is written once, before `count` publishes it, and only read after.
unsafe impl Sync for Markers {}

static MARKERS: Markers = Markers {
    slots: [const {
        UnsafeCell::new(Marker {
            bytes: [0; MAX_MARKER_LEN],
            len: 0,
            label: "",
        })
    }; MAX_MARKERS],
    count: AtomicUsize::new(0),
};
static SCANNING: AtomicBool = AtomicBool::new(false);
/// Each finding: the secret, the step, where, and the size of the block freed.
static FINDINGS: Mutex<Vec<(&'static str, &'static str, Backtrace, usize)>> =
    Mutex::new(Vec::new());

/// What the test is doing, so a finding names the step it happened in.
const STEPS: &[&str] = &[
    "setup",
    "reveal",
    "export",
    "set passcode",
    "backup",
    "reveal with passcode",
    "unlock",
    "restore phrase",
    "import key",
    "access file",
    "refused call",
];
static STEP: AtomicUsize = AtomicUsize::new(0);

fn step(name: &str) {
    let index = STEPS.iter().position(|step| *step == name).unwrap();
    STEP.store(index, Ordering::Release);
}

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

struct Scan;

#[global_allocator]
static ALLOCATOR: Scan = Scan;

// SAFETY: every call forwards to `System`; `dealloc` reads the block it is
// about to free, which the caller still owns.
unsafe impl GlobalAlloc for Scan {
    // Every block starts zeroed, so a freed block holds only what was written
    // into it, never the bytes of a block freed before a secret was watched.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    // `realloc` keeps the default (allocate, copy, free), so an outgrown
    // buffer is scanned as it is freed.
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if SCANNING.load(Ordering::Acquire) {
            let block = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
            scan(block);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn scan(block: &[u8]) {
    let Ok(outer) = INSIDE.try_with(|inside| inside.replace(true)) else {
        return;
    };
    if outer {
        return;
    }
    let count = MARKERS.count.load(Ordering::Acquire);
    for slot in &MARKERS.slots[..count] {
        // SAFETY: published slots are never written again.
        let marker = unsafe { &*slot.get() };
        if contains(block, &marker.bytes[..marker.len]) {
            let trace = Backtrace::force_capture();
            let step = STEPS[STEP.load(Ordering::Acquire)];
            FINDINGS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((marker.label, step, trace, block.len()));
        }
    }
    INSIDE.with(|inside| inside.set(false));
}

fn contains(block: &[u8], marker: &[u8]) -> bool {
    marker.len() >= 8
        && block.len() >= marker.len()
        && block
            .windows(marker.len())
            .any(|window| window[0] == marker[0] && window == marker)
}

/// From now on, a freed block holding `secret` is a finding.
fn watch(label: &'static str, secret: &[u8]) {
    assert!(secret.len() <= MAX_MARKER_LEN);
    let slot = MARKERS.count.load(Ordering::Acquire);
    assert!(slot < MAX_MARKERS);
    // SAFETY: only this test thread registers, and the slot is unpublished.
    let marker = unsafe { &mut *MARKERS.slots[slot].get() };
    marker.bytes[..secret.len()].copy_from_slice(secret);
    marker.len = secret.len();
    marker.label = label;
    MARKERS.count.store(slot + 1, Ordering::Release);
    SCANNING.store(true, Ordering::Release);
}

/// Findings in this repository's code, and the `ELSEWHERE` entries seen with
/// the size of each block they freed a secret in.
fn findings() -> (Vec<String>, Vec<(&'static str, usize)>) {
    let findings = std::mem::take(&mut *FINDINGS.lock().unwrap());
    let mut ours = Vec::new();
    let mut elsewhere = Vec::new();
    for (label, step, trace, size) in findings {
        let trace = trace.to_string();
        let origin = origin(&trace);
        let site = origin.and_then(|(function, file)| {
            ELSEWHERE.iter().find(|(krate, place, _)| {
                let from = if file.is_empty() {
                    function.starts_with(&format!("{krate}::"))
                } else {
                    ["/", "\\"]
                        .iter()
                        .any(|sep| file.contains(&format!("{sep}{krate}-")))
                };
                from && (bare(function) == *place || file.contains(place))
            })
        });
        match site {
            Some((_, name, _)) => elsewhere.push((*name, size)),
            None => ours.push(format!(
                "{label} was freed unzeroized during {step}, at:\n{trace}"
            )),
        }
    }
    (ours, elsewhere)
}

/// Where code outside this repository frees a secret unzeroized, by crate
/// and function or source file. Each entry is still needed, or it goes.
const ELSEWHERE: &[(&str, &str, &str)] = &[
    (
        "serde_json",
        "from_trait",
        "serde_json: its scratch buffer for strings with escapes",
    ),
    #[cfg(windows)]
    (
        "mio",
        "named_pipe.rs",
        "mio: a Windows pipe's read and write buffers, which hold each frame",
    ),
];

/// A function's own name, without its path or generic arguments, which
/// line-tables-only debug info leaves out.
fn bare(function: &str) -> &str {
    let function = function.split('<').next().unwrap_or(function);
    let function = function.trim_end_matches("::");
    function.rsplit("::").next().unwrap_or(function)
}

/// The first frame outside the allocator, the standard library and this
/// test, as its function and source file. Frames are told apart by file,
/// since names may lack their paths; a build without debug info names no files,
/// and its names have them.
fn origin(trace: &str) -> Option<(&str, &str)> {
    let mut frames: Vec<(&str, &str)> = Vec::new();
    for line in trace.lines().map(str::trim) {
        if let Some(file) = line.strip_prefix("at ") {
            if let Some(frame) = frames.last_mut()
                && frame.1.is_empty()
            {
                frame.1 = file;
            }
        } else {
            let name = match line.split_once(": ") {
                Some((index, name)) if index.bytes().all(|b| b.is_ascii_digit()) => name,
                _ => line,
            };
            frames.push((name, ""));
        }
    }
    frames.into_iter().find(|(name, file)| {
        if file.is_empty() {
            ![
                "secret_residue::",
                "std::",
                "core::",
                "alloc::",
                "__rust",
                "backtrace",
                "__pthread",
            ]
            .iter()
            .any(|skip| name.contains(skip))
        } else {
            !["/rustc/", "rustlib", "secret_residue.rs"]
                .iter()
                .any(|skip| file.contains(skip))
        }
    })
}

const WAIT: Duration = Duration::from_secs(20);

/// The reply's result; the caller scrubs it once read.
async fn call(client: &HostClient, name: &str, payload: Value) -> Value {
    match client.call(name, payload).await {
        Ok(CallReply::Json(value)) => value,
        Ok(CallReply::Binary(_)) => panic!("{name} replied with bytes"),
        Err(error) => panic!("{name}: {} {}", error.code, error.message),
    }
}

/// Takes `field` out of a reply into zeroizing storage and scrubs the rest.
fn take(mut reply: Value, field: &str) -> Zeroizing<String> {
    let secret = match reply.get_mut(field).map(Value::take) {
        Some(Value::String(text)) => Zeroizing::new(text),
        other => panic!("no {field}: {other:?}"),
    };
    ratspeak_ipc::scrub(&mut reply);
    secret
}

async fn event(events: &mut Receiver<Incoming>, wanted: impl Fn(&str, &Value) -> bool) {
    timeout(WAIT, async {
        loop {
            match events.recv().await {
                Some(Incoming::Event(event)) if wanted(&event.name, &event.payload) => return,
                Some(_) => {}
                None => panic!("event stream closed"),
            }
        }
    })
    .await
    .expect("the event came");
}

async fn ready(events: &mut Receiver<Incoming>) {
    event(events, |name, payload| {
        name == "system_status" && payload["status"] == "ready"
    })
    .await;
}

async fn hold(host: &Host) -> (HostClient, Receiver<Incoming>) {
    let (client, events) = HostClient::connect(host.endpoint(), ClientKind::NetworkApp, "test")
        .await
        .unwrap();
    client.subscribe(None).await.unwrap();
    (client, events)
}

/// The tests take turns: both watch secrets and read the findings.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn the_harness_ignores_stale_bytes_in_a_block_allocated_before_the_watch() {
    let _serial = SERIAL.blocking_lock();
    let secret: Zeroizing<Vec<u8>> =
        Zeroizing::new((0..64u8).map(|i| i.wrapping_mul(37) ^ 0xa5).collect());
    // Freed before the watch, unscanned; large enough that the allocator
    // hands the same block straight back, holding those bytes.
    drop(std::hint::black_box(secret.repeat(1024)));
    let unwritten = std::hint::black_box(Vec::<u8>::with_capacity(64 * 1024));
    watch("stale secret", &secret);
    drop(unwritten);
    drop(secret);
    let mut found = FINDINGS.lock().unwrap_or_else(|error| error.into_inner());
    assert!(
        !found.iter().any(|(label, ..)| *label == "stale secret"),
        "a block allocated before the watch was reported for bytes it never held"
    );
    found.retain(|(label, ..)| *label != "stale secret");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_leave_no_copies_behind() {
    let _serial = SERIAL.lock().await;
    let root = tempfile::tempdir().unwrap();
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = hold(&host).await;
    let setup = call(
        &network,
        "api_setup_complete",
        json!({ "args": { "display_name": "Fir" } }),
    )
    .await;
    let mut setup = setup;
    ratspeak_ipc::scrub(&mut setup);
    call(&network, "api_setup_restart", json!({})).await;
    ready(&mut events).await;
    let hash = call(&network, "host_info", json!({})).await["identity"]["active"]
        .as_str()
        .unwrap()
        .to_owned();

    // The phrase, once known, from every later reveal.
    step("reveal");
    let reveal = json!({ "args": { "hash": hash, "confirmed": true } });
    let phrase = take(
        call(&network, "reveal_identity_mnemonic", reveal.clone()).await,
        "mnemonic",
    );
    watch("recovery phrase", phrase.as_bytes());
    let again = take(
        call(&network, "reveal_identity_mnemonic", reveal).await,
        "mnemonic",
    );
    assert_eq!(again, phrase);

    // The private key, from every later export.
    step("export");
    let export = json!({ "hashHex": hash, "confirmed": true });
    let encoded = take(
        call(
            &network,
            "api_export_identity_reticulum_base64",
            export.clone(),
        )
        .await,
        "data_base64",
    );
    let key = Zeroizing::new(B64.decode(encoded.as_bytes()).unwrap());
    watch("private key", &key);
    watch("private key, base64", encoded.as_bytes());
    let mut exported = call(
        &network,
        "api_export_identity_reticulum_base64",
        export.clone(),
    )
    .await;
    ratspeak_ipc::scrub(&mut exported);
    let mut exported = call(&network, "api_export_identity_reticulum_base32", export).await;
    ratspeak_ipc::scrub(&mut exported);

    // A passcode, a backup PIN and the phrase inside the backup.
    step("set passcode");
    let passcode = "residue passcode 7f3a9c";
    watch("passcode", passcode.as_bytes());
    call(
        &network,
        "set_identity_passcode",
        json!({ "args": { "hash": hash, "passcode": passcode } }),
    )
    .await;
    step("backup");
    let backup_pin = "residue backup 41d07e";
    watch("backup PIN", backup_pin.as_bytes());
    let mut backup = call(
        &network,
        "api_export_identity_backup_base64",
        json!({ "hashHex": hash, "passcode": backup_pin, "identityPasscode": passcode }),
    )
    .await;
    ratspeak_ipc::scrub(&mut backup);
    step("reveal with passcode");
    let revealed = take(
        call(
            &network,
            "reveal_identity_mnemonic",
            json!({ "args": { "hash": hash, "passcode": passcode } }),
        )
        .await,
        "mnemonic",
    );
    assert_eq!(revealed, phrase);

    // Unlocking after a restart.
    step("unlock");
    call(&network, "lock_app", json!({})).await;
    drop((network, events));
    host.stop().await;
    let host = Host::start(root.path().to_path_buf(), "test")
        .await
        .unwrap();
    let (network, mut events) = hold(&host).await;
    timeout(WAIT, async {
        while call(&network, "host_info", json!({})).await["identity"]["locked"] != true {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the identity came up locked");
    let unlocked = call(&network, "unlock_identity", json!({ "secret": passcode })).await;
    assert_eq!(unlocked["ok"], true, "{unlocked}");
    ready(&mut events).await;

    // A restored phrase and an imported key.
    step("restore phrase");
    let restored_phrase =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";
    watch("restored phrase", restored_phrase.as_bytes());
    let mut restored = call(
        &network,
        "restore_seed_identity",
        json!({ "args": { "phrase": restored_phrase, "nickname": "Elm" } }),
    )
    .await;
    ratspeak_ipc::scrub(&mut restored);
    step("import key");
    let imported_key = Zeroizing::new(
        (0..64u8)
            .map(|byte| byte.wrapping_mul(37) ^ 0x5a)
            .collect::<Vec<_>>(),
    );
    let imported = Zeroizing::new(B64.encode(&*imported_key));
    watch("imported key", &imported_key);
    watch("imported key, base64", imported.as_bytes());
    let mut import = call(
        &network,
        "api_import_identity_base64",
        json!({ "args": { "key": imported.as_str(), "nickname": "Yew" } }),
    )
    .await;
    ratspeak_ipc::scrub(&mut import);

    // A shared instance's access file.
    step("access file");
    call(&network, "set_developer_mode", json!({ "enabled": true })).await;
    // Built before it is watched: the test's own formatting is not the host's.
    let rpc_key = "9c41e0d7a2b85f36e1c4d09a7b2e5f8c";
    let access = Zeroizing::new(format!(
        r#"{{"version":1,"endpoint":{{"carrier":"tcp","packet_port":37430,"control_port":37431}},"rpc_key":"{rpc_key}"}}"#
    ));
    watch("rpc key", rpc_key.as_bytes());
    let mut parsed = call(
        &network,
        "import_shared_access",
        json!({ "content": access.as_str() }),
    )
    .await;
    ratspeak_ipc::scrub(&mut parsed);

    // A call refused before it reads every argument.
    step("refused call");
    let unread = "residue unread argument 5c2e91";
    watch("unread argument", unread.as_bytes());
    let refused = network
        .call(
            "api_export_identity_backup_base64",
            json!({ "hashHex": 5, "passcode": unread }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, "bad_request", "{}", refused.message);

    drop((network, events));
    host.stop().await;
    SCANNING.store(false, Ordering::Release);
    let (ours, elsewhere) = findings();
    assert!(
        ours.is_empty(),
        "{} unzeroized copies:\n\n{}",
        ours.len(),
        ours.join("\n\n")
    );
    for (krate, site, why) in ELSEWHERE {
        assert!(
            elsewhere.iter().any(|(seen, _)| seen == site),
            "{krate}'s {site} no longer leaves a copy ({why}); remove it from ELSEWHERE"
        );
    }
    // Only small blocks are wiped, so every copy left to the allocator must
    // be in one.
    let largest = elsewhere.iter().map(|(_, size)| *size).max().unwrap_or(0);
    assert!(
        largest <= ratspeak_common::alloc::WIPE_LIMIT,
        "a secret was freed in a {largest}-byte block, which the allocator does not wipe: {elsewhere:?}"
    );
}
