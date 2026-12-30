mod scenario;

use std::{
    collections::HashSet,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use tokio::{
    join,
    sync::mpsc::{unbounded_channel, UnboundedReceiver},
    time::timeout,
};
use uuid::Uuid;

use crate::{
    handler::Handler,
    session::{
        HandshakeTransition, Message, Outgoing, PendingSessionInitiator, PendingSessionPoker,
        PendingSessionResponder, RawMessage, SessionId, SessionPacket,
    },
    snow_types::{
        InitiatorTransition, LossyTransportState, ResponderTransition, SnowInitiator, SnowKeypair,
        SnowResponder, SnowResponse,
    },
    veq::{ConnectionInfo, VeqSessionAlias, VeqSocket},
};

fn expect_initiator_advance(transition: InitiatorTransition) -> LossyTransportState {
    match transition {
        InitiatorTransition::Advance(transport) => transport,
        InitiatorTransition::Reject(_) => panic!("initiator rejected valid response"),
    }
}

fn expect_responder_advance(
    transition: ResponderTransition,
) -> (LossyTransportState, SnowResponse) {
    match transition {
        ResponderTransition::Advance(advance) => (advance.transport, advance.response),
        ResponderTransition::Reject(_) => panic!("responder rejected valid initiation"),
    }
}

async fn get_conns() -> (VeqSessionAlias, VeqSessionAlias) {
    let mut socket1 = VeqSocket::dualstack("0.0.0.0:0", "[::]:0").await.unwrap();
    let mut socket2 = VeqSocket::bind("0.0.0.0:0").await.unwrap();

    let id = Uuid::new_v4();
    let info1 = socket1.connection_info();
    let info2 = socket2.connection_info();
    let (alias1, alias2) = join!(socket1.connect(id, info2), socket2.connect(id, info1),);
    (alias1.unwrap(), alias2.unwrap())
}

#[tokio::test]
async fn test_bind_port() {
    let port = 54783;
    let socket = VeqSocket::bind(&format!("0.0.0.0:{}", port)).await.unwrap();
    let connection_info = socket.connection_info();
    let bound_port = connection_info.addresses.into_iter().next().unwrap().port();
    assert_eq!(port, bound_port);
}

#[tokio::test]
async fn test_bidirectional_small() {
    let (mut conn1, mut conn2) = get_conns().await;

    let data = vec![0, 1, 2, 3];
    conn1.send(data.clone()).await.unwrap();
    let received = conn2.recv().await;
    assert_eq!(data, received.unwrap());

    let data2 = vec![5, 6, 7, 8];
    conn2.send(data2.clone()).await.unwrap();
    let received2 = conn1.recv().await;
    assert_eq!(data2, received2.unwrap());
}

#[tokio::test]
async fn test_no_premature_drop() {
    let (conn1_temp, mut conn2) = get_conns().await;
    let mut conn1 = conn1_temp.clone();
    drop(conn1_temp);

    let data = vec![0, 1, 2, 3];
    conn1.send(data.clone()).await.unwrap();
    let received = conn2.recv().await;
    assert_eq!(data, received.unwrap());

    let data2 = vec![5, 6, 7, 8];
    conn2.send(data2.clone()).await.unwrap();
    let received2 = conn1.recv().await;
    assert_eq!(data2, received2.unwrap());

    drop(conn1);
    assert!(conn2.recv().await.is_err());
}

#[tokio::test]
async fn test_queued_small() {
    let (mut conn1, mut conn2) = get_conns().await;
    let data1 = vec![0, 1, 2, 3];
    let data2 = vec![5, 4, 3, 2];
    let data3 = vec![7, 8, 9, 10];
    conn1.send(data1.clone()).await.unwrap();
    conn1.send(data2.clone()).await.unwrap();
    conn1.send(data3.clone()).await.unwrap();
    assert_eq!(data1, conn2.recv().await.unwrap());
    assert_eq!(data2, conn2.recv().await.unwrap());
    assert_eq!(data3, conn2.recv().await.unwrap());
}

#[tokio::test]
async fn test_large_payload() {
    let (mut conn1, mut conn2) = get_conns().await;
    let data: Vec<u8> = (1..655350).map(|n: usize| (n % 256) as u8).collect();
    conn1.send(data.clone()).await.unwrap();
    assert_eq!(data, conn2.recv().await.unwrap());
}

#[tokio::test]
async fn test_session_id_reuse() {
    let mut socket1 = VeqSocket::bind("0.0.0.0:0").await.unwrap();
    let mut socket2 = VeqSocket::bind("0.0.0.0:0").await.unwrap();

    let id = Uuid::new_v4();
    let info1 = socket1.connection_info();
    let info2 = socket2.connection_info();

    let (session1, session2) = join!(
        socket1.connect(id, info2.clone()),
        socket2.connect(id, info1.clone()),
    );
    let mut session1 = session1.unwrap();
    let mut session2 = session2.unwrap();

    session1.send(vec![0, 1, 2, 3]).await.unwrap();
    assert_eq!(vec![0, 1, 2, 3], session2.recv().await.unwrap());

    drop(session1);
    drop(session2);

    let (session1, session2) = join!(socket1.connect(id, info2), socket2.connect(id, info1),);

    let mut session1 = session1.unwrap();
    let mut session2 = session2.unwrap();

    session1.send(vec![4, 5, 6, 7]).await.unwrap();
    assert_eq!(vec![4, 5, 6, 7], session2.recv().await.unwrap());
}

#[tokio::test]
async fn test_drop_session() {
    let (conn1, mut conn2) = get_conns().await;
    drop(conn1);
    assert!(conn2.recv().await.is_err());
}

#[tokio::test]
async fn test_bind_with_key() {
    let keypair = SnowKeypair::new().unwrap();
    let socket1 = VeqSocket::bind_with_keypair("0.0.0.0:0", keypair.clone())
        .await
        .unwrap();
    let socket2 = VeqSocket::bind_with_keypair("0.0.0.0:0", keypair)
        .await
        .unwrap();

    assert_eq!(
        socket1.connection_info().public_key,
        socket2.connection_info().public_key
    );
}

#[tokio::test]
async fn test_dualstack_with_key() {
    let keypair = SnowKeypair::new().unwrap();
    let socket_addr_v4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
    let socket_addr_v6 = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0);
    let socket1 =
        VeqSocket::dualstack_with_keypair(socket_addr_v4, socket_addr_v6, keypair.clone())
            .await
            .unwrap();
    let socket2 = VeqSocket::dualstack_with_keypair(socket_addr_v4, socket_addr_v6, keypair)
        .await
        .unwrap();

    assert_eq!(
        socket1.connection_info().public_key,
        socket2.connection_info().public_key
    );
}

