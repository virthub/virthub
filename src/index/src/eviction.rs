// virthub/src/index/src/eviction.rs

use std::collections::VecDeque;
use parking_lot::Mutex;
use store::kv_block::KvBlockKey;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EvictionError {
    #[error("Eviction queue is empty")]
    QueueEmpty,

    #[error("Target Key not found in eviction index")]
    KeyNotFound,
}

/// Abstract trait for cache eviction strategies across Virthub storage tiers
#[async_trait::async_trait]
pub trait EvictionPolicy: Send + Sync {
    async fn record_access(&self, key: &KvBlockKey);
    async fn evict(&self) -> Result<KvBlockKey, EvictionError>;
}

/// 2Q (Two-Queue) Cache Eviction Policy for handling frequency and recency queues.
///
/// This implementation uses `parking_lot::Mutex` for low‑overhead locking.
/// All methods are `async` for API compatibility, but internally they lock
/// synchronously and do not yield, which is acceptable for short critical sections.
pub struct TwoQEvictionPolicy {
    in_queue: Mutex<VecDeque<KvBlockKey>>,
    lru_queue: Mutex<VecDeque<KvBlockKey>>,
}

impl TwoQEvictionPolicy {
    pub fn new() -> Self {
        Self {
            in_queue: Mutex::new(VecDeque::new()),
            lru_queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Update page access status; promotes keys between FIFO and LRU queues
    /// (true 2Q: first access lands in the in-queue, a second access promotes
    /// the key to the LRU queue).
    pub async fn touch(&self, key: &KvBlockKey) {
        // Lock LRU queue first
        let mut lru = self.lru_queue.lock();
        if let Some(pos) = lru.iter().position(|k| k == key) {
            let k = lru.remove(pos).unwrap();
            lru.push_back(k);
            return;
        }
        drop(lru);

        // Second access: promote from in-queue to LRU.
        let mut in_q = self.in_queue.lock();
        if let Some(pos) = in_q.iter().position(|k| k == key) {
            let k = in_q.remove(pos).unwrap();
            drop(in_q);
            let mut lru = self.lru_queue.lock();
            lru.push_back(k);
        } else {
            in_q.push_back(*key);
        }
    }

    /// Select and evict the next candidate key based on 2Q semantics
    pub async fn evict_next(&self) -> Result<KvBlockKey, EvictionError> {
        // First try LRU queue
        let mut lru = self.lru_queue.lock();
        if let Some(key) = lru.pop_front() {
            return Ok(key);
        }
        drop(lru);

        // Then in-queue
        let mut in_q = self.in_queue.lock();
        in_q.pop_front().ok_or(EvictionError::QueueEmpty)
    }

    /// Remove a key explicitly upon manual invalidation or block deletion
    pub async fn remove(&self, key: &KvBlockKey) -> Result<(), EvictionError> {
        // Check LRU first
        let mut lru = self.lru_queue.lock();
        if let Some(pos) = lru.iter().position(|k| k == key) {
            lru.remove(pos);
            return Ok(());
        }
        drop(lru);

        // Then in-queue
        let mut in_q = self.in_queue.lock();
        if let Some(pos) = in_q.iter().position(|k| k == key) {
            in_q.remove(pos);
            return Ok(());
        }

        Err(EvictionError::KeyNotFound)
    }
}

impl Default for TwoQEvictionPolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// The `EvictionPolicy` abstraction is implemented by `TwoQEvictionPolicy`
/// (previously the trait was never implemented by anything).
#[async_trait::async_trait]
impl EvictionPolicy for TwoQEvictionPolicy {
    async fn record_access(&self, key: &KvBlockKey) {
        self.touch(key).await;
    }

    async fn evict(&self) -> Result<KvBlockKey, EvictionError> {
        self.evict_next().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_two_q_eviction_lifecycle() {
        let policy = TwoQEvictionPolicy::new();
        let key1 = KvBlockKey::new(1, 100);
        let key2 = KvBlockKey::new(1, 101);

        policy.touch(&key1).await;
        policy.touch(&key2).await;

        let evicted = policy.evict_next().await.expect("Key should be evicted");
        assert_eq!(evicted, key1);

        let evicted_second = policy.evict_next().await.expect("Key should be evicted");
        assert_eq!(evicted_second, key2);

        assert!(policy.evict_next().await.is_err());
    }

    #[tokio::test]
    async fn test_two_q_promotes_on_second_access() {
        let policy = TwoQEvictionPolicy::new();
        let key = KvBlockKey::new(1, 100);
        let other = KvBlockKey::new(1, 200);

        // First access: in-queue only.
        policy.touch(&key).await;
        // Second access: promote in-queue -> LRU.
        policy.touch(&key).await;
        policy.touch(&other).await; // other stays in-queue (one access)

        // Eviction must prefer the LRU (frequent) queue first.
        let evicted = policy.evict_next().await.expect("key in LRU");
        assert_eq!(evicted, key, "second-access key must be promoted to the LRU queue");
        let evicted2 = policy.evict_next().await.expect("key in in-queue");
        assert_eq!(evicted2, other);
    }

    #[tokio::test]
    async fn test_eviction_policy_trait_is_implemented() {
        let policy: std::sync::Arc<dyn EvictionPolicy> = std::sync::Arc::new(TwoQEvictionPolicy::new());
        let key = KvBlockKey::new(1, 42);
        policy.record_access(&key).await;
        let evicted = policy.evict().await.expect("trait evict must work");
        assert_eq!(evicted, key);
    }

    #[tokio::test]
    async fn test_remove_key_from_both_queues() {
        let policy = TwoQEvictionPolicy::new();
        let k1 = KvBlockKey::new(1, 1);
        let k2 = KvBlockKey::new(1, 2);
        policy.touch(&k1).await;
        policy.touch(&k1).await; // promote k1 -> LRU
        policy.touch(&k2).await; // k2 stays in the in-queue

        assert!(policy.remove(&k1).await.is_ok(), "remove from LRU");
        assert!(policy.remove(&k2).await.is_ok(), "remove from in-queue");
        assert!(policy.remove(&k1).await.is_err(), "unknown key -> KeyNotFound");
        assert!(policy.evict_next().await.is_err(), "both queues empty");
    }
}
