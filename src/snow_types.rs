use std::{collections::BTreeSet, hash::Hash, sync::Arc};

use anyhow::Context;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};
use tokio::sync::Mutex;

static NOISE_PARAMS: &str = "Noise_KKhfs_25519+Kyber1024_XChaChaPoly_BLAKE2b";
pub(crate) fn builder<'a>() -> Builder<'a> {
    snow::Builder::new(NOISE_PARAMS.parse().unwrap())
}

pub(crate) struct LossyTransportState {
    stateless: StatelessTransportState,
    size: usize,
    next_nonce: Arc<Mutex<u64>>,
    received_nonces: Arc<Mutex<BTreeSet<u64>>>,
}

#[derive(Serialize, Deserialize)]
struct Nonced(u64, Vec<u8>);

impl LossyTransportState {
    pub(crate) fn from_stateless(stateless: StatelessTransportState) -> LossyTransportState {
        LossyTransportState::new(stateless, 1)
    }
    pub(crate) fn new(stateless: StatelessTransportState, size: usize) -> LossyTransportState {
        LossyTransportState {
            stateless,
            size,
            next_nonce: Arc::new(Mutex::new(0u64)),
            received_nonces: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    pub(crate) async fn write_message(
        &mut self,
        payload: &[u8],
        message: &mut [u8],
    ) -> anyhow::Result<usize> {
        let mut guard = self.next_nonce.lock().await;
        let nonce = *guard;
        (*guard) += 1;

        let len = self.stateless.write_message(nonce, payload, message)?;

        let nonced = Nonced(nonce, message[..len].to_vec());
        let serialized = bincode::serialize(&nonced)?;

        for (d, s) in message.iter_mut().zip(serialized.iter()) {
            *d = *s;
        }
        let len = serialized.len();
        Ok(len)
    }

    pub(crate) async fn read_message(
        &mut self,
        payload: &[u8],
        message: &mut [u8],
    ) -> anyhow::Result<usize> {
        let nonced: Nonced = bincode::deserialize(payload)
            .context("failed to deserialize transport nonce/payload")?;
        let nonce = nonced.0;
        let payload = nonced.1;

        let mut guard = self.received_nonces.lock().await;
        if guard.contains(&nonce) || guard.first().map(|f| f > &nonce).unwrap_or(false) {
            return Err(anyhow::anyhow!(
                "rejected replay/out-of-window nonce={} min_seen={:?} max_seen={:?} window={}",
                nonce,
                guard.first(),
                guard.last(),
                self.size
            ));
        }
        guard.insert(nonce);
        while guard.len() > self.size {
            guard.pop_first();
        }
        self.stateless
            .read_message(nonce, &payload[..], message)
            .with_context(|| format!("transport decryption failed nonce={nonce}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SnowKeypair(SnowPublicKey, SnowPrivateKey);
#[derive(Clone, Debug, Serialize, Deserialize, PartialOrd, Eq, PartialEq, Hash)]
pub struct SnowPublicKey(Vec<u8>);

impl SnowPublicKey {
    pub fn base64(self) -> String {
        STANDARD.encode(self.0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialOrd, Eq, PartialEq, Hash)]
pub struct SnowPrivateKey(Vec<u8>);

impl SnowKeypair {
    pub fn new() -> Result<SnowKeypair, snow::error::Error> {
        let keypair = builder().generate_keypair()?;
        Ok(SnowKeypair(
            SnowPublicKey(keypair.public.clone()),
            SnowPrivateKey(keypair.private),
        ))
    }
    pub fn public(&self) -> SnowPublicKey {
        self.0.clone()
    }
    pub fn private(&self) -> SnowPrivateKey {
        self.1.clone()
    }
    pub(crate) fn builder(&self) -> Builder<'_> {
        builder().local_private_key(&self.1 .0).unwrap()
    }
}

impl Default for SnowKeypair {
    fn default() -> Self {
        Self::new().unwrap()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SnowInitiation(Vec<u8>);

#[derive(Debug)]
pub(crate) struct SnowInitiator(HandshakeState, SnowInitiation);

pub(crate) enum ReceiveResponseResult {
    Ok(LossyTransportState),
    Err(Box<SnowInitiator>),
}

impl ReceiveResponseResult {
    pub(crate) fn unwrap(self) -> LossyTransportState {
        match self {
            ReceiveResponseResult::Ok(state) => state,
            ReceiveResponseResult::Err(_) => panic!("unwrap called on Err"),
        }
    }
}

impl SnowInitiator {
    pub(crate) fn new(
        keypair: &SnowKeypair,
        remote_public_key: &SnowPublicKey,
    ) -> Result<SnowInitiator, snow::Error> {
        let mut state = keypair
            .builder()
            .remote_public_key(&remote_public_key.0[..])?
            .build_initiator()?;
        let mut buf = [0u8; 65535];
        let len = state.write_message(&[], &mut buf)?;
        let message = SnowInitiation(buf[..len].to_vec());
        Ok(SnowInitiator(state, message))
    }
    pub(crate) fn initiation(&self) -> SnowInitiation {
        self.1.clone()
    }
    pub(crate) fn receive_response(
        mut self,
        response: SnowResponse,
    ) -> Result<ReceiveResponseResult, snow::Error> {
        let mut buf = [0u8; 65535];
        let result = self.0.read_message(&response.0, &mut buf);
        if let Err(e) = result {
            log::error!("Decryption error while trying to establish session: {}", e);
            return Ok(ReceiveResponseResult::Err(Box::new(self)));
        }
        Ok(ReceiveResponseResult::Ok(
            LossyTransportState::from_stateless(self.0.into_stateless_transport_mode()?),
        ))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SnowResponse(Vec<u8>);

pub(crate) struct SnowResponder(HandshakeState);

impl SnowResponder {
    pub(crate) fn new(
        keypair: &SnowKeypair,
        remote_public_key: &SnowPublicKey,
    ) -> Result<SnowResponder, snow::Error> {
        let state = keypair
            .builder()
            .remote_public_key(&remote_public_key.0[..])?
            .build_responder()?;
        Ok(SnowResponder(state))
    }
    pub(crate) fn response(
        mut self,
        initiation: SnowInitiation,
    ) -> Result<(LossyTransportState, SnowResponse), snow::Error> {
        let mut temp = [0u8; 65535];
        self.0.read_message(&initiation.0, &mut temp)?;
        let mut buf = [0u8; 65535];
        let len = self.0.write_message(&[], &mut buf)?;
        let _message = SnowResponse(buf[..len].to_vec());
        Ok((
            LossyTransportState::from_stateless(self.0.into_stateless_transport_mode()?),
            SnowResponse(buf[..len].to_vec()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{ReceiveResponseResult, SnowInitiator, SnowKeypair, SnowResponder, SnowResponse};

    #[tokio::test]
    async fn test_initiator_to_responder() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();

        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();

        let initiation = initiator.initiation();
        let (mut transport2, response) = responder.response(initiation).unwrap();
        let mut transport1 = initiator.receive_response(response).unwrap().unwrap();

        let data = vec![1, 2, 3, 4];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport1
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport2
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);

        let data = vec![5, 6, 7, 8];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport1
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport2
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);
    }

    #[tokio::test]
    async fn test_responder_to_initiator() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();

        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();

        let initiation = initiator.initiation();
        let (mut transport2, response) = responder.response(initiation).unwrap();
        let mut transport1 = initiator.receive_response(response).unwrap().unwrap();

        let data = vec![1, 2, 3, 4];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport2
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport1
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);

        let data = vec![5, 6, 7, 8];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport2
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport1
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);
    }

    #[tokio::test]
    async fn test_bidirectional() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();

        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();

        let initiation = initiator.initiation();
        let (mut transport2, response) = responder.response(initiation).unwrap();
        let mut transport1 = initiator.receive_response(response).unwrap().unwrap();

        let data = vec![1, 2, 3, 4];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport1
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport2
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);

        let data = vec![5, 6, 7, 8];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];
        let len = transport2
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport1
            .read_message(&encrypted_buf[..len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);
    }

    #[tokio::test]
    #[should_panic]
    async fn test_nonce_rejects() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();

        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();

        let initiation = initiator.initiation();
        let (mut transport2, response) = responder.response(initiation).unwrap();
        let mut transport1 = initiator.receive_response(response).unwrap().unwrap();

        let data = vec![1, 2, 3, 4];
        let mut encrypted_buf = [0u8; 65535];
        let mut result_buf = [0u8; 65535];

        let encrypted_len = transport1
            .write_message(&data, &mut encrypted_buf)
            .await
            .unwrap();
        let len = transport2
            .read_message(&encrypted_buf[..encrypted_len], &mut result_buf)
            .await
            .unwrap();
        assert_eq!(&data[..], &result_buf[..len]);

        transport2
            .read_message(&encrypted_buf[..encrypted_len], &mut result_buf)
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn test_initiator_recovers_after_invalid_response() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();
        let (_, response) = responder.response(initiator.initiation()).unwrap();

        let mut initiator = initiator;
        let len = response.0.len();
        let mut bit_flipped_head = response.clone();
        bit_flipped_head.0[0] ^= 0xff;
        let mut bit_flipped_tail = response.clone();
        *bit_flipped_tail.0.last_mut().unwrap() ^= 0xff;
        let invalid_responses = [
            SnowResponse(Vec::new()),
            SnowResponse(response.0[..1].to_vec()),
            SnowResponse(response.0[..len / 2].to_vec()),
            SnowResponse(response.0[..len - 1].to_vec()),
            SnowResponse(vec![0xff; len]),
            bit_flipped_head,
            bit_flipped_tail,
        ];

        for invalid_response in invalid_responses {
            initiator = match initiator.receive_response(invalid_response).unwrap() {
                ReceiveResponseResult::Err(initiator) => *initiator,
                ReceiveResponseResult::Ok(_) => panic!("invalid response was accepted"),
            };
        }
        assert!(matches!(
            initiator.receive_response(response),
            Ok(ReceiveResponseResult::Ok(_))
        ));
    }

    #[tokio::test]
    async fn test_failed_decrypt_does_not_consume_nonce() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();
        let initiation = initiator.initiation();
        let (mut transport2, response) = responder.response(initiation).unwrap();
        let mut transport1 = initiator.receive_response(response).unwrap().unwrap();

        let data = b"hello".to_vec();
        let mut encrypted = [0u8; 65535];
        let len = transport1
            .write_message(&data, &mut encrypted)
            .await
            .unwrap();
        let encrypted = encrypted[..len].to_vec();
        let mut corrupted = encrypted.clone();
        *corrupted.last_mut().unwrap() ^= 0xff;
        let mut output = [0u8; 65535];

        assert!(transport2
            .read_message(&corrupted, &mut output)
            .await
            .is_err());
        let len = transport2
            .read_message(&encrypted, &mut output)
            .await
            .unwrap();
        assert_eq!(&output[..len], data.as_slice());
        assert!(transport2
            .read_message(&encrypted, &mut output)
            .await
            .is_err());
    }
}
