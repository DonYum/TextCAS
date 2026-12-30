//! Non-blocking write-ahead chunk pin coordination between concurrent writers (`save_version`,
//! `restore`, `import_ndjson`) and Mark-and-Sweep GC.
//!
//! Writers hold a [`WritePinGuard`] from before writing chunks until after publishing their
//! manifest(s), while split-backend GC holds a [`GcGuard`] across chunk snapshot, mark, and sweep.
//! Neither guard holds any lock across I/O or `.await`, preventing deadlocks even under re-entrant
//! hooks while guaranteeing that in-flight and concurrently reused chunks are never reclaimed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use textcas_core::ChunkHash;

use crate::time::utc_now_unix_nanos;

type UnixNanos = (i64, u32);

#[derive(Default)]
struct PinState {
    next_gc_id: u64,
    last_ts: UnixNanos,
    /// Currently active in-flight writes: `scope_id -> { chunk_hash -> refcount }`.
    active_pins: HashMap<String, HashMap<ChunkHash, usize>>,
    /// Currently active GC runs: `gc_id -> (scope_id, sweep_cutoff)`.
    active_gcs: BTreeMap<u64, (String, UnixNanos)>,
    /// Hashes pinned or released while at least one GC was active in `scope_id`, mapped to a
    /// strictly monotonic timestamp greater than any previously registered GC cutoff.
    recent_writes: HashMap<String, HashMap<ChunkHash, UnixNanos>>,
}

impl PinState {
    fn next_monotonic_ts(&mut self) -> UnixNanos {
        let now = utc_now_unix_nanos();
        let next = if now > self.last_ts {
            now
        } else {
            increment_unix_nanos(self.last_ts)
        };
        self.last_ts = next;
        next
    }

    fn advance_floor(&mut self, floor: UnixNanos) {
        if floor > self.last_ts {
            self.last_ts = floor;
        }
    }

    fn has_active_gc(&self, scope_id: &str) -> bool {
        self.active_gcs.values().any(|(s, _)| s == scope_id)
    }

    fn prune_recent_for_scope(&mut self, scope_id: &str) {
        let min_cutoff = self
            .active_gcs
            .values()
            .filter(|(s, _)| s == scope_id)
            .map(|(_, c)| *c)
            .min();
        match min_cutoff {
            None => {
                self.recent_writes.remove(scope_id);
            }
            Some(min_c) => {
                if let Some(map) = self.recent_writes.get_mut(scope_id) {
                    map.retain(|_, ts| *ts > min_c);
                    if map.is_empty() {
                        self.recent_writes.remove(scope_id);
                    }
                }
            }
        }
    }
}

fn increment_unix_nanos((secs, nanos): UnixNanos) -> UnixNanos {
    if nanos < 999_999_999 {
        (secs, nanos + 1)
    } else {
        (secs.saturating_add(1), 0)
    }
}

fn state() -> &'static Mutex<PinState> {
    static STATE: OnceLock<Mutex<PinState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PinState::default()))
}

/// RAII guard pinning a writer's chunk hashes in `scope_id` from before `put_chunks` until after
/// the referencing manifest(s) commit.
pub(crate) struct WritePinGuard {
    scope_id: String,
    hashes: Vec<ChunkHash>,
}

impl WritePinGuard {
    pub(crate) fn acquire(scope_id: &str, hashes: impl IntoIterator<Item = ChunkHash>) -> Self {
        let mut unique: Vec<ChunkHash> = hashes.into_iter().collect();
        unique.sort();
        unique.dedup();
        if !unique.is_empty() {
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            let ts = guard.next_monotonic_ts();
            let track_recent = guard.has_active_gc(scope_id);
            {
                let scope_pins = guard.active_pins.entry(scope_id.to_string()).or_default();
                for h in &unique {
                    *scope_pins.entry(h.clone()).or_insert(0) += 1;
                }
            }
            if track_recent {
                let scope_recent = guard.recent_writes.entry(scope_id.to_string()).or_default();
                for h in &unique {
                    let entry = scope_recent.entry(h.clone()).or_insert(ts);
                    if ts > *entry {
                        *entry = ts;
                    }
                }
            }
        }
        Self {
            scope_id: scope_id.to_string(),
            hashes: unique,
        }
    }
}

