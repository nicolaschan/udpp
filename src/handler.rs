use std::{collections::HashMap, future::Future, net::SocketAddr, pin::Pin, sync::Arc};

use log::debug;
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    oneshot, Mutex,
};
use uuid::Uuid;

use crate::{
    session::{
        HandshakeTransition, Outgoing, PendingSessionInitiator, PendingSessionPoker,
        PendingSessionResponder, RawMessage, Receiving, Session, SessionId, SessionPacket,
    },
    snow_types::{SnowInitiation, SnowInitiator, SnowKeypair, SnowResponder, SnowTransition},
    veq::ConnectionInfo,
};

pub(crate) type OneTimeId = SessionId;

type SessionSlot = Arc<Mutex<Option<SessionCoordinator>>>;
type SessionMap = HashMap<SessionId, SessionEntry>;

struct SessionEntry {
    one_time_id: OneTimeId,
    coordinator: SessionSlot,
}

struct CoordinatorContext {
    id: SessionId,
    keypair: Arc<SnowKeypair>,
    peer: ConnectionInfo,
    sender: UnboundedSender<Outgoing>,
}

struct SessionCoordinator {
    context: CoordinatorContext,
    phase: SessionPhase,
}

enum SessionPhase {
    Initiator {
        attempt: Box<PendingSessionInitiator>,
        readiness: oneshot::Sender<()>,
    },
    Responder {
        readiness: oneshot::Sender<()>,
        stage: ResponderStage,
    },
    Established(Session),
}

enum ResponderStage {
    Poking(Box<PendingSessionPoker>),
    Paths(HashMap<SocketAddr, PendingSessionResponder>),
}

impl CoordinatorContext {
    fn new_poker(&self) -> Result<PendingSessionPoker, snow::Error> {
        let responder = SnowResponder::new(&self.keypair, &self.peer.public_key)?;
        Ok(PendingSessionPoker::new(
            self.sender.clone(),
            self.id,
            self.peer.clone(),
            responder,
        ))
    }

    fn handle_responder(
        &self,
        readiness: oneshot::Sender<()>,
        stage: ResponderStage,
        src: SocketAddr,
        packet: &SessionPacket,
    ) -> Option<SessionPhase> {
        let raw_message = match bincode::deserialize::<RawMessage>(&packet.data) {
            Ok(message) => message,
            Err(e) => {
                log::debug!(
                    "Responder failed to deserialize packet session={} src={} err={e:#}",
                    self.id,
                    src
                );
                return Some(SessionPhase::Responder { readiness, stage });
            }
        };

        match (stage, raw_message) {
            (ResponderStage::Poking(poker), RawMessage::HandshakeInitiation(_)) => {
                match (*poker).handle_incoming(src, packet) {
                    Ok(HandshakeTransition::Advance(attempt)) => {
                        log::debug!(
                            "PendingSessionResponder created session={} remote_addr={}",
                            self.id,
                            src
                        );
                        let paths = HashMap::from([(src, attempt)]);
                        Some(SessionPhase::Responder {
                            readiness,
                            stage: ResponderStage::Paths(paths),
                        })
                    }
                    Ok(HandshakeTransition::Reject(poker)) => Some(SessionPhase::Responder {
                        readiness,
                        stage: ResponderStage::Poking(Box::new(poker)),
                    }),
                    Err(e) => {
                        log::debug!(
                            "PendingSessionPoker responder() failed session={} src={} packet_len={} with {e:#}",
                            self.id,
                            src,
                            packet.data.len()
                        );
                        match self.new_poker() {
                            Ok(poker) => Some(SessionPhase::Responder {
                                readiness,
                                stage: ResponderStage::Poking(Box::new(poker)),
                            }),
                            Err(e) => {
                                log::debug!(
                                    "Failed to restart poker session={} err={e:#}",
                                    self.id
                                );
                                None
                            }
                        }
                    }
                }
            }
            (ResponderStage::Poking(poker), _) => Some(SessionPhase::Responder {
                readiness,
                stage: ResponderStage::Poking(poker),
            }),
            (ResponderStage::Paths(mut paths), RawMessage::HandshakeInitiation(initiation)) => {
                self.add_responder_path(&mut paths, src, initiation);
                Some(SessionPhase::Responder {
                    readiness,
                    stage: ResponderStage::Paths(paths),
                })
            }
            (ResponderStage::Paths(mut paths), RawMessage::Encrypted(_)) => {
                let Some(attempt) = paths.remove(&src) else {
                    return Some(SessionPhase::Responder {
                        readiness,
                        stage: ResponderStage::Paths(paths),
                    });
                };
                match attempt.handle_incoming(src, packet) {
                    Ok(HandshakeTransition::Advance(session)) => {
                        let _ = readiness.send(());
                        Some(SessionPhase::Established(session))
                    }
                    Ok(HandshakeTransition::Reject(attempt)) => {
                        paths.insert(src, attempt);
                        Some(SessionPhase::Responder {
                            readiness,
                            stage: ResponderStage::Paths(paths),
                        })
                    }
                    Err(e) => {
                        log::debug!(
                            "PendingSessionResponder session() failed session={} src={} packet_len={} err={e:#}",
                            self.id,
                            src,
                            packet.data.len()
                        );
                        Some(SessionPhase::Responder {
                            readiness,
                            stage: ResponderStage::Paths(paths),
                        })
                    }
                }
            }
            (ResponderStage::Paths(paths), _) => Some(SessionPhase::Responder {
                readiness,
                stage: ResponderStage::Paths(paths),
            }),
        }
    }

