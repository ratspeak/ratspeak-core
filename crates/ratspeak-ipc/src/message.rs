use ratspeak_api::{ApiRange, ApiVersion, Secret};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ProtocolVersion;

/// Overwrites every string in `value`, so what it said does not linger in
/// freed memory: a payload can carry a secret.
pub fn scrub(value: &mut Value) {
    match value {
        Value::String(text) => zeroize::Zeroize::zeroize(text),
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::Object(map) => map.values_mut().for_each(scrub),
        _ => {}
    }
}

/// Same JSON shape as the app's `AppError`, so forwarded command errors reach
/// the UI unchanged. `update` is set when updating an app would fix it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Update>,
    /// PIN tries left before the identity is erased, once few are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tries_left: Option<u8>,
    /// Passcodes the host needs stretched by the app they were typed in
    /// (`ratspeak_vault::assist`), which then calls again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stretch: Option<Value>,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            update: None,
            tries_left: None,
            stretch: None,
        }
    }

    pub fn with_update(mut self, update: Update) -> Self {
        self.update = Some(update);
        self
    }

    pub fn with_tries_left(mut self, tries_left: Option<u8>) -> Self {
        self.tries_left = tries_left;
        self
    }
}

/// Which app an update fixes, seen from the client that gets the error:
/// itself, Ratspeak Core, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    App,
    Network,
    Both,
}

/// A hello capability: a Ratspeak client that only posts its alerts (Android's
/// `:alerts`). The host sends it only what alerts need; a host that predates it
/// sends everything, as to any messenger.
pub const ALERTS_ONLY: &str = "alerts_only";

/// A hello capability: the app stretches the passcodes its calls carry when
/// the host asks (`ErrorBody::stretch`).
pub const STRETCHES: &str = "stretches_passcodes";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Messenger,
    NetworkApp,
    Browser,
    Cli,
    ThirdParty,
}

/// Where a client stopped reading. A cursor from another host run or another
/// identity session is never replayed; the client resyncs instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub epoch: String,
    pub igen: u64,
    pub seq: u64,
}

/// `igen` and `rgen` are stamped where the event originated, not when it is
/// sent, so a late event from an old identity session is never relabelled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub epoch: String,
    pub seq: u64,
    pub igen: u64,
    pub rgen: u64,
    pub name: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityState {
    pub locked: bool,
    /// Only full-scope clients learn which identity is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResyncReason {
    EpochChanged,
    IdentityChanged,
    Gap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol: ProtocolVersion,
        app_version: String,
        client: ClientKind,
        /// The API versions this app works with; absent from apps that predate them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api: Option<ApiRange>,
        #[serde(default)]
        capabilities: Vec<String>,
        /// Where the host asks for one (iOS), Ratspeak Core and the CLI
        /// prove themselves with the host's per-run token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<Secret>,
    },
    Call {
        id: u64,
        name: String,
        #[serde(default)]
        payload: Value,
        /// Identity generation the caller acted under; stale calls get `conflict`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        igen: Option<u64>,
    },
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Cursor>,
    },
    SetVisibility {
        visible: bool,
        /// It leaves for a file picker or camera it opened itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        picking: bool,
    },
    FileResolve {
        id: u64,
        token: String,
    },
    Shutdown {
        reason: String,
    },
}

