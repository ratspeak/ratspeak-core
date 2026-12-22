//! Identity loads, switches and removals with real runtimes, driven through
//! the host's dispatcher. Reticulum runs with no interfaces and shares no
//! instance. Runtimes take process-wide locks, so these tests live in their
//! own binary and run one at a time.

use std::sync::{Arc, Mutex};

use ratspeak_common::EmitError;
use ratspeak_host::{Reply, config::DashboardConfig, db, dispatch, state::AppState};
use serde_json::{Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Recorder(Mutex<Vec<(String, Value)>>);

impl ratspeak_common::Emitter for Recorder {
    fn try_emit(&self, event: &str, payload: Value) -> Result<(), EmitError> {
        self.0.lock().unwrap().push((event.to_owned(), payload));
        Ok(())
    }
}

impl Recorder {
    fn last(&self, name: &str) -> Option<Value> {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .rev()
            .find(|(event, _)| event == name)
            .map(|(_, payload)| payload.clone())
    }
}

struct Fixture {
    state: Arc<AppState>,
    recorder: Arc<Recorder>,
    runtime: tokio::runtime::Runtime,
    _root: tempfile::TempDir,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let data_root = root.path().to_path_buf();
        ratspeak_runtime::lxmf::initialize_storage_namespace(&data_root).unwrap();
        let rns_dir = data_root.join("rns");
        std::fs::create_dir_all(&rns_dir).unwrap();
        std::fs::write(
            rns_dir.join("config"),
            "[reticulum]\nshare_instance = No\nenable_transport = No\n\n[stamps]\ndestination_value = 8\ndestination_cost = 6\n\n[interfaces]\n",
        )
        .unwrap();
        let config = DashboardConfig {
            data_root: data_root.clone(),
            data_dir: data_root.join(".ratspeak"),
            rns_config_dir: rns_dir,
            rns_config_dir_overridden: true,
            max_log_entries: 20,
        };
        let pool = db::init_pool(&data_root).unwrap();
        db::init_schema(&pool).unwrap();
        let recorder = Arc::new(Recorder::default());
        let state = Arc::new(AppState::new(
            config,
            pool,
            Arc::clone(&recorder) as Arc<dyn ratspeak_common::Emitter>,
        ));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        Self {
            state,
            recorder,
            runtime,
            _root: root,
            _serial: serial,
        }
    }

    fn invoke(&self, name: &str, args: Value) -> Result<Value, (String, String)> {
        self.runtime
            .block_on(dispatch(Arc::clone(&self.state), name, args))
            .map(|reply| match reply {
                Reply::Json(value) | Reply::Held(value, _) => value,
                Reply::Binary(_) => panic!("{name} answered in bytes"),
            })
            .map_err(|error| (error.code.to_string(), error.message))
    }

    /// A plain identity on disk and in the identity table, never activated.
    fn import(&self, nickname: &str) -> String {
        let key = rns_identity::identity::Identity::new()
            .get_private_key()
            .unwrap()
            .to_vec();
        ratspeak_runtime::lxmf::LxmfManager::import_identity_to_data_dir(
            &self.state.config.data_dir,
            &key,
            nickname,
            &self.state.db,
        )
        .unwrap()
        .0
    }

    /// Start whichever identity is active, as the host does at launch.
    fn launch(&self) {
        self.runtime.block_on(ratspeak_runtime::init_rns_lxmf(
            Arc::clone(&self.state),
            self.state.config.data_root.clone(),
        ));
    }

    fn start(&self, identity: &str) {
        db::set_active_identity(&self.state.db, identity).unwrap();
        self.launch();
        assert_eq!(self.loaded().as_deref(), Some(identity));
    }

    fn profile(&self, identity: &str) -> std::path::PathBuf {
        self.state.config.data_dir.join("identities").join(identity)
    }

    fn active(&self) -> Option<String> {
        db::get_active_identity(&self.state.db)
            .unwrap()
            .map(|row| row.hash)
    }

    fn loaded(&self) -> Option<String> {
        self.state
            .lxmf
            .lock()
            .unwrap()
            .as_ref()
            .map(|mgr| mgr.identity_hash.clone())
    }

    fn running(&self) -> bool {
        self.state.rns.read().unwrap().is_some()
    }

    fn set_last_used(&self, identity: &str, at: f64) {
        self.state
            .db
            .get()
            .unwrap()
            .execute(
                "UPDATE identities SET last_used = ?1 WHERE hash = ?2",
                rusqlite::params![at, identity],
            )
            .unwrap();
    }

    /// H: a hardware identity on disk and in the identity table.
    fn hardware(&self) -> String {
        let h = "cccccccccccccccccccccccccccccccc".to_string();
        std::fs::create_dir_all(self.profile(&h)).unwrap();
        std::fs::write(self.profile(&h).join("identity.hwid"), b"{}").unwrap();
        db::save_identity(
            &self.state.db,
            &h,
            "dddddddddddddddddddddddddddddddd",
            "H",
            "H",
        );
        h
    }

    fn last_used(&self, identity: &str) -> Option<f64> {
        db::get_identity(&self.state.db, identity)
            .unwrap()
            .last_used
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self
            .runtime
            .block_on(ratspeak_runtime::shutdown_rns_lxmf(&self.state));
    }
}