    fn add_responder_path(
        &self,
        paths: &mut HashMap<SocketAddr, PendingSessionResponder>,
        src: SocketAddr,
        initiation: SnowInitiation,
    ) {
        let max_paths = self.peer.addresses.len().max(1);
        if paths.len() >= max_paths && !paths.contains_key(&src) {
            log::debug!(
                "Responder path limit reached session={} src={} limit={}",
                self.id,
                src,
                max_paths
            );
            return;
        }

        let responder = match SnowResponder::new(&self.keypair, &self.peer.public_key) {
            Ok(responder) => responder,
            Err(e) => {
                log::debug!(
                    "Failed to create responder session={} src={} err={e:#}",
                    self.id,
                    src
                );
                return;
            }
        };
        match responder.response(initiation) {
            Ok(SnowTransition::Advance(advance)) => {
                let pending = PendingSessionResponder::new(
                    self.sender.clone(),
                    self.id,
                    src,
                    advance.transport,
                    advance.response,
                    self.peer.public_key.clone(),
                );
                paths.insert(src, pending);
                log::debug!(
                    "PendingSessionResponder created session={} remote_addr={}",
                    self.id,
                    src
                );
            }
            Ok(SnowTransition::Reject(rejection)) => {
                log::debug!(
                    "PendingSessionResponder rejected initiation session={} src={} err={:#}",
                    self.id,
                    src,
                    rejection.error
                );
            }
            Err(e) => {
                log::debug!(
                    "PendingSessionResponder responder() failed session={} src={} err={e:#}",
                    self.id,
                    src
                );
            }
        }
    }
}

impl SessionCoordinator {
    async fn handle_incoming(self, src: SocketAddr, packet: SessionPacket) -> Option<Self> {
        let Self { context, phase } = self;
        let phase = match phase {
            SessionPhase::Established(mut session) => {
                let packet_len = packet.data.len();
                if let Err(e) = session.handle_incoming(src, packet).await {
                    log::debug!(
                        "Established session handle_incoming failed session={} src={} packet_len={} err={e:#}",
                        context.id,
                        src,
                        packet_len
                    );
                }
                SessionPhase::Established(session)
            }
            SessionPhase::Initiator { attempt, readiness } => {
                match attempt.handle_incoming(src, &packet) {
                    Ok(HandshakeTransition::Advance(session)) => {
                        let _ = readiness.send(());
                        SessionPhase::Established(session)
                    }
                    Ok(HandshakeTransition::Reject(attempt)) => SessionPhase::Initiator {
                        attempt: Box::new(attempt),
                        readiness,
                    },
                    Err(e) => {
                        log::debug!(
                        "PendingSessionInitiator session() failed session={} src={} packet_len={} with {e:#}",
                        context.id,
                        src,
                        packet.data.len()
                    );
                        return None;
                    }
                }
            }
            SessionPhase::Responder { readiness, stage } => {
                context.handle_responder(readiness, stage, src, &packet)?
            }
        };
        Some(Self { context, phase })
    }
}

#[derive(Clone)]
pub(crate) struct Handler {
    outgoing_sender: UnboundedSender<Outgoing>,
    sessions: Arc<std::sync::Mutex<SessionMap>>,
    keypair: Arc<SnowKeypair>,
}

type PacketSender = UnboundedSender<Outgoing>;
type PacketReceiver = UnboundedReceiver<Outgoing>;

impl Handler {
    pub(crate) fn new(keypair: SnowKeypair) -> (Handler, UnboundedReceiver<Outgoing>) {
        let (outgoing_sender, outgoing_receiver): (PacketSender, PacketReceiver) =
            unbounded_channel();
        (
            Handler {
                outgoing_sender,
                sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
                keypair: Arc::new(keypair),
            },
            outgoing_receiver,
        )
    }

    fn slot(&self, id: SessionId) -> Option<SessionSlot> {
        self.sessions
            .lock()
            .unwrap()
            .get(&id)
            .map(|entry| entry.coordinator.clone())
    }

    pub(crate) async fn handle_incoming(
        &mut self,
        src: SocketAddr,
        data: Vec<u8>,
    ) -> Result<(), bincode::Error> {
        let packet: SessionPacket = bincode::deserialize(&data[..])?;
        let Some(slot) = self.slot(packet.id) else {
            return Ok(());
        };
        let mut guard = slot.lock().await;
        let Some(coordinator) = guard.take() else {
            return Ok(());
        };
        *guard = coordinator.handle_incoming(src, packet).await;
        Ok(())
    }

