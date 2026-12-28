//! Per-group priority queue for requests waiting on capacity. Only the head of a group's queue
//! (lowest priority value, then earliest arrival) may try to claim a deployment, so urgent
//! requests are served first when capacity frees up.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) type Ticket = (i32, u64);

#[derive(Default)]
pub(crate) struct PriorityQueue {
    waiting: Mutex<HashMap<String, BTreeSet<Ticket>>>,
    seq: AtomicU64,
}

impl PriorityQueue {
    pub fn join(&self, group: &str, priority: i32) -> Ticket {
        let t = (priority, self.seq.fetch_add(1, Ordering::Relaxed));
        self.waiting.lock().unwrap().entry(group.to_string()).or_default().insert(t);
        t
    }

    pub fn is_first(&self, group: &str, t: &Ticket) -> bool {
        self.waiting.lock().unwrap().get(group).and_then(|s| s.first()) == Some(t)
    }

    pub fn leave(&self, group: &str, t: &Ticket) {
        if let Some(s) = self.waiting.lock().unwrap().get_mut(group) {
            s.remove(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_by_priority_then_arrival() {
        let q = PriorityQueue::default();
        let low = q.join("g", 10);
        let high = q.join("g", 1);
        let high2 = q.join("g", 1);
        assert!(q.is_first("g", &high));
        q.leave("g", &high);
        assert!(q.is_first("g", &high2));
        q.leave("g", &high2);
        assert!(q.is_first("g", &low));
        assert!(!q.is_first("other", &low));
    }
}
