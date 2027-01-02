//! Scenario tests for udpp handshake failure modes.
//!
//! These tests connect two `Handler`s through an in-memory network so that
//! packet loss, delay, and source-address rewriting can be controlled
//! deterministically without real sockets or timing races.

use std::{
    collections::HashSet,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use tokio::{
    sync::mpsc::UnboundedReceiver,
    time::{timeout, Instant},
};
use uuid::Uuid;

use super::{addr as test_addr, advance_and_yield, packet as session_packet};

use crate::{
    handler::{Handler, SessionReady},
    session::{Message, Outgoing, RawMessage, SessionPacket},
    snow_types::{
        LossyTransportState, SnowInitiation, SnowInitiator, SnowKeypair, SnowResponse,
        SnowTransition,
    },
    veq::ConnectionInfo,
};

struct Route {
    src: SocketAddr,
    bytes: Vec<u8>,
    delay: Option<Duration>,
}

fn connection_info(keypair: &SnowKeypair, addresses: &[SocketAddr]) -> ConnectionInfo {
    ConnectionInfo {
        addresses: addresses.iter().copied().collect::<HashSet<_>>(),
        public_key: keypair.public(),
    }
}

fn encode_packet(packet: &SessionPacket) -> Vec<u8> {
    bincode::serialize(packet).unwrap()
}

fn raw_message(packet: &SessionPacket) -> Option<RawMessage> {
    bincode::deserialize(&packet.data).ok()
}

#[derive(Clone)]
struct SwitchableDestination(Arc<Mutex<Option<Handler>>>);

impl SwitchableDestination {
    fn new(handler: Handler) -> Self {
        SwitchableDestination(Arc::new(Mutex::new(Some(handler))))
    }

    fn set(&self, handler: Option<Handler>) {
        *self.0.lock().unwrap() = handler;
    }
}

fn spawn_switchable_forwarder<F>(
    mut outgoing: UnboundedReceiver<Outgoing>,
    destination: SwitchableDestination,
    mut route: F,
) where
    F: FnMut(Outgoing) -> Option<Route> + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(outgoing) = outgoing.recv().await {
            if let Some(Route { src, bytes, delay }) = route(outgoing) {
                let Some(mut destination) = destination.0.lock().unwrap().clone() else {
                    continue;
                };
                if let Some(delay) = delay {
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = destination.handle_incoming(src, bytes).await;
                    });
                } else {
                    let _ = destination.handle_incoming(src, bytes).await;
                }
            }
        }
    });
}

fn spawn_forwarder<F>(outgoing: UnboundedReceiver<Outgoing>, destination: Handler, route: F)
where
    F: FnMut(Outgoing) -> Option<Route> + Send + 'static,
{
    spawn_switchable_forwarder(outgoing, SwitchableDestination::new(destination), route);
}

async fn wait_both_ready(
    initiator: &mut Pin<&mut SessionReady>,
    responder: &mut Pin<&mut SessionReady>,
    limit: Duration,
) -> (bool, bool) {
    let (initiator, responder) = tokio::join!(
        timeout(limit, initiator.as_mut()),
        timeout(limit, responder.as_mut()),
    );
    (initiator.is_ok(), responder.is_ok())
}

