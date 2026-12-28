//! Server-side enforcement of `idle_lock_minutes`.
//!
//! Ported from `lib.rs:2289-2335`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::state::{now_unix, AppState};

/// Enforce `idle_lock_minutes` in Rust.
///
/// The auto-lock used to be a `setTimeout` in the webview, i.e. a security
/// control on the untrusted side of the boundary: a compromised or wedged
/// renderer simply never locked, and the vault password plus every decrypted
/// signer stayed resident in RAM across screen-lock, sleep and hibernation.
/// The UI now only reports activity (`note_activity`); the timer lives here.
///
/// This matters more over HTTP than on the desktop: closing the browser tab
/// stops the heartbeat, so an abandoned session drops the keys on its own.
pub fn spawn_idle_lock_watchdog(state: Arc<AppState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(15));

            let minutes = {
                let s = state.session.lock();
                if !s.is_unlocked() {
                    continue;
                }
                s.settings.idle_lock_minutes
            };
            // 0 disables auto-lock (explicit operator choice).
            if minutes == 0 {
                continue;
            }
            let idle = now_unix().saturating_sub(state.last_activity.load(Ordering::SeqCst));
            if idle >= (minutes as u64).saturating_mul(60) {
                // Take the session lock BEFORE re-checking the run state, and
                // hold it across the clear. Money paths clone the session under
                // this same mutex, so a run cannot slip in between the check and
                // the lock and end up holding keys the UI reports as locked.
                let mut s = state.session.lock();
                if state.mint_running() || state.calendar_scan_running() {
                    // Never yank keys out from under an in-flight money path
                    // (the calendar scan holds a Session clone too).
                    drop(s);
                    state.touch_activity();
                    continue;
                }
                if !s.is_unlocked() {
                    continue;
                }
                s.lock();
                crate::copy_mint::on_vault_lock(&state);
                drop(s);
                state.touch_activity();
                eprintln!("vault auto-locked after {minutes} min idle");
            }
        }
    });
}
