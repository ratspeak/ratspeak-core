//! A PIN-protected backup made on a computer costs more memory to open than
//! the packet tunnel has, so this app opens it and hands the host the same
//! backup at a phone's cost.

use ratspeak_vault::{VaultError, backup::reseal_for_host};
use serde_json::Value;

use crate::ShellError;

const IMPORTS: [&str; 2] = [
    "api_import_identity_base64",
    "api_preview_identity_import_base64",
];

pub async fn fit(name: &str, mut args: Value) -> Result<Value, ShellError> {
    if !IMPORTS.contains(&name) {
        return Ok(args);
    }
    let text = |field: &str| args["args"][field].as_str().map(str::to_owned);
    let (Some(key), Some(passcode)) = (text("key"), text("passcode")) else {
        return Ok(args);
    };
    let (key, passcode) = (
        zeroize::Zeroizing::new(key),
        zeroize::Zeroizing::new(passcode),
    );
    let resealed = tokio::task::spawn_blocking(move || reseal_for_host(&key, &passcode))
        .await
        .map_err(|_| ShellError::internal("the backup was not read"))?
        .map_err(|error| match error {
            VaultError::Auth => ShellError::new(
                "bad_request",
                "Incorrect backup PIN or corrupt identity backup",
            ),
            other => ShellError::new("bad_request", other.to_string()),
        })?;
    if let Some(resealed) = resealed {
        args["args"]["key"] = Value::String(resealed.to_string());
    }
    Ok(args)
}
