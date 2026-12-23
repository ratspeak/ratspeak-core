//! Bounded event replay for clients that reconnect. Secrets and one-shot
//! replies are never pushed here; they go only to the connection that asked.

use std::collections::VecDeque;

use serde_json::Value;

use crate::{Cursor, EventEnvelope, ResyncReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventClass {
    /// Every occurrence matters and is replayed in order.
    Change,
    /// Only the latest of this name matters; older ones are dropped.
    Snapshot,
}

pub struct ReplayRing {
    epoch: String,
    igen: u64,
    rgen: u64,
    capacity: usize,
    /// Approximate heap the held payloads may take; a count alone does not
    /// bound memory when one event carries thousands of rows.
    max_bytes: usize,
    bytes: usize,
    last_seq: u64,
    /// Highest sequence number dropped for capacity; older cursors must resync.
    evicted_through: u64,
    entries: VecDeque<(EventClass, EventEnvelope, usize)>,
}

impl ReplayRing {
    pub fn new(epoch: impl Into<String>, igen: u64, rgen: u64, capacity: usize) -> Self {
        Self {
            epoch: epoch.into(),
            igen,
            rgen,
            capacity: capacity.max(1),
            max_bytes: usize::MAX,
            bytes: 0,
            last_seq: 0,
            evicted_through: 0,
            entries: VecDeque::new(),
        }
    }

    /// Also evict the oldest events while the held payloads exceed `max_bytes`.
    pub fn with_byte_budget(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes.max(1);
        self
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn igen(&self) -> u64 {
        self.igen
    }

    pub fn rgen(&self) -> u64 {
        self.rgen
    }

    pub fn cursor(&self) -> Cursor {
        Cursor {
            epoch: self.epoch.clone(),
            igen: self.igen,
            seq: self.last_seq,
        }
    }

    /// Record an event produced under identity session `igen`. Events from any
    /// other session are refused, so nothing from an old identity is ringed.
    pub fn push(
        &mut self,
        class: EventClass,
        igen: u64,
        name: impl Into<String>,
        payload: Value,
    ) -> Option<EventEnvelope> {
        if igen != self.igen {
            return None;
        }
        self.last_seq += 1;
        let event = EventEnvelope {
            epoch: self.epoch.clone(),
            seq: self.last_seq,
            igen,
            rgen: self.rgen,
            name: name.into(),
            payload,
        };
        if class == EventClass::Snapshot {
            let bytes = &mut self.bytes;
            self.entries.retain(|(kind, old, size)| {
                let superseded = *kind == EventClass::Snapshot && old.name == event.name;
                if superseded {
                    *bytes -= size;
                }
                !superseded
            });
        }
        let size = payload_size(&event.payload);
        self.bytes += size;
        self.entries.push_back((class, event.clone(), size));
        self.evict();
        Some(event)
    }

    /// Hold at most `capacity` events and `max_bytes` of payload from now on,
    /// dropping the oldest at once and the slots a smaller ring no longer
    /// needs; cursors older than what is left resync.
    pub fn set_limits(&mut self, capacity: usize, max_bytes: usize) {
        self.capacity = capacity.max(1);
        self.max_bytes = max_bytes.max(1);
        self.evict();
        self.entries.shrink_to(self.capacity);
    }

    fn evict(&mut self) {
        while self.entries.len() > self.capacity
            || (self.bytes > self.max_bytes && self.entries.len() > 1)
        {
            if let Some((_, old, size)) = self.entries.pop_front() {
                self.bytes -= size;
                self.evicted_through = old.seq;
            }
        }
    }

    /// A new identity session: everything from the previous one is dropped.
    pub fn switch_identity(&mut self, igen: u64, rgen: u64) {
        // What the ended session's events said does not linger in memory.
        for (_, mut event, _) in self.entries.drain(..) {
            crate::scrub(&mut event.payload);
        }
        self.bytes = 0;
        self.igen = igen;
        self.rgen = rgen;
        self.evicted_through = self.last_seq;
    }

    pub fn set_rgen(&mut self, rgen: u64) {
        self.rgen = rgen;
    }

    pub fn since(&self, cursor: &Cursor) -> Result<Vec<EventEnvelope>, ResyncReason> {
        if cursor.epoch != self.epoch {
            return Err(ResyncReason::EpochChanged);
        }
        if cursor.igen != self.igen {
            return Err(ResyncReason::IdentityChanged);
        }
        if cursor.seq < self.evicted_through || cursor.seq > self.last_seq {
            return Err(ResyncReason::Gap);
        }
        Ok(self
            .entries
            .iter()
            .filter(|(_, event, _)| event.seq > cursor.seq)
            .map(|(_, event, _)| event.clone())
            .collect())
    }
}

/// Roughly what a JSON payload holds on the heap, beside the value itself.
fn payload_size(value: &Value) -> usize {
    const VALUE: usize = std::mem::size_of::<Value>();
    // A `BTreeMap` leaf has room for eleven entries however few it holds;
    // about eight fill it.
    const LEAF: usize = 11 * (std::mem::size_of::<String>() + VALUE) + 16;
    let text = |length: usize| length.next_multiple_of(16);
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(value) => text(value.len()),
        Value::Array(items) => items.len() * VALUE + items.iter().map(payload_size).sum::<usize>(),
        Value::Object(map) => {
            map.len().div_ceil(8) * LEAF
                + map
                    .iter()
                    .map(|(key, item)| text(key.len()) + payload_size(item))
                    .sum::<usize>()
        }
    }
}

/// Overwrites every string a payload carries before it is freed.
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn names(events: &[EventEnvelope]) -> Vec<&str> {
        events.iter().map(|event| event.name.as_str()).collect()
    }

    #[test]
    fn replays_what_a_client_missed_and_keeps_only_the_latest_snapshot() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 16);
        let start = ring.cursor();
        ring.push(EventClass::Snapshot, 1, "stats_update", json!({"n": 1}));
        ring.push(EventClass::Change, 1, "lxmf_message", json!({"id": "a"}));
        ring.push(EventClass::Snapshot, 1, "stats_update", json!({"n": 2}));
        ring.push(EventClass::Change, 1, "lxmf_message", json!({"id": "b"}));

        let missed = ring.since(&start).unwrap();
        assert_eq!(
            names(&missed),
            ["lxmf_message", "stats_update", "lxmf_message"]
        );
        assert_eq!(missed[1].payload, json!({"n": 2}));
        assert!(ring.since(&ring.cursor()).unwrap().is_empty());
    }

    #[test]
    fn large_payloads_are_evicted_by_bytes_before_the_count_is_reached() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 4096).with_byte_budget(512 * 1024);
        let start = ring.cursor();
        let rows: Vec<_> = (0..200)
            .map(|n| json!({"hash": format!("{n:032x}")}))
            .collect();
        for _ in 0..100 {
            ring.push(
                EventClass::Change,
                1,
                "peers_updated",
                json!({ "peers": rows }),
            );
        }
        assert!(ring.bytes <= 512 * 1024, "{} bytes held", ring.bytes);
        assert!(ring.entries.len() < 100);
        assert_eq!(ring.since(&start), Err(ResyncReason::Gap));
        let newest = ring.since(&Cursor {
            seq: ring.evicted_through,
            ..ring.cursor()
        });
        assert_eq!(newest.unwrap().len(), ring.entries.len());
    }

    #[test]
    fn superseded_snapshots_and_switches_release_their_bytes() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 16).with_byte_budget(1 << 20);
        ring.push(
            EventClass::Snapshot,
            1,
            "stats_update",
            json!({"text": "x".repeat(1000)}),
        );
        let one = ring.bytes;
        ring.push(
            EventClass::Snapshot,
            1,
            "stats_update",
            json!({"text": "x".repeat(1000)}),
        );
        assert_eq!(ring.bytes, one);
        ring.switch_identity(2, 2);
        assert_eq!(ring.bytes, 0);
    }

    #[test]
    fn smaller_limits_evict_at_once_and_old_cursors_resync() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 64).with_byte_budget(1 << 20);
        let start = ring.cursor();
        for n in 0..8 {
            ring.push(EventClass::Change, 1, "lxmf_message", json!({"n": n}));
        }
        let middle = ring.since(&start).unwrap()[5].seq;
        ring.set_limits(2, 1 << 20);
        assert_eq!(ring.entries.len(), 2);
        assert!(ring.since(&start).is_err());
        let cursor = Cursor {
            seq: middle,
            ..ring.cursor()
        };
        assert_eq!(ring.since(&cursor).unwrap().len(), 2);
        ring.set_limits(64, 1);
        assert_eq!(ring.entries.len(), 1, "one event always stays");
    }

    #[test]
    fn eviction_forces_a_resync_for_old_cursors() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 2);
        let start = ring.cursor();
        for id in 0..3 {
            ring.push(EventClass::Change, 1, "lxmf_message", json!({ "id": id }));
        }
        assert_eq!(ring.since(&start), Err(ResyncReason::Gap));
    }

    #[test]
    fn identity_switch_purges_and_rejects_old_sessions() {
        let mut ring = ReplayRing::new("boot-1", 1, 1, 16);
        ring.push(EventClass::Change, 1, "lxmf_message", json!({"id": "a"}));
        let old = ring.cursor();

        ring.switch_identity(2, 2);
        assert!(
            ring.push(EventClass::Change, 1, "lxmf_message", json!({"id": "late"}))
                .is_none()
        );
        assert_eq!(ring.since(&old), Err(ResyncReason::IdentityChanged));

        let fresh = ring.cursor();
        ring.push(EventClass::Change, 2, "lxmf_message", json!({"id": "b"}));
        let replay = ring.since(&fresh).unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].igen, 2);
    }

    #[test]
    fn a_purged_payload_is_overwritten() {
        let mut payload = json!({"body": "secret", "parts": ["a", {"key": "b"}], "n": 1});
        crate::scrub(&mut payload);
        assert_eq!(
            payload,
            json!({"body": "", "parts": ["", {"key": ""}], "n": 1})
        );
    }

    #[test]
    fn foreign_epochs_and_future_cursors_resync() {
        let ring = ReplayRing::new("boot-2", 1, 1, 4);
        let stale = Cursor {
            epoch: "boot-1".into(),
            igen: 1,
            seq: 0,
        };
        assert_eq!(ring.since(&stale), Err(ResyncReason::EpochChanged));
        let future = Cursor {
            epoch: "boot-2".into(),
            igen: 1,
            seq: 9,
        };
        assert_eq!(ring.since(&future), Err(ResyncReason::Gap));
    }
}
