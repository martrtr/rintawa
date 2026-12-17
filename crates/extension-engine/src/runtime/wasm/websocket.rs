//! Activation-scoped WebSockets. Guest calls never block on a peer or a full queue.
use crate::runtime::wasm::{
    WasmHostState,
    bindings::rintawa::engine::websocket::{
        Client, CloseFrame as WitClose, Error, Event, Host, Message, Options, Server,
    },
};
use crate::runtime_permissions::RuntimeCancellation;
use rintawa_sdk::{contracts::ComponentRef, runtime_permissions::RuntimePermission as Permission};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{
    Notify, Semaphore,
    mpsc::{
        self,
        error::{TryRecvError, TrySendError},
    },
};
use tokio_tungstenite::tungstenite::{
    Message as Frame,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

#[cfg(test)]
mod tests;
mod transport;

static WORKERS: Semaphore = Semaphore::const_new(64);
// Bound queue capacity across all Stores, even when a guest stops polling
// after its peer disconnects. Keep the reservation until both halves drop.
static BUFFER_BYTES: Semaphore = Semaphore::const_new(256 * 1024 * 1024);
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const QUEUE_DEPTH: usize = 4;

type Result<T> = std::result::Result<T, Error>;
type Incoming = mpsc::Sender<Result<Event>>;

#[derive(PartialEq)]
enum Phase {
    Connecting,
    Open,
    Closing,
    Ended,
}

pub(super) struct Socket {
    pub(super) owner: ComponentRef,
    activation: u64,
    grants: Vec<Arc<RuntimeCancellation>>,
    stop: Arc<Notify>,
    input: mpsc::Receiver<Result<Event>>,
    output: mpsc::Sender<Frame>,
    limit: usize,
    phase: Phase,
    _buffers: Arc<tokio::sync::SemaphorePermit<'static>>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}
impl Socket {
    fn revoked(&self) -> bool {
        self.grants.iter().any(|token| token.is_cancelled())
    }
}

struct Admission {
    owner: ComponentRef,
    activation: u64,
    stop: Arc<Notify>,
    grants: Vec<Arc<RuntimeCancellation>>,
    limit: usize,
    timeout: Duration,
    permit: tokio::sync::SemaphorePermit<'static>,
}

impl Admission {
    fn new(state: &mut WasmHostState, limits: Options, permissions: &[Permission]) -> Result<Self> {
        let (owner, activation) = identity(state)?;
        let limit = limits.max_message_bytes as usize;
        if !(1..=MAX_MESSAGE).contains(&limit)
            || !(1..=120_000).contains(&limits.handshake_timeout_ms)
        {
            return Err(Error::LimitExceeded);
        }
        state.websockets.retain(|_, s| !s.revoked());
        if state
            .websockets
            .values()
            .filter(|s| s.owner == owner)
            .count()
            >= state.max_network_handles
        {
            return Err(Error::LimitExceeded);
        }
        let stop = Arc::new(Notify::new());
        let mut grants = Vec::new();
        for &permission in permissions {
            let wake = stop.clone();
            let token = state
                .runtime_permissions
                .register_resource(
                    &owner,
                    activation,
                    permission,
                    Some(Box::new(move || wake.notify_one())),
                )
                .map_err(|_| Error::PermissionDenied)?;
            grants.push(token);
        }
        Ok(Self {
            owner,
            activation,
            stop,
            grants,
            limit,
            timeout: Duration::from_millis(limits.handshake_timeout_ms.into()),
            permit: WORKERS.try_acquire().map_err(|_| Error::LimitExceeded)?,
        })
    }

    fn launch(
        self,
        state: &mut WasmHostState,
        prepare: impl FnOnce(&mut WasmHostState) -> Result<transport::Start>,
    ) -> Result<u64> {
        let Self {
            owner,
            activation,
            stop,
            grants,
            limit,
            timeout,
            permit,
        } = self;
        let id = state.next_websocket;
        state.next_websocket = id.checked_add(1).ok_or(Error::LimitExceeded)?;
        let bytes = limit.max(16 * 1024) * (2 * QUEUE_DEPTH + 2);
        let buffers = Arc::new(
            BUFFER_BYTES
                .try_acquire_many(bytes as u32)
                .map_err(|_| Error::LimitExceeded)?,
        );
        let worker_buffers = buffers.clone();
        let (events, input) = mpsc::channel(QUEUE_DEPTH);
        let (output, commands) = mpsc::channel(QUEUE_DEPTH);
        let cancelled = stop.clone();
        // Do not take an accepted TCP stream until worker admission succeeds.
        let (submit, ready) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("rintawa-ws".into())
            .spawn(move || {
                let _permit = permit;
                let _buffers = worker_buffers;
                let Ok(start) = ready.recv() else { return };
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = events.try_send(Err(Error::Unavailable));
                    return;
                };
                rt.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancelled.notified() => {},
                        _ = async {
                            let result = transport::run(start, limit, timeout, commands, &events).await;
                            let _ = events.send(result.map(|()| Event::Ended)).await;
                        } => {}
                    }
                });
            })
            .map_err(|_| Error::Unavailable)?;
        submit
            .send(prepare(state)?)
            .map_err(|_| Error::Unavailable)?;
        state.websockets.insert(
            id,
            Socket {
                owner,
                activation,
                grants,
                stop,
                input,
                output,
                limit,
                phase: Phase::Connecting,
                _buffers: buffers,
            },
        );
        Ok(id)
    }
}

