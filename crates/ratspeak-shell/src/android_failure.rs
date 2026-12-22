//! Android: what Ratspeak Core's service says of a failed start, as the gate
//! reads it. Free of JNI, so the rules are tested on every system.

use crate::Blocked;

// RatspeakHost's lifecycle codes.
pub(crate) const STARTING: i32 = 0;
pub(crate) const FAILED: i32 = 2;
pub(crate) const STOPPED: i32 = 3;
/// `RatspeakCore.REASON_SETUP`.
pub(crate) const SETUP_NEEDED: &str = "setup_needed";

pub(crate) fn parse_failure(raw: &str) -> (String, Option<u64>) {
    match raw.split_once(':') {
        Some((reason, bytes)) => (reason.to_owned(), bytes.parse().ok()),
        None => (raw.to_owned(), None),
    }
}

/// The service's lifecycle code and failure reason, as last heard.
pub(crate) fn blocked_by(state: i32, reason: Option<&str>) -> Option<Blocked> {
    match state {
        // Held before Ratspeak Core's own agreement: not set up, never a person's Stop.
        STOPPED if reason == Some(SETUP_NEEDED) => Some(Blocked::NotSetUp),
        STOPPED => Some(Blocked::Stopped),
        STARTING if reason == Some("moving") => Some(Blocked::Moving),
        FAILED => Some(
            match reason.map(parse_failure).as_ref().map(|(r, _)| r.as_str()) {
                Some("profile_busy") => Blocked::ProfileInUse,
                Some("newer_schema") => Blocked::NewerDatabase,
                Some("key_lost") => Blocked::KeyLost,
                Some("passcode_needed") => Blocked::PasscodeNeeded,
                Some("keystore_unavailable") => Blocked::KeystoreUnavailable,
                Some("missing_native") => Blocked::Incomplete,
                Some("update_messenger") => Blocked::UpdateMessenger,
                Some("handover") => Blocked::Handover,
                // The hand-over's own space check and the one-time update's both.
                Some("no_space" | "adoption_failed") => Blocked::AdoptFailed,
                _ => Blocked::Storage,
            },
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failure_names_its_gate_and_no_space_carries_its_bytes() {
        assert_eq!(blocked_by(STOPPED, None), Some(Blocked::Stopped));
        assert_eq!(
            blocked_by(STOPPED, Some("setup_needed")),
            Some(Blocked::NotSetUp)
        );
        assert_eq!(
            blocked_by(STOPPED, Some("client_stop")),
            Some(Blocked::Stopped)
        );
        assert_eq!(blocked_by(1, None), None);
        assert_eq!(blocked_by(STARTING, None), None);
        assert_eq!(blocked_by(STARTING, Some("moving")), Some(Blocked::Moving));
        for (reason, gate) in [
            ("profile_busy", Blocked::ProfileInUse),
            ("newer_schema", Blocked::NewerDatabase),
            ("key_lost", Blocked::KeyLost),
            ("passcode_needed", Blocked::PasscodeNeeded),
            ("keystore_unavailable", Blocked::KeystoreUnavailable),
            ("missing_native", Blocked::Incomplete),
            ("update_messenger", Blocked::UpdateMessenger),
            ("no_space:1400000000", Blocked::AdoptFailed),
            ("no_space", Blocked::AdoptFailed),
            ("adoption_failed", Blocked::AdoptFailed),
            ("handover", Blocked::Handover),
            ("storage", Blocked::Storage),
        ] {
            assert_eq!(blocked_by(FAILED, Some(reason)), Some(gate), "{reason}");
        }
        assert_eq!(
            parse_failure("no_space:1400000000"),
            ("no_space".into(), Some(1_400_000_000))
        );
        assert_eq!(
            parse_failure("adoption_failed"),
            ("adoption_failed".into(), None)
        );
    }
}
