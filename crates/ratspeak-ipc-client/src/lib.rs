//! Client for the Ratspeak Core host: connect and say hello, call commands
//! by name, receive events. Reconnection policy belongs to the caller, which
//! knows what its UI shows while the host is away.

mod link;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use link::{HostLink, HostState, LinkEvent, LinkHold, PAUSE_GRACE, TokenProvider};
pub use ratspeak_api as api;
use ratspeak_api::{BinaryCommand, Command, Event, Secret};
#[cfg(target_os = "ios")]
pub use ratspeak_ipc::ignore_broken_pipes;
pub use ratspeak_ipc::owner;
use ratspeak_ipc::transport::{FrameReader, TransportError, Writer, connect, write_frame};
/// Apps outside the host's package connect through a hand-off (`Endpoint::Handoff`).
#[cfg(unix)]
pub use ratspeak_ipc::transport::{HandoffConnector, set_handoff_connector};
pub use ratspeak_ipc::{
    ALERTS_ONLY, API_VERSION, ApiRange, ApiVersion, CORE_IDENTIFIER, ClientKind, Cursor,
    DATA_IDENTIFIER, Endpoint, ErrorBody, EventEnvelope, IdentityState, OWNER_LOCK_FILE,
    ProtocolVersion, ResyncReason, STRETCHES, Update, codes, core_app_dir, default_data_root,
    host_running, scrub,
};
use ratspeak_ipc::{ClientMessage, Frame, HostMessage, MAX_FRAME_LEN, PROTOCOL, check_api};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

const OUTBOUND_FRAMES: usize = 256;
const INCOMING_EVENTS: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("host unreachable: {0}")]
    Unreachable(#[from] std::io::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("host refused the connection: {} ({})", .0.message, .0.code)]
    Rejected(ErrorBody),
    #[error("unexpected handshake reply")]
    Handshake,
    #[error("connection closed")]
    Closed,
}

#[derive(Debug, Clone)]
pub struct Welcome {
    pub protocol: ProtocolVersion,
    pub api: ApiVersion,
    pub host_version: String,
    pub epoch: String,
    pub igen: u64,
    pub rgen: u64,
    pub identity: IdentityState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CallReply {
    Json(Value),
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Event(EventEnvelope),
    /// A stream frame the host sent, such as audio for an attached device.
    Stream {
        stream: u32,
        data: Vec<u8>,
    },
    /// The client's view is stale: reload state, then resubscribe.
    Resync {
        epoch: String,
        igen: u64,
        reason: ResyncReason,
    },
    Closed,
}

/// Calls awaiting replies; `None` once the connection closed, so a late call
/// fails at once instead of waiting for a reply that cannot come.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Result<CallReply, ErrorBody>>>>>>;

pub struct HostClient {
    outbound: mpsc::Sender<Frame>,
    pending: Pending,
    next_id: AtomicU64,
    welcome: Welcome,
    /// The newest identity session seen, sent with every call.
    igen: Arc<AtomicU64>,
}

pub(crate) fn encode<T: serde::Serialize>(command: &T) -> Result<Value, ErrorBody> {
    serde_json::to_value(command)
        .map_err(|error| ErrorBody::new(codes::BAD_REQUEST, error.to_string()))
}

/// A reply this app cannot read means the two apps disagree on the contract.
pub(crate) fn decode<C: Command>(reply: CallReply) -> Result<C::Reply, ErrorBody> {
    match reply {
        CallReply::Json(value) => serde_json::from_value(value).map_err(|error| {
            ErrorBody::new(
                codes::INTERNAL,
                format!("unexpected reply to `{}`: {error}", C::NAME),
            )
            .with_update(Update::Both)
        }),
        CallReply::Binary(_) => Err(ErrorBody::new(
            codes::INTERNAL,
            format!("`{}` replied with bytes", C::NAME),
        )),
    }
}

pub(crate) fn bytes(name: &str, reply: CallReply) -> Result<Vec<u8>, ErrorBody> {
    match reply {
        CallReply::Binary(bytes) => Ok(bytes),
        CallReply::Json(_) => Err(ErrorBody::new(
            codes::INTERNAL,
            format!("`{name}` replied with JSON"),
        )),
    }
}

/// `event`'s payload, when it is an `E`.
pub fn event_payload<E: Event>(
    event: &EventEnvelope,
) -> Option<Result<E::Payload, serde_json::Error>> {
    (event.name == E::NAME).then(|| E::Payload::deserialize(&event.payload))
}

fn unavailable() -> ErrorBody {
    ErrorBody::new(codes::HOST_UNAVAILABLE, "Ratspeak Core is not running")
}

impl HostClient {
    /// Connect and complete the handshake. The receiver yields events once
    /// `subscribe` is called, and `Closed` when the host goes away.
    pub async fn connect(
        endpoint: &Endpoint,
        client: ClientKind,
        app_version: &str,
    ) -> Result<(Self, mpsc::Receiver<Incoming>), ClientError> {
        Self::connect_supporting(endpoint, client, app_version, ApiRange::CURRENT).await
    }