impl Drop for WritePinGuard {
    fn drop(&mut self) {
        if self.hashes.is_empty() {
            return;
        }
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        let track_recent = guard.has_active_gc(&self.scope_id);
        let ts = if track_recent {
            Some(guard.next_monotonic_ts())
        } else {
            None
        };
        if let Some(ts) = ts {
            let scope_recent = guard
                .recent_writes
                .entry(self.scope_id.clone())
                .or_default();
            for h in &self.hashes {
                let entry = scope_recent.entry(h.clone()).or_insert(ts);
                if ts > *entry {
                    *entry = ts;
                }
            }
        }
        if let Some(scope_pins) = guard.active_pins.get_mut(&self.scope_id) {
            for h in &self.hashes {
                if let Some(cnt) = scope_pins.get_mut(h) {
                    if *cnt <= 1 {
                        scope_pins.remove(h);
                    } else {
                        *cnt -= 1;
                    }
                }
            }
            if scope_pins.is_empty() {
                guard.active_pins.remove(&self.scope_id);
            }
        }
    }
}

/// RAII guard registering an active GC sweep cutoff for `scope_id`.
pub(crate) struct GcGuard {
    id: u64,
    scope_id: String,
    cutoff: UnixNanos,
}

impl GcGuard {
    /// Register an active GC run for `scope_id` with `sweep_cutoff` and advance the monotonic
    /// clock floor to at least `sweep_cutoff` so any subsequent write pin stamp is strictly newer.
    pub(crate) fn enter(scope_id: &str, sweep_cutoff: UnixNanos) -> Self {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.advance_floor(sweep_cutoff);
        let id = guard.next_gc_id;
        guard.next_gc_id = guard.next_gc_id.wrapping_add(1);
        guard
            .active_gcs
            .insert(id, (scope_id.to_string(), sweep_cutoff));
        Self {
            id,
            scope_id: scope_id.to_string(),
            cutoff: sweep_cutoff,
        }
    }

    pub(crate) fn cutoff(&self) -> UnixNanos {
        self.cutoff
    }
}

impl Drop for GcGuard {
    fn drop(&mut self) {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.active_gcs.remove(&self.id);
        guard.prune_recent_for_scope(&self.scope_id);
    }
}

/// Collect all hashes in `scope_id` currently held by active in-flight write guards.
pub(crate) fn active_pinned_hashes(scope_id: &str) -> HashSet<ChunkHash> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .active_pins
        .get(scope_id)
        .map(|pins| pins.keys().cloned().collect())
        .unwrap_or_default()
}

/// Collect all hashes in `scope_id` that are currently pinned by in-flight writers or were
/// pinned/released after `cutoff`.
pub(crate) fn protected_hashes(scope_id: &str, cutoff: UnixNanos) -> HashSet<ChunkHash> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = HashSet::new();
    if let Some(pins) = guard.active_pins.get(scope_id) {
        out.extend(pins.keys().cloned());
    }
    if let Some(recent) = guard.recent_writes.get(scope_id) {
        for (h, ts) in recent {
            if *ts > cutoff {
                out.insert(h.clone());
            }
        }
    }
    out
}

/// Check whether `(scope_id, hash)` is currently protected by an active write pin or a write
/// recorded strictly after `cutoff` (when provided).
pub(crate) fn is_protected(scope_id: &str, hash: &ChunkHash, cutoff: Option<UnixNanos>) -> bool {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if guard
        .active_pins
        .get(scope_id)
        .is_some_and(|pins| pins.contains_key(hash))
    {
        return true;
    }
    if let Some(cut) = cutoff {
        if guard
            .recent_writes
            .get(scope_id)
            .and_then(|recent| recent.get(hash))
            .is_some_and(|ts| *ts > cut)
        {
            return true;
        }
    }
    false
}
