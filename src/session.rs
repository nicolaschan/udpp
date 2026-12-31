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
use tokio::{sync::mpsc::UnboundedSender, time};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use crate::{
    snow_types::{
        LossyTransportState, RejectedInitiation, RejectedResponse, ResponderAdvance,
        SnowInitiation, SnowInitiator, SnowPublicKey, SnowResponder, SnowResponse, SnowTransition,
    },
    veq::{ConnectionInfo, VeqError},
};

pub(crate) type SessionId = Uuid;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SessionPacket {
    pub(crate) id: SessionId,
    pub(crate) data: Vec<u8>,
}

impl SessionPacket {
    pub(crate) fn new(id: SessionId, data: Vec<u8>) -> SessionPacket {
        SessionPacket { id, data }
    }
}

#[derive(Debug)]
pub(crate) struct Outgoing {
    pub(crate) dest: SocketAddr,
    pub(crate) packet: SessionPacket,
    pub(crate) ttl: u32,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum RawMessage {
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
pub(crate) enum Message {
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

fn log_ready(
    role: &'static str,
    id: SessionId,
    started_at: Instant,
    src: SocketAddr,
    packet_len: usize,
    packet_kind: &'static str,
) {
    log::debug!(
        "{} ready session={} src={} packet_len={} packet_kind={} elapsed_ms={}",
        role,
        id,
        src,
        packet_len,
        packet_kind,
        started_at.elapsed().as_millis()
    );
}

fn log_rejected(
    role: &'static str,
    id: SessionId,
    started_at: Instant,
    src: SocketAddr,
    packet_len: usize,
    packet_kind: &'static str,
    error: &anyhow::Error,
) {
    log::debug!(
        "{} rejected packet session={} src={} packet_len={} packet_kind={} elapsed_ms={} err={error:#}",
        role,
        id,
        src,
        packet_len,
        packet_kind,
        started_at.elapsed().as_millis()
    );
}

pub(crate) enum HandshakeTransition<R, P> {
    Advance(R),
    Reject(P),
}

pub(crate) type PokerTransition = HandshakeTransition<PendingSessionResponder, PendingSessionPoker>;
pub(crate) type InitiatorTransition = HandshakeTransition<Session, PendingSessionInitiator>;
pub(crate) type ResponderTransition = HandshakeTransition<Session, PendingSessionResponder>;

pub(crate) struct PendingSessionPoker {
    handle: AbortOnDropHandle<()>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    responder: SnowResponder,
    remote_public_key: SnowPublicKey,
    started_at: Instant,
}

impl PendingSessionPoker {
    pub(crate) fn new(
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
        let handle = AbortOnDropHandle::new(tokio::spawn(async move {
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
        }));
        PendingSessionPoker {
            handle,
            id,
            sender,
            responder,
            remote_public_key,
            started_at: Instant::now(),
        }
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowInitiation), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .context("failed to deserialize RawMessage")
            .map_err(|error| ("Invalid", error))?;
        let packet_kind = raw_message.kind();
        let RawMessage::HandshakeInitiation(initiation) = raw_message else {
            return Err((
                packet_kind,
                anyhow::anyhow!("Deserialized message not of type HandshakeInitiation."),
            ));
        };
        Ok((packet_kind, initiation))
    }

    pub(crate) fn handle_incoming(
        self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> anyhow::Result<PokerTransition> {
        let packet_len = packet.data.len();
        let (packet_kind, initiation) = match self.parse_incoming(packet) {
            Ok(value) => value,
            Err((packet_kind, error)) => {
                log_rejected(
                    "PendingSessionPoker",
                    self.id,
                    self.started_at,
                    src,
                    packet_len,
                    packet_kind,
                    &error,
                );
                return Ok(HandshakeTransition::Reject(self));
            }
        };
        let PendingSessionPoker {
            handle,
            sender,
            id,
            responder,
            remote_public_key,
            started_at,
        } = self;
        match responder.response(initiation)? {
            SnowTransition::Advance(ResponderAdvance {
                transport,
                response,
            }) => {
                log_ready(
                    "PendingSessionPoker",
                    id,
                    started_at,
                    src,
                    packet_len,
                    packet_kind,
                );
                Ok(HandshakeTransition::Advance(PendingSessionResponder::new(
                    sender,
                    id,
                    src,
                    transport,
                    response,
                    remote_public_key,
                )))
            }
            SnowTransition::Reject(RejectedInitiation { responder, error }) => {
                log_rejected(
                    "PendingSessionPoker",
                    id,
                    started_at,
                    src,
                    packet_len,
                    packet_kind,
                    &error,
                );
                Ok(HandshakeTransition::Reject(PendingSessionPoker {
                    handle,
                    id,
                    sender,
                    responder,
                    remote_public_key,
                    started_at,
                }))
            }
        }
    }
}

struct IncomingRejection {
    packet_kind: &'static str,
    message_kind: Option<&'static str>,
    error: anyhow::Error,
}

pub(crate) struct PendingSessionInitiator {
    handle: AbortOnDropHandle<()>,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    initiator: SnowInitiator,
    started_at: Instant,
}

impl PendingSessionInitiator {
    pub(crate) fn new(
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
        let handle = AbortOnDropHandle::new(tokio::spawn(async move {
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
        }));
        PendingSessionInitiator {
            handle,
            id,
            sender,
            initiator,
            started_at: Instant::now(),
        }
    }

    fn parse_incoming(
        &self,
        packet: &SessionPacket,
    ) -> Result<(&'static str, SnowResponse), (&'static str, anyhow::Error)> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)
            .context("failed to deserialize RawMessage")
            .map_err(|error| ("Invalid", error))?;
        let packet_kind = raw_message.kind();
        let RawMessage::HandshakeResponse(response) = raw_message else {
            return Err((
                packet_kind,
                anyhow::anyhow!("Deserialized message not of type HandshakeResponse."),
            ));
        };
        Ok((packet_kind, response))
    }

    pub(crate) fn handle_incoming(
        self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> anyhow::Result<InitiatorTransition> {
        let packet_len = packet.data.len();
        let (packet_kind, response) = match self.parse_incoming(packet) {
            Ok(value) => value,
            Err((packet_kind, error)) => {
                log_rejected(
                    "PendingSessionInitiator",
                    self.id,
                    self.started_at,
                    src,
                    packet_len,
                    packet_kind,
                    &error,
                );
                return Ok(HandshakeTransition::Reject(self));
            }
        };
        let PendingSessionInitiator {
            handle,
            id,
            sender,
            initiator,
            started_at,
        } = self;
        match initiator.receive_response(response)? {
            SnowTransition::Advance(transport) => {
                log_ready(
                    "PendingSessionInitiator",
                    id,
                    started_at,
                    src,
                    packet_len,
                    packet_kind,
                );
                let elapsed = started_at.elapsed();
                log::debug!(
                    "PendingSessionInitiator -> Session session={} remote_addr={} elapsed_ms={}",
                    id,
                    src,
                    elapsed.as_millis()
                );
                let session = Session::new(id, src, sender, transport)?;
                Ok(HandshakeTransition::Advance(session))
            }
            SnowTransition::Reject(RejectedResponse { initiator, error }) => {
                log_rejected(
                    "PendingSessionInitiator",
                    id,
                    started_at,
                    src,
                    packet_len,
                    packet_kind,
                    &error,
                );
                Ok(HandshakeTransition::Reject(PendingSessionInitiator {
                    handle,
                    id,
                    sender,
                    initiator,
                    started_at,
                }))
            }
        }
    }
}

pub(crate) struct PendingSessionResponder {
    handle: AbortOnDropHandle<()>,
    remote_addr: SocketAddr,
    id: SessionId,
    sender: UnboundedSender<Outgoing>,
    transport: LossyTransportState,
    started_at: Instant,
    rejected_packets: u64,
}

impl PendingSessionResponder {
    pub(crate) fn new(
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
        let handle = AbortOnDropHandle::new(tokio::spawn(async move {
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
        }));
        PendingSessionResponder {
            handle,
            remote_addr,
            id,
            sender,
            transport,
            started_at: Instant::now(),
            rejected_packets: 0,
        }
    }

    pub(crate) fn remote_addr(&self) -> SocketAddr {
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
    ) -> ResponderTransition {
        self.rejected_packets = self.rejected_packets.saturating_add(1);
        self.log_rejected(src, packet_len, packet_kind, message_kind, &error);
        HandshakeTransition::Reject(self)
    }

    fn parse_incoming(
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
        let decrypted =
            self.transport
                .read_message(&encrypted)
                .map_err(|error| IncomingRejection {
                    packet_kind,
                    message_kind: None,
                    error,
                })?;
        let message = bincode::deserialize::<Message>(&decrypted)
            .context("failed to deserialize decrypted Message")
            .map_err(|error| IncomingRejection {
                packet_kind,
                message_kind: None,
                error,
            })?;
        Ok((packet_kind, message))
    }

    pub(crate) fn handle_incoming(
        mut self,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> anyhow::Result<ResponderTransition> {
        let packet_len = packet.data.len();
        let (packet_kind, message) = match self.parse_incoming(packet) {
            Ok(value) => value,
            Err(rejection) => {
                return Ok(self.reject(
                    src,
                    packet_len,
                    rejection.packet_kind,
                    rejection.message_kind,
                    rejection.error,
                ));
            }
        };
        let message_kind = message.kind();
        if let Message::Payload(_) = message {
            let error = anyhow::anyhow!("Deserialized decrypted message not of type Keepalive.");
            return Ok(self.reject(src, packet_len, packet_kind, Some(message_kind), error));
        }
        self.log_ready(src, packet_len, packet_kind, message_kind);
        let PendingSessionResponder {
            handle: _handle,
            remote_addr,
            id,
            sender,
            transport,
            started_at,
            ..
        } = self;
        let elapsed = started_at.elapsed();
        let session = Session::new(id, remote_addr, sender, transport)?;
        log::debug!(
            "PendingSessionResponder -> Session session={} src={} remote_addr={} elapsed_ms={}",
            id,
            src,
            remote_addr,
            elapsed.as_millis()
        );
        Ok(HandshakeTransition::Advance(session))
    }
}

mod session_channel {
    use std::net::SocketAddr;

    use anyhow::Context as _;
    use tokio::sync::mpsc::UnboundedSender;

    use crate::snow_types::LossyTransportState;

    use super::{Message, Outgoing, RawMessage, SessionId, SessionPacket};

    // Jointly owns both sender and transport to ensure in-order queuing of sent packets,
    // avoiding (n+1)'th encrypted packet being sent before the n'th encrypted packet.
    pub(crate) struct SessionChannel {
        id: SessionId,
        remote_addr: SocketAddr,
        sender: UnboundedSender<Outgoing>,
        transport: LossyTransportState,
    }

    impl SessionChannel {
        pub(crate) fn new(
            id: SessionId,
            remote_addr: SocketAddr,
            sender: UnboundedSender<Outgoing>,
            transport: LossyTransportState,
        ) -> Self {
            Self {
                id,
                remote_addr,
                sender,
                transport,
            }
        }

        pub(crate) fn send_message(&mut self, message: Message) -> anyhow::Result<()> {
            let serialized = bincode::serialize(&message).context("failed to serialize message")?;
            let encrypted = self.transport.write_message(&serialized)?;
            let serialized = bincode::serialize(&RawMessage::Encrypted(encrypted))
                .context("failed to serialize encrypted message")?;
            let packet = SessionPacket::new(self.id, serialized);
            self.sender
                .send(Outgoing {
                    dest: self.remote_addr,
                    packet,
                    ttl: 64,
                })
                .context("failed to enqueue outgoing message")?;
            Ok(())
        }

        pub(crate) fn receive_message(&mut self, encrypted: &[u8]) -> anyhow::Result<Message> {
            let decrypted = self.transport.read_message(encrypted)?;
            bincode::deserialize(&decrypted).context("failed to deserialize decrypted Message")
        }
    }
}

use session_channel::SessionChannel;

pub(crate) struct Session {
    id: SessionId,
    pub(crate) remote_addr: SocketAddr,
    channel: Arc<tokio::sync::Mutex<SessionChannel>>,
    messages_sender: Sender<Vec<u8>>,
    messages_receiver: Receiver<Vec<u8>>,
    wakers: Arc<Mutex<BTreeMap<Uuid, Waker>>>,
    heartbeat: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    last_inbound: Arc<Mutex<Instant>>,
    last_keepalive: Arc<Mutex<Instant>>,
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
        let channel = Arc::new(tokio::sync::Mutex::new(SessionChannel::new(
            id,
            remote_addr,
            sender,
            transport,
        )));

        let heartbeat = Arc::new(AtomicBool::new(true));
        let dead = Arc::new(AtomicBool::new(false));
        let last_inbound = Arc::new(Mutex::new(Instant::now()));
        let last_keepalive = Arc::new(Mutex::new(Instant::now()));
        let dead_clone = dead.clone();

        let channel_clone = channel.clone();
        tokio::spawn(async move {
            let mut interval = time::interval(Duration::from_millis(1000));
            loop {
                interval.tick().await;
                if let Err(e) = channel_clone.lock().await.send_message(Message::Keepalive) {
                    log::debug!("Failed to send keepalive: {e:#}");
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
            channel,
            messages_sender,
            messages_receiver,
            wakers,
            heartbeat,
            dead,
            last_inbound,
            last_keepalive,
        })
    }
    pub(crate) async fn handle_incoming(
        &mut self,
        src: SocketAddr,
        packet: SessionPacket,
    ) -> anyhow::Result<()> {
        let raw_message = bincode::deserialize::<RawMessage>(&packet.data)?;
        let packet_kind = raw_message.kind();
        let RawMessage::Encrypted(encrypted) = raw_message else {
            log::debug!(
                "Established session ignored handshake packet session={} src={} packet_kind={}",
                self.id,
                src,
                packet_kind
            );
            return Ok(());
        };
        let message = self.channel.lock().await.receive_message(&encrypted)?;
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
        Ok(())
    }
    pub(crate) async fn send(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        if self.is_dead() {
            return Err(anyhow::anyhow!("Can't send because am dead"));
        }
        self.channel
            .lock()
            .await
            .send_message(Message::Payload(data))
    }
    pub(crate) fn recv(&mut self) -> Option<Receiving> {
        if self.is_dead() {
            return None;
        }
        Some(Receiving::new(
            self.wakers.clone(),
            self.messages_receiver.clone(),
            self.dead.clone(),
        ))
    }
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }
    pub(crate) fn close(&self) {
        self.dead.store(true, Ordering::Release);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct Receiving {
    wakers: Arc<Mutex<BTreeMap<Uuid, Waker>>>,
    receiver: Receiver<Vec<u8>>,
    dead: Arc<AtomicBool>,
    id: Uuid,
}

impl Receiving {
    pub(crate) fn new(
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc::unbounded_channel;
    use uuid::Uuid;

    use super::{session_channel::SessionChannel, Message, Outgoing, RawMessage};
    use crate::snow_types::{SnowInitiator, SnowKeypair, SnowResponder, SnowTransition};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_session_channel_sends_preserve_nonce_and_enqueue_order() {
        let kp_i = SnowKeypair::new().unwrap();
        let kp_r = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&kp_i, &kp_r.public()).unwrap();
        let responder = SnowResponder::new(&kp_r, &kp_i.public()).unwrap();
        let initiation = initiator.initiation();
        let (sender_transport, response) = match responder.response(initiation).unwrap() {
            SnowTransition::Advance(advance) => (advance.transport, advance.response),
            SnowTransition::Reject(_) => panic!("responder rejected valid initiation"),
        };
        let mut receiver_transport = match initiator.receive_response(response).unwrap() {
            SnowTransition::Advance(transport) => transport,
            SnowTransition::Reject(_) => panic!("initiator rejected valid response"),
        };

        let id = Uuid::new_v4();
        let remote_addr = "127.0.0.1:12345".parse().unwrap();
        let (tx, mut rx) = unbounded_channel::<Outgoing>();
        let channel = Arc::new(tokio::sync::Mutex::new(SessionChannel::new(
            id,
            remote_addr,
            tx,
            sender_transport,
        )));

        let mut handles = Vec::new();
        for i in 0..32u8 {
            let channel = channel.clone();
            handles.push(tokio::spawn(async move {
                let mut channel = channel.lock().await;
                channel.send_message(Message::Payload(vec![i])).unwrap();
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        drop(channel);

        // Verifies nonce ordering by decrypting all and expecting all values to
        // be seen, and each only once. If a nonce was sent out-of-order, then
        // LossyTransportState would reject the lower value nonces that come after.
        let mut seen = [false; 32];
        while let Some(outgoing) = rx.recv().await {
            assert_eq!(outgoing.dest, remote_addr);
            let RawMessage::Encrypted(encrypted) =
                bincode::deserialize::<RawMessage>(&outgoing.packet.data).unwrap()
            else {
                panic!("expected encrypted outgoing packet");
            };
            let plaintext = receiver_transport.read_message(&encrypted).unwrap();
            let Message::Payload(payload) = bincode::deserialize::<Message>(&plaintext).unwrap()
            else {
                panic!("expected payload message");
            };
            let value = payload[0];
            assert!(!seen[value as usize], "payload {} delivered twice", value);
            seen[value as usize] = true;
        }

        assert!(seen.iter().all(|seen| *seen));
    }
}
