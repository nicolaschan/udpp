use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use crossbeam::channel::{unbounded, Receiver, Sender};
use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;
use tokio::{sync::mpsc::UnboundedSender, task::JoinHandle, time};
use uuid::Uuid;

use crate::{
    snow_types::{
        LossyTransportState, ReceiveResponseResult, SnowInitiation, SnowInitiator, SnowPublicKey,
        SnowResponder, SnowResponse,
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

impl Message {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Keepalive => "Keepalive",
            Self::Payload(_) => "Payload",
        }
    }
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
    remote_public_key: SnowPublicKey,
    started_at: Instant,
}

impl PendingSessionPoker {
    pub async fn new(
        sender: UnboundedSender<Outgoing>,
        id: SessionId,
        conn_info: ConnectionInfo,
        responder: SnowResponder,
    ) -> PendingSessionPoker {
        let remote_public_key = conn_info.public_key.clone();
        let addresses = conn_info.addresses;
        let target_count = addresses.len();
        let ipv4_targets = addresses.iter().filter(|addr| addr.is_ipv4()).count();
        let ipv6_targets = addresses.iter().filter(|addr| addr.is_ipv6()).count();
        let mut targets: Vec<SocketAddr> = addresses.iter().copied().collect();
        targets.sort();
        log::debug!(
            "PendingSessionPoker created session={} targets={} ipv4_targets={} ipv6_targets={} remote_public_key={} addresses={:?}",
            id,
            target_count,
            ipv4_targets,
            ipv6_targets,
            remote_public_key.clone().base64(),
            targets
        );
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
            remote_public_key,
            started_at: Instant::now(),
        }
    }

    fn log_ready(&self, src: SocketAddr, packet_len: usize, packet_kind: &'static str) {
        log::debug!(
            "PendingSessionPoker ready session={} src={} packet_len={} packet_kind={} elapsed_ms={}",
            self.id,
            src,
            packet_len,
            packet_kind,
            self.started_at.elapsed().as_millis()
        );
    }

    fn log_rejected(
        &self,
        src: SocketAddr,
        packet_len: usize,
        packet_kind: &'static str,
        error: &anyhow::Error,
    ) {
        log::debug!(
            "PendingSessionPoker rejected packet session={} src={} packet_len={} packet_kind={} elapsed_ms={} err={error:#}",
            self.id,
            src,
            packet_len,
            packet_kind,
            self.started_at.elapsed().as_millis()
        );
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowInitiation), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .context("failed to deserialize RawMessage")
            .map_err(|error| ("Invalid", error))?;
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
        let packet_len = packet.data.len();
        match self.parse_incoming(packet) {
            Ok((packet_kind, initiation)) => {
                self.log_ready(src, packet_len, packet_kind);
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
            Err((packet_kind, error)) => {
                self.log_rejected(src, packet_len, packet_kind, &error);
                IncomingOutcome::Rejected(self)
            }
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

struct IncomingRejection {
    packet_kind: &'static str,
    message_kind: Option<&'static str>,
    error: anyhow::Error,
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
            remote_public_key,
            ..
        } = self.pending;
        handle.abort();
        let (transport, response) = responder.response(self.initiation)?;
        Ok(PendingSessionResponder::new(
            sender,
            id,
            self.src,
            transport,
            response,
            remote_public_key,
        )
        .await)
    }
}

