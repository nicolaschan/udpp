use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use crossbeam::channel::{unbounded, Receiver, Sender};
use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;
use tokio::{sync::mpsc::UnboundedSender, task::JoinHandle, time};
use uuid::Uuid;

use crate::{
    snow_types::{
        LossyTransportState, ReceiveResponseResult, SnowInitiation, SnowInitiator, SnowResponder,
        SnowResponse,
    },
    veq::{ConnectionInfo, VeqError},
};

pub type SessionId = Uuid;

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionPacket {
    pub id: SessionId,
    pub data: Vec<u8>,
}

impl SessionPacket {
    pub fn new(id: SessionId, data: Vec<u8>) -> SessionPacket {
        SessionPacket { id, data }
    }
}

#[derive(Debug)]
pub struct Outgoing {
    pub dest: SocketAddr,
    pub packet: SessionPacket,
    pub ttl: u32,
}

#[derive(Deserialize, Serialize)]
pub enum RawMessage {
    HandshakePoke,
    HandshakeInitiation(SnowInitiation),
    HandshakeResponse(SnowResponse),
    Encrypted(Vec<u8>),
}

impl RawMessage {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::HandshakePoke => "HandshakePoke",
            Self::HandshakeInitiation(_) => "HandshakeInitiation",
            Self::HandshakeResponse(_) => "HandshakeResponse",
            Self::Encrypted(_) => "Encrypted",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Message {
    Keepalive,
    Payload(Vec<u8>),
}

pub enum IncomingOutcome<R, P> {
    Ready(R),
    Rejected(P),
}

pub type PokerIncomingOutcome = IncomingOutcome<ReadyPoker, PendingSessionPoker>;
pub type InitiatorIncomingOutcome = IncomingOutcome<ReadyInitiator, PendingSessionInitiator>;
pub type ResponderIncomingOutcome = IncomingOutcome<ReadyResponder, PendingSessionResponder>;

pub struct PendingSessionPoker {
    handle: JoinHandle<()>,
    waker: Arc<Mutex<Option<Waker>>>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    responder: SnowResponder,
}

impl PendingSessionPoker {
    pub async fn new(
        sender: UnboundedSender<Outgoing>,
        id: SessionId,
        conn_info: ConnectionInfo,
        responder: SnowResponder,
    ) -> PendingSessionPoker {
        let addresses = conn_info.addresses;
        let sender_clone = sender.clone();
        let handle = tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            let serialized_message = bincode::serialize(&RawMessage::HandshakePoke)
                .expect("Failed to serialize handshake poke");
            loop {
                interval.tick().await;
                addresses.clone().into_iter().for_each(|addr| {
                    if let Err(e) = sender_clone.send(Outgoing {
                        dest: addr,
                        packet: SessionPacket::new(id, serialized_message.clone()),
                        ttl: 64,
                    }) {
                        log::warn!("Could not send handshake poke to {addr}: {}", e);
                    };
                });
            }
        });
        PendingSessionPoker {
            handle,
            waker: Arc::new(Mutex::new(None)),
            id,
            sender,
            responder,
        }
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowInitiation), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .map_err(|error| ("Invalid", anyhow::Error::from(error)))?;
        let packet_kind = raw_message.kind();
        match raw_message {
            RawMessage::HandshakeInitiation(initiation) => Ok((packet_kind, initiation)),
            _ => Err((
                packet_kind,
                anyhow::anyhow!("Deserialized message not of type HandshakeInitiation."),
            )),
        }
    }

    pub async fn handle_incoming(
        self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> PokerIncomingOutcome {
        match self.parse_incoming(packet) {
            Ok((_packet_kind, initiation)) => {
                {
                    let mut guard = self.waker.lock().unwrap();
                    if let Some(waker) = guard.take() {
                        waker.wake_by_ref();
                    }
                }
                IncomingOutcome::Ready(ReadyPoker {
                    pending: self,
                    src,
                    initiation,
                })
            }
            Err((_packet_kind, _error)) => IncomingOutcome::Rejected(self),
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

pub struct ReadyPoker {
    pending: PendingSessionPoker,
    src: SocketAddr,
    initiation: SnowInitiation,
}

impl ReadyPoker {
    pub async fn into_responder(self) -> anyhow::Result<PendingSessionResponder> {
        let PendingSessionPoker {
            handle,
            sender,
            id,
            responder,
            ..
        } = self.pending;
        handle.abort();
        let (transport, response) = responder.response(self.initiation)?;
        Ok(PendingSessionResponder::new(sender, id, self.src, transport, response).await)
    }
}

pub struct PendingSessionInitiator {
    handle: JoinHandle<()>,
    waker: Arc<Mutex<Option<Waker>>>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    initiator: SnowInitiator,
}

pub enum SessionResult<E> {
    Ok(Session),
    Err(E),
}

impl PendingSessionInitiator {
    pub async fn new(
        sender: UnboundedSender<Outgoing>,
        id: SessionId,
        conn_info: ConnectionInfo,
        initiator: SnowInitiator,
    ) -> PendingSessionInitiator {
        let addresses = conn_info.addresses;
        let sender_clone = sender.clone();
        let initiation = initiator.initiation();
        let handle = tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            let serialized_message =
                bincode::serialize(&RawMessage::HandshakeInitiation(initiation))
                    .expect("Failed to serialize handshake initiation");
            loop {
                interval.tick().await;
                addresses.clone().into_iter().for_each(|addr| {
                    if let Err(e) = sender_clone.send(Outgoing {
                        dest: addr,
                        packet: SessionPacket::new(id, serialized_message.clone()),
                        ttl: 64,
                    }) {
                        log::warn!("Could not send handshake initiation to {addr}: {}", e);
                    };
                });
            }
        });
        PendingSessionInitiator {
            handle,
            waker: Arc::new(Mutex::new(None)),
            id,
            sender,
            initiator,
        }
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowResponse), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .map_err(|error| ("Invalid", anyhow::Error::from(error)))?;
        let packet_kind = raw_message.kind();
        match raw_message {
            RawMessage::HandshakeResponse(response) => Ok((packet_kind, response)),
            _ => Err((
                packet_kind,
                anyhow::anyhow!("Deserialized message not of type HandshakeResponse."),
            )),
        }
    }

    pub async fn handle_incoming(
        self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> InitiatorIncomingOutcome {
        match self.parse_incoming(packet) {
            Ok((_packet_kind, response)) => {
                {
                    let mut guard = self.waker.lock().unwrap();
                    if let Some(waker) = guard.take() {
                        waker.wake_by_ref();
                    }
                }
                IncomingOutcome::Ready(ReadyInitiator {
                    pending: self,
                    src,
                    response,
                })
            }
            Err((_packet_kind, _error)) => IncomingOutcome::Rejected(self),
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

pub struct ReadyInitiator {
    pending: PendingSessionInitiator,
    src: SocketAddr,
    response: SnowResponse,
}

impl ReadyInitiator {
    pub async fn into_session(self) -> anyhow::Result<SessionResult<PendingSessionInitiator>> {
        let PendingSessionInitiator {
            handle,
            waker,
            id,
            sender,
            initiator,
            ..
        } = self.pending;
        handle.abort();
        match initiator.receive_response(self.response)? {
            ReceiveResponseResult::Ok(transport) => Ok(SessionResult::Ok(Session::new(
                id, self.src, sender, transport,
            )?)),
            ReceiveResponseResult::Err(initiator) => {
                Ok(SessionResult::Err(PendingSessionInitiator {
                    handle,
                    waker,
                    id,
                    sender,
                    initiator: *initiator,
                }))
            }
        }
    }
}

pub struct PendingSessionResponder {
    handle: JoinHandle<()>,
    remote_addr: SocketAddr,
    waker: Arc<Mutex<Option<Waker>>>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    transport: LossyTransportState,
}

impl PendingSessionResponder {
    pub async fn new(
        sender: UnboundedSender<Outgoing>,
        id: SessionId,
        remote_addr: SocketAddr,
        transport: LossyTransportState,
        response: SnowResponse,
    ) -> PendingSessionResponder {
        let sender_clone = sender.clone();
        let serialized_message = bincode::serialize(&RawMessage::HandshakeResponse(response))
            .expect("Failed to serialize handshake response");
        let handle = tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            loop {
                interval.tick().await;
                if let Err(e) = sender_clone.send(Outgoing {
                    dest: remote_addr,
                    packet: SessionPacket::new(id, serialized_message.clone()),
                    ttl: 64,
                }) {
                    log::warn!("Could not send handshake response to {remote_addr}: {}", e);
                };
            }
        });
        PendingSessionResponder {
            handle,
            remote_addr,
            waker: Arc::new(Mutex::new(None)),
            id,
            sender,
            transport,
        }
    }

    async fn parse_incoming(&mut self, packet: &SessionPacket) -> anyhow::Result<Message> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)?;
        let RawMessage::Encrypted(encrypted) = raw_message else {
            return Err(anyhow::anyhow!(
                "Deserialized message not of type Encrypted."
            ));
        };
        let mut decrypted = [0u8; 65535];
        let len = self
            .transport
            .read_message(&encrypted, &mut decrypted)
            .await?;
        let message = bincode::deserialize::<Message>(&decrypted[..len])?;
        Ok(message)
    }

    pub async fn handle_incoming(
        mut self,
        _src: SocketAddr,
        packet: &SessionPacket,
    ) -> ResponderIncomingOutcome {
        match self.parse_incoming(packet).await {
            Ok(Message::Keepalive) => {
                {
                    let mut guard = self.waker.lock().unwrap();
                    if let Some(waker) = guard.take() {
                        waker.wake_by_ref();
                    }
                }
                IncomingOutcome::Ready(ReadyResponder(self))
            }
            Ok(Message::Payload(_)) | Err(_) => IncomingOutcome::Rejected(self),
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

pub struct ReadyResponder(PendingSessionResponder);

impl ReadyResponder {
    pub async fn into_session(self) -> anyhow::Result<Session> {
        let PendingSessionResponder {
            handle,
            id,
            remote_addr,
            sender,
            transport,
            ..
        } = self.0;
        handle.abort();
        Ok(Session::new(id, remote_addr, sender, transport)?)
    }
}

pub struct Session {
    id: SessionId,
    pub remote_addr: SocketAddr,
    sender: UnboundedSender<Outgoing>,
    messages_sender: Sender<Vec<u8>>,
    messages_receiver: Receiver<Vec<u8>>,
    wakers: Arc<Mutex<BTreeMap<Uuid, Waker>>>,
    heartbeat: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    transport: Arc<tokio::sync::Mutex<LossyTransportState>>,
}

impl Session {
    fn new(
        id: SessionId,
        remote_addr: SocketAddr,
        sender: UnboundedSender<Outgoing>,
        transport: LossyTransportState,
    ) -> Result<Session, bincode::Error> {
        let (messages_sender, messages_receiver) = unbounded();
        let wakers = Arc::new(Mutex::new(BTreeMap::new()));
        let transport = Arc::new(tokio::sync::Mutex::new(transport));

        let heartbeat = Arc::new(AtomicBool::new(true));
        let dead = Arc::new(AtomicBool::new(false));
        let dead_clone = dead.clone();

        let sender_clone = sender.clone();
        let transport_clone = transport.clone();
        let keepalive_serialized = bincode::serialize(&Message::Keepalive)?;
        tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            loop {
                interval.tick().await;
                let mut encrypted = [0u8; 65535];
                let mut guard = transport_clone.lock().await;
                let len = guard
                    .write_message(&keepalive_serialized, &mut encrypted)
                    .await;
                if let Err(e) = len {
                    log::debug!("Failed to write keepalive_serialized message: {e}");
                    continue;
                }
                let len = len.unwrap();
                let serialized_message =
                    bincode::serialize(&RawMessage::Encrypted(encrypted[..len].to_vec()));
                if let Err(e) = serialized_message {
                    log::debug!("Failed to serialize encrypted keepalive_serialized message: {e}");
                    continue;
                }
                let serialized_message = serialized_message.unwrap();
                if let Err(e) = sender_clone.send(Outgoing {
                    dest: remote_addr,
                    packet: SessionPacket::new(id, serialized_message),
                    ttl: 64,
                }) {
                    log::debug!(
                        "Failed to send serialized encrypted keepalive_serialized message: {e}"
                    );
                    continue;
                }
                if dead_clone.load(Ordering::Acquire) {
                    break;
                }
            }
        });

        let heartbeat_clone = heartbeat.clone();
        let dead_clone = dead.clone();
        let wakers_clone = wakers.clone();
        tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(5000));
            loop {
                interval.tick().await;
                if !heartbeat_clone.load(Ordering::Acquire) {
                    // This session has died, so clean up all remaining wakers
                    dead_clone.store(true, Ordering::Release);
                    let guard = wakers_clone.lock().unwrap();
                    guard.clone().values().for_each(|w: &Waker| w.wake_by_ref());
                    break;
                }
                heartbeat_clone.store(false, Ordering::Release);
            }
        });
        Ok(Session {
            id,
            remote_addr,
            sender,
            messages_sender,
            messages_receiver,
            wakers,
            heartbeat,
            dead,
            transport,
        })
    }
    pub async fn handle_incoming(&mut self, packet: SessionPacket) -> anyhow::Result<()> {
        match bincode::deserialize::<RawMessage>(&packet.data)? {
            RawMessage::HandshakePoke => {}
            RawMessage::HandshakeInitiation(_) => {}
            RawMessage::HandshakeResponse(_) => {}
            RawMessage::Encrypted(encrypted) => {
                let mut data = [0u8; 65535];
                let mut guard = self.transport.lock().await;
                let len = guard.read_message(&encrypted, &mut data).await?;
                let message = bincode::deserialize::<Message>(&data[..len])?;
                match message {
                    Message::Keepalive => {
                        self.heartbeat.store(true, Ordering::Release);
                    }
                    Message::Payload(data) => {
                        self.messages_sender.send(data)?;
                        let mut wakers_guard = self.wakers.lock().unwrap();
                        if let Some((_uuid, w)) = wakers_guard.pop_first() {
                            w.wake_by_ref();
                        }
                    }
                }
            }
        }
        Ok(())
    }
    pub async fn send(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        if self.is_dead() {
            return Err(anyhow::anyhow!("Can't send because am dead"));
        }
        let serialized_message = bincode::serialize(&Message::Payload(data))?;
        let mut encrypted = [0u8; 65535];
        let mut guard = self.transport.lock().await;
        let len = guard
            .write_message(&serialized_message, &mut encrypted)
            .await?;
        let message = RawMessage::Encrypted(encrypted[..len].to_vec());
        let serialized = bincode::serialize(&message)?;
        let packet = SessionPacket::new(self.id, serialized);
        self.sender.send(Outgoing {
            dest: self.remote_addr,
            packet,
            ttl: 64,
        })?;
        Ok(())
    }
    pub fn recv(&mut self) -> Option<Receiving> {
        if self.is_dead() {
            return None;
        }
        Some(Receiving::new(
            self.wakers.clone(),
            self.messages_receiver.clone(),
            self.dead.clone(),
        ))
    }
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }
    pub fn close(&self) {
        self.dead.store(true, Ordering::Release);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct Receiving {
    wakers: Arc<Mutex<BTreeMap<Uuid, Waker>>>,
    receiver: Receiver<Vec<u8>>,
    dead: Arc<AtomicBool>,
    id: Uuid,
}

impl Receiving {
    pub fn new(
        wakers: Arc<Mutex<BTreeMap<Uuid, Waker>>>,
        receiver: Receiver<Vec<u8>>,
        dead: Arc<AtomicBool>,
    ) -> Receiving {
        let id = Uuid::new_v4();
        Receiving {
            wakers,
            receiver,
            dead,
            id,
        }
    }
}

impl Future for Receiving {
    type Output = Result<Vec<u8>, VeqError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.dead.load(Ordering::Acquire) {
            return Poll::Ready(Err(VeqError::Disconnected));
        }
        match self.receiver.try_recv() {
            Ok(data) => {
                let mut guard = self.wakers.lock().unwrap();
                guard.remove(&self.id);
                Poll::Ready(Ok(data))
            }
            Err(_) => {
                let mut guard = self.wakers.lock().unwrap();
                guard.insert(self.id, cx.waker().to_owned());
                Poll::Pending
            }
        }
    }
}