    /// As `connect`, for an app that works with every API version in `api`.
    /// A host outside it is refused with `version_mismatch`, naming the app
    /// to update.
    pub async fn connect_supporting(
        endpoint: &Endpoint,
        client: ClientKind,
        app_version: &str,
        api: ApiRange,
    ) -> Result<(Self, mpsc::Receiver<Incoming>), ClientError> {
        Self::connect_with(endpoint, client, app_version, api, None).await
    }

    /// As `connect_supporting`, presenting `token`: a host that asks for one
    /// (iOS) admits Ratspeak Core and the CLI only with its own.
    pub async fn connect_with(
        endpoint: &Endpoint,
        client: ClientKind,
        app_version: &str,
        api: ApiRange,
        token: Option<Secret>,
    ) -> Result<(Self, mpsc::Receiver<Incoming>), ClientError> {
        Self::connect_declaring(endpoint, client, app_version, api, token, &[]).await
    }

    /// As `connect_with`, naming `capabilities` in the hello (e.g. [`ALERTS_ONLY`]).
    pub async fn connect_declaring(
        endpoint: &Endpoint,
        client: ClientKind,
        app_version: &str,
        api: ApiRange,
        token: Option<Secret>,
        capabilities: &[String],
    ) -> Result<(Self, mpsc::Receiver<Incoming>), ClientError> {
        let connection = connect(endpoint).await?;
        let mut frames = FrameReader::new(connection.reader, MAX_FRAME_LEN);
        let mut writer = connection.writer;
        let hello = ClientMessage::Hello {
            protocol: PROTOCOL,
            app_version: app_version.to_owned(),
            client,
            api: Some(api),
            capabilities: capabilities.to_vec(),
            token,
        };
        write_frame(
            &mut writer,
            &Frame::message(&hello).map_err(TransportError::from)?,
            MAX_FRAME_LEN,
        )
        .await?;
        let reply = frames.next().await?.ok_or(ClientError::Closed)?;
        let welcome = match reply.parse::<HostMessage>().map_err(TransportError::from)? {
            HostMessage::Welcome {
                protocol,
                api: host_api,
                host_version,
                epoch,
                igen,
                rgen,
                identity,
            } => {
                // A host from before API versions cannot refuse this app itself.
                check_api(host_api, &host_version, Some(api)).map_err(ClientError::Rejected)?;
                Welcome {
                    protocol,
                    api: host_api.unwrap_or(api.min),
                    host_version,
                    epoch,
                    igen,
                    rgen,
                    identity,
                }
            }
            HostMessage::Rejected { error } => return Err(ClientError::Rejected(error)),
            _ => return Err(ClientError::Handshake),
        };

        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let igen = Arc::new(AtomicU64::new(welcome.igen));
        let (outbound, queue) = mpsc::channel(OUTBOUND_FRAMES);
        let (incoming, events) = mpsc::channel(INCOMING_EVENTS);
        let (writer_done, stop) = oneshot::channel();
        tokio::spawn(write_frames(writer, queue, writer_done));
        tokio::spawn(read_frames(
            frames,
            Arc::clone(&pending),
            incoming,
            Arc::clone(&igen),
            stop,
        ));
        Ok((
            Self {
                outbound,
                pending,
                next_id: AtomicU64::new(1),
                welcome,
                igen,
            },
            events,
        ))
    }

    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Run a host command in the newest identity session this client has
    /// seen; a command from an ended one gets `conflict`. A vanished host reads
    /// as `host_unavailable`.
    pub async fn call(&self, name: &str, payload: Value) -> Result<CallReply, ErrorBody> {
        let igen = self.igen.load(Ordering::SeqCst);
        self.call_at(name, payload, Some(igen)).await
    }