fn identity(state: &WasmHostState) -> Result<(ComponentRef, u64)> {
    if !state.network_access_active {
        return Err(Error::AccessNotActive);
    }
    let ctx = state
        .execution_context
        .as_ref()
        .ok_or(Error::AccessNotActive)?;
    let owner = ctx.principal.component();
    if state.current_execution_owner() != Some(&owner) {
        return Err(Error::PermissionDenied);
    }
    Ok((owner, ctx.principal.activation))
}
fn socket(state: &mut WasmHostState, id: u64) -> Result<&mut Socket> {
    let (owner, activation) = identity(state)?;
    let s = state.websockets.get_mut(&id).ok_or(Error::UnknownHandle)?;
    if s.owner != owner || s.activation != activation || s.revoked() {
        return Err(Error::PermissionDenied);
    }
    Ok(s)
}

impl Host for WasmHostState {
    fn connect(&mut self, request: Client, limits: Options) -> Result<u64> {
        let (start, extra) = transport::client(request)?;
        let mut permissions = vec![Permission::WebsocketConnect];
        permissions.extend(extra);
        Admission::new(self, limits, &permissions)?.launch(self, |_| Ok(start))
    }
    fn upgrade(&mut self, id: u64, response: Server, limits: Options) -> Result<u64> {
        let handshake = transport::prepare_upgrade(response)?;
        let admission = Admission::new(self, limits, &[Permission::LoopbackListen])?;
        let owner = admission.owner.clone();
        let activation = admission.activation;
        admission.launch(self, |state| {
            let (stream, previous) = state
                .take_accepted_stream(id, &owner, activation)
                .ok_or(Error::UnknownHandle)?;
            if previous.revoked.load(Ordering::Acquire) {
                return Err(Error::PermissionDenied);
            }
            Ok(transport::Start::Server(stream, handshake))
        })
    }
    fn poll(&mut self, id: u64) -> Result<Event> {
        let s = socket(self, id)?;
        if s.phase == Phase::Ended {
            return Ok(Event::Ended);
        }
        let event = match s.input.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => return Ok(Event::Pending),
            Err(TryRecvError::Disconnected) => Err(Error::Disconnected),
        };
        match &event {
            Ok(Event::Opened(_)) => s.phase = Phase::Open,
            Ok(Event::Received(Message::Close(_))) => s.phase = Phase::Closing,
            Ok(Event::Ended | Event::Rejected(_)) | Err(_) => s.phase = Phase::Ended,
            _ => {}
        }
        event
    }
    fn send(&mut self, id: u64, data: Message) -> Result<()> {
        let s = socket(self, id)?;
        if s.phase != Phase::Open {
            return Err(Error::InvalidState);
        }
        let frame = outgoing(data, s.limit)?;
        let closing = frame.is_close();
        s.output.try_send(frame).map_err(|e| match e {
            TrySendError::Full(_) => Error::WouldBlock,
            TrySendError::Closed(_) => Error::Disconnected,
        })?;
        if closing {
            s.phase = Phase::Closing
        }
        Ok(())
    }
    fn close(&mut self, id: u64) -> Result<()> {
        socket(self, id)?;
        self.websockets.remove(&id);
        Ok(())
    }
}

fn outgoing(data: Message, limit: usize) -> Result<Frame> {
    Ok(match data {
        Message::Text(s) if s.len() <= limit => Frame::Text(s.into()),
        Message::Binary(b) if b.len() <= limit => Frame::Binary(b.into()),
        Message::Ping(b) if b.len() <= 125 => Frame::Ping(b.into()),
        Message::Pong(b) if b.len() <= 125 => Frame::Pong(b.into()),
        Message::Close(None) => Frame::Close(None),
        Message::Close(Some(f)) => {
            let code = CloseCode::from(f.code);
            if !code.is_allowed() || f.reason.len() > 123 {
                return Err(Error::InvalidMessage);
            }
            Frame::Close(Some(CloseFrame {
                code,
                reason: f.reason.into(),
            }))
        }
        _ => return Err(Error::MessageTooLarge),
    })
}
fn incoming(frame: Frame) -> Result<Message> {
    Ok(match frame {
        Frame::Text(s) => Message::Text(s.to_string()),
        Frame::Binary(b) => Message::Binary(b.to_vec()),
        Frame::Ping(b) => Message::Ping(b.to_vec()),
        Frame::Pong(b) => Message::Pong(b.to_vec()),
        Frame::Close(f) => Message::Close(f.map(|f| WitClose {
            code: f.code.into(),
            reason: f.reason.to_string(),
        })),
        Frame::Frame(_) => return Err(Error::Protocol),
    })
}
