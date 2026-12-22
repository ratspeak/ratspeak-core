//! The host inside the `:network` process: `RatspeakHost` starts and stops it
//! and hands it the connections other apps open through the binder;
//! `RatspeakHostBridge` carries platform state in and native requests out.
//! Native state must reach Rust while no window exists, so nothing here
//! depends on a WebView.

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jobjectArray};
use ratspeak_host::handover_check;
use ratspeak_host::host::{
    Host, HostError, HostOptions, PROFILE_ENTRIES, adoption_failure, is_newer_schema,
    is_profile_busy, is_schema_mismatch, key_failure,
};
use ratspeak_host::mobile_platform::{
    MobilePlatformBridge, NativeBleRnodeDisconnect, NativeBleRnodeRequest,
};
use ratspeak_host::server::Server;
use ratspeak_host::state::AppState;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::policy::{
    NetworkType, accept_monotonic_sequence, handed_over_kind, native_ble_failure_reason,
    native_ble_waiting_reason, owner_after_rejected_ble_replacement, valid_ble_native_request,
};

const HOST_BRIDGE_CLASS: &str = "org.ratspeak.android.RatspeakHostBridge";
const SUPERVISOR_CLASS: &str = "org.ratspeak.android.RatspeakPlatformSupervisor";
const STOP_WAIT: Duration = Duration::from_secs(5);

/// What `RatspeakHostBridge.onHostState` receives.
#[repr(i32)]
#[derive(Clone, Copy)]
enum HostPhase {
    Starting = 0,
    Serving = 1,
    Failed = 2,
    Stopped = 3,
}

static APP_STATE: OnceLock<RwLock<Weak<AppState>>> = OnceLock::new();
static RUNTIME: RwLock<Option<Handle>> = RwLock::new(None);
/// The serving host's server, for connections the binder hands over.
static SERVER: RwLock<Option<Arc<Server>>> = RwLock::new(None);
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static CLASS_LOADER: OnceLock<GlobalRef> = OnceLock::new();
static LAST_NETWORK_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static LAST_USB_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static NETWORK_WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
static PENDING_NETWORK: Mutex<Option<PendingNetwork>> = Mutex::new(None);
static PENDING_BLE_RNODE: Mutex<Option<NativeBleRnodeRequest>> = Mutex::new(None);
static BLE_REPLACEMENT_LOCK: Mutex<()> = Mutex::new(());

struct Running {
    stop: oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
    /// The offline host (`RatspeakOfflineService`), storage alone while
    /// Ratspeak Core is off. It shares this one slot, so the profile has one writer.
    offline: bool,
}

#[derive(Clone, Copy, Debug)]
struct PendingNetwork {
    sequence: u64,
    network_type: NetworkType,
    transition: Option<u64>,
}

/// Initialize btleplug before any adapter access; the JNI 0.19 registrations
/// for BLE Peer and RNode, RFCOMM and USB stay independent of it.
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: jni::JavaVM, _reserved: *mut std::ffi::c_void) -> jint {
    ratspeak_host::process::harden();
    let _ = ratspeak_diagnostics::init("host");
    // SAFETY: JNI_OnLoad receives the live process JavaVM. Each wrapper borrows
    // the same stable JNI pointer and none owns or destroys the VM; objects and
    // environments never cross between the 0.19 and 0.22 APIs.
    let btle_vm = unsafe { jni_btleplug::JavaVM::from_raw(vm.get_java_vm_pointer().cast()) };
    match btle_vm.attach_current_thread_for_scope(btleplug::platform::init) {
        Ok(()) => rns_interface::ble_rnode::mark_btleplug_initialized(),
        Err(_) => tracing::debug!(reason = "btleplug_init_failed", "btleplug init failed"),
    }
    if let Ok(vm) = unsafe { jni::JavaVM::from_raw(vm.get_java_vm_pointer()) } {
        rns_interface::ble_peer::init_android_jvm(vm);
    }
    if let Ok(vm) = unsafe { jni::JavaVM::from_raw(vm.get_java_vm_pointer()) } {
        rns_interface::android_usb::init_vm(vm);
    }
    if let Ok(vm) = unsafe { jni::JavaVM::from_raw(vm.get_java_vm_pointer()) } {
        ratspeak_host::vault::native::set_java_vm(vm);
    }
    jni::sys::JNI_VERSION_1_6
}

/// Starts the host on its own thread and returns at once; the outcome arrives
/// through `RatspeakHostBridge.onHostState`. A second start while one runs is
/// ignored; an offline host serving is stopped first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeStart(
    env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    version: JString,
) {
    start(&env, data_dir, version, false);
}

/// Starts the offline host (no runtime, the exact schema only), unless any
/// host runs; its outcome arrives through `RatspeakHostBridge.onOfflineState`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeStartOffline(
    env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    version: JString,
) {
    start(&env, data_dir, version, true);
}

