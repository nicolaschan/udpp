use std::{collections::BTreeSet, hash::Hash};

use anyhow::Context;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};

static NOISE_PARAMS: &str = "Noise_KKhfs_25519+Kyber1024_XChaChaPoly_BLAKE2b";
pub(crate) fn builder<'a>() -> Builder<'a> {
    snow::Builder::new(NOISE_PARAMS.parse().unwrap())
}

// All AEAD ciphers supported by snow use a 16-byte authentication tag. snow's
// `constants::TAGLEN` is private, so it is duplicated here.
const TRANSPORT_TAG_LEN: usize = 16;
// Noise's maximum message length (snow's private `constants::MAXMSGLEN`).
const MAX_MESSAGE_LEN: usize = 65535;

pub(crate) enum SnowTransition<A, R> {
    Advance(A),
    Reject(R),
}

pub(crate) struct RejectedResponse {
    pub(crate) initiator: SnowInitiator,
    pub(crate) error: anyhow::Error,
}

pub(crate) struct RejectedInitiation {
    pub(crate) responder: SnowResponder,
    pub(crate) error: anyhow::Error,
}

pub(crate) struct ResponderAdvance {
    pub(crate) transport: LossyTransportState,
    pub(crate) response: SnowResponse,
}

pub(crate) type InitiatorTransition = SnowTransition<LossyTransportState, RejectedResponse>;
pub(crate) type ResponderTransition = SnowTransition<ResponderAdvance, RejectedInitiation>;

struct ReplayWindow {
    size: usize,
    nonces: BTreeSet<u64>,
}

impl ReplayWindow {
    fn new(size: usize) -> Self {
        Self {
            size,
            nonces: BTreeSet::new(),
        }
    }

    fn rejects(&self, nonce: u64) -> bool {
        self.nonces.contains(&nonce) || self.nonces.first().is_some_and(|first| *first > nonce)
    }