/// `identity`'s key loads, but its ratchet store cannot open.
fn break_ratchets(f: &Fixture, identity: &str) {
    let ratchets = f.profile(identity).join("ratchets");
    std::fs::remove_dir_all(&ratchets).unwrap();
    std::fs::write(&ratchets, b"not a directory").unwrap();
}

// A plain identity that cannot load ends its start in an error: the network
// never runs without it, as if the app were ready.
#[test]
fn a_plain_identity_that_cannot_load_ends_its_start_in_an_error() {
    let f = Fixture::new();
    let s = f.import("S");
    break_ratchets(&f, &s);
    db::set_active_identity(&f.state.db, &s).unwrap();

    f.launch();

    assert!(f.loaded().is_none());
    assert_eq!(f.state.get_startup_stage(), "error");
    assert!(!f.running(), "the network ran without its identity");
}

// A switch to an identity that cannot load does not count as its use, so it
// never becomes the one a later start without an active identity opens.
#[test]
fn a_switch_to_an_identity_that_cannot_load_is_not_counted_as_its_use() {
    let f = Fixture::new();
    let a = f.import("A");
    let s = f.import("S");
    f.start(&a);
    break_ratchets(&f, &s);
    let unused = f.last_used(&s);

    let result = f.invoke("switch_identity", json!({ "hash": s }));

    assert!(result.is_err());
    assert_eq!(f.active().as_deref(), Some(a.as_str()));
    assert_eq!(f.loaded().as_deref(), Some(a.as_str()));
    assert_eq!(f.last_used(&s), unused);
    assert!(f.recorder.last("identity_switch_failed").is_some());
}

// A switch that opens its identity counts as its use.
#[test]
fn a_switch_that_opens_its_identity_counts_as_its_use() {
    let f = Fixture::new();
    let a = f.import("A");
    let b = f.import("B");
    f.start(&a);
    let before = f.last_used(&b);

    f.invoke("switch_identity", json!({ "hash": b })).unwrap();

    assert_eq!(f.loaded().as_deref(), Some(b.as_str()));
    assert!(
        f.last_used(&b) > before,
        "{:?} after {before:?}",
        f.last_used(&b)
    );
}

// A failed switch whose previous identity cannot be made active again ends in
// an error: a start would only open the failed identity again.
#[test]
fn a_failed_switch_that_cannot_bring_the_previous_identity_back_ends_in_an_error() {
    let f = Fixture::new();
    let a = f.import("A");
    let s = f.import("S");
    f.start(&a);
    break_ratchets(&f, &s);
    f.state
        .db
        .get()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_a BEFORE UPDATE OF is_active ON identities \
             WHEN NEW.hash = '{a}' AND NEW.is_active = 1 \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        ))
        .unwrap();

    assert!(f.invoke("switch_identity", json!({ "hash": s })).is_err());

    assert!(f.loaded().is_none());
    assert!(!f.running());
    assert_eq!(f.state.get_startup_stage(), "error");
}