    pub(crate) async fn send(&self, id: SessionId, data: Vec<u8>) -> anyhow::Result<()> {
        let slot = self
            .slot(id)
            .ok_or_else(|| anyhow::anyhow!("SessionId {id} is not in established sessions"))?;
        let mut guard = slot.lock().await;
        let coordinator = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("SessionId {id} is not in established sessions"))?;
        let SessionPhase::Established(session) = &mut coordinator.phase else {
            return Err(anyhow::anyhow!(
                "SessionId {id} is not in established sessions"
            ));
        };
        session.send(data).await
    }

    pub(crate) async fn recv_from(&self, id: SessionId) -> Option<Receiving> {
        let slot = self.slot(id)?;
        let mut guard = slot.lock().await;
        let coordinator = guard.as_mut()?;
        let SessionPhase::Established(session) = &mut coordinator.phase else {
            return None;
        };
        if session.is_dead() {
            drop(guard);
            self.remove_session(id, None);
            None
        } else {
            session.recv()
        }
    }

    pub(crate) async fn remote_addr(&self, id: SessionId) -> Option<SocketAddr> {
        let slot = self.slot(id)?;
        let guard = slot.lock().await;
        match guard.as_ref()?.phase {
            SessionPhase::Established(ref session) => Some(session.remote_addr),
            _ => None,
        }
    }

    pub(crate) fn initiate(
        &mut self,
        id: SessionId,
        info: ConnectionInfo,
    ) -> Result<SessionReady, snow::Error> {
        self.remove_session(id, None);
        let initiator = SnowInitiator::new(&self.keypair, &info.public_key)?;
        let attempt =
            PendingSessionInitiator::new(self.outgoing_sender.clone(), id, info.clone(), initiator);
        let context = CoordinatorContext {
            id,
            keypair: self.keypair.clone(),
            peer: info,
            sender: self.outgoing_sender.clone(),
        };
        let one_time_id = Uuid::new_v4();
        let (readiness, ready_rx) = oneshot::channel();
        let coordinator = SessionCoordinator {
            context,
            phase: SessionPhase::Initiator {
                attempt: Box::new(attempt),
                readiness,
            },
        };
        let slot = Arc::new(Mutex::new(Some(coordinator)));
        self.sessions.lock().unwrap().insert(
            id,
            SessionEntry {
                one_time_id,
                coordinator: slot,
            },
        );
        Ok(session_ready(id, one_time_id, ready_rx, self.clone()))
    }

    pub(crate) fn respond(
        &mut self,
        id: SessionId,
        info: ConnectionInfo,
    ) -> Result<SessionReady, snow::Error> {
        self.remove_session(id, None);
        let context = CoordinatorContext {
            id,
            keypair: self.keypair.clone(),
            peer: info,
            sender: self.outgoing_sender.clone(),
        };
        let poker = context.new_poker()?;
        let one_time_id = Uuid::new_v4();
        let (readiness, ready_rx) = oneshot::channel();
        let coordinator = SessionCoordinator {
            context,
            phase: SessionPhase::Responder {
                readiness,
                stage: ResponderStage::Poking(Box::new(poker)),
            },
        };
        let slot = Arc::new(Mutex::new(Some(coordinator)));
        self.sessions.lock().unwrap().insert(
            id,
            SessionEntry {
                one_time_id,
                coordinator: slot,
            },
        );
        Ok(session_ready(id, one_time_id, ready_rx, self.clone()))
    }

    pub(crate) fn close_session(&self, id: SessionId, one_time_id: OneTimeId) {
        self.remove_session(id, Some(one_time_id));
    }

    fn remove_session(&self, id: SessionId, one_time_id: Option<OneTimeId>) {
        debug!("Removing session id={:?} one_time_id={:?}", id, one_time_id);
        let mut sessions = self.sessions.lock().unwrap();
        let matches = sessions
            .get(&id)
            .is_some_and(|entry| one_time_id.is_none_or(|wanted| entry.one_time_id == wanted));
        if matches {
            debug!("Removing session id={:?} one_time_id={:?}", id, one_time_id);
            let _ = sessions.remove(&id);
        }
    }
}

pub(crate) type SessionReady = Pin<Box<dyn Future<Output = (SessionId, OneTimeId)> + Send>>;

struct SessionReadyGuard {
    id: SessionId,
    one_time_id: OneTimeId,
    handler: Handler,
    completed: bool,
}

impl Drop for SessionReadyGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.handler.close_session(self.id, self.one_time_id);
        }
    }
}

fn session_ready(
    id: SessionId,
    one_time_id: OneTimeId,
    receiver: oneshot::Receiver<()>,
    handler: Handler,
) -> SessionReady {
    let guard = SessionReadyGuard {
        id,
        one_time_id,
        handler,
        completed: false,
    };
    Box::pin(async move {
        let mut guard = guard;
        if receiver.await.is_ok() {
            guard.completed = true;
            (id, one_time_id)
        } else {
            std::future::pending::<()>().await;
            unreachable!()
        }
    })
}
