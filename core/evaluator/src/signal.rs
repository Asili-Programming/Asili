//! Signal state for mfumo: pending signal flag and handler registry.
//! OS handler only sets an atomic; eval loop dispatches to registered kazi by name.
//! Dispatch is polled at the top of every statement (see eval/stmt.rs's eval_stmt_impl and
//! eval/mod.rs's eval_block_in_env, both of which call take_pending()).

// Runtime code never panics on its own: an impossible state is an error the program sees
// (and its safe state handles), not a crash (see docs/design/safety-critical-roadmap.md §3).
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]
//
// sikiliza_ishara/rejesha_ishara are no-ops on non-unix platforms (#[cfg(not(unix))]) at this
// module's level; the mfumo builtin wrappers surface this as Tokeo(Kosa(...)) instead of
// silently succeeding — see core/evaluator/src/builtins/mfumo.rs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::Mutex;

/// Signal numbers the flags below cover (Linux realtime signals end at 64).
const SIGNAL_SLOTS: usize = 65;

/// One flag per signal number that has arrived and not been taken. Set from the OS handler, so
/// it only does atomic operations. Two signals arriving before a poll are both kept.
static PENDING: [AtomicBool; SIGNAL_SLOTS] = [const { AtomicBool::new(false) }; SIGNAL_SLOTS];
/// Whether any flag in `PENDING` may be set: the check `take_pending` makes on every call.
static ANY_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
static HANDLERS: std::sync::OnceLock<Mutex<HashMap<i32, String>>> = std::sync::OnceLock::new();

#[cfg(unix)]
static INSTALLED: std::sync::OnceLock<Mutex<HashSet<i32>>> = std::sync::OnceLock::new();

#[cfg(unix)]
fn handlers() -> &'static Mutex<HashMap<i32, String>> {
    HANDLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(unix)]
fn installed() -> &'static Mutex<HashSet<i32>> {
    INSTALLED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Set pending signal (called from OS signal handler or from builtin for testing).
#[cfg(unix)]
pub fn set_pending(sig_id: i32) {
    let Some(flag) = usize::try_from(sig_id)
        .ok()
        .and_then(|sig| PENDING.get(sig))
    else {
        return;
    };
    flag.store(true, Ordering::SeqCst);
    ANY_PENDING.store(true, Ordering::SeqCst);
}

#[cfg(not(unix))]
pub fn set_pending(_sig_id: i32) {}

/// Take one pending signal id and clear it. Returns 0 if none. Signals that are still pending
/// are returned by later calls, one per call, lowest number first.
pub fn take_pending() -> i32 {
    // Checked with a plain load first: a swap writes the cache line on every call, and this runs
    // on every host operation, almost always with nothing pending.
    if !ANY_PENDING.load(Ordering::SeqCst) {
        return 0;
    }
    if let Some(sig) = first_pending() {
        return sig;
    }
    // Nothing pending: clear the summary, then look once more, so a signal that arrived in
    // between is not left unseen with the summary off.
    ANY_PENDING.store(false, Ordering::SeqCst);
    match first_pending() {
        Some(sig) => {
            ANY_PENDING.store(true, Ordering::SeqCst);
            sig
        }
        None => 0,
    }
}

/// Clear and return the lowest pending signal number, if any (signal 0 is not a signal).
fn first_pending() -> Option<i32> {
    (1..SIGNAL_SLOTS)
        .find(|&sig| PENDING[sig].swap(false, Ordering::SeqCst))
        .and_then(|sig| i32::try_from(sig).ok())
}

/// Register handler: when signal sig_id is received, dispatch to kazi with this name.
#[cfg(unix)]
pub fn register_handler(sig_id: i32, kazi_name: String) {
    crate::sync::lock(&handlers()).insert(sig_id, kazi_name);
    let mut inst = crate::sync::lock(&installed());
    if inst.insert(sig_id) {
        let sig = sig_id;
        // # Safety:
        // We are registering a simple signal handler that sets a static atomic variable (`set_pending`).
        // This is safe because:
        // 1. `signal_hook::low_level::register` ensures that only async-signal-safe operations are
        //    performed in the handler.
        // 2. `set_pending` only performs atomic operations, which are async-signal-safe.
        let _ = unsafe { signal_hook::low_level::register(sig, move || set_pending(sig)) };
    }
}

#[cfg(not(unix))]
pub fn register_handler(_sig_id: i32, _kazi_name: String) {}

/// Get kazi name for signal, if registered.
#[cfg(unix)]
pub fn get_handler(sig_id: i32) -> Option<String> {
    crate::sync::lock(&handlers()).get(&sig_id).cloned()
}

#[cfg(not(unix))]
pub fn get_handler(_sig_id: i32) -> Option<String> {
    None
}

/// Clear handler for signal (rejesha_ishara).
#[cfg(unix)]
pub fn clear_handler(sig_id: i32) {
    crate::sync::lock(&handlers()).remove(&sig_id);
}

#[cfg(not(unix))]
pub fn clear_handler(_sig_id: i32) {}

#[cfg(test)]
mod pending_tests {
    use super::*;

    /// Two signals pending before a poll are both taken, one per poll, lowest first; a repeat of
    /// a pending signal counts once. (Numbers the other tests do not use, as the flags are global.)
    #[test]
    fn every_pending_signal_is_taken_once() {
        set_pending(41);
        set_pending(40);
        set_pending(41);
        assert_eq!(take_pending(), 40);
        assert_eq!(take_pending(), 41);
        assert_eq!(take_pending(), 0);
    }
}
