//! The first-run agreement an app's user accepted: each document's version
//! (its effective date) and when. Kept in the app's own preferences, so it
//! answers before any host runs. Each app keeps its own, and can read the
//! other's: the two show the same documents, so what someone accepted in one
//! is not asked again in the other.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tauri::AppHandle;

use crate::{ShellError, preferences};

pub const PREFERENCE: &str = ratspeak_common::agreement::PREFERENCE;
const MAX_DOCUMENTS: usize = 8;
/// When this app's acceptance was last forgotten; the other app's from before
/// then no longer counts here.
const FORGOTTEN: &str = "agreement_forgotten";

/// The stored acceptance, or null when this app has none.
pub fn stored(preferences: &Value) -> Value {
    if ratspeak_common::agreement::accepted(preferences) {
        preferences[PREFERENCE].clone()
    } else {
        Value::Null
    }
}

/// A desktop's Ratspeak: whether Ratspeak Core's own agreement is accepted,
/// as Core's window saved it in its app folder. Before it no Core host runs,
/// so Ratspeak opens Core's window on it.
pub fn core_accepted() -> bool {
    ratspeak_ipc_client::core_app_dir()
        .is_some_and(|dir| ratspeak_common::agreement::accepted_in(&dir))
}

fn document_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// An effective date, `YYYY-MM-DD`, which orders as text.
fn version(value: &str) -> bool {
    value.len() == 10
        && value.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// What an acceptance stores: the version of every document the person viewed, and when.
pub fn record(documents: &Value, at: u64) -> Result<Value, ShellError> {
    let documents = documents
        .as_object()
        .filter(|documents| (1..=MAX_DOCUMENTS).contains(&documents.len()))
        .ok_or_else(|| ShellError::bad_request("An agreement names one to eight documents"))?;
    for (id, value) in documents {
        if !document_id(id) || !value.as_str().is_some_and(version) {
            return Err(ShellError::bad_request(format!(
                "Unknown document or version: {id}"
            )));
        }
    }
    Ok(json!({ "documents": documents, "at": at }))
}

/// The other app's acceptance as this one may use it: whole, and from after
/// this app last forgot its own.
fn counted(preferences: &Value, theirs: Value) -> Value {
    let Some(at) = theirs["at"].as_u64() else {
        return Value::Null;
    };
    let forgotten = preferences[FORGOTTEN].as_u64();
    match record(&theirs["documents"], at) {
        Ok(theirs) if forgotten.is_none_or(|forgotten| at > forgotten) => theirs,
        _ => Value::Null,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// This app's acceptance, and what the other app holds (`elsewhere`), each
/// null when there is none.
#[tauri::command]
pub async fn agreement_state(app: AppHandle) -> Value {
    let state = tauri::async_runtime::spawn_blocking(move || {
        let preferences = preferences::read(&app);
        let accepted = stored(&preferences);
        other::publish(&app, &accepted);
        let elsewhere =
            other::read(&app).map_or(Value::Null, |theirs| counted(&preferences, theirs));
        json!({ "accepted": accepted, "elsewhere": elsewhere })
    });
    state
        .await
        .unwrap_or_else(|_| json!({ "accepted": null, "elsewhere": null }))
}

#[tauri::command]
pub fn accept_agreement(app: AppHandle, documents: Value) -> Result<Value, ShellError> {
    let accepted = record(&documents, now())?;
    preferences::write(&app, PREFERENCE, accepted.clone())?;
    other::publish(&app, &accepted);
    Ok(json!({ "accepted": accepted }))
}

/// Delete everything: the next run asks again, as a fresh install does.
#[tauri::command]
pub fn forget_agreement(app: AppHandle) -> Result<(), ShellError> {
    preferences::write(&app, PREFERENCE, Value::Null)?;
    preferences::write(&app, FORGOTTEN, now().into())?;
    other::publish(&app, &Value::Null);
    Ok(())
}

/// The other app's acceptance on a desktop: its own preferences, beside ours.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod other {
    use std::path::{Path, PathBuf};

    use ratspeak_ipc_client::{CORE_IDENTIFIER, DATA_IDENTIFIER};
    use serde_json::Value;
    use tauri::{AppHandle, Manager};

    use crate::preferences;

    /// The two apps' folders sit side by side, each under its identifier.
    pub(super) fn preferences_of(ours: &Path) -> Option<PathBuf> {
        let theirs = if ours.file_name()? == CORE_IDENTIFIER {
            DATA_IDENTIFIER
        } else {
            CORE_IDENTIFIER
        };
        Some(ours.with_file_name(theirs).join(preferences::FILE))
    }

    pub(super) fn read(app: &AppHandle) -> Option<Value> {
        let path = preferences_of(&app.path().app_data_dir().ok()?)?;
        Some(super::stored(&preferences::read_file(Some(&path))))
    }

    pub(super) fn publish(_app: &AppHandle, _accepted: &Value) {}
}

/// iOS: each app's folder is its own, so each leaves a copy in the App Group.
#[cfg(target_os = "ios")]
mod other {
    use serde_json::Value;
    use tauri::AppHandle;

    use crate::ios_group;

    const CORE: &str = "org.ratspeak.core";

    fn is_core(app: &AppHandle) -> bool {
        app.config().identifier == CORE
    }

    pub(super) fn read(app: &AppHandle) -> Option<Value> {
        ios_group::paths()?.read_agreement(!is_core(app))
    }

    pub(super) fn publish(app: &AppHandle, accepted: &Value) {
        let Some(paths) = ios_group::paths() else {
            return;
        };
        if let Err(error) = paths.write_agreement(is_core(app), accepted) {
            tracing::warn!(kind = ?error.kind(), "the other app cannot read this agreement");
        }
    }
}

/// Android: each app answers the other, if its signer is trusted, through its
/// agreement provider.
#[cfg(target_os = "android")]
mod other {
    use serde_json::Value;
    use tauri::AppHandle;

    pub(super) fn read(_app: &AppHandle) -> Option<Value> {
        let text = crate::android_host::static_string_with_context(
            "org.ratspeak.core.client.RatspeakAgreement",
            "elsewhere",
        )?;
        serde_json::from_str(&text).ok()
    }

    pub(super) fn publish(_app: &AppHandle, _accepted: &Value) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_acceptance_keeps_each_documents_version_and_refuses_anything_else() {
        let documents = json!({ "terms": "2026-08-15", "privacy": "2026-11-21" });
        assert_eq!(
            record(&documents, 7).unwrap(),
            json!({ "documents": documents, "at": 7 })
        );
        for bad in [
            json!({}),
            json!([]),
            json!({ "Terms": "2026-08-15" }),
            json!({ "terms": "2026-8-15" }),
            json!({ "terms": "2026/08/15" }),
            json!({ "terms": 20260815 }),
            json!({ "a": "2026-08-15", "b": "2026-08-15", "c": "2026-08-15", "d": "2026-08-15",
                    "e": "2026-08-15", "f": "2026-08-15", "g": "2026-08-15", "h": "2026-08-15",
                    "i": "2026-08-15" }),
        ] {
            assert_eq!(record(&bad, 0).unwrap_err().code, "bad_request", "{bad}");
        }
    }

    #[test]
    fn only_a_record_with_documents_reads_as_accepted() {
        let accepted = json!({ "documents": { "terms": "2026-08-15" }, "at": 1 });
        assert_eq!(
            stored(&json!({ "agreement": accepted.clone(), "tray_icon": true })),
            accepted
        );
        assert_eq!(stored(&json!({})), Value::Null);
        assert_eq!(stored(&json!({ "agreement": true })), Value::Null);
        assert_eq!(stored(&json!({ "agreement": { "at": 1 } })), Value::Null);
    }

    #[test]
    fn the_other_apps_acceptance_counts_unless_this_app_forgot_its_own_since() {
        let theirs = json!({ "documents": { "terms": "2026-08-15" }, "at": 20 });
        assert_eq!(counted(&json!({}), theirs.clone()), theirs);
        assert_eq!(counted(&json!({ FORGOTTEN: 19 }), theirs.clone()), theirs);
        assert_eq!(counted(&json!({ FORGOTTEN: 20 }), theirs), Value::Null);
        for none in [
            Value::Null,
            json!({ "documents": { "terms": "2026-08-15" } }),
            json!({ "documents": { "terms": "soon" }, "at": 20 }),
            json!({ "documents": {}, "at": 20 }),
        ] {
            assert_eq!(counted(&json!({}), none), Value::Null);
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn each_app_reads_the_folder_beside_its_own() {
        use std::path::Path;
        let data = Path::new("data");
        assert_eq!(
            other::preferences_of(&data.join("org.ratspeak.core")).unwrap(),
            data.join("org.ratspeak.desktop").join(preferences::FILE)
        );
        assert_eq!(
            other::preferences_of(&data.join("org.ratspeak.desktop")).unwrap(),
            data.join("org.ratspeak.core").join(preferences::FILE)
        );
    }

    #[test]
    fn a_forgotten_acceptance_reads_as_none_and_keeps_the_other_preferences() {
        let dir = std::env::temp_dir().join(format!(
            "ratspeak-shell-agreement-forget-{}",
            std::process::id()
        ));
        let path = dir.join(preferences::FILE);
        preferences::write_file(&path, "tray_icon", json!(false)).unwrap();
        let accepted = record(&json!({ "data": "2026-11-21" }), 9).unwrap();
        preferences::write_file(&path, PREFERENCE, accepted).unwrap();
        preferences::write_file(&path, PREFERENCE, Value::Null).unwrap();
        let read = preferences::read_file(Some(&path));
        assert_eq!(stored(&read), Value::Null);
        assert!(!ratspeak_common::agreement::accepted(&read));
        assert_eq!(read["tray_icon"], json!(false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_acceptance_is_written_beside_the_other_preferences() {
        let dir =
            std::env::temp_dir().join(format!("ratspeak-shell-agreement-{}", std::process::id()));
        let path = dir.join(preferences::FILE);
        preferences::write_file(&path, "tray_icon", json!(false)).unwrap();
        let accepted = record(&json!({ "data": "2026-11-21" }), 9).unwrap();
        preferences::write_file(&path, PREFERENCE, accepted.clone()).unwrap();
        let read = preferences::read_file(Some(&path));
        assert_eq!(stored(&read), accepted);
        assert_eq!(read["tray_icon"], json!(false));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