fn start(env: &JNIEnv, data_dir: JString, version: JString, offline: bool) {
    let (Some(data_dir), Some(version)) = (
        decode_string(env, data_dir).filter(|dir| !dir.is_empty()),
        decode_string(env, version),
    ) else {
        report(offline, HostPhase::Failed, Some("storage"));
        return;
    };
    if !offline {
        stop_run(true);
    }
    let Ok(mut running) = RUNNING.lock() else {
        return;
    };
    if running
        .as_ref()
        .is_some_and(|run| !run.thread.is_finished())
    {
        return;
    }
    let (stop, stopped) = oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("ratspeak-host".into())
        .spawn(move || run_host(PathBuf::from(data_dir), version, stopped, offline));
    match spawned {
        Ok(thread) => {
            *running = Some(Running {
                stop,
                thread,
                offline,
            })
        }
        Err(_) => report(offline, HostPhase::Failed, Some("storage")),
    }
}

/// Stops the full host and waits for it, within `STOP_WAIT`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    stop_run(false);
}

/// Stops the offline host and waits for it; it holds no runtime, so this is
/// about dropping its pool and lock.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeStopOffline(
    _env: JNIEnv,
    _class: JClass,
) {
    stop_run(true);
}

/// Stops the run of that kind, if one runs.
fn stop_run(offline: bool) {
    let taken = RUNNING.lock().ok().and_then(|mut run| {
        if run.as_ref().is_some_and(|run| run.offline == offline) {
            run.take()
        } else {
            None
        }
    });
    let Some(Running { stop, thread, .. }) = taken else {
        return;
    };
    let _ = stop.send(());
    let deadline = std::time::Instant::now() + STOP_WAIT;
    while !thread.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if thread.is_finished() {
        let _ = thread.join();
    } else {
        tracing::warn!(
            reason = "host_stop_timeout",
            "the host did not stop in time"
        );
    }
}

/// Whether an offline host could serve `root` now, as `{ok, reason}` JSON;
/// reads without writing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeOfflineProbe(
    env: JNIEnv,
    _class: JClass,
    root: JString,
    agreed: jboolean,
) -> jni::sys::jstring {
    let Some(root) = decode_string(&env, root).filter(|root| !root.is_empty()) else {
        return std::ptr::null_mut();
    };
    let probe = ratspeak_host::offline::probe(std::path::Path::new(&root), agreed != 0);
    // Each change once: Ratspeak asks every two seconds while its gate shows.
    static SAID: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|error| error.into_inner());
    if *said != Some(probe.reason) {
        *said = Some(probe.reason);
        tracing::info!(ok = probe.ok, reason = probe.reason, "offline probe");
    }
    drop(said);
    let json = serde_json::to_string(&probe).unwrap_or_default();
    env.new_string(json).map_or_else(
        |_| {
            clear_exception(&env);
            std::ptr::null_mut()
        },
        |string| string.into_inner(),
    )
}

/// Serves one end of a socket pair the network service made for a caller it
/// trusted, as that caller's `kind`. Always takes the descriptor; false when
/// no host serves or the kind is unknown.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeAdopt(
    env: JNIEnv,
    _class: JClass,
    fd: jint,
    kind: JString,
) -> jboolean {
    if fd < 0 {
        return 0;
    }
    // SAFETY: Kotlin detached this descriptor from its ParcelFileDescriptor
    // and hands its ownership here; nothing else closes it.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let Some(kind) = decode_string(&env, kind).filter(|kind| handed_over_kind(kind)) else {
        return 0;
    };
    let (Ok(kind), Some(server)) = (
        serde_json::from_value(serde_json::Value::String(kind)),
        SERVER.read().ok().and_then(|server| server.clone()),
    ) else {
        return 0;
    };
    jboolean::from(server.adopt(stream, kind).is_ok())
}

/// What the host keeps at the top of its data root: what moving a profile here moves.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeProfileEntries(
    env: JNIEnv,
    _class: JClass,
) -> jobjectArray {
    let entries = (|| {
        let array = env.new_object_array(
            PROFILE_ENTRIES.len() as i32,
            "java/lang/String",
            JObject::null(),
        )?;
        for (index, entry) in PROFILE_ENTRIES.iter().enumerate() {
            env.set_object_array_element(array, index as i32, env.new_string(entry)?)?;
        }
        Ok::<_, jni::errors::Error>(array)
    })();
    entries.unwrap_or_else(|_| {
        clear_exception(&env);
        std::ptr::null_mut()
    })
}

/// The profile at `root` holds an identity's key (`handover_check::has_identity`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeHasIdentity(
    env: JNIEnv,
    _class: JClass,
    root: JString,
) -> jboolean {
    decode_string(&env, root)
        .filter(|root| !root.is_empty())
        .is_some_and(|root| handover_check::has_identity(std::path::Path::new(&root)))
        .into()
}