    /// Run a typed command; the reply decodes into its contract type.
    pub async fn invoke<C: Command>(&self, command: &C) -> Result<C::Reply, ErrorBody> {
        decode::<C>(self.call(C::NAME, encode(command)?).await?)
    }

    /// Run a typed command that replies with raw bytes.
    pub async fn invoke_bytes<C: BinaryCommand>(&self, command: &C) -> Result<Vec<u8>, ErrorBody> {
        bytes(C::NAME, self.call(C::NAME, encode(command)?).await?)
    }

    /// As `call`, refused with `conflict` if the identity session moved past
    /// `igen` before the host ran it.
    pub async fn call_at(
        &self,
        name: &str,
        payload: Value,
        igen: Option<u64>,
    ) -> Result<CallReply, ErrorBody> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(pending) => pending.insert(id, reply),
            None => return Err(unavailable()),
        };
        let mut message = ClientMessage::Call {
            id,
            name: name.to_owned(),
            payload,
            igen,
        };
        let frame = Frame::message(&message);
        message.scrub();
        let sent = match frame {
            Ok(frame) => self.outbound.send(frame).await.is_ok(),
            Err(error) => {
                self.forget(id);
                return Err(ErrorBody::new(codes::BAD_REQUEST, error.to_string()));
            }
        };
        if !sent {
            self.forget(id);
            return Err(unavailable());
        }
        response
            .await
            .unwrap_or_else(|_| Err(unavailable()))
            .map_err(|error| match error.update {
                // The handshake matched API versions, so a missing command is a host behind.
                None if error.code == codes::UNKNOWN_COMMAND => error.with_update(Update::Network),
                _ => error,
            })
    }

    /// Start (or restart) the event stream, replaying from `after` when the
    /// host still holds it. This only queues the request: the host installs
    /// it before it reads this connection's next frame, so a reply to a later
    /// call on this client means it is in place; another connection's calls
    /// are not ordered with it.
    pub async fn subscribe(&self, after: Option<Cursor>) -> Result<(), ClientError> {
        self.send(ClientMessage::Subscribe { after }).await
    }

    /// Send one frame of a stream the host opened; best effort, and false
    /// when the host speaks no streams (protocol 1.0) or the connection is
    /// full or gone.
    pub fn send_stream(&self, stream: u32, data: Vec<u8>) -> bool {
        self.welcome.protocol.has_streams()
            && !self.is_closed()
            && self
                .outbound
                .try_send(Frame::Stream { stream, data })
                .is_ok()
    }

    pub async fn set_visibility(&self, visible: bool) -> Result<(), ClientError> {
        self.send(ClientMessage::SetVisibility {
            visible,
            picking: false,
        })
        .await
    }

    /// The window leaves for a file picker or camera the app opened itself.
    pub async fn leave_to_pick(&self) -> Result<(), ClientError> {
        self.send(ClientMessage::SetVisibility {
            visible: false,
            picking: true,
        })
        .await
    }

    /// Ask the host to stop; honoured for the network app, the messenger, and the CLI.
    pub async fn shutdown_host(&self, reason: &str) -> Result<(), ClientError> {
        self.send(ClientMessage::Shutdown {
            reason: reason.to_owned(),
        })
        .await
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.pending).is_none()
    }

    fn forget(&self, id: u64) {
        if let Some(pending) = lock(&self.pending).as_mut() {
            pending.remove(&id);
        }
    }

    async fn send(&self, message: ClientMessage) -> Result<(), ClientError> {
        let frame = Frame::message(&message).map_err(TransportError::from)?;
        self.outbound
            .send(frame)
            .await
            .map_err(|_| ClientError::Closed)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// `_done` drops with the writer: a Windows pipe's halves share one handle, so
/// the reader must stop too before a dropped client's connection closes.
async fn write_frames(
    mut writer: Writer,
    mut queue: mpsc::Receiver<Frame>,
    _done: oneshot::Sender<()>,
) {
    while let Some(frame) = queue.recv().await {
        if write_frame(&mut writer, &frame, MAX_FRAME_LEN)
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn read_frames(
    mut frames: FrameReader,
    pending: Pending,
    incoming: mpsc::Sender<Incoming>,
    igen: Arc<AtomicU64>,
    mut stop: oneshot::Receiver<()>,
) {
    loop {
        let frame = tokio::select! {
            frame = frames.next() => frame,
            _ = &mut stop => break,
        };
        let Ok(Some(frame)) = frame else { break };
        match frame {
            Frame::Binary { id, data } => complete(&pending, id, Ok(CallReply::Binary(data))),
            Frame::Stream { stream, data } => {
                if incoming
                    .send(Incoming::Stream { stream, data })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            message => match message.parse::<HostMessage>() {
                Ok(HostMessage::Reply {
                    id,
                    result,
                    error,
                    igen: session,
                }) => {
                    if let Some(session) = session {
                        igen.fetch_max(session, Ordering::SeqCst);
                    }
                    let outcome = match error {
                        Some(error) => Err(error),
                        None => Ok(CallReply::Json(result.unwrap_or(Value::Null))),
                    };
                    complete(&pending, id, outcome);
                }
                Ok(HostMessage::Event(event)) => {
                    igen.fetch_max(event.igen, Ordering::SeqCst);
                    if incoming.send(Incoming::Event(event)).await.is_err() {
                        break;
                    }
                }
                Ok(HostMessage::Resync {
                    epoch,
                    igen: session,
                    reason,
                }) => {
                    igen.fetch_max(session, Ordering::SeqCst);
                    let resync = Incoming::Resync {
                        epoch,
                        igen: session,
                        reason,
                    };
                    if incoming.send(resync).await.is_err() {
                        break;
                    }
                }
                Ok(HostMessage::Welcome { .. } | HostMessage::Rejected { .. }) | Err(_) => break,
            },
        }
    }
    let waiting = lock(&pending).take().unwrap_or_default();
    for (_, reply) in waiting {
        let _ = reply.send(Err(unavailable()));
    }
    let _ = incoming.send(Incoming::Closed).await;
}

fn complete(pending: &Pending, id: u64, outcome: Result<CallReply, ErrorBody>) {
    let reply = lock(pending)
        .as_mut()
        .and_then(|pending| pending.remove(&id));
    if let Some(reply) = reply {
        let _ = reply.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratspeak_api::system::GetVersion;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn a_dropped_client_closes_a_connection_whose_halves_share_one_handle() {
        // A Windows pipe's shape: two halves of one stream.
        let (near, mut far) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(near);
        let (outbound, queue) = mpsc::channel(1);
        let (incoming, mut events) = mpsc::channel(1);
        let (done, stop) = oneshot::channel();
        tokio::spawn(write_frames(Box::pin(writer), queue, done));
        tokio::spawn(read_frames(
            FrameReader::new(Box::pin(reader), MAX_FRAME_LEN),
            Arc::new(Mutex::new(Some(HashMap::new()))),
            incoming,
            Arc::new(AtomicU64::new(0)),
            stop,
        ));
        drop(outbound);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("the reader kept the connection open");
        assert!(matches!(closed, Some(Incoming::Closed)));
        assert_eq!(
            far.read(&mut [0; 1]).await.unwrap(),
            0,
            "the host sees it close"
        );
    }

    #[test]
    fn a_reply_this_app_cannot_read_asks_to_update_both_apps() {
        let error = decode::<GetVersion>(CallReply::Json(serde_json::json!({"name": 1})))
            .expect_err("a version reply without a version decoded");
        assert_eq!(error.update, Some(Update::Both));
        let version = decode::<GetVersion>(CallReply::Json(
            serde_json::json!({"name": "Ratspeak Core", "version": "1.0.0"}),
        ))
        .unwrap();
        assert_eq!(version.version, "1.0.0");
    }
}
