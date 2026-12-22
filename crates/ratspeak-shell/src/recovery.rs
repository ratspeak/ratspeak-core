//! Opening an encrypted profile whose device key is gone, from an app's
//! window: a phone's does it in its own process, a computer's through
//! `ratspeakd --recover`, whose keystore item it becomes.

use std::path::Path;

use ratspeak_ipc_client::api::Secret;

use crate::ShellError;

/// The page's error for a refusal: its code is `RecoverError::reason`'s name.
pub fn refused(reason: &str) -> ShellError {
    let (code, message) = match reason {
        "not_a_key" => (
            "not_a_key",
            "That isn't a recovery phrase or an identity's key",
        ),
        "backup_pin" => ("backup_pin", "That PIN doesn't open this backup"),
        "no_such_identity" => (
            "no_such_identity",
            "No identity here has this phrase or key",
        ),
        "keystore_unavailable" => (
            "keystore_unavailable",
            "This device's keystore didn't answer",
        ),
        "busy" => ("busy", "Something else is using this data"),
        _ => ("recover_failed", "This data couldn't be opened"),
    };
    ShellError::new(code, message)
}

/// Open the profile at `data_root` in this process, blocking. No host may
/// serve it.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn recover_here(
    data_root: &Path,
    secret: &Secret,
    pin: Option<&Secret>,
) -> Result<(), ShellError> {
    ratspeak_vault::recovery::recover(
        data_root,
        secret.expose(),
        pin.map(Secret::expose),
        ratspeak_vault::opened::KeystoreChoice::for_apps(),
    )
    .map_err(|error| refused(error.reason()))?;
    let _ = ratspeak_ipc_client::owner::remove_failure(data_root);
    Ok(())
}

/// [`recover_here`], off the async threads.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub async fn recover(
    data_root: &Path,
    secret: Secret,
    pin: Option<Secret>,
) -> Result<(), ShellError> {
    let root = data_root.to_owned();
    tauri::async_runtime::spawn_blocking(move || recover_here(&root, &secret, pin.as_ref()))
        .await
        .map_err(|_| refused("failed"))?
}

/// Delete the profile at `data_root`, which nothing here opens, blocking. No
/// host may serve it.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn start_over_here(data_root: &Path) -> Result<(), ShellError> {
    ratspeak_vault::recovery::start_over(data_root).map_err(|error| refused(error.reason()))?;
    let _ = ratspeak_ipc_client::owner::remove_failure(data_root);
    Ok(())
}

/// [`start_over_here`], off the async threads.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub async fn start_over(data_root: &Path) -> Result<(), ShellError> {
    let root = data_root.to_owned();
    tauri::async_runtime::spawn_blocking(move || start_over_here(&root))
        .await
        .map_err(|_| refused("failed"))?
}

/// Open the profile at `data_root` with its passcode in this process,
/// blocking, for the host that starts next. No host may serve it.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn unlock_here(data_root: &Path, passcode: &Secret) -> Result<(), ShellError> {
    ratspeak_vault::recovery::unlock(data_root, passcode.expose())
        .map_err(|error| ShellError::new(error.reason(), error.words()))?;
    let _ = ratspeak_ipc_client::owner::remove_failure(data_root);
    Ok(())
}

/// [`unlock_here`], off the async threads.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub async fn unlock(data_root: &Path, passcode: Secret) -> Result<(), ShellError> {
    let root = data_root.to_owned();
    tauri::async_runtime::spawn_blocking(move || unlock_here(&root, &passcode))
        .await
        .map_err(|_| refused("failed"))?
}

/// Whether the profile at `data_root`, whose key was missing, opens by now:
/// iCloud Keychain can bring it minutes after a new iPhone's first launch.
#[cfg(target_os = "ios")]
pub async fn key_arrived(data_root: &Path) -> bool {
    let root = data_root.to_owned();
    tauri::async_runtime::spawn_blocking(move || ratspeak_vault::recovery::opens(&root))
        .await
        .unwrap_or(false)
}

/// Open the profile at `data_root` with `binary`, a `ratspeakd`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn recover(
    binary: &Path,
    data_root: &Path,
    secret: Secret,
    pin: Option<Secret>,
) -> Result<(), ShellError> {
    #[derive(serde::Serialize)]
    struct Request {
        secret: Secret,
        pin: Option<Secret>,
    }
    let request = serde_json::to_string(&Request { secret, pin })
        .map(Secret::new)
        .map_err(|_| refused("failed"))?;
    ask(binary, data_root, request).await
}

/// Open the profile at `data_root` with its passcode, with `binary`, for the
/// host that starts next.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn unlock(binary: &Path, data_root: &Path, passcode: Secret) -> Result<(), ShellError> {
    #[derive(serde::Serialize)]
    struct Request {
        passcode: Secret,
    }
    let request = serde_json::to_string(&Request { passcode })
        .map(Secret::new)
        .map_err(|_| refused("failed"))?;
    ask(binary, data_root, request).await
}

/// Delete the profile at `data_root`, which nothing here opens, with `binary`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn start_over(binary: &Path, data_root: &Path) -> Result<(), ShellError> {
    ask(binary, data_root, Secret::new(r#"{"start_over":true}"#)).await
}

/// The request goes over a pipe, never in an argument other programs could read.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn ask(binary: &Path, data_root: &Path, request: Secret) -> Result<(), ShellError> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    #[derive(serde::Deserialize)]
    struct Answer {
        ok: bool,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        message: Option<String>,
    }
    let failed = |_| refused("failed");
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--recover")
        .arg("--data-dir")
        .arg(data_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(failed)?;
    let mut stdin = child.stdin.take().ok_or_else(|| refused("failed"))?;
    stdin
        .write_all(request.expose().as_bytes())
        .await
        .map_err(failed)?;
    drop(stdin);
    let output = child.wait_with_output().await.map_err(failed)?;
    match serde_json::from_slice(&output.stdout) {
        Ok(Answer { ok: true, .. }) => Ok(()),
        Ok(Answer {
            reason: Some(reason),
            message: Some(message),
            ..
        }) => Err(ShellError::new(reason, message)),
        Ok(Answer { reason, .. }) => Err(refused(reason.as_deref().unwrap_or_default())),
        Err(_) => Err(refused("failed")),
    }
}
