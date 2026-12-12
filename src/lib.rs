mod dualstack;
mod framing;
mod handler;
mod ip_discovery;
mod session;
pub mod snow_types;
mod transform;
pub mod veq;

#[cfg(test)]
mod tests {

    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    use tokio::join;
    use uuid::Uuid;

    use crate::{
        snow_types::SnowKeypair,
        veq::{VeqSessionAlias, VeqSocket},
    };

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

    #[tokio::test]
    async fn test_handshake_and_data_respect_mtu() {
        use std::{
            io,
            net::SocketAddr,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            },
        };
        use tokio::net::UdpSocket;

        use crate::dualstack::{
            bidir_socket::BidirSocket, maybe_dual::MaybeDual, versioned_socket::VersionedSocket,
        };

        const MAX_UDP_DATAGRAM: usize = 1232;

        struct MtuCheckingSocket {
            inner: VersionedSocket,
            max_seen: Arc<AtomicUsize>,
        }

        impl BidirSocket for MtuCheckingSocket {
            async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
                self.inner.recv_from(buf).await
            }
            fn set_ttl(&self, ttl: u32) -> io::Result<()> {
                self.inner.set_ttl(ttl)
            }
            async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
                assert!(
                    buf.len() <= MAX_UDP_DATAGRAM,
                    "outgoing UDP datagram {} bytes exceeded MTU limit {}",
                    buf.len(),
                    MAX_UDP_DATAGRAM
                );
                self.max_seen.fetch_max(buf.len(), Ordering::Relaxed);
                self.inner.send_to(buf, addr).await
            }
        }

        impl MaybeDual for MtuCheckingSocket {
            type SocketT = UdpSocket;
            fn v4(&self) -> Option<&Self::SocketT> {
                self.inner.v4()
            }
            fn v6(&self) -> Option<&Self::SocketT> {
                self.inner.v6()
            }
        }

        let max_seen1 = Arc::new(AtomicUsize::new(0));
        let max_seen2 = Arc::new(AtomicUsize::new(0));

        let raw1 = MtuCheckingSocket {
            inner: VersionedSocket::bind("127.0.0.1:0").await.unwrap(),
            max_seen: max_seen1.clone(),
        };
        let raw2 = MtuCheckingSocket {
            inner: VersionedSocket::bind("127.0.0.1:0").await.unwrap(),
            max_seen: max_seen2.clone(),
        };

        let mut socket1 = VeqSocket::from_socket(raw1, SnowKeypair::new().unwrap())
            .await
            .unwrap();
        let mut socket2 = VeqSocket::from_socket(raw2, SnowKeypair::new().unwrap())
            .await
            .unwrap();

        let id = Uuid::new_v4();
        let info1 = socket1.connection_info();
        let info2 = socket2.connection_info();
        let (s1, s2) = join!(socket1.connect(id, info2), socket2.connect(id, info1));
        let mut conn1 = s1.unwrap();
        let mut conn2 = s2.unwrap();

        // Send a multi-chunk payload (~10 KB) to exercise both handshake framing and Chunker
        let payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        conn1.send(payload.clone()).await.unwrap();
        assert_eq!(conn2.recv().await.unwrap(), payload);

        let largest = max_seen1
            .load(Ordering::Relaxed)
            .max(max_seen2.load(Ordering::Relaxed));
        assert!(largest > 0 && largest <= MAX_UDP_DATAGRAM);
    }
}