// A switch whose activation fails ends with its closing event, which says
// why, and leaves the previous identity running, in a session of its own.
#[test]
fn a_failed_switch_ends_with_its_event_and_the_previous_identity_running() {
    for failure in ["an unloadable key", "a refused activation"] {
        let f = Fixture::new();
        let a = f.import("A");
        let b = f.import("B");
        f.start(&a);
        if failure == "an unloadable key" {
            std::fs::write(f.profile(&b).join("identity"), b"not a key").unwrap();
        } else {
            f.state
                .db
                .get()
                .unwrap()
                .execute_batch(&format!(
                    "CREATE TRIGGER refuse_b BEFORE UPDATE OF is_active ON identities \
                     WHEN NEW.hash = '{b}' AND NEW.is_active = 1 \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;"
                ))
                .unwrap();
        }
        let generation = f.state.current_identity_session_generation();

        let result = f.invoke("switch_identity", json!({ "hash": b }));

        assert!(result.is_err(), "{failure}");
        let closing = f
            .recorder
            .last("identity_switch_failed")
            .unwrap_or_else(|| panic!("{failure}: the switch never ended"));
        assert_eq!(closing["hash"], b.as_str(), "{failure}");
        assert_eq!(
            closing["error"],
            result.unwrap_err().1.as_str(),
            "{failure}"
        );
        assert!(f.recorder.last("identity_switched").is_none(), "{failure}");
        assert_eq!(f.active().as_deref(), Some(a.as_str()), "{failure}");
        assert_eq!(f.loaded().as_deref(), Some(a.as_str()), "{failure}");
        assert!(f.running(), "{failure}: the network stayed down");
        let resumed = f.state.current_identity_session_generation();
        assert!(
            resumed > generation + 1,
            "{failure}: the restored session reuses the failed switch's generation"
        );
        assert_eq!(closing["generation"], resumed.to_string(), "{failure}");
    }
}

// The reset runs before the switch begins, so a refused one changes
// nothing: no new session, no switching state, the same identity running.
#[test]
fn a_switch_whose_activity_reset_is_refused_changes_nothing() {
    let f = Fixture::new();
    let a = f.import("A");
    let b = f.import("B");
    f.start(&a);
    f.runtime.block_on(f.state.activity.shutdown()).unwrap();
    let generation = f.state.current_identity_session_generation();

    let (code, _) = f
        .invoke("switch_identity", json!({ "hash": b }))
        .unwrap_err();

    assert_eq!(code, "service_unavailable");
    assert_eq!(f.state.current_identity_session_generation(), generation);
    assert!(f.recorder.last("identity_switching").is_none());
    assert!(f.recorder.last("identity_switch_failed").is_none());
    assert_eq!(f.active().as_deref(), Some(a.as_str()));
    assert_eq!(f.loaded().as_deref(), Some(a.as_str()));
    assert!(f.running());
}

// With no active row the most recently used identity that opens takes over,
// in a session of its own; a protected one opens to its lock sheet, and a
// plain key that no longer loads is passed over.
#[test]
fn a_cold_start_without_an_active_row_opens_the_most_recent_identity() {
    for case in ["protected", "unusable"] {
        let f = Fixture::new();
        let older = f.import("Older");
        let newer = f.import("Newer");
        if case == "protected" {
            std::fs::rename(
                f.profile(&newer).join("identity"),
                f.profile(&newer).join("identity.enc"),
            )
            .unwrap();
        } else {
            std::fs::write(f.profile(&newer).join("identity"), b"short").unwrap();
        }
        f.set_last_used(&older, 1.0);
        f.set_last_used(&newer, 2.0);
        let generation = f.state.current_identity_session_generation();

        f.launch();

        assert!(
            f.state.current_identity_session_generation() > generation,
            "{case}"
        );
        if case == "protected" {
            assert_eq!(f.active().as_deref(), Some(newer.as_str()));
            assert_eq!(f.state.hw_locked_hash().as_deref(), Some(newer.as_str()));
        } else {
            assert_eq!(f.active().as_deref(), Some(older.as_str()));
            assert_eq!(f.loaded().as_deref(), Some(older.as_str()));
        }
    }
}

// Only an activation marks an identity used: one created or imported but
// never opened doesn't take over from the one in daily use.
#[test]
fn only_an_activation_marks_an_identity_used() {
    let f = Fixture::new();
    let used = f.import("Used");
    db::set_active_identity(&f.state.db, &used).unwrap();
    let imported = f.import("Imported");
    assert_eq!(f.last_used(&imported), Some(0.0), "an import is not a use");
    let lxmf_hash = db::get_identity(&f.state.db, &used).unwrap().lxmf_hash;
    db::save_identity(&f.state.db, &used, &lxmf_hash, "Used", "Renamed");
    assert_eq!(
        ratspeak_runtime::most_recent_identity(&f.state.db, &f.state.config.data_dir).unwrap(),
        Some(used),
    );
}

