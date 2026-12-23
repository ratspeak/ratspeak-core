//! Android: Ratspeak Core's service as this window's process sees it,
//! through `RatspeakHostClient` (its binder). The network's own window reaches
//! the host over the socket file; any other app's window gets each connection
//! as one end of a socket pair from the binder. Calls still go over that
//! connection; this only connects, starts, stops and reports why none serves.

use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use ratspeak_ipc_client::Endpoint;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::Blocked;
use crate::android_failure::{FAILED, blocked_by, parse_failure};

const CLIENT_CLASS: &str = "org.ratspeak.android.RatspeakHostClient";
const NETWORK_PACKAGE: &str = "org.ratspeak.core";

static CLASS_LOADER: OnceLock<GlobalRef> = OnceLock::new();
static VM: OnceLock<jni::JavaVM> = OnceLock::new();
static APP_WATCHES: AtomicBool = AtomicBool::new(false);

/// The app says why no host serves itself (Ratspeak while it may run its own
/// host): the shell's lock watch leaves the gate alone.
pub fn set_app_watches(on: bool) {
    APP_WATCHES.store(on, Ordering::Release);
}

pub(crate) fn app_watches() -> bool {
    APP_WATCHES.load(Ordering::Acquire)
}

/// Each window's library hands over its JavaVM from its own `JNI_OnLoad`:
/// Tauri sets up no `ndk_context` in these processes.
pub fn set_java_vm(vm: jni::JavaVM) {
    // SAFETY: the process's one VM, which lives as long as it does.
    if let Ok(keystores) = unsafe { jni::JavaVM::from_raw(vm.get_java_vm_pointer()) } {
        ratspeak_vault::native::set_java_vm(keystores);
    }
    let _ = VM.set(vm);
}

/// Where this window's link connects: the socket file inside the network's own
/// package, else a connection the network's binder hands over.
pub(crate) fn endpoint(data_root: &Path) -> Endpoint {
    if own_package().as_deref() == Some(NETWORK_PACKAGE) {
        return Endpoint::for_data_root(data_root);
    }
    ratspeak_ipc_client::set_handoff_connector(Box::new(open_connection));
    Endpoint::Handoff
}

/// One host connection from `RatspeakHostClient.openConnection()`, which waits
/// briefly for the binder; the link calls this on a blocking thread. An app
/// that installs its own hand-off connector reaches Ratspeak Core through it.
pub fn open_connection() -> io::Result<OwnedFd> {
    let fd = with_client(|env, class| {
        env.call_static_method(class, "openConnection", "()I", &[])?
            .i()
    })
    .unwrap_or(-1);
    if fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Ratspeak Core is not serving",
        ));
    }
    // SAFETY: `openConnection` detached this descriptor for its caller to own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn own_package() -> Option<String> {
    let env = VM.get()?.attach_current_thread().ok()?;
    let name = (|| {
        let app = application(&env)?;
        let name = env
            .call_method(app, "getPackageName", "()Ljava/lang/String;", &[])?
            .l()?;
        Ok::<_, jni::errors::Error>(String::from(env.get_string(JString::from(name))?))
    })();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    name.ok()
}

/// Why no host serves, as the service reports it; `None` while it may still.
pub fn blocked() -> Option<Blocked> {
    let (state, reason) = service_state()?;
    if state == UNKNOWN {
        // A stopped service ends itself before a binding can ask it; its provider still knows.
        return with_client(|env, class| {
            env.call_static_method(class, "stoppedByPerson", "()I", &[])?
                .i()
        })
        .filter(|answer| *answer == 1)
        .map(|_| Blocked::Stopped);
    }
    blocked_by(state, reason.as_deref())
}

/// `RatspeakCore.UNKNOWN`: no state from the service yet.
const UNKNOWN: i32 = -1;

/// What a failed start says it needs: its reason and, for `no_space`, the
/// bytes to free (`no_space:<bytes>`).
pub fn failure() -> Option<(String, Option<u64>)> {
    let (state, reason) = service_state()?;
    if state != FAILED {
        return None;
    }
    reason.as_deref().map(parse_failure)
}

fn service_state() -> Option<(i32, Option<String>)> {
    with_client(|env, class| {
        let state = env
            .call_static_method(class, "currentState", "()I", &[])?
            .i()?;
        let reason = env
            .call_static_method(class, "currentFailure", "()Ljava/lang/String;", &[])?
            .l()?;
        let reason = if reason.is_null() {
            None
        } else {
            Some(String::from(env.get_string(JString::from(reason))?))
        };
        Ok((state, reason))
    })
}

pub fn start() -> bool {
    with_client(|env, class| env.call_static_method(class, "start", "()Z", &[])?.z())
        .unwrap_or(false)
}

pub fn restart() -> bool {
    with_client(|env, class| env.call_static_method(class, "restart", "()Z", &[])?.z())
        .unwrap_or(false)
}