fn addr(port: u16) -> SocketAddr {
    format!("127.0.0.1:{port}").parse().unwrap()
}

fn conn_info(kp: &SnowKeypair, addr: SocketAddr) -> ConnectionInfo {
    ConnectionInfo {
        addresses: HashSet::from([addr]),
        public_key: kp.public(),
    }
}

fn packet(id: SessionId, message: RawMessage) -> SessionPacket {
    SessionPacket::new(id, bincode::serialize(&message).unwrap())
}

async fn recv_outgoing(rx: &mut UnboundedReceiver<Outgoing>) -> Outgoing {
    timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("timed out waiting for outgoing packet")
        .expect("outgoing channel closed")
}

async fn advance_and_yield(duration: Duration) {
    tokio::time::advance(duration).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

fn pending_poker(
    id: SessionId,
    kp_i: &SnowKeypair,
    kp_r: &SnowKeypair,
    addr_i: SocketAddr,
    tx: tokio::sync::mpsc::UnboundedSender<Outgoing>,
) -> PendingSessionPoker {
    let responder = SnowResponder::new(kp_r, &kp_i.public()).unwrap();
    PendingSessionPoker::new(tx, id, conn_info(kp_i, addr_i), responder)
}

fn pending_initiator(
    id: SessionId,
    kp_i: &SnowKeypair,
    kp_r: &SnowKeypair,
    addr_r: SocketAddr,
    tx: tokio::sync::mpsc::UnboundedSender<Outgoing>,
) -> PendingSessionInitiator {
    let initiator = SnowInitiator::new(kp_i, &kp_r.public()).unwrap();
    PendingSessionInitiator::new(tx, id, conn_info(kp_r, addr_r), initiator)
}

fn pending_responder(
    id: SessionId,
    kp_i: &SnowKeypair,
    kp_r: &SnowKeypair,
    addr_i: SocketAddr,
    tx: tokio::sync::mpsc::UnboundedSender<Outgoing>,
) -> (PendingSessionResponder, LossyTransportState) {
    let initiator = SnowInitiator::new(kp_i, &kp_r.public()).unwrap();
    let responder = SnowResponder::new(kp_r, &kp_i.public()).unwrap();
    let initiation = initiator.initiation();
    let (responder_transport, response) =
        expect_responder_advance(responder.response(initiation).unwrap());
    let initiator_transport =
        expect_initiator_advance(initiator.receive_response(response.clone()).unwrap());
    let pending =
        PendingSessionResponder::new(tx, id, addr_i, responder_transport, response, kp_i.public());
    (pending, initiator_transport)
}

fn encrypted_keepalive(id: SessionId, transport: &mut LossyTransportState) -> SessionPacket {
    let payload = bincode::serialize(&Message::Keepalive).unwrap();
    let encrypted = transport.write_message(&payload).unwrap();
    packet(id, RawMessage::Encrypted(encrypted))
}

fn drain_has_kind(rx: &mut UnboundedReceiver<Outgoing>, kind: fn(&RawMessage) -> bool) -> bool {
    let mut found = false;
    while let Ok(outgoing) = rx.try_recv() {
        if let Ok(message) = bincode::deserialize::<RawMessage>(&outgoing.packet.data) {
            found |= kind(&message);
        }
    }
    found
}

fn is_poke(message: &RawMessage) -> bool {
    matches!(message, RawMessage::HandshakePoke)
}

fn is_initiation(message: &RawMessage) -> bool {
    matches!(message, RawMessage::HandshakeInitiation(_))
}

fn is_response(message: &RawMessage) -> bool {
    matches!(message, RawMessage::HandshakeResponse(_))
}

#[tokio::test(start_paused = true)]
async fn successful_transition_aborts_old_retry_task() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let id = Uuid::new_v4();
    let addr_i = addr(55001);
    let addr_r = addr(55002);

    // Poker -> Responder: old task must stop sending HandshakePoke.
    {
        let (tx, mut rx) = unbounded_channel();
        let poker = pending_poker(id, &kp_i, &kp_r, addr_i, tx);
        let first = recv_outgoing(&mut rx).await;
        assert!(is_poke(
            &bincode::deserialize::<RawMessage>(&first.packet.data).unwrap()
        ));

        let initiation = SnowInitiator::new(&kp_i, &kp_r.public())
            .unwrap()
            .initiation();
        let incoming = packet(id, RawMessage::HandshakeInitiation(initiation));
        let responder = match poker.handle_incoming(addr_i, &incoming).unwrap() {
            HandshakeTransition::Advance(responder) => responder,
            HandshakeTransition::Reject(_) => panic!("valid initiation was rejected"),
        };

        advance_and_yield(Duration::from_secs(1)).await;
        assert!(
            !drain_has_kind(&mut rx, is_poke),
            "poker retry task kept sending after transitioning to responder"
        );
        drop(responder);
    }

    // Initiator -> Session: old task must stop sending HandshakeInitiation.
    {
        let (tx, mut rx) = unbounded_channel();
        let initiator = pending_initiator(id, &kp_i, &kp_r, addr_r, tx);
        let first = recv_outgoing(&mut rx).await;
        let initiation = match bincode::deserialize::<RawMessage>(&first.packet.data).unwrap() {
            RawMessage::HandshakeInitiation(initiation) => initiation,
            _ => panic!("expected HandshakeInitiation"),
        };
        let responder = SnowResponder::new(&kp_r, &kp_i.public()).unwrap();
        let (_, response) = expect_responder_advance(responder.response(initiation).unwrap());
        let incoming = packet(id, RawMessage::HandshakeResponse(response));
        match initiator.handle_incoming(addr_r, &incoming).unwrap() {
            HandshakeTransition::Advance(_session) => {}
            HandshakeTransition::Reject(_) => panic!("valid response was rejected"),
        }

        advance_and_yield(Duration::from_secs(1)).await;
        assert!(
            !drain_has_kind(&mut rx, is_initiation),
            "initiator retry task kept sending after transitioning to session"
        );
    }

    // Responder -> Session: old task must stop sending HandshakeResponse.
    {
        let (tx, mut rx) = unbounded_channel();
        let (responder, mut transport) = pending_responder(id, &kp_i, &kp_r, addr_i, tx);
        let first = recv_outgoing(&mut rx).await;
        assert!(is_response(
            &bincode::deserialize::<RawMessage>(&first.packet.data).unwrap()
        ));
        let incoming = encrypted_keepalive(id, &mut transport);
        match responder.handle_incoming(addr_i, &incoming).unwrap() {
            HandshakeTransition::Advance(_session) => {}
            HandshakeTransition::Reject(_) => panic!("valid keepalive was rejected"),
        }

        advance_and_yield(Duration::from_secs(1)).await;
        assert!(
            !drain_has_kind(&mut rx, is_response),
            "responder retry task kept sending after transitioning to session"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_pending_state_aborts_retry_task() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let id = Uuid::new_v4();
    let addr_i = addr(55301);
    let addr_r = addr(55302);

    let (tx, mut rx) = unbounded_channel();
    let poker = pending_poker(id, &kp_i, &kp_r, addr_i, tx);
    let _ = recv_outgoing(&mut rx).await;
    drop(poker);
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("timed out waiting for poker task to stop")
            .is_none(),
        "poker task still running after pending object dropped"
    );

    let (tx, mut rx) = unbounded_channel();
    let initiator = pending_initiator(id, &kp_i, &kp_r, addr_r, tx);
    let _ = recv_outgoing(&mut rx).await;
    drop(initiator);
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("timed out waiting for initiator task to stop")
            .is_none(),
        "initiator task still running after pending object dropped"
    );

    let (tx, mut rx) = unbounded_channel();
    let (responder, _) = pending_responder(id, &kp_i, &kp_r, addr_i, tx);
    let _ = recv_outgoing(&mut rx).await;
    drop(responder);
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("timed out waiting for responder task to stop")
            .is_none(),
        "responder task still running after pending object dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn recoverable_bad_response_keeps_initiator_retry_alive() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let id = Uuid::new_v4();
    let addr_r = addr(55401);

    let (tx, mut rx) = unbounded_channel();
    let initiator = pending_initiator(id, &kp_i, &kp_r, addr_r, tx);
    let first = recv_outgoing(&mut rx).await;
    let initiation = match bincode::deserialize::<RawMessage>(&first.packet.data).unwrap() {
        RawMessage::HandshakeInitiation(initiation) => initiation,
        _ => panic!("expected HandshakeInitiation"),
    };
    let responder = SnowResponder::new(&kp_r, &kp_i.public()).unwrap();
    let (_, response) = expect_responder_advance(responder.response(initiation).unwrap());
    let mut raw = bincode::serialize(&RawMessage::HandshakeResponse(response)).unwrap();
    *raw.last_mut().unwrap() ^= 0xff;
    let bad_response = SessionPacket::new(id, raw);

    let initiator = match initiator.handle_incoming(addr_r, &bad_response).unwrap() {
        HandshakeTransition::Reject(initiator) => initiator,
        HandshakeTransition::Advance(_) => panic!("corrupted response created a session"),
    };
    advance_and_yield(Duration::from_secs(1)).await;
    assert!(
        drain_has_kind(&mut rx, is_initiation),
        "initiator did not retry after a recoverable response failure"
    );
    drop(initiator);
}

