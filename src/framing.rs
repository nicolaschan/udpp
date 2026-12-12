use std::{
    collections::{HashMap, VecDeque},
    convert::TryFrom,
    net::SocketAddr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum unframed payload per UDP datagram.
///
/// With `WireFrame::Fragment`'s 24-byte bincode header, serialized datagrams
/// stay at or below 1,174 bytes — safely under both IPv6's 1,232-byte minimum
/// UDP payload and typical IPv4/VPN MTUs (~1,200 bytes) without IP fragmentation.
pub const MAX_DATAGRAM_PAYLOAD: usize = 1150;

/// Maximum number of fragments allowed in a single wire message (~73 KB).
/// Covers Noise's 65,535-byte `MAX_MESSAGE_LEN` plus `SessionPacket`/`RawMessage`
/// framing overhead while bounding unauthenticated memory allocation.
pub const MAX_FRAGMENTS: u16 = 64;

/// Maximum number of incomplete fragment groups tracked simultaneously.
const MAX_IN_FLIGHT_GROUPS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireFrame {
    /// Fast path for packets that fit in a single MTU-safe datagram.
    Single(Vec<u8>),
    /// Fragmented datagram for larger packets (e.g., PQ handshakes).
    Fragment {
        group: u64,
        index: u16,
        total: u16,
        data: Vec<u8>,
    },
}

#[derive(Debug, Error)]
pub enum FramingError {
    #[error("failed to deserialize wire frame: {0}")]
    Deserialize(#[from] bincode::Error),
    #[error("invalid fragment header (index={index}, total={total}, len={len})")]
    InvalidFragment { index: u16, total: u16, len: usize },
    #[error("conflicting fragment total for group {group} (expected {expected}, got {got})")]
    ConflictingTotal { group: u64, expected: u16, got: u16 },
}

/// Encode a serialized packet into one or more MTU-safe `WireFrame` datagrams.
pub fn encode_frames(payload: Vec<u8>, next_group: &mut u64) -> Result<Vec<Vec<u8>>, bincode::Error> {
    if payload.len() <= MAX_DATAGRAM_PAYLOAD {
        let encoded = bincode::serialize(&WireFrame::Single(payload))?;
        return Ok(vec![encoded]);
    }

    let chunks: Vec<&[u8]> = payload.chunks(MAX_DATAGRAM_PAYLOAD).collect();
    let total = u16::try_from(chunks.len())
        .ok()
        .filter(|&n| n <= MAX_FRAGMENTS)
        .ok_or_else(|| {
            bincode::Error::from(bincode::ErrorKind::Custom(
                "payload exceeds maximum fragment count".into(),
            ))
        })?;
    let group = *next_group;
    *next_group = next_group.wrapping_add(1);

    let mut frames = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let frame = WireFrame::Fragment {
            group,
            index: idx as u16,
            total,
            data: chunk.to_vec(),
        };
        frames.push(bincode::serialize(&frame)?);
    }
    Ok(frames)
}

struct FragmentGroup {
    slots: Vec<Option<Vec<u8>>>,
    received: u16,
    total: u16,
}

impl FragmentGroup {
    fn new(total: u16) -> Self {
        Self {
            slots: vec![None; total as usize],
            received: 0,
            total,
        }
    }

    /// Insert a fragment idempotently. Duplicate indices do not double-count.
    fn insert(&mut self, index: u16, data: Vec<u8>) -> bool {
        let slot = &mut self.slots[index as usize];
        if slot.is_none() {
            *slot = Some(data);
            self.received += 1;
        }
        self.received == self.total
    }

    fn assemble(self) -> Vec<u8> {
        let total_len: usize = self
            .slots
            .iter()
            .filter_map(|s| s.as_ref().map(Vec::len))
            .sum();
        let mut out = Vec::with_capacity(total_len);
        for slot in self.slots {
            if let Some(chunk) = slot {
                out.extend_from_slice(&chunk);
            }
        }
        out
    }
}

/// Reassembles fragmented `WireFrame` datagrams keyed by `(SocketAddr, group)`.
pub struct FragmentReassembler {
    groups: HashMap<(SocketAddr, u64), FragmentGroup>,
    order: VecDeque<(SocketAddr, u64)>,
}

impl Default for FragmentReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FragmentReassembler {
    pub fn new() -> Self {
        Self {
            groups: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn handle_datagram(
        &mut self,
        src: SocketAddr,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, FramingError> {
        let frame: WireFrame = bincode::deserialize(bytes)?;
        match frame {
            WireFrame::Single(data) => Ok(Some(data)),
            WireFrame::Fragment {
                group,
                index,
                total,
                data,
            } => {
                if total == 0
                    || total > MAX_FRAGMENTS
                    || index >= total
                    || data.len() > MAX_DATAGRAM_PAYLOAD
                {
                    return Err(FramingError::InvalidFragment {
                        index,
                        total,
                        len: data.len(),
                    });
                }

                let key = (src, group);
                if let Some(existing) = self.groups.get(&key) {
                    if existing.total != total {
                        return Err(FramingError::ConflictingTotal {
                            group,
                            expected: existing.total,
                            got: total,
                        });
                    }
                } else {
                    self.evict_if_full();
                    self.groups.insert(key, FragmentGroup::new(total));
                    self.order.push_back(key);
                }

                let complete = self
                    .groups
                    .get_mut(&key)
                    .expect("group inserted above")
                    .insert(index, data);

                if complete {
                    let group = self.groups.remove(&key).expect("group exists");
                    self.order.retain(|k| k != &key);
                    Ok(Some(group.assemble()))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn evict_if_full(&mut self) {
        while self.groups.len() >= MAX_IN_FLIGHT_GROUPS {
            if let Some(oldest) = self.order.pop_front() {
                self.groups.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn single_frame_roundtrip_and_mtu() {
        let mut next_group = 0;
        let payload = vec![42u8; 512];
        let frames = encode_frames(payload.clone(), &mut next_group).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].len() <= 1200);
        assert_eq!(next_group, 0);

        let mut reassembler = FragmentReassembler::new();
        let out = reassembler.handle_datagram(peer(1000), &frames[0]).unwrap();
        assert_eq!(out, Some(payload));
    }

    #[test]
    fn fragmented_pq_handshake_sized_roundtrip_and_mtu() {
        let mut next_group = 0;
        // ~3.5 KB, larger than a hybrid ML-KEM-1024 KK handshake message
        let payload: Vec<u8> = (0..3500).map(|i| (i % 251) as u8).collect();
        let frames = encode_frames(payload.clone(), &mut next_group).unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(next_group, 1);
        for f in &frames {
            assert!(
                f.len() <= 1200,
                "frame len {} exceeded 1200-byte MTU budget",
                f.len()
            );
        }

        let mut reassembler = FragmentReassembler::new();
        // Deliver out of order
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[2]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[0]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[3]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[1]).unwrap(),
            Some(payload)
        );
    }

    #[test]
    fn duplicate_fragments_are_idempotent() {
        let mut next_group = 0;
        let payload = vec![7u8; MAX_DATAGRAM_PAYLOAD * 2 + 100];
        let frames = encode_frames(payload.clone(), &mut next_group).unwrap();
        assert_eq!(frames.len(), 3);

        let mut reassembler = FragmentReassembler::new();
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[0]).unwrap(),
            None
        );
        // Send duplicate of fragment 0 multiple times — must not prematurely complete or panic
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[0]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[0]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[1]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &frames[2]).unwrap(),
            Some(payload)
        );
    }

    #[test]
    fn multi_peer_group_ids_do_not_collide() {
        let mut g1 = 0;
        let mut g2 = 0;
        let p1 = vec![1u8; MAX_DATAGRAM_PAYLOAD + 50];
        let p2 = vec![2u8; MAX_DATAGRAM_PAYLOAD + 50];
        let f1 = encode_frames(p1.clone(), &mut g1).unwrap();
        let f2 = encode_frames(p2.clone(), &mut g2).unwrap();

        let mut reassembler = FragmentReassembler::new();
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &f1[0]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(2000), &f2[0]).unwrap(),
            None
        );
        assert_eq!(
            reassembler.handle_datagram(peer(1000), &f1[1]).unwrap(),
            Some(p1)
        );
        assert_eq!(
            reassembler.handle_datagram(peer(2000), &f2[1]).unwrap(),
            Some(p2)
        );
    }

    #[test]
    fn rejects_malformed_and_out_of_bounds_fragments() {
        let mut reassembler = FragmentReassembler::new();

        // Garbage bytes
        assert!(reassembler.handle_datagram(peer(1000), &[0xff, 0x00]).is_err());

        // index >= total
        let bad_idx = bincode::serialize(&WireFrame::Fragment {
            group: 0,
            index: 2,
            total: 2,
            data: vec![1, 2, 3],
        })
        .unwrap();
        assert!(reassembler.handle_datagram(peer(1000), &bad_idx).is_err());

        // total == 0
        let zero_total = bincode::serialize(&WireFrame::Fragment {
            group: 0,
            index: 0,
            total: 0,
            data: vec![],
        })
        .unwrap();
        assert!(reassembler.handle_datagram(peer(1000), &zero_total).is_err());

        // total > MAX_FRAGMENTS
        let huge_total = bincode::serialize(&WireFrame::Fragment {
            group: 0,
            index: 0,
            total: MAX_FRAGMENTS + 1,
            data: vec![1],
        })
        .unwrap();
        assert!(reassembler.handle_datagram(peer(1000), &huge_total).is_err());
    }

    #[test]
    fn evicts_oldest_incomplete_groups_when_full() {
        let mut reassembler = FragmentReassembler::new();
        for g in 0..(MAX_IN_FLIGHT_GROUPS as u64 + 10) {
            let frag = bincode::serialize(&WireFrame::Fragment {
                group: g,
                index: 0,
                total: 2,
                data: vec![1, 2, 3],
            })
            .unwrap();
            assert_eq!(reassembler.handle_datagram(peer(1000), &frag).unwrap(), None);
        }
        assert!(reassembler.groups.len() <= MAX_IN_FLIGHT_GROUPS);
    }
}
