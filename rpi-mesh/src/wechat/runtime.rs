//! WeChat channel runtime state: the getupdates cursor plus the set of
//! recently processed message ids, stored as one encrypted
//! `channel_state["wechat:runtime"]` blob.
//!
//! Why not the old per-lease cursor (`leases.state_json`): that column died
//! with the lease row, so every `/wechat stop`, crash or prune wiped the
//! cursor and the next owner replayed the server's update buffer. It was
//! also unreachable for remote stores. `channel_state` survives lease churn
//! and round-trips over the wire for guests, so both takeover paths start
//! exactly where the previous owner stopped.
//!
//! Why a persistent seen set at all: the cursor alone cannot fence the
//! hand-off race where the old owner's in-flight long poll lands after the
//! new owner has already read the (not yet advanced) cursor — both sides
//! would process the same batch from the same cursor. The seen set makes
//! processing idempotent: whoever gets there second skips the duplicates.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::wechat::channel::Channel;

/// `channel_state` key holding the runtime blob.
const RUNTIME_KEY: &str = "wechat:runtime";
/// Seen entries expire after this long (messages live nowhere near this
/// long in the server's update buffer; the entries only need to fence a
/// crash window and a hand-off race).
const SEEN_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Cap on stored ids: ids beyond this many are dropped oldest-first. The
/// fallback keeps the blob tiny even if `now` regressed and TTL pruning
/// could not retire anything.
const SEEN_MAX: usize = 512;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeState {
    #[serde(default)]
    pub cursor: String,
    /// message id → processed-at (ms). Loaded at bridge start; persisted
    /// after each delivered message.
    #[serde(default)]
    pub seen: HashMap<String, i64>,
}

/// Load the runtime blob. `None` (no row, unparseable row) is the clean
/// first-poll state.
pub fn load(mesh: &Channel) -> Option<RuntimeState> {
    let value = mesh.store().channel_state(RUNTIME_KEY)?;
    serde_json::from_value(value).ok()
}

/// Persist cursor and seen in one write.
pub fn save(mesh: &Channel, state: &RuntimeState) {
    let Ok(value) = serde_json::to_value(state) else {
        return;
    };
    mesh.store().set_channel_state(RUNTIME_KEY, &value);
}

/// Record one processed message id (delivery first, then this — the
/// contract is at-least-once, never silent loss).
pub fn record_seen(mesh: &Channel, state: &mut RuntimeState, message_id: &str, now: i64) {
    if message_id.is_empty() {
        return;
    }
    state.seen.insert(message_id.to_string(), now);
    save(mesh, state);
}

/// Drop expired entries, then the oldest overflow beyond [`SEEN_MAX`].
/// Returns true when anything was removed (the caller can skip the write).
pub fn prune_seen(state: &mut RuntimeState, now: i64) -> bool {
    let before = state.seen.len();
    state.seen.retain(|_, ts| now - *ts < SEEN_TTL_MS);
    if state.seen.len() > SEEN_MAX {
        let mut by_ts: Vec<(String, i64)> = state.seen.clone().into_iter().collect();
        by_ts.sort_by_key(|(_, ts)| *ts);
        let drop = by_ts.len() - SEEN_MAX;
        for (id, _) in by_ts.into_iter().take(drop) {
            state.seen.remove(&id);
        }
    }
    state.seen.len() != before
}

/// A `HashSet`-shaped gate: `insert` returns true only for ids that have
/// not been processed yet, mirroring the old in-memory dedupe behavior.
#[derive(Debug, Default)]
pub struct SeenGate {
    seen: HashMap<String, i64>,
}

impl SeenGate {
    pub fn new(state: &RuntimeState) -> Self {
        Self {
            seen: state.seen.clone(),
        }
    }

    pub fn insert(&mut self, message_id: &str, now: i64) -> bool {
        if message_id.is_empty() {
            return true;
        }
        self.seen.insert(message_id.to_string(), now).is_none()
    }

    pub fn into_state(self, cursor: &str) -> RuntimeState {
        RuntimeState {
            cursor: cursor.to_string(),
            seen: self.seen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_gate_is_insert_semantics() {
        let mut gate = SeenGate::default();
        assert!(gate.insert("m1", 100));
        assert!(!gate.insert("m1", 200));
        assert!(gate.insert("m2", 200));
        assert!(gate.insert("", 200));
    }

    #[test]
    fn prune_drops_expired_then_oldest_overflow() {
        let mut state = RuntimeState::default();
        state.cursor = "c".into();
        let now = SEEN_TTL_MS + 1_000;
        state.seen.insert("fresh".into(), now - 500);
        state.seen.insert("stale".into(), now - SEEN_TTL_MS - 100);
        assert!(prune_seen(&mut state, now));
        assert!(state.seen.contains_key("fresh"));
        assert!(!state.seen.contains_key("stale"));

        // Overflow: keep SEEN_MAX newest, drop the rest.
        let mut big = RuntimeState::default();
        for index in 0..(SEEN_MAX as i64 + 10) {
            big.seen.insert(format!("m{index}"), index);
        }
        assert!(prune_seen(&mut big, SEEN_MAX as i64 + 10));
        assert_eq!(big.seen.len(), SEEN_MAX);
        assert!(!big.seen.contains_key("m0"));
        assert!(big.seen.contains_key(&format!("m{}", SEEN_MAX as i64 + 9)));
    }

    #[test]
    fn gate_round_trips_through_the_blob() {
        let mut gate = SeenGate::default();
        gate.insert("a", 1);
        gate.insert("b", 2);
        let state = gate.into_state("cursor-7");
        let value = serde_json::to_value(&state).unwrap();
        let back: RuntimeState = serde_json::from_value(value).unwrap();
        assert_eq!(back.cursor, "cursor-7");
        assert_eq!(back.seen.get("a"), Some(&1));

        // An empty-id message must not enter the persisted set.
        let mut gate = SeenGate::new(&back);
        assert!(gate.insert("", 3));
        let state = gate.into_state("cursor-8");
        assert_eq!(state.seen.len(), 2);
        assert!(!state.seen.contains_key(""));
        assert_eq!(state.cursor, "cursor-8");
    }
}