/// 1. Two users are in the same room and can reach each other over a lossless and delayless communication channel.
/// 2. Both start insanity/connect to the peer.
/// 3. The Noise handshake exchange completes and both sides enter `Session`.
#[tokio::test]
async fn normal_handshake_reaches_ready() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let addr_i = test_addr(50001);
    let addr_r = test_addr(50002);
    let id = Uuid::new_v4();

    let (mut handler_i, out_i) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());

    spawn_forwarder(out_i, handler_r.clone(), move |outgoing| {
        Some(Route {
            src: addr_i,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });
    spawn_forwarder(out_r, handler_i.clone(), move |outgoing| {
        Some(Route {
            src: addr_r,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });

    let ready_i = handler_i
        .initiate(id, connection_info(&kp_r, &[addr_r]))
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .unwrap();
    tokio::pin!(ready_r);

    let (initiator_ready, responder_ready) =
        wait_both_ready(&mut ready_i, &mut ready_r, Duration::from_secs(4)).await;
    assert!(
        initiator_ready && responder_ready,
        "normal handshake failed: initiator={} responder={}",
        initiator_ready,
        responder_ready
    );
}

/// 1. Peers advertise multiple candidate addresses (e.g. multiple discovered
///    interfaces/NAT paths).
/// 2. The first candidate pair reaches the responder immediately, but the
///    responder's return path to that initiator address is broken; another
///    candidate pair works in both directions (but reaches the responder second).
/// 3. The responder receives the initiation on the dead path first and must
///    not remain locked to that source address once the good path works.
///
/// In the test, the good initiator -> responder path is delayed by 300ms so
/// the dead path always wins the first-arrival race.
#[tokio::test]
async fn dead_first_candidate_pair_does_not_wedge_handshake() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let addr_i_dead = test_addr(51001);
    let addr_i_good = test_addr(51002);
    let addr_r_dead = test_addr(51003);
    let addr_r_good = test_addr(51004);
    let id = Uuid::new_v4();

    let (mut handler_i, out_i) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());

    // Initiator -> responder: the dead path is immediate, while the good path
    // is delayed so the dead path always wins the first-arrival race.
    spawn_forwarder(out_i, handler_r.clone(), move |outgoing| {
        let bytes = encode_packet(&outgoing.packet);
        if outgoing.dest == addr_r_dead {
            Some(Route {
                src: addr_i_dead,
                bytes,
                delay: None,
            })
        } else {
            Some(Route {
                src: addr_i_good,
                bytes,
                delay: Some(Duration::from_millis(300)),
            })
        }
    });
    // Responder -> initiator: replies to the initiator's dead address vanish;
    // replies to the good address arrive from the responder's good address.
    let record_losing = Arc::new(AtomicBool::new(false));
    let stray_losing_response = Arc::new(AtomicBool::new(false));
    {
        let record_losing = record_losing.clone();
        let stray_losing_response = stray_losing_response.clone();
        spawn_forwarder(out_r, handler_i.clone(), move |outgoing| {
            if outgoing.dest == addr_i_dead {
                if record_losing.load(Ordering::SeqCst)
                    && matches!(
                        raw_message(&outgoing.packet),
                        Some(RawMessage::HandshakeResponse(_))
                    )
                {
                    stray_losing_response.store(true, Ordering::SeqCst);
                }
                None
            } else {
                route(addr_r_good, &outgoing, None)
            }
        });
    }

    let ready_i = handler_i
        .initiate(id, connection_info(&kp_r, &[addr_r_dead, addr_r_good]))
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i_dead, addr_i_good]))
        .unwrap();
    tokio::pin!(ready_r);

    let (initiator_ready, responder_ready) =
        wait_both_ready(&mut ready_i, &mut ready_r, Duration::from_secs(8)).await;
    assert!(
        initiator_ready && responder_ready,
        "handshake wedged on dead first candidate pair: initiator={} responder={}",
        initiator_ready,
        responder_ready
    );
    assert_eq!(handler_r.remote_addr(id).await, Some(addr_i_good));
    record_losing.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        !stray_losing_response.load(Ordering::SeqCst),
        "losing responder path kept retrying after the session was established"
    );
}

/// 1. Two users connect; the initiator's handshake initiation reaches the
///    responder, putting the responder in its pending responder stage.
/// 2. The responder -> initiator path is temporarily blocked/lost, so
///    responder packets are dropped.
/// 3. The path recovers without either user restarting insanity; the original
///    pending handshake must complete.
#[tokio::test]
async fn one_sided_recovery_while_responder_is_pending_recovers() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let addr_i = test_addr(52001);
    let addr_r = test_addr(52002);
    let id = Uuid::new_v4();

    let (mut handler_i, out_i) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());

    let deliver_responder_packets = Arc::new(AtomicBool::new(false));
    let responses_sent = Arc::new(AtomicUsize::new(0));

    spawn_forwarder(out_i, handler_r.clone(), move |outgoing| {
        Some(Route {
            src: addr_i,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });
    {
        let deliver = deliver_responder_packets.clone();
        let sent = responses_sent.clone();
        spawn_forwarder(out_r, handler_i.clone(), move |outgoing| {
            if matches!(
                raw_message(&outgoing.packet),
                Some(RawMessage::HandshakeResponse(_))
            ) {
                sent.fetch_add(1, Ordering::SeqCst);
            }
            if deliver.load(Ordering::SeqCst) {
                Some(Route {
                    src: addr_r,
                    bytes: encode_packet(&outgoing.packet),
                    delay: None,
                })
            } else {
                None
            }
        });
    }

    let ready_i = handler_i
        .initiate(id, connection_info(&kp_r, &[addr_r]))
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .unwrap();
    tokio::pin!(ready_r);

    let deadline = Instant::now() + Duration::from_secs(4);
    while responses_sent.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        responses_sent.load(Ordering::SeqCst) > 0,
        "responder never answered initial initiation"
    );
    assert!(
        timeout(Duration::from_millis(200), ready_i.as_mut())
            .await
            .is_err(),
        "initiator became ready before responder packets were delivered"
    );
    assert!(
        timeout(Duration::from_millis(200), ready_r.as_mut())
            .await
            .is_err(),
        "responder became ready before receiving initiator keepalive"
    );

    // The responder -> initiator channel is repaired without restarting either
    // side. The pending exchange must now complete.
    deliver_responder_packets.store(true, Ordering::SeqCst);

    let (initiator_ready, responder_ready) =
        wait_both_ready(&mut ready_i, &mut ready_r, Duration::from_secs(8)).await;
    assert!(
        initiator_ready && responder_ready,
        "one-sided recovery failed: initiator={} responder={}",
        initiator_ready,
        responder_ready
    );
}

