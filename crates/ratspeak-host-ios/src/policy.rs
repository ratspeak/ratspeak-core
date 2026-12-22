//! What the C boundary returns: phases, failures and the counters' JSON.
//! Only iOS calls it; elsewhere it is built for its tests.
#![cfg_attr(not(target_os = "ios"), allow(dead_code))]

use std::ffi::CStr;
use std::time::Duration;

/// How long after the first busy start the next try waits, or `None` to give
/// up: Ratspeak's offline host gives the profile back on the yield, so every
/// 100 ms for 3 s, then every second up to 30 s.
pub(crate) fn busy_retry(since_first: Duration) -> Option<Duration> {
    if since_first < Duration::from_secs(3) {
        Some(Duration::from_millis(100))
    } else if since_first < Duration::from_secs(30) {
        Some(Duration::from_secs(1))
    } else {
        None
    }
}

/// `ratspeak_host_ios_state`, Android's codes.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Starting = 0,
    Serving = 1,
    Failed = 2,
    Stopped = 3,
}

/// Why no host serves, as `ratspeak_host_ios_failure` names it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Storage = 1,
    ProfileBusy = 2,
    NewerSchema = 3,
    SocketPath = 4,
    ClientStop = 5,
    NoSpace = 6,
    AdoptionFailed = 7,
    LegacyProfile = 8,
    KeyLost = 9,
    KeystoreUnavailable = 10,
    PasscodeNeeded = 11,
}

impl Failure {
    pub(crate) const fn name(self) -> &'static CStr {
        match self {
            Self::Storage => c"storage",
            Self::ProfileBusy => c"profile_busy",
            Self::NewerSchema => c"newer_schema",
            Self::SocketPath => c"socket_path",
            Self::ClientStop => c"client_stop",
            Self::NoSpace => c"no_space",
            Self::AdoptionFailed => c"adoption_failed",
            Self::LegacyProfile => c"legacy_profile",
            Self::KeyLost => c"key_lost",
            Self::KeystoreUnavailable => c"keystore_unavailable",
            Self::PasscodeNeeded => c"passcode_needed",
        }
    }

    /// The failure an atomic holds; 0 and unknown codes are none.
    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Storage,
            2 => Self::ProfileBusy,
            3 => Self::NewerSchema,
            4 => Self::SocketPath,
            5 => Self::ClientStop,
            6 => Self::NoSpace,
            7 => Self::AdoptionFailed,
            8 => Self::LegacyProfile,
            9 => Self::KeyLost,
            10 => Self::KeystoreUnavailable,
            11 => Self::PasscodeNeeded,
            _ => return None,
        })
    }
}

/// What the tunnel's memory log records beside its own memory readings. `None`
/// is a count the host cannot read now.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Counters {
    /// Destinations the LXMF router knows an identity for.
    pub destinations: Option<usize>,
    /// Reticulum's duplicate-packet hashlist, both generations, and its cap.
    pub hashlist: Option<usize>,
    pub hashlist_max: Option<usize>,
    pub paths: Option<usize>,
    pub announce_table: Option<usize>,
    pub links: Option<usize>,
    /// Announces queued on every interface, and held by ingress control.
    pub announce_queue: Option<u64>,
    pub held_announces: Option<u64>,
    pub interfaces_online: Option<usize>,
    /// Apps attached now.
    pub clients: usize,
    /// Unix seconds of the stats poll the interface counts come from.
    pub stats_at: Option<f64>,
    pub db: Option<DbLoad>,
    /// The runtime's worker threads and its blocking pool's cap, which every
    /// database call runs on.
    pub workers: Option<usize>,
    pub max_blocking: Option<usize>,
    /// Your devices' packets and page fetches (`TunnelPort::diagnostics`).
    pub bridge: Option<serde_json::Value>,
}

/// The database pool now, and how long taking a connection waited since the
/// host's process started (`ratspeak_db::PoolLoad`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DbLoad {
    pub max: u32,
    pub in_use: u32,
    pub idle: u32,
    pub checkouts: u64,
    /// Checkouts that took longer than 5 ms, and those that never got one.
    pub waits: u64,
    pub timeouts: u64,
    pub wait_ms_max: f64,
    pub wait_ms_total: f64,
}

impl Counters {
    pub(crate) fn to_json(&self) -> String {
        serde_json::json!({
            "destinations": self.destinations,
            "hashlist": self.hashlist,
            "hashlist_max": self.hashlist_max,
            "paths": self.paths,
            "announce_table": self.announce_table,
            "links": self.links,
            "announce_queue": self.announce_queue,
            "held_announces": self.held_announces,
            "interfaces_online": self.interfaces_online,
            "clients": self.clients,
            "stats_at": self.stats_at,
            "db": self.db.map(|db| serde_json::json!({
                "max": db.max,
                "in_use": db.in_use,
                "idle": db.idle,
                "checkouts": db.checkouts,
                "waits": db.waits,
                "timeouts": db.timeouts,
                "wait_ms_max": db.wait_ms_max,
                "wait_ms_total": db.wait_ms_total,
            })),
            "workers": self.workers,
            "blocking": self.max_blocking.map(|max| serde_json::json!({ "max": max })),
            "bridge": self.bridge,
        })
        .to_string()
    }
}

/// `ratspeak_host_ios_build`'s JSON, which the tunnel adds to `host-state.json`.
pub(crate) fn build_json(schema_max: i64, api: &str) -> String {
    serde_json::json!({ "schema_max": schema_max, "api": api, "encrypted": true }).to_string()
}

