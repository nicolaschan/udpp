use std::{
    collections::{BTreeMap, VecDeque},
    iter,
    sync::Arc,
};

use crate::veq::VeqError;
use tokio::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[async_trait]
pub trait Bidirectional {
    async fn send(&mut self, data: Vec<u8>) -> Result<(), VeqError>;
    async fn recv(&mut self) -> Result<Vec<u8>, VeqError>;
}

#[async_trait]
impl Bidirectional for Arc<Mutex<VecDeque<Vec<u8>>>> {
    async fn send(&mut self, data: Vec<u8>) -> Result<(), VeqError> {
        let mut guard = self.lock().await;
        guard.push_back(data);
        Ok(())
    }
    async fn recv(&mut self) -> Result<Vec<u8>, VeqError> {
        let mut guard = self.lock().await;
        Ok(guard.pop_front().unwrap())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkedData {
    group: u64,
    index: u64,
    group_length: u64,
    data: Vec<u8>,
}

#[derive(Debug)]
pub struct ChunkGroup {
    chunks: Vec<Option<ChunkedData>>,
    size: u64,
    group_length: u64,
}

impl ChunkGroup {
    pub fn new(group_length: u64) -> ChunkGroup {
        ChunkGroup {
            chunks: iter::repeat(None).take(group_length as usize).collect(),
            size: 0,
            group_length,
        }
    }

    pub fn add_chunk(&mut self, chunk: ChunkedData) {
        if chunk.index >= self.group_length {
            log::debug!(
                "Ignoring out-of-bounds chunk index {} (group_length {})",
                chunk.index,
                self.group_length
            );
            return;
        }
        let slot = &mut self.chunks[chunk.index as usize];
        if slot.is_none() {
            *slot = Some(chunk);
            self.size += 1;
        }
    }

    pub fn is_complete(&self) -> bool {
        self.size == self.group_length
    }

    pub fn collect(self) -> Vec<u8> {
        let mut output = Vec::new();
        for chunk in self.chunks {
            output.extend(chunk.unwrap().data);
        }
        output
    }
}

#[derive(Clone)]
pub struct Chunker<T> {
    delegate: T,
    chunk_size: u64,
    current_group: Arc<Mutex<u64>>,
    chunk_groups: Arc<Mutex<BTreeMap<u64, ChunkGroup>>>,
    completed_chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl<T> Chunker<T> {
    pub fn new(delegate: T, chunk_size: u64) -> Chunker<T> {
        Chunker {
            delegate,
            chunk_size,
            current_group: Arc::new(Mutex::new(0)),
            chunk_groups: Arc::new(Mutex::new(BTreeMap::new())),
            completed_chunks: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub async fn add_chunk(&mut self, chunk: ChunkedData) {
        if chunk.group_length == 0 || chunk.index >= chunk.group_length {
            log::debug!(
                "Ignoring invalid chunk header (index={}, group_length={})",
                chunk.index,
                chunk.group_length
            );
            return;
        }
        let group_id = chunk.group;
        let is_complete = {
            let mut chunk_groups_guard = self.chunk_groups.lock().await;
            let group = chunk_groups_guard
                .entry(chunk.group)
                .or_insert_with(|| ChunkGroup::new(chunk.group_length));
            if group.group_length != chunk.group_length {
                log::debug!(
                    "Ignoring chunk with conflicting group_length {} (expected {})",
                    chunk.group_length,
                    group.group_length
                );
                return;
            }
            group.add_chunk(chunk);
            group.is_complete()
        };
        if is_complete {
            let g = self.chunk_groups.lock().await.remove(&group_id).unwrap();
            self.completed_chunks.lock().await.push_back(g.collect());
        }

        // Clean up old chunk groups
        let mut chunk_groups_guard = self.chunk_groups.lock().await;
        if chunk_groups_guard.len() > 10 {
            chunk_groups_guard.pop_first();
        }
    }

    pub async fn next_ready_chunk(&mut self) -> Option<Vec<u8>> {
        self.completed_chunks.lock().await.pop_front()
    }
}

#[async_trait]
impl<T: Bidirectional + Send> Bidirectional for Chunker<T> {
    async fn send(&mut self, data: Vec<u8>) -> Result<(), VeqError> {
        let group = {
            let mut current_group_guard = self.current_group.lock().await;
            let g = *current_group_guard;
            *current_group_guard = g.wrapping_add(1);
            g
        };

        let data: Vec<Vec<u8>> = if data.is_empty() {
            vec![bincode::serialize(&ChunkedData {
                group,
                index: 0,
                group_length: 1,
                data: Vec::new(),
            })
            .unwrap()]
        } else {
            let chunks = data.chunks(self.chunk_size as usize);
            let group_length = chunks.len() as u64;
            chunks
                .into_iter()
                .map(|s| s.to_vec())
                .enumerate()
                .map(|(index, data)| ChunkedData {
                    group,
                    index: index as u64,
                    group_length,
                    data,
                })
                .map(|chunked| bincode::serialize(&chunked).unwrap())
                .collect()
        };

        for d in data {
            self.delegate.send(d).await?;
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Vec<u8>, VeqError> {
        loop {
            match self.next_ready_chunk().await {
                Some(ready) => {
                    return Ok(ready);
                }
                None => {
                    let bytes = self.delegate.recv().await?;
                    match bincode::deserialize::<ChunkedData>(&bytes) {
                        Ok(chunked_data) => self.add_chunk(chunked_data).await,
                        Err(e) => {
                            log::debug!("Failed to deserialize ChunkedData: {e}");
                        }
                    }
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Arc};

    use tokio::sync::Mutex;

    use crate::transform::Chunker;

    use super::Bidirectional;

    #[tokio::test]
    async fn test_send_recv() {
        let delegate: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut chunker = Chunker::new(delegate, 3);

        let data = vec![1, 2, 3, 4, 5, 6, 7, 8];
        chunker.send(data.clone()).await.unwrap();
        let received = chunker.recv().await.unwrap();
        assert_eq!(data, received);
    }

    #[tokio::test]
    async fn test_send_recv_lossy() {
        let mut delegate: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut chunker = Chunker::new(delegate.clone(), 3);

        let data = vec![1, 2, 3, 4, 5, 6, 7, 8];
        chunker.send(data.clone()).await.unwrap();

        // Steal the [1,2,3]
        delegate.recv().await.unwrap();

        let data = vec![9, 10, 11, 12, 13, 14, 15, 16];
        chunker.send(data.clone()).await.unwrap();
        let received = chunker.recv().await.unwrap();
        assert_eq!(data, received);
    }

    #[tokio::test]
    async fn test_duplicate_and_invalid_chunks_do_not_panic() {
        let mut delegate: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut chunker = Chunker::new(delegate.clone(), 3);

        // Send a duplicate chunk 0 twice, an invalid out-of-bounds chunk, and garbage bytes
        let c0 = bincode::serialize(&super::ChunkedData {
            group: 0,
            index: 0,
            group_length: 2,
            data: vec![1, 2, 3],
        })
        .unwrap();
        let bad = bincode::serialize(&super::ChunkedData {
            group: 0,
            index: 99,
            group_length: 2,
            data: vec![9],
        })
        .unwrap();
        let c1 = bincode::serialize(&super::ChunkedData {
            group: 0,
            index: 1,
            group_length: 2,
            data: vec![4, 5],
        })
        .unwrap();

        delegate.send(c0.clone()).await.unwrap();
        delegate.send(c0).await.unwrap();
        delegate.send(bad).await.unwrap();
        delegate.send(vec![0xff, 0xfe]).await.unwrap();
        delegate.send(c1).await.unwrap();

        let received = chunker.recv().await.unwrap();
        assert_eq!(received, vec![1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn test_empty_payload() {
        let delegate: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut chunker = Chunker::new(delegate, 3);

        chunker.send(Vec::new()).await.unwrap();
        let received = chunker.recv().await.unwrap();
        assert!(received.is_empty());
    }
}