// A hardware activation that fails after the previous runtime stopped brings
// the previous identity back, in a session of its own, and ends with the
// switch's closing event, as a failed switch does.
#[cfg(feature = "hardware")]
#[test]
fn a_failed_hardware_activation_resumes_the_previous_identity() {
    let f = Fixture::new();
    let a = f.import("A");
    f.start(&a);
    let h = f.hardware();
    f.state
        .db
        .get()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_h BEFORE UPDATE OF is_active ON identities \
             WHEN NEW.hash = '{h}' AND NEW.is_active = 1 \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        ))
        .unwrap();
    let generation = f.state.current_identity_session_generation();

    let result = f.invoke(
        "hw_activate_and_unlock",
        json!({ "hash": h, "pin": "123456" }),
    );

    assert!(result.is_err());
    let closing = f
        .recorder
        .last("identity_switch_failed")
        .expect("the failed activation never ended");
    assert_eq!(closing["hash"], h.as_str());
    assert_eq!(f.active().as_deref(), Some(a.as_str()));
    assert_eq!(f.loaded().as_deref(), Some(a.as_str()));
    assert!(f.running(), "the previous identity stayed down");
    let resumed = f.state.current_identity_session_generation();
    assert!(
        resumed > generation + 1,
        "the restored session reuses the failed activation's generation"
    );
    assert_eq!(closing["generation"], resumed.to_string());
}

/// What `hw_remove` finds: H, a hardware identity, is the active one.
#[cfg(feature = "hardware")]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Removal {
    /// S is plain and the most recently used.
    PlainS,
    /// S is passcode-protected.
    ProtectedS,
    /// S's key no longer loads; an older identity is next.
    UnusableS,
    /// H is the active row but neither loaded nor locked.
    ActiveOnly,
}

// After hw_remove(H), a plain S is active and running; a passcode S is
// active and locked. An S whose key doesn't load is passed over, and H counts
// as live while it is the active row.
#[cfg(feature = "hardware")]
#[test]
fn removing_the_live_hardware_identity_activates_the_most_recent_one() {
    for case in [
        Removal::PlainS,
        Removal::ProtectedS,
        Removal::UnusableS,
        Removal::ActiveOnly,
    ] {
        let f = Fixture::new();
        let older = f.import("Older");
        let s = f.import("S");
        match case {
            Removal::ProtectedS => std::fs::rename(
                f.profile(&s).join("identity"),
                f.profile(&s).join("identity.enc"),
            )
            .unwrap(),
            Removal::UnusableS => std::fs::write(f.profile(&s).join("identity"), b"short").unwrap(),
            _ => {}
        }
        let h = f.hardware();
        f.set_last_used(&older, 1.0);
        f.set_last_used(&s, 2.0);
        db::set_active_identity(&f.state.db, &h).unwrap();
        if case != Removal::ActiveOnly {
            f.state.set_hw_locked(Some(h.clone()));
            f.state.set_startup_stage("hw_locked");
        }
        let generation = f.state.current_identity_session_generation();

        let removed = f.invoke("hw_remove", json!({ "hash": h })).unwrap();

        assert_eq!(removed["needs_setup"], false, "{case:?}");
        assert!(db::get_identity(&f.state.db, &h).is_none(), "{case:?}");
        assert!(
            f.state.current_identity_session_generation() > generation,
            "{case:?}"
        );
        let expected = if case == Removal::UnusableS {
            &older
        } else {
            &s
        };
        assert_eq!(f.active().as_deref(), Some(expected.as_str()), "{case:?}");
        if case == Removal::ProtectedS {
            assert_eq!(f.state.hw_locked_hash().as_deref(), Some(s.as_str()));
        } else {
            assert_eq!(f.loaded().as_deref(), Some(expected.as_str()), "{case:?}");
            assert!(f.running(), "{case:?}: {expected} is not running");
        }
        let _ = f
            .runtime
            .block_on(ratspeak_runtime::shutdown_rns_lxmf(&f.state));
    }
}