pub fn stop() -> bool {
    with_client(|env, class| env.call_static_method(class, "stop", "()Z", &[])?.z())
        .unwrap_or(false)
}

/// Start at boot as the service reads it, `None` where it cannot be read.
pub fn start_at_boot() -> Option<bool> {
    with_client(|env, class| {
        let app = application(env)?;
        env.call_static_method(
            class,
            "startAtBoot",
            "(Landroid/content/Context;)Z",
            &[JValue::Object(app)],
        )?
        .z()
    })
}

/// Sets start at boot; answers the state that holds after.
pub fn set_start_at_boot(on: bool) -> Option<bool> {
    with_client(|env, class| {
        let app = application(env)?;
        env.call_static_method(
            class,
            "setStartAtBoot",
            "(Landroid/content/Context;Z)Z",
            &[JValue::Object(app), JValue::Bool(on.into())],
        )?
        .z()
    })
}

/// A static `int method(Context)` of this app's `class`, with the
/// application context; `None` when it could not be called. For the app's own
/// classes, e.g. Ratspeak Core's first run asking what Ratspeak holds.
pub fn static_int_with_context(class: &str, method: &str) -> Option<i32> {
    with_class(class, |env, class| {
        let app = application(env)?;
        env.call_static_method(
            class,
            method,
            "(Landroid/content/Context;)I",
            &[JValue::Object(app)],
        )?
        .i()
    })
}

/// A static `String method(Context)`; `None` for null too.
pub(crate) fn static_string_with_context(class: &str, method: &str) -> Option<String> {
    with_class(class, |env, class| {
        let app = application(env)?;
        let answer = env
            .call_static_method(
                class,
                method,
                "(Landroid/content/Context;)Ljava/lang/String;",
                &[JValue::Object(app)],
            )?
            .l()?;
        if answer.is_null() {
            return Ok(None);
        }
        Ok(Some(env.get_string(JString::from(answer))?.into()))
    })
    .flatten()
}

const BIOMETRY_CLASS: &str = "org.ratspeak.core.client.RatspeakBiometry";

/// A static `String method(Context[, byte[]])` of the prompt's class.
pub(crate) fn biometry(method: &str, proof: Option<&[u8]>) -> Option<String> {
    with_class(BIOMETRY_CLASS, |env, class| {
        let app = application(env)?;
        let answer = match proof {
            Some(proof) => {
                let proof = env.byte_array_from_slice(proof)?;
                let proof = JObject::from(proof);
                env.call_static_method(
                    class,
                    method,
                    "(Landroid/content/Context;[B)Ljava/lang/String;",
                    &[JValue::Object(app), JValue::Object(proof)],
                )?
            }
            None => env.call_static_method(
                class,
                method,
                "(Landroid/content/Context;)Ljava/lang/String;",
                &[JValue::Object(app)],
            )?,
        }
        .l()?;
        if answer.is_null() {
            return Err(jni::errors::Error::NullPtr("no answer"));
        }
        Ok(String::from(env.get_string(JString::from(answer))?))
    })
}

pub(crate) fn cover_in_switcher(on: bool) {
    with_class(BIOMETRY_CLASS, |env, class| {
        let app = application(env)?;
        env.call_static_method(
            class,
            "coverInSwitcher",
            "(Landroid/content/Context;Z)V",
            &[JValue::Object(app), JValue::Bool(on.into())],
        )
        .map(drop)
    });
}

fn with_client<T>(call: impl FnOnce(&JNIEnv, JClass) -> jni::errors::Result<T>) -> Option<T> {
    with_class(CLIENT_CLASS, call)
}

fn with_class<T>(
    name: &str,
    call: impl FnOnce(&JNIEnv, JClass) -> jni::errors::Result<T>,
) -> Option<T> {
    let env = VM.get()?.attach_current_thread().ok()?;
    let result = (|| {
        let class = find_class(&env, name)?;
        call(&env, class)
    })();
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    result.ok()
}

fn application<'a>(env: &'a JNIEnv) -> jni::errors::Result<JObject<'a>> {
    let thread = env.find_class("android/app/ActivityThread")?;
    env.call_static_method(
        thread,
        "currentApplication",
        "()Landroid/app/Application;",
        &[],
    )?
    .l()
}

/// Through the application's class loader: a native thread's own sees only
/// the system classes.
fn find_class<'a>(env: &'a JNIEnv, name: &str) -> jni::errors::Result<JClass<'a>> {
    if CLASS_LOADER.get().is_none() {
        let app = application(env)?;
        let loader = env
            .call_method(app, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let _ = CLASS_LOADER.set(env.new_global_ref(loader)?);
    }
    let Some(loader) = CLASS_LOADER.get() else {
        return Err(jni::errors::Error::NullPtr("class loader"));
    };
    let name = env.new_string(name)?;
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
