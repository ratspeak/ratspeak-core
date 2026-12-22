//! By-name command dispatch. Every `#[command]` yields a `Handler`; the
//! registry is the allow-list, so an unregistered name never runs.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::error::AppError;
use crate::state::AppState;
use ratspeak_runtime::activity::ActivityIpcResponse;

/// Raw bytes handed back without JSON encoding (attachment chunks).
pub struct Binary(pub Vec<u8>);

#[derive(Debug)]
pub enum Reply {
    Json(Value),
    /// JSON whose guard lives until the reply is queued behind every earlier
    /// reply to the client.
    Held(Value, Hold),
    Binary(Vec<u8>),
}

/// Keeps a reply's guard, such as Activity's privacy lease, alive.
pub struct Hold(#[allow(dead_code)] Box<dyn Send>);

impl std::fmt::Debug for Hold {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Hold")
    }
}

/// How a command's result encodes as the reply its contract names (`R`).
pub trait JsonReply<R> {
    fn into_reply(self) -> Result<Reply, AppError>;
}

impl<R: Serialize> JsonReply<R> for R {
    fn into_reply(self) -> Result<Reply, AppError> {
        Ok(Reply::Json(serde_json::to_value(self)?))
    }
}

/// An Activity answer keeps the recorder's privacy lease until it is queued,
/// so Clear cannot acknowledge ahead of it.
impl<R: Serialize + Send + 'static> JsonReply<R> for ActivityIpcResponse<R> {
    fn into_reply(self) -> Result<Reply, AppError> {
        let value = serde_json::to_value(&self)?;
        Ok(Reply::Held(value, Hold(Box::new(self))))
    }
}

pub type CommandFuture = Pin<Box<dyn Future<Output = Result<Reply, AppError>> + Send>>;
pub type Handler = fn(Arc<AppState>, Map<String, Value>) -> CommandFuture;

/// A call's arguments. Whatever no parameter took is scrubbed when the call
/// ends, since it can carry a secret.
#[doc(hidden)]
pub struct Args(Map<String, Value>);

impl Args {
    pub fn new(args: Map<String, Value>) -> Self {
        Self(args)
    }
}

impl std::ops::Deref for Args {
    type Target = Map<String, Value>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Args {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Args {
    fn drop(&mut self) {
        self.0.values_mut().for_each(ratspeak_ipc::scrub);
    }
}

/// Run registered command `name` with the caller's JSON arguments.
pub async fn dispatch(state: Arc<AppState>, name: &str, args: Value) -> Result<Reply, AppError> {
    let handler = crate::registry::handler(name).ok_or_else(|| {
        AppError::new(
            ratspeak_ipc::codes::UNKNOWN_COMMAND,
            format!("unknown command `{name}`"),
        )
    })?;
    if let Some(locked) = crate::commands::app_lock::refusal(&state, name) {
        let mut args = args;
        ratspeak_ipc::scrub(&mut args);
        return Err(locked);
    }
    let args = match args {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        mut other => {
            ratspeak_ipc::scrub(&mut other);
            return Err(AppError::bad_request(format!(
                "arguments for `{name}` must be an object"
            )));
        }
    };
    handler(state, args).await
}

/// Decode a command's arguments as its contract entry, whose field defaults
/// apply. Decoded from a borrow, so `Args` still scrubs every value on drop.
#[doc(hidden)]
pub fn request<T: DeserializeOwned>(
    args: &mut Map<String, Value>,
    command: &str,
) -> Result<T, AppError> {
    let value = Value::Object(std::mem::take(args));
    let decoded = T::deserialize(&value);
    if let Value::Object(map) = value {
        *args = map;
    }
    decoded.map_err(|error| {
        AppError::bad_request(format!("invalid args for command `{command}`: {error}"))
    })
}

#[doc(hidden)]
pub fn json_reply<R, T: JsonReply<R>>(result: Result<T, AppError>) -> Result<Reply, AppError> {
    result?.into_reply()
}

#[doc(hidden)]
pub fn binary_reply(result: Result<Binary, AppError>) -> Result<Reply, AppError> {
    result.map(|Binary(bytes)| Reply::Binary(bytes))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ratspeak_api::activity::ActivityReplayResult;
    use ratspeak_runtime::activity::ActivityRecorder;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activity_answers_hold_the_privacy_lease_until_queued() {
        let recorder = ActivityRecorder::new();
        let started = recorder.start().await.unwrap();
        let session = started.capture_session().unwrap().to_string();
        let answer = recorder
            .replay_for_ipc(session, None, 10, 64 * 1024)
            .await
            .unwrap();
        let Reply::Held(_, hold) = json_reply::<ActivityReplayResult, _>(Ok(answer)).unwrap()
        else {
            panic!("an Activity answer must keep its lease");
        };

        let clearing = recorder.clone();
        let mut clear = tokio::spawn(async move { clearing.clear().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut clear)
                .await
                .is_err(),
            "Clear acknowledged while an older answer was still unsent"
        );
        drop(hold);
        clear.await.unwrap().unwrap();
        recorder.shutdown().await.unwrap();
    }
}
