//! Hub 消费移交点判重：只抑制已接手处理过的键，不碰队列里未消费的事件副本。

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 默认容量：覆盖平台重投窗口且内存有界。
pub(crate) const DEDUP_CAPACITY: usize = 4096;

/// 一条事件的判重键与可选存活时间（`None` = 仅受容量驱逐限制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupHint {
    pub key: String,
    pub ttl: Option<Duration>,
}

struct DedupInner {
    entries: HashMap<String, (u64, Option<Instant>)>,
    order: VecDeque<(String, u64)>,
    next_seq: u64,
}

/// 有界判重表：单次 `Mutex` 内完成查重与标记，锁内不跨 `.await`。
/// `order` 按插入先后存 `(key, seq)`，驱逐时核对 `seq` 跳过已被覆盖的旧序号。
pub(crate) struct EventDedup {
    capacity: usize,
    inner: Mutex<DedupInner>,
}

impl EventDedup {
    pub(crate) fn new() -> Self {
        Self::with_capacity(DEDUP_CAPACITY)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "dedup capacity must be positive");
        Self {
            capacity,
            inner: Mutex::new(DedupInner {
                entries: HashMap::with_capacity(capacity),
                order: VecDeque::with_capacity(capacity),
                next_seq: 0,
            }),
        }
    }

    /// 已存在未过期键返回 `false`（重复，应跳过）；否则插入并返回 `true`（放行）。
    pub(crate) fn check_and_insert(&self, key: String, ttl: Option<Duration>) -> bool {
        self.check_and_insert_at(key, ttl, Instant::now())
    }

    fn check_and_insert_at(&self, key: String, ttl: Option<Duration>, now: Instant) -> bool {
        let expires_at = ttl.map(|d| now + d);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let DedupInner {
            entries,
            order,
            next_seq,
        } = &mut *guard;
        if let Some((_, existing_exp)) = entries.get(&key).copied() {
            if existing_exp.is_none_or(|exp| exp > now) {
                return false;
            }
        }
        let seq = *next_seq;
        *next_seq += 1;
        entries.insert(key.clone(), (seq, expires_at));
        order.push_back((key, seq));
        while order.len() > self.capacity {
            if let Some((old_key, old_seq)) = order.pop_front() {
                if entries.get(&old_key).is_some_and(|(s, _)| *s == old_seq) {
                    entries.remove(&old_key);
                }
            }
        }
        true
    }
}

/// `hint` 为 `None`（该事件不去重）或未见过时返回 `false` 放行；重复键返回 `true` 应跳过。
pub(crate) fn should_skip_duplicate(dedup: &EventDedup, hint: Option<DedupHint>) -> bool {
    hint.is_some_and(|h| !dedup.check_and_insert(h.key, h.ttl))
}

#[cfg(test)]
#[path = "dedup_test.rs"]
mod tests;