// Removing a hardware identity clears what deleting one does: its network
// ownership setting and its legacy shared attachments.
#[cfg(feature = "hardware")]
#[test]
fn removing_a_hardware_identity_forgets_what_deleting_one_does() {
    let f = Fixture::new();
    let s = f.import("S");
    f.start(&s);
    let h = f.hardware();
    let ownership = format!("network_ownership.v1.{h}");
    db::set_setting(
        &f.state.db,
        &ownership,
        r#"{"mode":"managed","share":false,"endpoint":null,"credential_ref":null}"#,
    );
    let files = f.state.config.data_dir.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("h-legacy.bin"), b"attachment").unwrap();
    db::try_save_message(
        &f.state.db,
        "m1",
        "ee",
        "dd",
        "hi",
        "",
        1.0,
        "received",
        "inbound",
        &h,
        "a.bin",
        "h-legacy.bin",
        "",
        "",
        "",
        "",
        None,
    )
    .unwrap();

    f.invoke("hw_remove", json!({ "hash": h })).unwrap();

    assert_eq!(db::get_setting(&f.state.db, &ownership), None);
    assert!(!files.join("h-legacy.bin").exists());
    assert_eq!(f.active().as_deref(), Some(s.as_str()));
}

// When the identity taking over from a removed live hardware identity can't
// load, no identity is left active without a runtime.
#[cfg(feature = "hardware")]
#[test]
fn a_takeover_that_cannot_load_leaves_no_identity_active() {
    let f = Fixture::new();
    let s = f.import("S");
    break_ratchets(&f, &s);
    let h = f.hardware();
    db::set_active_identity(&f.state.db, &h).unwrap();
    f.state.set_hw_locked(Some(h.clone()));
    f.state.set_startup_stage("hw_locked");

    let removed = f.invoke("hw_remove", json!({ "hash": h })).unwrap();

    assert_eq!(removed["needs_setup"], false);
    let failed = f
        .recorder
        .last("identity_switch_failed")
        .expect("the takeover never ended");
    assert_eq!(failed["hash"], s.as_str());
    assert_eq!(f.active(), None, "S was left active with no runtime");
    assert!(f.loaded().is_none());
    assert!(!f.running());
    assert_eq!(f.state.get_startup_stage(), "ready");
}

// A takeover that cannot load and cannot be made inactive again ends in an
// error, not ready with an active identity and no runtime.
#[cfg(feature = "hardware")]
#[test]
fn a_takeover_that_cannot_be_made_inactive_ends_in_an_error() {
    let f = Fixture::new();
    let s = f.import("S");
    break_ratchets(&f, &s);
    f.state
        .db
        .get()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER keep_s BEFORE UPDATE OF is_active ON identities \
             WHEN OLD.hash = '{s}' AND OLD.is_active = 1 AND NEW.is_active = 0 \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        ))
        .unwrap();
    let h = f.hardware();
    db::set_active_identity(&f.state.db, &h).unwrap();
    f.state.set_hw_locked(Some(h.clone()));
    f.state.set_startup_stage("hw_locked");

    f.invoke("hw_remove", json!({ "hash": h })).unwrap();

    assert!(f.recorder.last("identity_switch_failed").is_some());
    assert!(f.loaded().is_none());
    assert!(!f.running());
    assert_eq!(f.state.get_startup_stage(), "error");
}

/// What a backup without end-to-end encryption leaves of an identity without
/// a PIN: its row, history and profile, not its key or phrase.
fn drop_clear_key(f: &Fixture, identity: &str) {
    for name in ["identity", "identity.seed"] {
        std::fs::remove_file(f.profile(identity).join(name)).unwrap();
    }
}

/// An identity created with a recovery phrase: its hash and phrase.
fn recoverable(f: &Fixture, nickname: &str) -> (String, String) {
    let created = f
        .invoke(
            "api_create_identity",
            json!({ "args": { "nickname": nickname } }),
        )
        .unwrap();
    (
        created["hash"].as_str().unwrap().to_owned(),
        created["mnemonic"].as_str().unwrap().to_owned(),
    )
}