impl ClientMessage {
    /// Scrubs a call's arguments, once framed.
    pub fn scrub(&mut self) {
        if let Self::Call { payload, .. } = self {
            scrub(payload);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    Welcome {
        protocol: ProtocolVersion,
        /// Absent from hosts that predate API versions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api: Option<ApiVersion>,
        host_version: String,
        epoch: String,
        igen: u64,
        rgen: u64,
        identity: IdentityState,
    },
    Reply {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
        /// The identity session the reply was made in, so a client learns of a
        /// new one before its first event arrives.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        igen: Option<u64>,
    },
    Event(EventEnvelope),
    Resync {
        epoch: String,
        igen: u64,
        reason: ResyncReason,
    },
    Rejected {
        error: ErrorBody,
    },
}

impl HostMessage {
    pub fn ok(id: u64, result: Value) -> Self {
        Self::Reply {
            id,
            result: Some(result),
            error: None,
            igen: None,
        }
    }

    pub fn err(id: u64, error: ErrorBody) -> Self {
        Self::Reply {
            id,
            result: None,
            error: Some(error),
            igen: None,
        }
    }

    /// A reply stamped with the session it was made in; other messages unchanged.
    pub fn in_session(mut self, session: u64) -> Self {
        if let Self::Reply { igen, .. } = &mut self {
            *igen = Some(session);
        }
        self
    }

    /// Scrubs a reply's result, once framed.
    pub fn scrub(&mut self) {
        if let Self::Reply {
            result: Some(result),
            ..
        } = self
        {
            scrub(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{PROTOCOL, codes};

    #[test]
    fn call_wire_shape_is_stable() {
        let call = ClientMessage::Call {
            id: 7,
            name: "api_version".into(),
            payload: json!({}),
            igen: Some(3),
        };
        assert_eq!(
            serde_json::to_value(&call).unwrap(),
            json!({"type": "call", "id": 7, "name": "api_version", "payload": {}, "igen": 3})
        );
        let parsed: ClientMessage =
            serde_json::from_value(json!({"type": "call", "id": 7, "name": "api_version"}))
                .unwrap();
        assert_eq!(
            parsed,
            ClientMessage::Call {
                id: 7,
                name: "api_version".into(),
                payload: Value::Null,
                igen: None,
            }
        );
    }

    #[test]
    fn error_reply_matches_app_error_shape() {
        let reply = HostMessage::err(9, ErrorBody::new(codes::CONFLICT, "No active identity"));
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"type": "reply", "id": 9, "error": {"code": "conflict", "message": "No active identity"}})
        );
    }

    #[test]
    fn events_and_welcome_round_trip() {
        let messages = [
            HostMessage::Event(EventEnvelope {
                epoch: "e1".into(),
                seq: 4,
                igen: 2,
                rgen: 1,
                name: "lxmf_message".into(),
                payload: json!({"id": "abc"}),
            }),
            HostMessage::Welcome {
                protocol: PROTOCOL,
                api: Some(ratspeak_api::API_VERSION),
                host_version: "1.0.34".into(),
                epoch: "e1".into(),
                igen: 2,
                rgen: 1,
                identity: IdentityState {
                    locked: false,
                    active: None,
                },
            },
            HostMessage::Resync {
                epoch: "e1".into(),
                igen: 2,
                reason: ResyncReason::Gap,
            },
        ];
        for message in messages {
            let text = serde_json::to_string(&message).unwrap();
            assert_eq!(serde_json::from_str::<HostMessage>(&text).unwrap(), message);
        }
    }

    #[test]
    fn replies_carry_their_session_only_when_stamped() {
        let plain = HostMessage::ok(3, json!(1));
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"type": "reply", "id": 3, "result": 1})
        );
        let stamped = plain.in_session(7);
        assert_eq!(
            serde_json::to_value(&stamped).unwrap(),
            json!({"type": "reply", "id": 3, "result": 1, "igen": 7})
        );
        let text = serde_json::to_string(&stamped).unwrap();
        assert_eq!(serde_json::from_str::<HostMessage>(&text).unwrap(), stamped);
    }

    #[test]
    fn errors_name_the_app_to_update_only_when_one_would_help() {
        let plain = ErrorBody::new(codes::NOT_FOUND, "gone");
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"code": "not_found", "message": "gone"})
        );
        let skew = ErrorBody::new(codes::VERSION_MISMATCH, "older").with_update(Update::Network);
        assert_eq!(
            serde_json::to_value(&skew).unwrap(),
            json!({"code": "version_mismatch", "message": "older", "update": "network"})
        );
        assert_eq!(
            serde_json::from_value::<ErrorBody>(json!({"code": "x", "message": "y"}))
                .unwrap()
                .update,
            None
        );
    }

    #[test]
    fn hello_and_welcome_carry_api_versions_and_tolerate_their_absence() {
        let hello: ClientMessage = serde_json::from_value(json!({
            "type": "hello",
            "protocol": {"major": 1, "minor": 0},
            "app_version": "1.0.0",
            "client": "messenger",
            "api": {"min": {"major": 0, "minor": 1}, "max": {"major": 0, "minor": 2}}
        }))
        .unwrap();
        let ClientMessage::Hello { api, .. } = hello else {
            panic!("not a hello");
        };
        assert_eq!(
            api,
            Some(ApiRange {
                min: ApiVersion { major: 0, minor: 1 },
                max: ApiVersion { major: 0, minor: 2 },
            })
        );
        let old: ClientMessage = serde_json::from_value(json!({
            "type": "hello",
            "protocol": {"major": 1, "minor": 0},
            "app_version": "1.0.0",
            "client": "messenger"
        }))
        .unwrap();
        assert!(matches!(old, ClientMessage::Hello { api: None, .. }));
        let welcome: HostMessage = serde_json::from_value(json!({
            "type": "welcome",
            "protocol": {"major": 1, "minor": 0},
            "host_version": "1.0.0",
            "epoch": "e",
            "igen": 0,
            "rgen": 0,
            "identity": {"locked": false}
        }))
        .unwrap();
        assert!(matches!(welcome, HostMessage::Welcome { api: None, .. }));
    }

    #[test]
    fn identity_hash_is_omitted_unless_provided() {
        let scoped = IdentityState {
            locked: true,
            active: None,
        };
        assert_eq!(
            serde_json::to_value(&scoped).unwrap(),
            json!({"locked": true})
        );
    }
}
