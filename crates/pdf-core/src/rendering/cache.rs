use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

pub struct MemoryBudgetCache<K, V> {
    max_bytes: usize,
    current_bytes: usize,
    entries: HashMap<K, (V, usize)>,
    lru_order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V> MemoryBudgetCache<K, V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert(&mut self, key: K, val: V, byte_cost: usize) {
        if let Some((_, old_cost)) = self.entries.remove(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(old_cost);
            self.lru_order.retain(|k| k != &key);
        }

        if byte_cost > self.max_bytes {
            return;
        }

        while self.current_bytes + byte_cost > self.max_bytes {
            if let Some(evicted_key) = self.lru_order.pop_front() {
                if let Some((_, cost)) = self.entries.remove(&evicted_key) {
                    self.current_bytes = self.current_bytes.saturating_sub(cost);
                }
            } else {
                break;
            }
        }

        self.current_bytes += byte_cost;
        self.lru_order.push_back(key.clone());
        self.entries.insert(key, (val, byte_cost));
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.entries.contains_key(key) {
            self.lru_order.retain(|k| k != key);
            self.lru_order.push_back(key.clone());
            self.entries.get(key).map(|(v, _)| v)
        } else {
            None
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
        self.current_bytes = 0;
    }
}