/// Copies `text` and a NUL into `out` when both fit; returns `text`'s length,
/// or 0 with `out` untouched.
pub(crate) fn write_c_string(text: &str, out: &mut [u8]) -> usize {
    let bytes = text.as_bytes();
    if bytes.contains(&0) || bytes.len() >= out.len() {
        return 0;
    }
    out[..bytes.len()].copy_from_slice(bytes);
    out[bytes.len()] = 0;
    bytes.len()
}

/// The call audio summary after `after` (`CallAudioLog::after`'s answer) into
/// `out`, as [`write_c_string`] does: its sequence number, so a reader moves
/// past one too long for `out`, and its length, 0 when there is none or it did
/// not fit.
pub(crate) fn next_call_audio(
    next: Option<(u64, String)>,
    after: u64,
    out: &mut [u8],
) -> (u64, usize) {
    next.map_or((after, 0), |(seq, json)| (seq, write_c_string(&json, out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_profile_is_tried_quickly_then_each_second_until_30_s() {
        let ms = Duration::from_millis;
        assert_eq!(busy_retry(ms(0)), Some(ms(100)));
        assert_eq!(busy_retry(ms(2_999)), Some(ms(100)));
        assert_eq!(busy_retry(ms(3_000)), Some(ms(1_000)));
        assert_eq!(busy_retry(ms(29_999)), Some(ms(1_000)));
        assert_eq!(busy_retry(ms(30_000)), None);
        // 30 tries in the first 3 s, then 27 more before it gives up.
        let mut at = Duration::ZERO;
        let mut tries = 0;
        while let Some(wait) = busy_retry(at) {
            at += wait;
            tries += 1;
        }
        assert_eq!(tries, 57);
    }

    #[test]
    fn a_call_audio_summary_moves_the_reader_on_even_when_too_long() {
        let mut out = [0u8; 32];
        assert_eq!(next_call_audio(None, 4, &mut out), (4, 0), "none yet");
        let json = "{\"ended\":false}".to_owned();
        assert_eq!(next_call_audio(Some((5, json)), 4, &mut out), (5, 15));
        assert_eq!(&out[..16], b"{\"ended\":false}\0");
        let long = format!("{{\"pad\":\"{}\"}}", "x".repeat(64));
        assert_eq!(
            next_call_audio(Some((6, long)), 5, &mut out),
            (6, 0),
            "too long: skipped, not stuck"
        );
    }

    #[test]
    fn failures_round_trip_through_their_codes_and_name_themselves() {
        for failure in [
            Failure::Storage,
            Failure::ProfileBusy,
            Failure::NewerSchema,
            Failure::SocketPath,
            Failure::ClientStop,
            Failure::NoSpace,
            Failure::AdoptionFailed,
            Failure::LegacyProfile,
            Failure::KeyLost,
            Failure::KeystoreUnavailable,
            Failure::PasscodeNeeded,
        ] {
            assert_eq!(Failure::from_code(failure as u8), Some(failure));
        }
        assert_eq!(Failure::from_code(0), None);
        assert_eq!(Failure::from_code(12), None);
        assert_eq!(Failure::NoSpace.name(), c"no_space");
        assert_eq!(Failure::AdoptionFailed.name(), c"adoption_failed");
        assert_eq!(Failure::LegacyProfile.name(), c"legacy_profile");
        assert_eq!(Failure::KeyLost.name(), c"key_lost");
        assert_eq!(Failure::KeystoreUnavailable.name(), c"keystore_unavailable");
        assert_eq!(Failure::PasscodeNeeded.name(), c"passcode_needed");
        assert_eq!(Failure::ProfileBusy.name(), c"profile_busy");
        assert_eq!(Failure::NewerSchema.name(), c"newer_schema");
    }

    #[test]
    fn the_build_reads_as_ratspeak_parses_it() {
        let json: serde_json::Value = serde_json::from_str(&build_json(100, "1.0")).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "schema_max": 100, "api": "1.0", "encrypted": true })
        );
    }

    #[test]
    fn phases_keep_androids_codes() {
        assert_eq!(
            [
                Phase::Starting as i32,
                Phase::Serving as i32,
                Phase::Failed as i32,
                Phase::Stopped as i32
            ],
            [0, 1, 2, 3]
        );
    }

    #[test]
    fn counters_name_every_field_and_unknown_ones_are_null() {
        let counters = Counters {
            destinations: Some(12),
            paths: Some(40),
            clients: 2,
            db: Some(DbLoad {
                max: 4,
                in_use: 1,
                idle: 1,
                waits: 3,
                wait_ms_max: 7.5,
                ..DbLoad::default()
            }),
            max_blocking: Some(8),
            ..Counters::default()
        };
        let value: serde_json::Value = serde_json::from_str(&counters.to_json()).unwrap();
        assert_eq!(value["destinations"], 12);
        assert_eq!(value["paths"], 40);
        assert_eq!(value["clients"], 2);
        assert!(value["hashlist"].is_null());
        assert!(value["workers"].is_null());
        assert_eq!(value["db"]["max"], 4);
        assert_eq!(value["db"]["waits"], 3);
        assert_eq!(value["db"]["wait_ms_max"], 7.5);
        assert_eq!(value["db"].as_object().unwrap().len(), 8);
        assert_eq!(value["blocking"]["max"], 8);
        assert!(value["bridge"].is_null());
        assert_eq!(value.as_object().unwrap().len(), 15);
    }

    #[test]
    fn a_c_string_is_written_only_when_it_fits_with_its_nul() {
        let mut out = [0xAA_u8; 4];
        assert_eq!(write_c_string("abcd", &mut out), 0);
        assert_eq!(out, [0xAA; 4], "untouched when it does not fit");
        assert_eq!(write_c_string("abc", &mut out), 3);
        assert_eq!(&out, b"abc\0");
        assert_eq!(write_c_string("a\0b", &mut out), 0);
        assert_eq!(write_c_string("", &mut []), 0);
    }
}