/// What the profile at `root` holds, as `handover_check::Summary` JSON, or
/// `{"error": reason}` for one this build must not take.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeProfileSummary(
    env: JNIEnv,
    _class: JClass,
    root: JString,
    integrity: jboolean,
) -> jni::sys::jstring {
    let Some(root) = decode_string(&env, root).filter(|root| !root.is_empty()) else {
        return std::ptr::null_mut();
    };
    let json = match handover_check::summarize(std::path::Path::new(&root), integrity != 0) {
        Ok(summary) => serde_json::to_string(&summary).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(reason = error.reason(), "a hand-over copy was refused");
            serde_json::json!({ "error": error.reason() }).to_string()
        }
    };
    env.new_string(json).map_or_else(
        |_| {
            clear_exception(&env);
            std::ptr::null_mut()
        },
        |string| string.into_inner(),
    )
}

/// The profile at `root` keeps everything the copy's summary held.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHost_nativeKeeps(
    env: JNIEnv,
    _class: JClass,
    root: JString,
    copy: JString,
) -> jboolean {
    let (Some(root), Some(copy)) = (decode_string(&env, root), decode_string(&env, copy)) else {
        return 0;
    };
    let Ok(copy) = serde_json::from_str::<handover_check::Summary>(&copy) else {
        return 0;
    };
    let root = std::path::Path::new(&root);
    // A copy that was locked was never checked, so the served profile is, whole.
    match handover_check::summarize(root, copy.locked.is_some()) {
        Ok(served) => handover_check::kept(&copy, &served, root).into(),
        Err(error) => {
            tracing::warn!(
                reason = error.reason(),
                "the served profile could not be read"
            );
            0
        }
    }
}

fn set_server(server: Option<Arc<Server>>) {
    if let Ok(mut slot) = SERVER.write() {
        *slot = server;
    }
}