    fn record(&mut self, nonce: u64) {
        self.nonces.insert(nonce);
        while self.nonces.len() > self.size {
            self.nonces.pop_first();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Nonced {
    nonce: u64,
    data: Vec<u8>,
}

pub(crate) struct LossyTransportState {
    stateless: StatelessTransportState,
    next_nonce: u64,
    replay: ReplayWindow,
}

impl LossyTransportState {
    pub(crate) fn from_stateless(stateless: StatelessTransportState) -> LossyTransportState {
        LossyTransportState::new(stateless, 1)
    }

    pub(crate) fn new(stateless: StatelessTransportState, size: usize) -> LossyTransportState {
        LossyTransportState {
            stateless,
            next_nonce: 0,
            replay: ReplayWindow::new(size),
        }
    }

    pub(crate) fn write_message(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        if payload.len() + TRANSPORT_TAG_LEN > MAX_MESSAGE_LEN {
            return Err(snow::Error::Input.into());
        }
        let nonce = self.next_nonce;
        let mut encrypted = vec![0u8; payload.len() + TRANSPORT_TAG_LEN];
        let len = self
            .stateless
            .write_message(nonce, payload, &mut encrypted)?;
        self.next_nonce += 1;
        encrypted.truncate(len);
        let nonced = Nonced {
            nonce,
            data: encrypted,
        };
        Ok(bincode::serialize(&nonced)?)
    }

    pub(crate) fn read_message(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let nonced: Nonced = bincode::deserialize(payload)
            .context("failed to deserialize transport nonce/payload")?;
        let nonce = nonced.nonce;
        let data = nonced.data;

        if self.replay.rejects(nonce) {
            return Err(anyhow::anyhow!(
                "rejected replay/out-of-window nonce={} min_seen={:?} max_seen={:?} window={}",
                nonce,
                self.replay.nonces.first(),
                self.replay.nonces.last(),
                self.replay.size
            ));
        }
        if data.len() > MAX_MESSAGE_LEN {
            return Err(snow::Error::Input.into());
        }
        let mut message = vec![0u8; data.len()];
        let len = self
            .stateless
            .read_message(nonce, &data, &mut message)
            .with_context(|| format!("transport decryption failed nonce={nonce}"))?;
        self.replay.record(nonce);
        message.truncate(len);
        Ok(message)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SnowKeypair {
    public: SnowPublicKey,
    private: SnowPrivateKey,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialOrd, Eq, PartialEq, Hash)]
pub struct SnowPublicKey {
    bytes: Vec<u8>,
}

impl SnowPublicKey {
    pub fn base64(self) -> String {
        STANDARD.encode(self.bytes)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialOrd, Eq, PartialEq, Hash)]
pub struct SnowPrivateKey {
    bytes: Vec<u8>,
}

impl SnowKeypair {
    pub fn new() -> Result<SnowKeypair, snow::error::Error> {
        let keypair = builder().generate_keypair()?;
        Ok(SnowKeypair {
            public: SnowPublicKey {
                bytes: keypair.public.clone(),
            },
            private: SnowPrivateKey {
                bytes: keypair.private,
            },
        })
    }
    pub fn public(&self) -> SnowPublicKey {
        self.public.clone()
    }
    pub fn private(&self) -> SnowPrivateKey {
        self.private.clone()
    }
    pub(crate) fn builder(&self) -> Builder<'_> {
        builder().local_private_key(&self.private.bytes).unwrap()
    }
}

impl Default for SnowKeypair {
    fn default() -> Self {
        Self::new().unwrap()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SnowInitiation {
    bytes: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct SnowInitiator {
    state: HandshakeState,
    initiation: SnowInitiation,
}

impl SnowInitiator {
    pub(crate) fn new(
        keypair: &SnowKeypair,
        remote_public_key: &SnowPublicKey,
    ) -> Result<SnowInitiator, snow::Error> {
        let mut state = keypair
            .builder()
            .remote_public_key(&remote_public_key.bytes)?
            .build_initiator()?;
        let mut buf = vec![0u8; MAX_MESSAGE_LEN];
        let len = state.write_message(&[], &mut buf)?;
        buf.truncate(len);
        Ok(SnowInitiator {
            state,
            initiation: SnowInitiation { bytes: buf },
        })
    }
    pub(crate) fn initiation(&self) -> SnowInitiation {
        self.initiation.clone()
    }
    pub(crate) fn receive_response(
        mut self,
        response: SnowResponse,
    ) -> anyhow::Result<InitiatorTransition> {
        let mut buf = vec![0u8; MAX_MESSAGE_LEN];
        if let Err(error) = self.state.read_message(&response.bytes, &mut buf) {
            return Ok(SnowTransition::Reject(RejectedResponse {
                initiator: self,
                error: error.into(),
            }));
        }
        Ok(SnowTransition::Advance(
            LossyTransportState::from_stateless(self.state.into_stateless_transport_mode()?),
        ))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SnowResponse {
    bytes: Vec<u8>,
}

pub(crate) struct SnowResponder {
    state: HandshakeState,
}

impl SnowResponder {
    pub(crate) fn new(
        keypair: &SnowKeypair,
        remote_public_key: &SnowPublicKey,
    ) -> Result<SnowResponder, snow::Error> {
        let state = keypair
            .builder()
            .remote_public_key(&remote_public_key.bytes)?
            .build_responder()?;
        Ok(SnowResponder { state })
    }
    pub(crate) fn response(
        mut self,
        initiation: SnowInitiation,
    ) -> anyhow::Result<ResponderTransition> {
        let mut temp = vec![0u8; MAX_MESSAGE_LEN];
        if let Err(error) = self.state.read_message(&initiation.bytes, &mut temp) {
            return Ok(SnowTransition::Reject(RejectedInitiation {
                responder: self,
                error: error.into(),
            }));
        }
        let len = self.state.write_message(&[], &mut temp)?;
        temp.truncate(len);
        let response = SnowResponse { bytes: temp };
        let transport =
            LossyTransportState::from_stateless(self.state.into_stateless_transport_mode()?);
        Ok(SnowTransition::Advance(ResponderAdvance {
            transport,
            response,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InitiatorTransition, LossyTransportState, ResponderTransition, SnowInitiation,
        SnowInitiator, SnowKeypair, SnowResponder, SnowResponse, SnowTransition,
    };

    fn advance_initiator(transition: InitiatorTransition) -> LossyTransportState {
        match transition {
            SnowTransition::Advance(transport) => transport,
            SnowTransition::Reject(_) => panic!("initiator rejected valid response"),
        }
    }

    fn advance_responder(transition: ResponderTransition) -> (LossyTransportState, SnowResponse) {
        match transition {
            SnowTransition::Advance(advance) => (advance.transport, advance.response),
            SnowTransition::Reject(_) => panic!("responder rejected valid initiation"),
        }
    }

    fn connected_transports() -> (LossyTransportState, LossyTransportState) {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();
        let initiation = initiator.initiation();
        let (transport2, response) = advance_responder(responder.response(initiation).unwrap());
        let transport1 = advance_initiator(initiator.receive_response(response).unwrap());
        (transport1, transport2)
    }

    #[test]
    fn test_bidirectional() {
        let (mut transport1, mut transport2) = connected_transports();

        for data in [vec![1, 2, 3, 4], vec![5, 6, 7, 8]] {
            let encrypted = transport1.write_message(&data).unwrap();
            assert_eq!(transport2.read_message(&encrypted).unwrap(), data);
        }
        for data in [vec![9, 10, 11, 12], vec![13, 14, 15, 16]] {
            let encrypted = transport2.write_message(&data).unwrap();
            assert_eq!(transport1.read_message(&encrypted).unwrap(), data);
        }
    }

    #[test]
    fn test_nonce_rejects() {
        let (mut transport1, mut transport2) = connected_transports();
        let encrypted = transport1.write_message(&[1, 2, 3, 4]).unwrap();
        assert_eq!(
            transport2.read_message(&encrypted).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert!(transport2.read_message(&encrypted).is_err());
    }

    #[test]
    fn test_responder_recovers_after_invalid_initiation() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let mut responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();

        let initiation = initiator.initiation();
        let len = initiation.bytes.len();
        let mut bit_flipped_head = initiation.clone();
        bit_flipped_head.bytes[0] ^= 0xff;
        let mut bit_flipped_tail = initiation.clone();
        *bit_flipped_tail.bytes.last_mut().unwrap() ^= 0xff;
        let invalid_initiations = [
            SnowInitiation { bytes: Vec::new() },
            SnowInitiation {
                bytes: initiation.bytes[..1].to_vec(),
            },
            SnowInitiation {
                bytes: initiation.bytes[..len / 2].to_vec(),
            },
            SnowInitiation {
                bytes: initiation.bytes[..len - 1].to_vec(),
            },
            SnowInitiation {
                bytes: vec![0xff; len],
            },
            bit_flipped_head,
            bit_flipped_tail,
        ];

        for invalid_initiation in invalid_initiations {
            responder = match responder.response(invalid_initiation).unwrap() {
                SnowTransition::Reject(rejection) => rejection.responder,
                SnowTransition::Advance(_) => panic!("invalid initiation was accepted"),
            };
        }

        let (mut transport2, response) = advance_responder(responder.response(initiation).unwrap());
        let mut transport1 = advance_initiator(initiator.receive_response(response).unwrap());
        let encrypted = transport1.write_message(b"recovered").unwrap();
        assert_eq!(transport2.read_message(&encrypted).unwrap(), b"recovered");
    }

    #[test]
    fn test_initiator_recovers_after_invalid_response() {
        let keypair1 = SnowKeypair::new().unwrap();
        let keypair2 = SnowKeypair::new().unwrap();
        let initiator = SnowInitiator::new(&keypair1, &keypair2.public()).unwrap();
        let responder = SnowResponder::new(&keypair2, &keypair1.public()).unwrap();
        let (_, response) = advance_responder(responder.response(initiator.initiation()).unwrap());

        let mut initiator = initiator;
        let len = response.bytes.len();
        let mut bit_flipped_head = response.clone();
        bit_flipped_head.bytes[0] ^= 0xff;
        let mut bit_flipped_tail = response.clone();
        *bit_flipped_tail.bytes.last_mut().unwrap() ^= 0xff;
        let invalid_responses = [
            SnowResponse { bytes: Vec::new() },
            SnowResponse {
                bytes: response.bytes[..1].to_vec(),
            },
            SnowResponse {
                bytes: response.bytes[..len / 2].to_vec(),
            },
            SnowResponse {
                bytes: response.bytes[..len - 1].to_vec(),
            },
            SnowResponse {
                bytes: vec![0xff; len],
            },
            bit_flipped_head,
            bit_flipped_tail,
        ];

        for invalid_response in invalid_responses {
            initiator = match initiator.receive_response(invalid_response).unwrap() {
                SnowTransition::Reject(rejection) => rejection.initiator,
                SnowTransition::Advance(_) => panic!("invalid response was accepted"),
            };
        }
        assert!(matches!(
            initiator.receive_response(response).unwrap(),
            SnowTransition::Advance(_)
        ));
    }

    #[test]
    fn test_failed_decrypt_does_not_consume_nonce() {
        let (mut transport1, mut transport2) = connected_transports();
        let data = b"hello".to_vec();
        let encrypted = transport1.write_message(&data).unwrap();
        let mut corrupted = encrypted.clone();
        *corrupted.last_mut().unwrap() ^= 0xff;

        assert!(transport2.read_message(&corrupted).is_err());
        assert_eq!(transport2.read_message(&encrypted).unwrap(), data);
        assert!(transport2.read_message(&encrypted).is_err());
    }
}
