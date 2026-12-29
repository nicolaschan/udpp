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

use crate::{
    handler::{Handler, SessionReady},
    session::{RawMessage, SessionPacket},
    snow_types::SnowKeypair,
    veq::ConnectionInfo,
};

struct Outgoing {
    dest: SocketAddr,
    packet: SessionPacket,
    _ttl: u32,
}

struct Route {
    src: SocketAddr,
    bytes: Vec<u8>,
    delay: Option<Duration>,
}

fn test_addr(port: u16) -> SocketAddr {
    format!("127.0.0.1:{port}").parse().unwrap()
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
    mut outgoing: UnboundedReceiver<(SocketAddr, SessionPacket, u32)>,
    destination: SwitchableDestination,
    mut route: F,
) where
    F: FnMut(Outgoing) -> Option<Route> + Send + 'static,
{
    tokio::spawn(async move {
        while let Some((dest, packet, ttl)) = outgoing.recv().await {
            let outgoing = Outgoing {
                dest,
                packet,
                _ttl: ttl,
            };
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

fn spawn_forwarder<F>(
    outgoing: UnboundedReceiver<(SocketAddr, SessionPacket, u32)>,
    destination: Handler,
    route: F,
) where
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
        .await
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .await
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
    spawn_forwarder(out_r, handler_i.clone(), move |outgoing| {
        if outgoing.dest == addr_i_dead {
            None
        } else {
            Some(Route {
                src: addr_r_good,
                bytes: encode_packet(&outgoing.packet),
                delay: None,
            })
        }
    });

    let ready_i = handler_i
        .initiate(id, connection_info(&kp_r, &[addr_r_dead, addr_r_good]))
        .await
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i_dead, addr_i_good]))
        .await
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
        .await
        .unwrap();
    tokio::pin!(ready_i);
    let ready_r = handler_r
        .respond(id, connection_info(&kp_i, &[addr_i]))
        .await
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
        .await
        .unwrap();
    tokio::pin!(ready_r);

    {
        let ready_i_a = handler_i
            .initiate(id, connection_info(&kp_r, &[addr_r]))
            .await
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
        .await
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
        .await
        .unwrap();
    tokio::pin!(ready_r);
    {
        let ready_i = handler_i_old
            .initiate(id, connection_info(&kp_r, &[addr_r]))
            .await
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
        .await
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