#[tokio::test(start_paused = true)]
async fn initiator_recovers_from_rejected_packets_and_bad_response() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let id = Uuid::new_v4();
    let addr_r = addr(55602);

    let (mut handler_i, mut out_i) = Handler::new(kp_i.clone());
    let ready = handler_i
        .initiate(id, conn_info(&kp_r, addr_r))
        .await
        .unwrap();
    tokio::pin!(ready);

    let first = recv_outgoing(&mut out_i).await;
    let initiation = match bincode::deserialize::<RawMessage>(&first.packet.data).unwrap() {
        RawMessage::HandshakeInitiation(initiation) => initiation,
        _ => panic!("expected HandshakeInitiation"),
    };

    // Unexpected packet kind: must be rejected and pending state reinserted.
    let wrong = bincode::serialize(&packet(id, RawMessage::HandshakePoke)).unwrap();
    handler_i.handle_incoming(addr_r, wrong).await.unwrap();

    // Corrupted handshake response: must fail validation and leave pending state alive.
    let responder = SnowResponder::new(&kp_r, &kp_i.public()).unwrap();
    let (_, response) = expect_responder_advance(responder.response(initiation).unwrap());
    let mut bad_raw = bincode::serialize(&RawMessage::HandshakeResponse(response.clone())).unwrap();
    *bad_raw.last_mut().unwrap() ^= 0xff;
    let bad_packet = SessionPacket::new(id, bad_raw);
    handler_i
        .handle_incoming(addr_r, bincode::serialize(&bad_packet).unwrap())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), ready.as_mut())
            .await
            .is_err(),
        "SessionReady resolved after a corrupted response"
    );

    // Valid response after rejection: must still complete the handshake.
    let good_packet = packet(id, RawMessage::HandshakeResponse(response));
    handler_i
        .handle_incoming(addr_r, bincode::serialize(&good_packet).unwrap())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_secs(1), ready.as_mut())
            .await
            .is_ok(),
        "initiator did not recover after rejected packets"
    );
    assert_eq!(handler_i.remote_addr(id).await, Some(addr_r));
    handler_i
        .send(id, b"after-recovery".to_vec())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn invalid_initiation_keeps_poker_alive() {
    let kp_i = SnowKeypair::new().unwrap();
    let kp_r = SnowKeypair::new().unwrap();
    let id = Uuid::new_v4();
    let addr_i = addr(55501);

    let (mut handler, mut out) = Handler::new(kp_r.clone());
    let _ready = handler.respond(id, conn_info(&kp_i, addr_i)).await.unwrap();
    let first = recv_outgoing(&mut out).await;
    assert!(is_poke(
        &bincode::deserialize::<RawMessage>(&first.packet.data).unwrap()
    ));

    let initiation = SnowInitiator::new(&kp_i, &kp_r.public())
        .unwrap()
        .initiation();
    let mut raw = bincode::serialize(&RawMessage::HandshakeInitiation(initiation)).unwrap();
    *raw.last_mut().unwrap() ^= 0xff;
    let incoming = SessionPacket::new(id, raw);
    let serialized = bincode::serialize(&incoming).unwrap();
    handler.handle_incoming(addr_i, serialized).await.unwrap();

    advance_and_yield(Duration::from_secs(1)).await;
    assert!(
        drain_has_kind(&mut out, is_poke),
        "invalid initiation caused pending poker to be dropped"
    );
}