/// 1. Two users try to connect. The initiation reaches the responder, which
///    enters its pending responder stage, but the responder's response never
///    reaches the initiator (or the initiator restarts before the responder
///    receives a keepalive).
/// 2. The initiator disconnects/reconnects, e.g. the user disables and
///    re-enables the peer or restarts insanity; the persisted Snow keypair and
///    session ID are reused.
/// 3. The responder -> initiator path is usable again and the initiator sends a
///    fresh HandshakeInitiation while the responder is still pending.
/// The responder must accept the fresh initiation and complete the handshake.
#[tokio::test]
async fn initiator_reconnect_while_responder_is_pending_recovers() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let addr_i = test_addr(53001);
    let addr_r = test_addr(53002);
    let id = Uuid::new_v4();

    let (mut handler_i, out_i) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());

    let deliver_responder_packets = Arc::new(AtomicBool::new(false));
    let responses_sent = Arc::new(AtomicUsize::new(0));

    spawn_forwarder(out_i, handler_r.clone(), move |outgoing| {
        Some(Route {
            src: addr_i,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });
    {
        let deliver = deliver_responder_packets.clone();
        let sent = responses_sent.clone();
        spawn_forwarder(out_r, handler_i.clone(), move |outgoing| {
            if matches!(
                raw_message(&outgoing.packet),
                Some(RawMessage::HandshakeResponse(_))
            ) {
                sent.fetch_add(1, Ordering::SeqCst);
            }
            if deliver.load(Ordering::SeqCst) {
                Some(Route {
                    src: addr_r,
                    bytes: encode_packet(&outgoing.packet),
                    delay: None,
                })
            } else {
                None
            }
        });
    }

    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .unwrap();
    tokio::pin!(ready_r);

    {
        let ready_i_a = handler_i
            .initiate(id, connection_info(&kp_r, &[addr_r]))
            .unwrap();
        tokio::pin!(ready_i_a);

        let deadline = Instant::now() + Duration::from_secs(4);
        while responses_sent.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            responses_sent.load(Ordering::SeqCst) > 0,
            "responder never answered initial initiation"
        );
    }

    // The initiator has disconnected/reconnected. The responder is still in
    // its pending responder stage. Repair the return path and start a fresh
    // initiator handshake with the same session ID.
    deliver_responder_packets.store(true, Ordering::SeqCst);
    let ready_i_b = handler_i
        .initiate(id, connection_info(&kp_r, &[addr_r]))
        .unwrap();
    tokio::pin!(ready_i_b);

    let (initiator_ready, responder_ready) =
        wait_both_ready(&mut ready_i_b, &mut ready_r, Duration::from_secs(8)).await;
    assert!(
        initiator_ready && responder_ready,
        "initiator reconnect did not recover while responder was pending: initiator={} responder={}",
        initiator_ready,
        responder_ready
    );

    handler_i
        .send(id, b"after-reconnect".to_vec())
        .await
        .unwrap();
    let receiving = timeout(Duration::from_secs(1), handler_r.recv_from(id))
        .await
        .expect("timed out waiting for responder session after reconnect")
        .expect("responder session missing after reconnect");
    let received = timeout(Duration::from_secs(1), receiving)
        .await
        .expect("timed out waiting for payload after reconnect")
        .expect("receiving payload after reconnect failed");
    assert_eq!(received, b"after-reconnect");
}