fn run_host(data_root: PathBuf, version: String, stopped: oneshot::Receiver<()>, offline: bool) {
    report(offline, HostPhase::Starting, None);
    let limits = if offline {
        ratspeak_host::HostLimits::offline()
    } else {
        ratspeak_host::HostLimits::desktop()
    };
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.thread_name("ratspeak-host-rt").enable_all();
    if let Some(workers) = limits.worker_threads {
        builder.worker_threads(workers);
    }
    if let Some(blocking) = limits.max_blocking_threads {
        builder.max_blocking_threads(blocking);
    }
    let runtime = match builder.build() {
        Ok(runtime) => runtime,
        Err(_) => {
            report(offline, HostPhase::Failed, Some("storage"));
            return;
        }
    };
    if let Ok(mut handle) = RUNTIME.write() {
        *handle = Some(runtime.handle().clone());
    }
    let root = data_root.clone();
    let mut state = std::sync::Weak::new();
    let mut busy = false;
    let detail_version = version.clone();
    let by_client = runtime.block_on(async {
        let endpoint = HostOptions::at(ratspeak_ipc::Endpoint::for_data_root(&data_root));
        let options = if offline {
            HostOptions {
                profile: ratspeak_host::profile::Profile::Offline,
                exact_schema: true,
                ..endpoint
            }
        } else {
            // Ratspeak Core owns the profile, and the hand-over is the person's choice.
            HostOptions {
                adopt_legacy: true,
                keystore: ratspeak_host::KeystoreChoice::for_apps(),
                ..endpoint
            }
        };
        let host = match Host::start_with_options(data_root, version, limits, options).await {
            Ok(host) => host,
            Err(error) => {
                busy = is_profile_busy(&error);
                let reason = failure_reason(&error);
                // What this start recorded; a busy profile's record is another host's.
                let detail = (!busy)
                    .then(|| {
                        ratspeak_ipc::owner::read_failure(&root).and_then(|record| record.detail)
                    })
                    .flatten()
                    .unwrap_or_else(|| {
                        ratspeak_host::host::failure_detail(&error, &root, "start", &detail_version)
                    });
                tracing::error!(reason = %reason, detail = %detail, "the host could not start");
                report(offline, HostPhase::Failed, Some(&reason));
                return None;
            }
        };
        // The platform's radios and networks are a full host's alone.
        if !offline {
            install(&host.state);
        }
        state = Arc::downgrade(&host.state);
        set_server(Some(Arc::clone(&host.server)));
        report(offline, HostPhase::Serving, None);
        // A client's stop request ends the host too, as it ends `ratspeakd`.
        let requested = tokio::select! {
            _ = stopped => false,
            _ = host.server.shutdown_requested() => true,
        };
        set_server(None);
        host.stop().await;
        Some(requested)
    });
    if let Ok(mut handle) = RUNTIME.write() {
        *handle = None;
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    // `:network` outlives its host: a lock kept here would read as busy to the
    // offline probe and to anything that checks the profile next. A busy start
    // never held it.
    if !busy {
        ratspeak_host::embedded::release_once_gone(&root, &state);
    }
    match by_client {
        // The service tells its own stops from a client's by this reason.
        Some(true) => report(offline, HostPhase::Stopped, Some("client_stop")),
        Some(false) => report(offline, HostPhase::Stopped, None),
        None => {}
    }
}

/// The reason Kotlin reads; a `no_space` carries the bytes still needed,
/// `no_space:<bytes>`, as the hand-over's own does.
fn failure_reason(error: &HostError) -> String {
    if is_profile_busy(error) {
        "profile_busy".into()
    } else if is_newer_schema(error) {
        "newer_schema".into()
    } else if is_schema_mismatch(error) {
        "schema".into()
    } else if let Some(key) = key_failure(error) {
        key.reason().into()
    } else if let Some(failure) = adoption_failure(error) {
        match failure.short_by() {
            Some(bytes) => format!("{}:{bytes}", failure.reason()),
            None => failure.reason().into(),
        }
    } else {
        "storage".into()
    }
}

/// To `onHostState`, or `onOfflineState` for the offline host, whose states
/// never reach the full host's listeners.
fn report(offline: bool, phase: HostPhase, reason: Option<&str>) {
    let method = if offline {
        "onOfflineState"
    } else {
        "onHostState"
    };
    let _ = with_class(HOST_BRIDGE_CLASS, |env, class| {
        let reason = reason
            .map(|reason| env.new_string(reason))
            .transpose()?
            .map(JObject::from)
            .unwrap_or_else(JObject::null);
        env.call_static_method(
            class,
            method,
            "(ILjava/lang/String;)V",
            &[JValue::Int(phase as i32), JValue::Object(reason)],
        )?;
        Ok(())
    });
}

fn install(state: &Arc<AppState>) {
    let slot = APP_STATE.get_or_init(|| RwLock::new(Weak::new()));
    if let Ok(mut installed) = slot.write() {
        *installed = Arc::downgrade(state);
    }
    if let Ok(mut pending) = PENDING_NETWORK.lock()
        && let Some(pending) = pending.as_mut()
    {
        pending.transition = Some(state.begin_network_transition());
    }
    ensure_network_worker();

    let bridge: Arc<dyn MobilePlatformBridge> = Arc::new(AndroidPlatformBridge {
        state: Arc::downgrade(state),
    });
    let _ = bridge.set_android_ble_rnode_auto_resume(state.android_ble_rnode_auto_resume_enabled());
    state.install_mobile_platform_bridge(bridge);
    state.mobile_platform_bridge().replay_platform_state();
}

fn installed_state() -> Option<Arc<AppState>> {
    APP_STATE
        .get()
        .and_then(|slot| slot.read().ok())
        .and_then(|state| state.upgrade())
}

fn spawn<F>(future: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    match RUNTIME.read().ok().and_then(|handle| handle.clone()) {
        Some(handle) => {
            handle.spawn(future);
            true
        }
        None => false,
    }
}

struct AndroidPlatformBridge {
    state: Weak<AppState>,
}

impl MobilePlatformBridge for AndroidPlatformBridge {
    /// The drafts live in the messenger's process; it drops them on this event.
    fn forget_shared_text_drafts(&self, identity: Option<&str>) -> Result<(), String> {
        if let Some(state) = self.state.upgrade() {
            state.emit::<ratspeak_api::events::SharedDraftsForgotten>(
                &ratspeak_api::identity::SharedDraftsForgotten {
                    identity: identity.map(str::to_owned),
                },
            );
        }
        Ok(())
    }

    fn start_or_replace_ble_rnode(&self, request: NativeBleRnodeRequest) -> bool {
        if !valid_ble_native_request(&request) {
            return false;
        }
        // Serialize Rust owner transitions with Kotlin's replacementLock. The
        // candidate must be visible before JNI because LISTENER_READY can call
        // Rust synchronously from startOrReplaceBleRnode().
        let Ok(_replacement) = BLE_REPLACEMENT_LOCK.lock() else {
            return false;
        };
        let previous = match PENDING_BLE_RNODE.lock() {
            Ok(mut pending) => pending.replace(request.clone()),
            Err(_) => return false,
        };
        let started = start_ble_rnode(&request);
        if !started && let Ok(mut pending) = PENDING_BLE_RNODE.lock() {
            // A terminal callback may already have consumed the candidate;
            // never resurrect ownership in that case.
            let current = pending.take();
            *pending = owner_after_rejected_ble_replacement(current, previous, request);
        }
        started
    }

    fn disconnect_ble_rnode(&self, owner: NativeBleRnodeDisconnect<'_>) -> bool {
        let Ok(_replacement) = BLE_REPLACEMENT_LOCK.lock() else {
            return false;
        };
        let Some((token, generation)) = PENDING_BLE_RNODE.lock().ok().and_then(|pending| {
            pending
                .as_ref()
                .filter(|pending| match owner {
                    NativeBleRnodeDisconnect::Current => true,
                    NativeBleRnodeDisconnect::ExactOperation(token) => {
                        token == pending.activity_operation
                    }
                    NativeBleRnodeDisconnect::Address(address) => {
                        address.eq_ignore_ascii_case(&pending.address)
                    }
                })
                .map(|pending| {
                    (
                        pending.activity_operation.clone(),
                        pending.native_generation,
                    )
                })
        }) else {
            return false;
        };
        // An address-scoped disconnect names the exact operation it matched.
        let operation = match owner {
            NativeBleRnodeDisconnect::Current => None,
            NativeBleRnodeDisconnect::ExactOperation(_) | NativeBleRnodeDisconnect::Address(_) => {
                Some(token.as_str())
            }
        };
        let disconnected = disconnect_ble_rnode(operation, generation);
        if disconnected
            && let Ok(mut pending) = PENDING_BLE_RNODE.lock()
            && pending.as_ref().is_some_and(|pending| {
                operation.is_none_or(|token| token == pending.activity_operation)
                    && generation == pending.native_generation
            })
        {
            *pending = None;
        }
        disconnected
    }

    fn submit_ble_rnode_pin(&self, activity_operation: &str, generation: u64, pin: &str) -> bool {
        let Ok(generation) = i64::try_from(generation) else {
            return false;
        };
        with_class(HOST_BRIDGE_CLASS, |env, class| {
            let operation = env.new_string(activity_operation)?;
            let pin = env.new_string(pin)?;
            env.call_static_method(
                class,
                "submitBleRnodePin",
                "(Ljava/lang/String;JLjava/lang/String;)Z",
                &[
                    JValue::Object(JObject::from(operation)),
                    JValue::Long(generation),
                    JValue::Object(JObject::from(pin)),
                ],
            )?
            .z()
        })
        .unwrap_or(false)
    }

    fn set_android_ble_rnode_auto_resume(&self, enabled: bool) -> bool {
        with_class(HOST_BRIDGE_CLASS, |env, class| {
            env.call_static_method(
                class,
                "setBleRnodeAutoResume",
                "(Z)Z",
                &[JValue::Bool(u8::from(enabled))],
            )?
            .z()
        })
        .unwrap_or(false)
    }

    fn android_usb_devices(&self) -> Option<Vec<ratspeak_api::interfaces::AndroidUsbDevice>> {
        let listed = with_class(SUPERVISOR_CLASS, |env, class| {
            let value = env
                .call_static_method(class, "listUsbDevices", "()Ljava/lang/String;", &[])?
                .l()?;
            Ok(decode_string(env, JString::from(value)))
        })??;
        serde_json::from_str(&listed).ok()
    }

    fn request_android_usb_device_permission(&self, device_name: &str) -> bool {
        with_class(SUPERVISOR_CLASS, |env, class| {
            let device_name = env.new_string(device_name)?;
            env.call_static_method(
                class,
                "requestUsbPermission",
                "(Ljava/lang/String;)V",
                &[JValue::Object(JObject::from(device_name))],
            )?;
            Ok(true)
        })
        .unwrap_or(false)
    }

    fn replay_platform_state(&self) {
        let _ = with_class(SUPERVISOR_CLASS, |env, class| {
            env.call_static_method(class, "replay", "()V", &[])?;
            Ok(())
        });
    }

    fn set_android_local_network_active(&self, active: bool) {
        let _ = with_class(SUPERVISOR_CLASS, |env, class| {
            env.call_static_method(
                class,
                "setLocalNetworkActive",
                "(Z)V",
                &[JValue::Bool(u8::from(active))],
            )?;
            Ok(())
        });
    }

    fn on_ui_visible(&self) {
        let _ = with_class(HOST_BRIDGE_CLASS, |env, class| {
            env.call_static_method(class, "onUiVisible", "()V", &[])?;
            Ok(())
        });
    }

    fn request_android_usb_permission(
        &self,
        vendor_id: u16,
        product_id: u16,
        serial_number: Option<&str>,
    ) -> bool {
        with_class(SUPERVISOR_CLASS, |env, class| {
            let serial = serial_number
                .map(|serial| env.new_string(serial))
                .transpose()?
                .map(JObject::from)
                .unwrap_or_else(JObject::null);
            env.call_static_method(
                class,
                "requestUsbPermissionForSelector",
                "(IILjava/lang/String;)V",
                &[
                    JValue::Int(i32::from(vendor_id)),
                    JValue::Int(i32::from(product_id)),
                    JValue::Object(serial),
                ],
            )?;
            Ok(true)
        })
        .unwrap_or(false)
    }

    fn request_android_usb_permission_legacy(&self, device_name: &str) -> bool {
        if device_name.is_empty() || device_name.len() > 256 {
            return false;
        }
        with_class(SUPERVISOR_CLASS, |env, class| {
            let device_name = env.new_string(device_name)?;
            env.call_static_method(
                class,
                "requestUsbPermissionForLegacyPath",
                "(Ljava/lang/String;)V",
                &[JValue::Object(JObject::from(device_name))],
            )?;
            Ok(true)
        })
        .unwrap_or(false)
    }
}

fn start_ble_rnode(request: &NativeBleRnodeRequest) -> bool {
    with_class(HOST_BRIDGE_CLASS, |env, class| {
        let address = env.new_string(&request.address)?;
        let token = env.new_string(&request.activity_operation)?;
        env.call_static_method(
            class,
            "startOrReplaceBleRnode",
            "(Ljava/lang/String;ILjava/lang/String;J)Z",
            &[
                JValue::Object(JObject::from(address)),
                JValue::Int(i32::from(request.tcp_port)),
                JValue::Object(JObject::from(token)),
                JValue::Long(request.native_generation as i64),
            ],
        )?
        .z()
    })
    .unwrap_or(false)
}

fn disconnect_ble_rnode(operation: Option<&str>, generation: u64) -> bool {
    with_class(HOST_BRIDGE_CLASS, |env, class| {
        let token = operation
            .map(|token| env.new_string(token))
            .transpose()?
            .map(JObject::from)
            .unwrap_or_else(JObject::null);
        env.call_static_method(
            class,
            "disconnectBleRnode",
            "(Ljava/lang/String;J)Z",
            &[JValue::Object(token), JValue::Long(generation as i64)],
        )?
        .z()
    })
    .unwrap_or(false)
}

/// Calls into a class of this package from any thread, through the
/// application's class loader (a native thread's own loader sees only the
/// system classes).
fn with_class<F, T>(class_name: &str, call: F) -> Option<T>
where
    F: FnOnce(&JNIEnv, JClass) -> jni::errors::Result<T>,
{
    let vm = rns_interface::android_usb::java_vm()?;
    let env = vm.attach_current_thread().ok()?;
    let class = find_class(&env, class_name).ok()?;
    match call(&env, class) {
        Ok(value) => Some(value),
        Err(_) => {
            clear_exception(&env);
            tracing::warn!(
                reason = "android_native_bridge_call_failed",
                "Android platform operation could not be applied"
            );
            None
        }
    }
}

fn find_class<'a>(env: &'a JNIEnv, class_name: &str) -> jni::errors::Result<JClass<'a>> {
    if CLASS_LOADER.get().is_none() {
        let thread = env.find_class("android/app/ActivityThread")?;
        let app = env
            .call_static_method(
                thread,
                "currentApplication",
                "()Landroid/app/Application;",
                &[],
            )?
            .l()?;
        let loader = env
            .call_method(app, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let _ = CLASS_LOADER.set(env.new_global_ref(loader)?);
    }
    let Some(loader) = CLASS_LOADER.get() else {
        return Err(jni::errors::Error::NullPtr("class loader"));
    };
    let name = env.new_string(class_name)?;
    let class = env
        .call_method(
            loader.as_obj(),
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(name.into())],
        )?
        .l()?;
    Ok(JClass::from(class))
}

