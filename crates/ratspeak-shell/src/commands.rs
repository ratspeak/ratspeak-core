//! Commands every app registers. Everything else the WebView calls reaches the
//! host through `host_call`; the host's registry decides what may run.

use ratspeak_ipc_client::{CallReply, HostState};
use serde_json::{Value, json};
use tauri::ipc::Response;
use tauri::{AppHandle, State};

use crate::{Shell, ShellError};

/// Forward one command to the host. JSON replies stay JSON, attachment chunks
/// stay raw bytes, and errors keep their `{code, message}`.
#[tauri::command]
pub async fn host_call(
    shell: State<'_, Shell>,
    name: String,
    args: Option<Value>,
) -> Result<Response, ShellError> {
    // The link owns visibility so it can tell a restarted host again.
    if name == "api_set_foreground" {
        let foreground = args
            .as_ref()
            .and_then(|args| args["args"]["foreground"].as_bool())
            .unwrap_or(true);
        shell.link.set_visibility(foreground);
        return Ok(Response::new(
            json!({ "foreground": foreground }).to_string(),
        ));
    }
    let args = args.unwrap_or(Value::Null);
    #[cfg(target_os = "ios")]
    let args = crate::ios_backup::fit(&name, args).await?;
    #[cfg(target_os = "ios")]
    let reply = crate::ios_passcodes::call(&shell.link, &name, args).await;
    #[cfg(not(target_os = "ios"))]
    let reply = shell.link.call(&name, args).await;
    log_call(&name, reply.as_ref().err().map(|error| error.code.as_str()));
    match reply? {
        CallReply::Json(value) => serde_json::to_string(&value)
            .map(Response::new)
            .map_err(|error| ShellError::internal(error.to_string())),
        CallReply::Binary(bytes) => Ok(Response::new(bytes)),
    }
}

/// A call's controls are logged as they reach the host, and every failed call,
/// by name and code, so a device capture shows where a tap went.
const LOGGED_CALLS: &[&str] = &[
    "voice_call",
    "voice_answer",
    "voice_reject",
    "voice_hangup",
    "voice_set_microphone_muted",
    "voice_restart_speaker",
];

fn log_call(name: &str, failed: Option<&str>) {
    let control = LOGGED_CALLS.contains(&name);
    match failed {
        Some(code) if control => {
            tracing::warn!(
                reason = "host_call_failed",
                call = name,
                code,
                "host call failed"
            );
        }
        Some(code) => tracing::info!(
            reason = "host_call_failed",
            call = name,
            code,
            "host call failed"
        ),
        None if control => tracing::info!(call = name, "host call"),
        None => {}
    }
}

/// This app's own name and version. The host reports Ratspeak Core's through
/// `api_version`; the messenger's differs, since each app has its own.
#[tauri::command]
pub fn app_info(app: AppHandle, shell: State<'_, Shell>) -> Value {
    json!({
        "name": crate::app_name(&app),
        "version": shell.version,
    })
}

/// Try the host again now instead of at the next retry, e.g. once the other
/// app has been updated.
#[tauri::command]
pub fn host_reconnect(shell: State<'_, Shell>) {
    shell.link.reconnect_now();
}

/// The link's state, with the identity read fresh from the host when ready.
#[tauri::command]
pub async fn host_state(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    let state = shell.link.state();
    let mut value = shell.state_json();
    if matches!(state, HostState::Ready { .. })
        && let Ok(CallReply::Json(info)) = shell.link.call("host_info", Value::Null).await
    {
        value["identity"] = info["identity"].clone();
    }
    Ok(value)
}