/// 1. Two users connect normally and the session is established.
/// 2. The initiator closes and reopens insanity (or restarts its process); its
///    persisted Snow keypair/session ID means it reconnects to the same peer
///    and session ID while the responder still has the old established session.
/// 3. The responder should accept the fresh handshake and reconnect
///    immediately, not wait for the old session's heartbeat timeout and
///    application reconnect loop.
#[tokio::test]
async fn initiator_restart_after_established_session_reconnects_quickly() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let addr_i = test_addr(54001);
    let addr_r = test_addr(54002);
    let id = Uuid::new_v4();

    let (mut handler_i_old, out_i_old) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());

    let deliver_old_initiator_packets = Arc::new(AtomicBool::new(true));
    let initiator_destination = SwitchableDestination::new(handler_i_old.clone());

    {
        let deliver = deliver_old_initiator_packets.clone();
        spawn_forwarder(out_i_old, handler_r.clone(), move |outgoing| {
            if deliver.load(Ordering::SeqCst) {
                Some(Route {
                    src: addr_i,
                    bytes: encode_packet(&outgoing.packet),
                    delay: None,
                })
            } else {
                None
            }
        });
    }
    spawn_switchable_forwarder(out_r, initiator_destination.clone(), move |outgoing| {
        Some(Route {
            src: addr_r,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });

    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .unwrap();
    tokio::pin!(ready_r);
    {
        let ready_i = handler_i_old
            .initiate(id, connection_info(&kp_r, &[addr_r]))
            .unwrap();
        tokio::pin!(ready_i);
        let (initiator_ready, responder_ready) =
            wait_both_ready(&mut ready_i, &mut ready_r, Duration::from_secs(4)).await;
        assert!(
            initiator_ready && responder_ready,
            "initial handshake failed: initiator={} responder={}",
            initiator_ready,
            responder_ready
        );
    }

    // Simulate the initiator closing: stop its traffic and drop its Handler.
    // The responder stays untouched with its old established session.
    deliver_old_initiator_packets.store(false, Ordering::SeqCst);
    initiator_destination.set(None);
    drop(handler_i_old);

    // Simulate the initiator reopening with the same persisted keypair and
    // session ID. The old responder still has an established Session for id.
    let (mut handler_i_new, out_i_new) = Handler::new(kp_i.clone());
    spawn_forwarder(out_i_new, handler_r.clone(), move |outgoing| {
        Some(Route {
            src: addr_i,
            bytes: encode_packet(&outgoing.packet),
            delay: None,
        })
    });
    initiator_destination.set(Some(handler_i_new.clone()));

    let ready_i_new = handler_i_new
        .initiate(id, connection_info(&kp_r, &[addr_r]))
        .unwrap();
    tokio::pin!(ready_i_new);

    // Reconnection should happen well before the 5-10 second heartbeat timeout.
    let reconnected = timeout(Duration::from_secs(3), ready_i_new.as_mut()).await;
    assert!(
        reconnected.is_ok(),
        "restarted initiator did not reconnect immediately"
    );

    handler_i_new
        .send(id, b"after-reconnect".to_vec())
        .await
        .unwrap();
    let receiving = timeout(Duration::from_secs(1), handler_r.recv_from(id))
        .await
        .expect("timed out waiting for responder session after reconnect")
        .expect("responder session missing after reconnect");
    let received = timeout(Duration::from_secs(1), receiving)
        .await
        .expect("timed out waiting for payload after reconnect")
        .expect("receiving payload after reconnect failed");
    assert_eq!(received, b"after-reconnect");
}

type Ready = SessionReady;

fn keypairs() -> (SnowKeypair, SnowKeypair) {
    (SnowKeypair::new().unwrap(), SnowKeypair::new().unwrap())
}

fn initiator(kp_i: &SnowKeypair, kp_r: &SnowKeypair) -> SnowInitiator {
    SnowInitiator::new(kp_i, &kp_r.public()).unwrap()
}

fn drain_outgoing(rx: &mut UnboundedReceiver<Outgoing>) -> Vec<Outgoing> {
    let mut outgoing = Vec::new();
    while let Ok(packet) = rx.try_recv() {
        outgoing.push(packet);
    }
    outgoing
}

async fn yield_tasks() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn route(src: SocketAddr, outgoing: &Outgoing, delay: Option<Duration>) -> Option<Route> {
    Some(Route {
        src,
        bytes: encode_packet(&outgoing.packet),
        delay,
    })
}

fn spawn_forwarder_to(
    outgoing: UnboundedReceiver<Outgoing>,
    destination: Handler,
    src: SocketAddr,
) {
    spawn_forwarder(outgoing, destination, move |outgoing| {
        route(src, &outgoing, None)
    });
}

fn simple_handlers(
    kp_i: &SnowKeypair,
    kp_r: &SnowKeypair,
    addr_i: SocketAddr,
    addr_r: SocketAddr,
) -> (Handler, Handler) {
    let (handler_i, out_i) = Handler::new(kp_i.clone());
    let (handler_r, out_r) = Handler::new(kp_r.clone());
    spawn_forwarder_to(out_i, handler_r.clone(), addr_i);
    spawn_forwarder_to(out_r, handler_i.clone(), addr_r);
    (handler_i, handler_r)
}

fn start(
    respond: bool,
    handler: &mut Handler,
    id: Uuid,
    peer: &SnowKeypair,
    addrs: &[SocketAddr],
) -> Ready {
    let info = connection_info(peer, addrs);
    let ready = if respond {
        handler.respond(id, info)
    } else {
        handler.initiate(id, info)
    };
    ready.unwrap()
}

async fn wait_pair(ready_i: &mut Ready, ready_r: &mut Ready, limit: Duration) -> (bool, bool) {
    let (i, r) = tokio::join!(
        timeout(limit, ready_i.as_mut()),
        timeout(limit, ready_r.as_mut())
    );
    (i.is_ok(), r.is_ok())
}

async fn send_and_receive(sender: &Handler, receiver: &Handler, id: Uuid, payload: &[u8]) {
    sender.send(id, payload.to_vec()).await.unwrap();
    let receiving = timeout(Duration::from_secs(1), receiver.recv_from(id))
        .await
        .expect("timed out waiting for session")
        .expect("session missing");
    let received = timeout(Duration::from_secs(1), receiving)
        .await
        .expect("timed out receiving payload")
        .unwrap();
    assert_eq!(received, payload);
}

async fn wait_until(mut condition: impl FnMut() -> bool, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while !condition() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    condition()
}

async fn collect_handshake_responses(
    rx: &mut UnboundedReceiver<Outgoing>,
    expected: &[SocketAddr],
) -> Vec<(SocketAddr, SnowResponse)> {
    let expected: HashSet<SocketAddr> = expected.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    let collect = async {
        while found.len() < expected.len() {
            let Some(outgoing) = rx.recv().await else {
                break;
            };
            if expected.contains(&outgoing.dest) && !seen.contains(&outgoing.dest) {
                if let Some(RawMessage::HandshakeResponse(response)) = raw_message(&outgoing.packet)
                {
                    seen.insert(outgoing.dest);
                    found.push((outgoing.dest, response));
                }
            }
        }
    };
    if timeout(Duration::from_secs(1), collect).await.is_err() {
        panic!(
            "did not receive handshake responses for all expected paths; got {:?}",
            seen
        );
    }
    assert_eq!(
        found.len(),
        expected.len(),
        "did not receive handshake responses for all expected paths; got {:?}",
        seen
    );
    found
}

fn advance_initiator(initiator: SnowInitiator, response: SnowResponse) -> LossyTransportState {
    match initiator.receive_response(response).unwrap() {
        SnowTransition::Advance(transport) => transport,
        SnowTransition::Reject(rejection) => {
            panic!("initiator rejected valid response: {:#}", rejection.error)
        }
    }
}

fn encrypted_message(transport: &mut LossyTransportState, message: &Message) -> RawMessage {
    let payload = bincode::serialize(message).unwrap();
    RawMessage::Encrypted(transport.write_message(&payload).unwrap())
}

async fn feed_keepalive(
    handler: &mut Handler,
    id: Uuid,
    src: SocketAddr,
    transport: &mut LossyTransportState,
) {
    let packet = session_packet(id, encrypted_message(transport, &Message::Keepalive));
    handler
        .handle_incoming(src, encode_packet(&packet))
        .await
        .unwrap();
}

async fn assert_dropping_ready_cancels(
    role: &str,
    ready: Ready,
    mut out: UnboundedReceiver<Outgoing>,
) {
    drop(ready);
    advance_and_yield(Duration::from_millis(10)).await;
    drain_outgoing(&mut out);
    advance_and_yield(Duration::from_secs(2)).await;
    assert!(
        drain_outgoing(&mut out).is_empty(),
        "{} retry task kept running after SessionReady was dropped",
        role
    );
}

struct DirectResponder {
    id: Uuid,
    handler: Handler,
    out: UnboundedReceiver<Outgoing>,
    ready: Ready,
}

fn direct_responder(
    kp_i: &SnowKeypair,
    kp_r: &SnowKeypair,
    id: Uuid,
    peer_addrs: &[SocketAddr],
) -> DirectResponder {
    let (mut handler, out) = Handler::new(kp_r.clone());
    let ready = start(true, &mut handler, id, kp_i, peer_addrs);
    DirectResponder {
        id,
        handler,
        out,
        ready,
    }
}

impl DirectResponder {
    fn drain(&mut self) -> Vec<Outgoing> {
        drain_outgoing(&mut self.out)
    }

    async fn settle(&mut self) {
        yield_tasks().await;
        self.drain();
    }

    async fn advance(&mut self, duration: Duration) -> Vec<Outgoing> {
        advance_and_yield(duration).await;
        self.drain()
    }

    async fn feed(&mut self, src: SocketAddr, message: RawMessage) {
        let packet = session_packet(self.id, message);
        self.handler
            .handle_incoming(src, encode_packet(&packet))
            .await
            .unwrap();
    }

    async fn feed_initiation(&mut self, src: SocketAddr, initiation: SnowInitiation) {
        self.feed(src, RawMessage::HandshakeInitiation(initiation))
            .await;
    }

    async fn responses(&mut self, expected: &[SocketAddr]) -> Vec<(SocketAddr, SnowResponse)> {
        collect_handshake_responses(&mut self.out, expected).await
    }

    async fn keepalive(&mut self, src: SocketAddr, transport: &mut LossyTransportState) {
        feed_keepalive(&mut self.handler, self.id, src, transport).await;
    }
}

fn response_count(outgoing: Vec<Outgoing>) -> usize {
    outgoing
        .into_iter()
        .filter(|outgoing| {
            matches!(
                raw_message(&outgoing.packet),
                Some(RawMessage::HandshakeResponse(_))
            )
        })
        .count()
}

#[tokio::test(start_paused = true)]
async fn duplicate_initiations_from_same_source_do_not_duplicate_attempts() {
    let (kp_i, kp_r) = keypairs();
    let id = Uuid::new_v4();
    let src = test_addr(56101);
    let mut responder = direct_responder(&kp_i, &kp_r, id, &[src]);
    responder.settle().await;

    let initiation = initiator(&kp_i, &kp_r).initiation();
    for _ in 0..3 {
        responder.feed_initiation(src, initiation.clone()).await;
    }
    responder.advance(Duration::from_millis(10)).await;

    let responses = response_count(responder.advance(Duration::from_secs(1)).await);
    assert_eq!(
        responses, 1,
        "duplicate initiations created extra responder retry tasks"
    );
}

#[tokio::test]
async fn responder_path_attempts_are_bounded() {
    let (kp_i, kp_r) = keypairs();
    let id = Uuid::new_v4();
    let peer_addrs: Vec<_> = (0..4).map(|i| test_addr(56200 + i)).collect();
    let (mut handler, mut out) = Handler::new(kp_r.clone());
    let _ready = start(true, &mut handler, id, &kp_i, &peer_addrs);
    tokio::time::sleep(Duration::from_millis(20)).await;
    drain_outgoing(&mut out);

    let initiation = initiator(&kp_i, &kp_r).initiation();
    for port_offset in 0..32 {
        let src = test_addr(56300 + port_offset);
        let packet = session_packet(id, RawMessage::HandshakeInitiation(initiation.clone()));
        handler
            .handle_incoming(src, encode_packet(&packet))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let accepted: HashSet<SocketAddr> = drain_outgoing(&mut out)
        .into_iter()
        .filter(|outgoing| {
            matches!(
                raw_message(&outgoing.packet),
                Some(RawMessage::HandshakeResponse(_))
            )
        })
        .map(|outgoing| outgoing.dest)
        .collect();
    assert!(!accepted.is_empty(), "no responder path was accepted");
    assert!(
        accepted.len() <= peer_addrs.len(),
        "responder created more path attempts than advertised peer addresses: {}",
        accepted.len()
    );
}

#[tokio::test(start_paused = true)]
async fn session_ready_drop_cancels_current_generation_but_not_stale() {
    let (kp_i, kp_r) = keypairs();
    let id = Uuid::new_v4();
    let src = test_addr(56501);

    let (mut handler_r, out_r) = Handler::new(kp_r.clone());
    let ready_r = start(true, &mut handler_r, id, &kp_i, &[src]);
    assert_dropping_ready_cancels("responder", ready_r, out_r).await;

    let (mut handler_i, out_i) = Handler::new(kp_i.clone());
    let ready_i = start(false, &mut handler_i, id, &kp_r, &[test_addr(56502)]);
    assert_dropping_ready_cancels("initiator", ready_i, out_i).await;

    let (mut handler, mut out) = Handler::new(kp_r.clone());
    let old_ready = start(true, &mut handler, id, &kp_i, &[src]);
    let new_ready = start(true, &mut handler, id, &kp_i, &[src]);
    advance_and_yield(Duration::from_millis(10)).await;
    drain_outgoing(&mut out);
    drop(old_ready);
    advance_and_yield(Duration::from_secs(1)).await;
    assert!(
        drain_outgoing(&mut out)
            .iter()
            .any(|packet| matches!(raw_message(&packet.packet), Some(RawMessage::HandshakePoke))),
        "new generation stopped retrying after stale SessionReady was dropped"
    );
    drop(new_ready);
}

#[tokio::test]
async fn first_path_completion_resolves_readiness_once() {
    let (kp_i, kp_r) = keypairs();
    let id = Uuid::new_v4();
    let src_a = test_addr(56701);
    let src_b = test_addr(56702);
    let mut responder = direct_responder(&kp_i, &kp_r, id, &[src_a, src_b]);

    let init_a = initiator(&kp_i, &kp_r);
    let init_b = initiator(&kp_i, &kp_r);
    responder.feed_initiation(src_a, init_a.initiation()).await;
    responder.feed_initiation(src_b, init_b.initiation()).await;

    let mut responses = responder.responses(&[src_a, src_b]).await;
    let take = |responses: &mut Vec<_>, dest| {
        let index = responses.iter().position(|(src, _)| *src == dest).unwrap();
        responses.remove(index).1
    };
    let response_a = take(&mut responses, src_a);
    let response_b = take(&mut responses, src_b);
    let mut transport_a = advance_initiator(init_a, response_a);
    let mut transport_b = advance_initiator(init_b, response_b);

    responder.keepalive(src_a, &mut transport_a).await;
    timeout(Duration::from_secs(1), responder.ready.as_mut())
        .await
        .expect("session did not become ready after first path completed");
    assert_eq!(responder.handler.remote_addr(id).await, Some(src_a));

    responder.keepalive(src_b, &mut transport_b).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        responder.handler.remote_addr(id).await,
        Some(src_a),
        "late completion from losing path replaced the winning path"
    );

    responder
        .feed(
            src_a,
            encrypted_message(&mut transport_a, &Message::Payload(b"winner".to_vec())),
        )
        .await;
    let receiving = timeout(Duration::from_secs(1), responder.handler.recv_from(id))
        .await
        .expect("timed out waiting for established session")
        .expect("established session missing");
    let received = timeout(Duration::from_secs(1), receiving)
        .await
        .expect("timed out receiving payload")
        .unwrap();
    assert_eq!(received, b"winner");
}

#[tokio::test]
async fn concurrent_session_ids_are_independent() {
    let (kp_i, kp_r) = keypairs();
    let addr_i = test_addr(57101);
    let addr_r = test_addr(57102);
    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let (mut handler_i, mut handler_r) = simple_handlers(&kp_i, &kp_r, addr_i, addr_r);

    let mut ready_i1 = start(false, &mut handler_i, id1, &kp_r, &[addr_r]);
    let mut ready_r1 = start(true, &mut handler_r, id1, &kp_i, &[addr_i]);
    let mut ready_i2 = start(true, &mut handler_i, id2, &kp_r, &[addr_r]);
    let mut ready_r2 = start(false, &mut handler_r, id2, &kp_i, &[addr_i]);

    let (i1, r1) = tokio::join!(
        timeout(Duration::from_secs(4), ready_i1.as_mut()),
        timeout(Duration::from_secs(4), ready_r1.as_mut()),
    );
    assert!(i1.is_ok() && r1.is_ok(), "session id1 did not complete");
    let (_, i1_one_time) = i1.unwrap();
    let (_, r1_one_time) = r1.unwrap();
    let (i2, r2) = tokio::join!(
        timeout(Duration::from_secs(4), ready_i2.as_mut()),
        timeout(Duration::from_secs(4), ready_r2.as_mut()),
    );
    assert!(i2.is_ok() && r2.is_ok(), "session id2 did not complete");

    send_and_receive(&handler_i, &handler_r, id1, b"one").await;
    send_and_receive(&handler_r, &handler_i, id2, b"two").await;

    handler_i.close_session(id1, i1_one_time);
    handler_r.close_session(id1, r1_one_time);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(handler_i.remote_addr(id1).await, None);
    assert_eq!(handler_r.remote_addr(id1).await, None);
    send_and_receive(&handler_r, &handler_i, id2, b"still-two").await;
}

#[tokio::test]
async fn invalid_or_incomplete_rehandshake_leaves_established_session_untouched() {
    let (kp_i, kp_r) = keypairs();
    let addr_i = test_addr(57201);
    let addr_r = test_addr(57202);
    let id = Uuid::new_v4();
    let (mut handler_i, mut handler_r) = simple_handlers(&kp_i, &kp_r, addr_i, addr_r);
    let mut ready_i = start(false, &mut handler_i, id, &kp_r, &[addr_r]);
    let mut ready_r = start(true, &mut handler_r, id, &kp_i, &[addr_i]);
    let (initiator_ready, responder_ready) =
        wait_pair(&mut ready_i, &mut ready_r, Duration::from_secs(4)).await;
    assert!(initiator_ready && responder_ready);

    let mut invalid_raw = bincode::serialize(&RawMessage::HandshakeInitiation(
        initiator(&kp_i, &kp_r).initiation(),
    ))
    .unwrap();
    *invalid_raw.last_mut().unwrap() ^= 0xff;
    handler_r
        .handle_incoming(addr_i, encode_packet(&SessionPacket::new(id, invalid_raw)))
        .await
        .unwrap();
    handler_r
        .handle_incoming(
            addr_i,
            encode_packet(&session_packet(
                id,
                RawMessage::HandshakeInitiation(initiator(&kp_i, &kp_r).initiation()),
            )),
        )
        .await
        .unwrap();

    let addr_i_losing = test_addr(57203);
    handler_r
        .handle_incoming(
            addr_i_losing,
            encode_packet(&session_packet(
                id,
                RawMessage::HandshakeInitiation(initiator(&kp_i, &kp_r).initiation()),
            )),
        )
        .await
        .unwrap();
    handler_r
        .handle_incoming(
            addr_i_losing,
            encode_packet(&session_packet(id, RawMessage::Encrypted(vec![0xff; 64]))),
        )
        .await
        .unwrap();

    assert_eq!(handler_r.remote_addr(id).await, Some(addr_i));
    send_and_receive(&handler_i, &handler_r, id, b"still-alive").await;
}

#[tokio::test]
async fn fresh_handshake_only_replaces_after_authenticated_completion() {
    let (kp_i, kp_r) = keypairs();
    let addr_i_old = test_addr(57301);
    let addr_i_new = test_addr(57302);
    let addr_r = test_addr(57303);
    let id = Uuid::new_v4();
    let (mut handler_i_old, out_i_old) = Handler::new(kp_i.clone());
    let (mut handler_i_new, out_i_new) = Handler::new(kp_i.clone());
    let (mut handler_r, out_r) = Handler::new(kp_r.clone());
    spawn_forwarder_to(out_i_old, handler_r.clone(), addr_i_old);
    spawn_forwarder_to(out_i_new, handler_r.clone(), addr_i_new);

    let responder_destination = SwitchableDestination::new(handler_i_old.clone());
    let new_phase = Arc::new(AtomicBool::new(false));
    let deliver_new = Arc::new(AtomicBool::new(false));
    let new_response_seen = Arc::new(AtomicBool::new(false));
    {
        let new_phase = new_phase.clone();
        let deliver_new = deliver_new.clone();
        let new_response_seen = new_response_seen.clone();
        spawn_switchable_forwarder(out_r, responder_destination.clone(), move |outgoing| {
            if !new_phase.load(Ordering::SeqCst) {
                return route(addr_r, &outgoing, None);
            }
            if outgoing.dest != addr_i_new
                || !matches!(
                    raw_message(&outgoing.packet),
                    Some(RawMessage::HandshakeResponse(_))
                )
            {
                return None;
            }
            new_response_seen.store(true, Ordering::SeqCst);
            deliver_new
                .load(Ordering::SeqCst)
                .then(|| route(addr_r, &outgoing, None))
                .flatten()
        });
    }

    let mut ready_i_old = start(false, &mut handler_i_old, id, &kp_r, &[addr_r]);
    let mut ready_r = start(true, &mut handler_r, id, &kp_i, &[addr_i_old, addr_i_new]);
    let (initiator_ready, responder_ready) =
        wait_pair(&mut ready_i_old, &mut ready_r, Duration::from_secs(4)).await;
    assert!(
        initiator_ready && responder_ready,
        "old session failed to establish"
    );

    new_phase.store(true, Ordering::SeqCst);
    responder_destination.set(Some(handler_i_new.clone()));
    let mut ready_i_new = start(false, &mut handler_i_new, id, &kp_r, &[addr_r]);
    assert!(
        wait_until(
            || new_response_seen.load(Ordering::SeqCst),
            Duration::from_secs(2)
        )
        .await,
        "established responder did not start a fresh handshake candidate"
    );
    assert!(
        timeout(Duration::from_millis(100), ready_i_new.as_mut())
            .await
            .is_err(),
        "new session became ready before receiving the candidate response"
    );

    send_and_receive(&handler_i_old, &handler_r, id, b"old-session").await;
    assert_eq!(handler_r.remote_addr(id).await, Some(addr_i_old));

    deliver_new.store(true, Ordering::SeqCst);
    timeout(Duration::from_secs(4), ready_i_new.as_mut())
        .await
        .expect("fresh initiator did not complete handshake");
    timeout(Duration::from_secs(2), async {
        while handler_r.remote_addr(id).await != Some(addr_i_new) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("established session was not replaced after candidate authentication");

    send_and_receive(&handler_i_new, &handler_r, id, b"new-session").await;
}