pub struct PendingSessionInitiator {
    handle: JoinHandle<()>,
    waker: Arc<Mutex<Option<Waker>>>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    initiator: SnowInitiator,
    started_at: Instant,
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
        let target_count = addresses.len();
        let ipv4_targets = addresses.iter().filter(|addr| addr.is_ipv4()).count();
        let ipv6_targets = addresses.iter().filter(|addr| addr.is_ipv6()).count();
        let sender_clone = sender.clone();
        let initiation = initiator.initiation();
        let handle = tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            let serialized_message =
                bincode::serialize(&RawMessage::HandshakeInitiation(initiation))
                    .expect("Failed to serialize handshake initiation");
            let initiation_len = serialized_message.len();
            loop {
                interval.tick().await;
                log::debug!(
                    "PendingSessionInitiator sending HandshakeInitiation session={} targets={} ipv4_targets={} ipv6_targets={} packet_len={}",
                    id,
                    target_count,
                    ipv4_targets,
                    ipv6_targets,
                    initiation_len
                );
                addresses.clone().into_iter().for_each(|addr| {
                    if let Err(e) = sender_clone.send(Outgoing {
                        dest: addr,
                        packet: SessionPacket::new(id, serialized_message.clone()),
                        ttl: 64,
                    }) {
                        log::warn!(
                            "Could not send handshake initiation session={} to {}: {}",
                            id,
                            addr,
                            e
                        );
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
            started_at: Instant::now(),
        }
    }

    fn log_ready(&self, src: SocketAddr, packet_len: usize, packet_kind: &'static str) {
        log::debug!(
            "PendingSessionInitiator ready session={} src={} packet_len={} packet_kind={} elapsed_ms={}",
            self.id,
            src,
            packet_len,
            packet_kind,
            self.started_at.elapsed().as_millis()
        );
    }

    fn log_rejected(
        &self,
        src: SocketAddr,
        packet_len: usize,
        packet_kind: &'static str,
        error: &anyhow::Error,
    ) {
        log::debug!(
            "PendingSessionInitiator rejected packet session={} src={} packet_len={} packet_kind={} elapsed_ms={} err={error:#}",
            self.id,
            src,
            packet_len,
            packet_kind,
            self.started_at.elapsed().as_millis()
        );
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowResponse), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .context("failed to deserialize RawMessage")
            .map_err(|error| ("Invalid", error))?;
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
        let packet_len = packet.data.len();
        match self.parse_incoming(packet) {
            Ok((packet_kind, response)) => {
                self.log_ready(src, packet_len, packet_kind);
                {
                    let mut guard = self.waker.lock().unwrap();
                    if let Some(waker) = guard.take() {
                        waker.wake_by_ref();
                    }
                }
                IncomingOutcome::Ready(ReadyInitiator {
                    pending: self,
                    src,
                    packet_len,
                    response,
                })
            }
            Err((packet_kind, error)) => {
                self.log_rejected(src, packet_len, packet_kind, &error);
                IncomingOutcome::Rejected(self)
            }
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

pub struct ReadyInitiator {
    pending: PendingSessionInitiator,
    src: SocketAddr,
    packet_len: usize,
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
            started_at,
            ..
        } = self.pending;
        handle.abort();
        let elapsed = started_at.elapsed();
        match initiator.receive_response(self.response)? {
            ReceiveResponseResult::Ok(transport) => {
                log::debug!(
                    "PendingSessionInitiator -> Session session={} src={} remote_addr={} packet_len={} elapsed_ms={}",
                    id,
                    self.src,
                    self.src,
                    self.packet_len,
                    elapsed.as_millis()
                );
                Ok(SessionResult::Ok(Session::new(
                    id, self.src, sender, transport,
                )?))
            }
            ReceiveResponseResult::Err(initiator) => {
                Ok(SessionResult::Err(PendingSessionInitiator {
                    handle,
                    waker,
                    id,
                    sender,
                    initiator: *initiator,
                    started_at,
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
    started_at: Instant,
    rejected_packets: u64,
}

impl PendingSessionResponder {
    pub async fn new(
        sender: UnboundedSender<Outgoing>,
        id: SessionId,
        remote_addr: SocketAddr,
        transport: LossyTransportState,
        response: SnowResponse,
        remote_public_key: SnowPublicKey,
    ) -> PendingSessionResponder {
        let sender_clone = sender.clone();
        let serialized_message = bincode::serialize(&RawMessage::HandshakeResponse(response))
            .expect("Failed to serialize handshake response");
        log::debug!(
            "PendingSessionResponder created session={} remote_addr={} response_len={} remote_public_key={}",
            id,
            remote_addr,
            serialized_message.len(),
            remote_public_key.clone().base64()
        );
        let handle = tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            loop {
                interval.tick().await;
                log::debug!(
                    "PendingSessionResponder sending HandshakeResponse session={} remote_addr={}",
                    id,
                    remote_addr,
                );
                if let Err(e) = sender_clone.send(Outgoing {
                    dest: remote_addr,
                    packet: SessionPacket::new(id, serialized_message.clone()),
                    ttl: 64,
                }) {
                    log::warn!(
                        "Could not send handshake response session={} to {}: {}",
                        id,
                        remote_addr,
                        e
                    );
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
            started_at: Instant::now(),
            rejected_packets: 0,
        }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    fn log_ready(
        &self,
        src: SocketAddr,
        packet_len: usize,
        packet_kind: &'static str,
        message_kind: &'static str,
    ) {
        log::debug!(
            "PendingSessionResponder ready session={} src={} packet_len={} packet_kind={} message_kind={} committed_remote_addr={} elapsed_ms={} rejections={}",
            self.id,
            src,
            packet_len,
            packet_kind,
            message_kind,
            self.remote_addr,
            self.started_at.elapsed().as_millis(),
            self.rejected_packets
        );
    }

    fn log_rejected(
        &self,
        src: SocketAddr,
        packet_len: usize,
        packet_kind: &'static str,
        message_kind: Option<&'static str>,
        error: &anyhow::Error,
    ) {
        log::debug!(
            "PendingSessionResponder rejected packet session={} src={} packet_len={} packet_kind={} message_kind={:?} committed_remote_addr={} elapsed_ms={} rejections={} err={error:#}",
            self.id,
            src,
            packet_len,
            packet_kind,
            message_kind,
            self.remote_addr,
            self.started_at.elapsed().as_millis(),
            self.rejected_packets
        );
    }

    fn reject(
        mut self,
        src: SocketAddr,
        packet_len: usize,
        packet_kind: &'static str,
        message_kind: Option<&'static str>,
        error: anyhow::Error,
    ) -> ResponderIncomingOutcome {
        self.rejected_packets = self.rejected_packets.saturating_add(1);
        self.log_rejected(src, packet_len, packet_kind, message_kind, &error);
        IncomingOutcome::Rejected(self)
    }

    async fn parse_incoming(
        &mut self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, Message), IncomingRejection> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .context("failed to deserialize RawMessage")
            .map_err(|error| IncomingRejection {
                packet_kind: "Invalid",
                message_kind: None,
                error,
            })?;
        let packet_kind = raw_message.kind();
        let RawMessage::Encrypted(encrypted) = raw_message else {
            return Err(IncomingRejection {
                packet_kind,
                message_kind: None,
                error: anyhow::anyhow!("Deserialized message not of type Encrypted."),
            });
        };
        let mut decrypted = [0u8; 65535];
        let len = self
            .transport
            .read_message(&encrypted, &mut decrypted)
            .await
            .map_err(|error| IncomingRejection {
                packet_kind,
                message_kind: None,
                error,
            })?;
        let message = bincode::deserialize::<Message>(&decrypted[..len])
            .context("failed to deserialize decrypted Message")
            .map_err(|error| IncomingRejection {
                packet_kind,
                message_kind: None,
                error,
            })?;
        Ok((packet_kind, message))
    }

    pub async fn handle_incoming(
        mut self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> ResponderIncomingOutcome {
        let packet_len = packet.data.len();
        let (packet_kind, message) = match self.parse_incoming(packet).await {
            Ok(value) => value,
            Err(rejection) => {
                return self.reject(
                    src,
                    packet_len,
                    rejection.packet_kind,
                    rejection.message_kind,
                    rejection.error,
                );
            }
        };
        let message_kind = message.kind();
        match message {
            Message::Keepalive => {
                {
                    let mut guard = self.waker.lock().unwrap();
                    if let Some(waker) = guard.take() {
                        waker.wake_by_ref();
                    }
                }
                self.log_ready(src, packet_len, packet_kind, message_kind);
                IncomingOutcome::Ready(ReadyResponder {
                    pending: self,
                    src,
                    packet_len,
                })
            }
            Message::Payload(_) => {
                let error =
                    anyhow::anyhow!("Deserialized decrypted message not of type Keepalive.");
                self.reject(src, packet_len, packet_kind, Some(message_kind), error)
            }
        }
    }

    pub fn abort(&mut self) {
        self.handle.abort();
    }
}

pub struct ReadyResponder {
    pending: PendingSessionResponder,
    src: SocketAddr,
    packet_len: usize,
}

impl ReadyResponder {
    pub async fn into_session(self) -> anyhow::Result<Session> {
        let PendingSessionResponder {
            handle,
            id,
            remote_addr,
            sender,
            transport,
            started_at,
            ..
        } = self.pending;
        let elapsed = started_at.elapsed();
        handle.abort();
        let session = Session::new(id, remote_addr, sender, transport)?;
        log::debug!(
            "PendingSessionResponder -> Session session={} src={} remote_addr={} packet_len={} elapsed_ms={}",
            id,
            self.src,
            remote_addr,
            self.packet_len,
            elapsed.as_millis()
        );
        Ok(session)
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
    last_inbound: Arc<Mutex<Instant>>,
    last_keepalive: Arc<Mutex<Instant>>,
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
        let last_inbound = Arc::new(Mutex::new(Instant::now()));
        let last_keepalive = Arc::new(Mutex::new(Instant::now()));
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
        let last_inbound_clone = last_inbound.clone();
        let last_keepalive_clone = last_keepalive.clone();
        tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(5000));
            loop {
                interval.tick().await;
                if !heartbeat_clone.load(Ordering::Acquire) {
                    let last_keepalive_age_ms =
                        last_keepalive_clone.lock().unwrap().elapsed().as_millis() as u64;
                    let last_inbound_age_ms =
                        last_inbound_clone.lock().unwrap().elapsed().as_millis() as u64;
                    log::debug!(
                        "Session heartbeat timeout session={} remote_addr={} last_keepalive_age_ms={} last_inbound_age_ms={}",
                        id,
                        remote_addr,
                        last_keepalive_age_ms,
                        last_inbound_age_ms
                    );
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
            last_inbound,
            last_keepalive,
            transport,
        })
    }
    pub async fn handle_incoming(
        &mut self,
        src: SocketAddr,
        packet: SessionPacket,
    ) -> anyhow::Result<()> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)?;
        let packet_kind = raw_message.kind();
        match raw_message {
            RawMessage::HandshakePoke
            | RawMessage::HandshakeInitiation(_)
            | RawMessage::HandshakeResponse(_) => {
                log::debug!(
                    "Established session ignored handshake packet session={} src={} packet_kind={}",
                    self.id,
                    src,
                    packet_kind
                );
            }
            RawMessage::Encrypted(encrypted) => {
                let mut data = [0u8; 65535];
                let mut guard = self.transport.lock().await;
                let len = guard.read_message(&encrypted, &mut data).await?;
                let message = bincode::deserialize::<Message>(&data[..len])
                    .context("failed to deserialize decrypted Message")?;
                *self.last_inbound.lock().unwrap() = Instant::now();
                match message {
                    Message::Keepalive => {
                        *self.last_keepalive.lock().unwrap() = Instant::now();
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