// A restored profile whose active identity lost its key opens the most recent
// identity that has one, keeps the keyless one with its history, and takes its
// key back from its phrase, names and all.
#[test]
fn an_identity_restored_without_its_key_waits_for_its_phrase() {
    let f = Fixture::new();
    let (kay, phrase) = recoverable(&f, "Kay");
    db::update_identity(&f.state.db, &kay, None, Some("Kay Announced")).unwrap();
    let kept = f.import("Kept");
    f.set_last_used(&kept, 1.0);
    drop_clear_key(&f, &kay);
    assert_eq!(f.active().as_deref(), Some(kay.as_str()));

    f.launch();

    assert_eq!(f.active().as_deref(), Some(kept.as_str()));
    assert_eq!(f.loaded().as_deref(), Some(kept.as_str()));
    assert_ne!(f.state.get_startup_stage(), "error");
    assert!(db::get_identity(&f.state.db, &kay).is_some());
    let (_, message) = f
        .invoke("switch_identity", json!({ "hash": kay }))
        .unwrap_err();
    assert!(message.contains("recovery phrase"), "{message}");

    let restored = f
        .invoke(
            "restore_seed_identity",
            json!({ "args": { "phrase": phrase } }),
        )
        .unwrap();

    assert_eq!(restored["hash"], kay);
    assert_eq!(restored["activated"], false);
    let row = db::get_identity(&f.state.db, &kay).unwrap();
    assert_eq!(
        (row.nickname.as_str(), row.display_name.as_str()),
        ("Kay", "Kay Announced")
    );
    f.invoke("switch_identity", json!({ "hash": kay })).unwrap();
    assert_eq!(f.loaded().as_deref(), Some(kay.as_str()));
    // Whoever typed the phrase has it; one made here is still to be saved.
    let backup = |hash: &str| {
        let list = f.invoke("api_list_identities", json!({})).unwrap();
        let rows = list.as_array().unwrap().clone();
        rows.into_iter().find(|row| row["hash"] == hash).unwrap()["backup"].clone()
    };
    assert_eq!(backup(&kay), "saved");
    let made = f
        .invoke(
            "api_create_identity",
            json!({ "args": { "nickname": "Lee" } }),
        )
        .unwrap()["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let note = |hash: &str, state: &str| {
        f.invoke(
            "set_identity_backup",
            json!({ "hash": hash, "backup": state }),
        )
    };
    assert_eq!(backup(&made), "unsaved");
    note(&made, "dismissed").unwrap();
    assert_eq!(backup(&made), "dismissed");
    note(&made, "saved").unwrap();
    note(&made, "dismissed").unwrap();
    assert_eq!(backup(&made), "saved");
    assert!(note(&made, "unsaved").is_err());
    assert!(note(&"0f".repeat(16), "saved").is_err());
    // Once it has its key again, it is a duplicate like any other.
    let (code, _) = f
        .invoke(
            "restore_seed_identity",
            json!({ "args": { "phrase": phrase } }),
        )
        .unwrap_err();
    assert_eq!(code, "conflict");
}

// With every identity's key left out, the first run comes back: a new identity
// can be created beside the keyless ones, and each can still be restored.
#[test]
fn a_profile_restored_without_any_key_runs_setup_again() {
    let f = Fixture::new();
    let (kay, phrase) = recoverable(&f, "Kay");
    drop_clear_key(&f, &kay);

    f.launch();

    assert!(f.active().is_none());
    assert!(f.loaded().is_none());
    assert_ne!(f.state.get_startup_stage(), "error");
    assert_eq!(
        f.invoke("api_setup_status", json!({})).unwrap()["needs_setup"],
        true
    );
    let created = f
        .invoke("api_setup_create", json!({ "displayName": "Sam" }))
        .unwrap();
    let sam = created["identity_hash"].as_str().unwrap().to_owned();
    assert_eq!(f.active().as_deref(), Some(sam.as_str()));

    let restored = f
        .invoke(
            "restore_seed_identity",
            json!({ "args": { "phrase": phrase, "nickname": "Kay again" } }),
        )
        .unwrap();
    assert_eq!(restored["hash"], kay);
    assert_eq!(
        db::get_identity(&f.state.db, &kay).unwrap().nickname,
        "Kay again"
    );
    assert!(f.profile(&kay).join("identity").exists());
    assert_eq!(
        f.invoke("api_setup_status", json!({})).unwrap()["needs_setup"],
        false
    );
}

// The oldest profiles kept the key beside the identities, not in them: that
// identity still opens as itself, never as one that lost its key.
#[test]
fn the_oldest_profiles_key_still_opens_its_identity() {
    let f = Fixture::new();
    let old = f.import("Old");
    std::fs::rename(
        f.profile(&old).join("identity"),
        f.state.config.data_dir.join("identity"),
    )
    .unwrap();
    db::set_active_identity(&f.state.db, &old).unwrap();

    f.launch();

    assert_eq!(f.loaded().as_deref(), Some(old.as_str()));
    assert_eq!(f.active().as_deref(), Some(old.as_str()));
    assert_eq!(db::get_identity(&f.state.db, &old).unwrap().nickname, "Old");
}