fn clear_exception(env: &JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn decode_string(env: &JNIEnv, value: JString) -> Option<String> {
    if value.is_null() {
        return None;
    }
    match env.get_string(value) {
        Ok(value) => Some(value.to_string_lossy().into_owned()),
        Err(_) => {
            clear_exception(env);
            None
        }
    }
}

fn pending_ble_request(token: &str, generation: u64) -> Option<NativeBleRnodeRequest> {
    PENDING_BLE_RNODE.lock().ok().and_then(|pending| {
        pending
            .as_ref()
            .filter(|pending| {
                pending.activity_operation == token && pending.native_generation == generation
            })
            .cloned()
    })
}

fn take_pending_ble_request(token: &str, generation: u64) -> Option<NativeBleRnodeRequest> {
    let mut pending = PENDING_BLE_RNODE.lock().ok()?;
    if pending.as_ref().is_some_and(|pending| {
        pending.activity_operation == token && pending.native_generation == generation
    }) {
        pending.take()
    } else {
        None
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeBleRnodeState(
    env: JNIEnv,
    _class: JClass,
    activity_operation: JString,
    generation: jlong,
    state_code: jint,
    tcp_port: jint,
    error_code: JString,
) {
    use ratspeak_host::commands::ble::{
        BleRnodeBridgeArgs, BleRnodeBridgeFailureArgs, BleRnodeNativeFailureCode,
        apply_ble_rnode_bridge_failed, apply_ble_rnode_bridge_ready,
    };
    let Some(activity_operation) = decode_string(&env, activity_operation) else {
        return;
    };
    let Ok(generation) = u64::try_from(generation) else {
        return;
    };
    let Some(request) = pending_ble_request(&activity_operation, generation) else {
        return;
    };
    let Some(app_state) = installed_state() else {
        return;
    };
    match state_code {
        0 | 1 | 3 => {
            // A closed state without address, device name or platform detail;
            // a retrying radio carries its last closed failure reason.
            let reason = if state_code == 3 {
                // An initializing link is explained only when it stayed small.
                decode_string(&env, error_code)
                    .filter(|code| code == "link_limited")
                    .map(|_| "link_limited")
            } else {
                decode_string(&env, error_code)
                    .as_deref()
                    .and_then(native_ble_waiting_reason)
            };
            app_state.publish_mobile_hardware_state(
                "ble_rnode",
                match state_code {
                    0 => "connecting",
                    1 => "waiting_for_radio",
                    _ => "initializing",
                },
                reason,
            );
        }
        2 => {
            let Ok(tcp_port) = u16::try_from(tcp_port) else {
                return;
            };
            if tcp_port == 0 || tcp_port != request.tcp_port {
                return;
            }
            spawn(async move {
                let args = BleRnodeBridgeArgs {
                    activity_operation: request.activity_operation,
                    tcp_port,
                    name: request.name,
                    port: request.port,
                    frequency: request.frequency,
                    bandwidth: request.bandwidth,
                    spreading_factor: request.spreading_factor,
                    coding_rate: request.coding_rate,
                    tx_power: request.tx_power,
                    mode: request.mode,
                    native_mode: Some(request.mode_value),
                    airtime_limit_short: request.airtime_limit_short,
                    airtime_limit_long: request.airtime_limit_long,
                    id_interval: request.id_interval,
                    id_callsign: request.id_callsign,
                    saved_startup: request.saved_startup,
                };
                if apply_ble_rnode_bridge_ready(app_state, args).await.is_err() {
                    tracing::warn!(
                        reason = "native_ble_rnode_handoff_failed",
                        "Android BLE RNode handoff could not be applied"
                    );
                }
            });
        }
        4 => {
            // The exact terminal callback owns removal; one from an older
            // generation can never clear its replacement.
            if take_pending_ble_request(&activity_operation, generation).is_none() {
                return;
            }
            let code = native_ble_failure_reason(decode_string(&env, error_code).as_deref());
            app_state.publish_mobile_hardware_state("ble_rnode", "failed", Some(code));
            spawn(async move {
                let failure_code = match code {
                    "bond_timeout" | "pairing_window_closed" => {
                        BleRnodeNativeFailureCode::BondTimeout
                    }
                    "bridge_unavailable" => BleRnodeNativeFailureCode::SetupTimeout,
                    _ => BleRnodeNativeFailureCode::ConnectFailed,
                };
                let args = BleRnodeBridgeFailureArgs {
                    activity_operation,
                    failure_code,
                };
                let _ = apply_ble_rnode_bridge_failed(app_state, args).await;
            });
        }
        5 => {
            app_state.publish_mobile_hardware_state("ble_rnode", "disabled", None);
            let _ = take_pending_ble_request(&activity_operation, generation);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeUsbDeviceEvent(
    env: JNIEnv,
    _class: JClass,
    action: jint,
    device_name: JString,
    vendor_id: jint,
    product_id: jint,
    serial: JString,
    permission: jboolean,
    sequence: jlong,
) {
    if !matches!(action, 1..=4) || vendor_id < 0 || product_id < 0 || permission > 1 {
        return;
    }
    let Ok(sequence) = u64::try_from(sequence) else {
        return;
    };
    if sequence == 0 || !accept_monotonic_sequence(&LAST_USB_SEQUENCE, sequence) {
        return;
    }
    let device_name =
        decode_string(&env, device_name).filter(|value| !value.is_empty() && value.len() <= 256);
    // Decoded only to bound the boundary: stable selectors are resolved by
    // the configuration path, and raw serials and names are never logged.
    let serial_valid =
        decode_string(&env, serial).is_none_or(|serial| !serial.is_empty() && serial.len() <= 256);
    if !serial_valid {
        return;
    }
    match action {
        2 => {
            if let Some(device_name) = device_name {
                rns_interface::android_usb::notify_android_usb_device_detached(&device_name);
            }
        }
        _ => rns_interface::android_usb::notify_android_usb_devices_changed(),
    }
    if let Some(state) = installed_state() {
        let hardware_state = match action {
            1 => "attached",
            2 => "detached",
            3 if permission != 0 => "permission_granted",
            3 => "permission_needed",
            _ => "inventory_changed",
        };
        state.publish_mobile_hardware_state("usb_rnode", hardware_state, None);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeSetNetworkType(
    env: JNIEnv,
    _class: JClass,
    network_type: JString,
    sequence: jlong,
) {
    let Some(value) = decode_string(&env, network_type) else {
        tracing::warn!(
            reason = "native_network_decode_failed",
            "ignored unreadable native network transition"
        );
        return;
    };
    let Ok(sequence) = u64::try_from(sequence) else {
        return;
    };
    submit_network(&value, sequence);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeUsbPermissionResult(
    env: JNIEnv,
    _class: JClass,
    device_name: JString,
    granted: jboolean,
    error: JString,
) {
    let Some(device_name) =
        decode_string(&env, device_name).filter(|value| !value.is_empty() && value.len() <= 256)
    else {
        return;
    };
    let error = decode_string(&env, error).map(|error| bounded(error, 256));
    if let Some(state) = installed_state() {
        state.emit::<ratspeak_api::events::AndroidUsbPermission>(
            &ratspeak_api::interfaces::AndroidUsbPermission {
                device_name,
                granted: granted != 0,
                error,
            },
        );
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeUsbSelectorPermissionResult(
    env: JNIEnv,
    _class: JClass,
    granted: jboolean,
    error_code: JString,
) {
    let error_code = decode_string(&env, error_code).map(|code| bounded(code, 64));
    if let Some(state) = installed_state() {
        state.emit::<ratspeak_api::events::AndroidUsbSelectorPermission>(
            &ratspeak_api::interfaces::AndroidUsbSelectorPermission {
                granted: granted != 0,
                error_code,
            },
        );
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeBleProgress(
    env: JNIEnv,
    _class: JClass,
    activity_operation: JString,
    generation: jlong,
    phase: JString,
) {
    let (Some(activity_operation), Some(phase), Ok(generation)) = (
        decode_string(&env, activity_operation),
        decode_string(&env, phase),
        u64::try_from(generation),
    ) else {
        return;
    };
    if activity_operation.len() != 32
        || !activity_operation.bytes().all(|b| b.is_ascii_hexdigit())
        || phase.is_empty()
        || phase.len() > 64
    {
        return;
    }
    if let Some(state) = installed_state() {
        state.emit::<ratspeak_api::events::BleConnectProgress>(
            &ratspeak_api::interfaces::BleConnectProgress {
                activity_operation,
                native_generation: generation.to_string(),
                phase,
            },
        );
    }
}

/// True when the messenger was told; the caller still releases the recorder.
/// True when a visible Ratspeak Core window was asked for the PIN; false
/// leaves Android's own pairing dialog.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeBlePinRequest(
    env: JNIEnv,
    _class: JClass,
    activity_operation: JString,
    generation: jlong,
) -> jboolean {
    let (Some(activity_operation), Ok(generation)) = (
        decode_string(&env, activity_operation),
        u64::try_from(generation),
    ) else {
        return 0;
    };
    if activity_operation.len() != 32 || !activity_operation.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return 0;
    }
    let Some(state) = installed_state().filter(|state| state.network_app_visible()) else {
        return 0;
    };
    state.emit::<ratspeak_api::events::BleRNodePinRequest>(
        &ratspeak_api::interfaces::BleRNodePinRequest {
            activity_operation,
            native_generation: generation.to_string(),
        },
    );
    1
}

fn bounded(mut value: String, max: usize) -> String {
    if value.len() > max {
        let mut end = max;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_ratspeak_android_RatspeakHostBridge_nativeMemoryPressure(
    _env: JNIEnv,
    _class: JClass,
    critical: jboolean,
) {
    let pressure = if critical != 0 {
        ratspeak_host::MemoryPressure::Critical
    } else {
        ratspeak_host::MemoryPressure::Warning
    };
    if let Some(server) = SERVER.read().ok().and_then(|server| server.clone()) {
        server.memory_pressure(pressure);
    } else if let Some(state) = installed_state() {
        state.handle_attachment_memory_pressure(critical != 0);
    }
}

/// Keeps the newest network transition, even one that arrives before the host
/// runs, and applies it once there is a runtime.
fn submit_network(network_type: &str, sequence: u64) {
    let Some(network_type) = NetworkType::parse(network_type) else {
        tracing::warn!(
            reason = "invalid_native_network_type",
            "ignored invalid native network transition"
        );
        return;
    };
    if sequence == 0 || !accept_monotonic_sequence(&LAST_NETWORK_SEQUENCE, sequence) {
        return;
    }
    let state = installed_state();
    if let Ok(mut pending) = PENDING_NETWORK.lock()
        && pending
            .as_ref()
            .is_none_or(|pending| sequence > pending.sequence)
    {
        *pending = Some(PendingNetwork {
            sequence,
            network_type,
            transition: state.as_ref().map(|state| state.begin_network_transition()),
        });
    }
    if state.is_some() {
        ensure_network_worker();
    }
}

fn ensure_network_worker() {
    if NETWORK_WORKER_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = spawn(async move {
        loop {
            let pending = PENDING_NETWORK
                .lock()
                .ok()
                .and_then(|mut pending| pending.take());
            let Some(mut pending) = pending else {
                NETWORK_WORKER_RUNNING.store(false, Ordering::Release);
                // Close the hand-off race with a callback that arrived between
                // the empty read and clearing the running flag.
                let has_pending = PENDING_NETWORK
                    .lock()
                    .is_ok_and(|pending| pending.is_some());
                if has_pending
                    && NETWORK_WORKER_RUNNING
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                return;
            };
            let Some(state) = installed_state() else {
                if let Ok(mut slot) = PENDING_NETWORK.lock() {
                    *slot = Some(pending);
                }
                NETWORK_WORKER_RUNNING.store(false, Ordering::Release);
                return;
            };
            let transition = pending
                .transition
                .take()
                .unwrap_or_else(|| state.begin_network_transition());
            if ratspeak_host::commands::interfaces::apply_network_type_change_transition(
                state,
                pending.network_type.as_str().to_string(),
                transition,
            )
            .await
            .is_err()
            {
                tracing::warn!(
                    reason = "native_network_apply_failed",
                    "native network transition could not be applied"
                );
            }
        }
    });
    if !spawned {
        NETWORK_WORKER_RUNNING.store(false, Ordering::Release);
    }
}
