//! The shell a command runs inside.
//!
//! Upstream these four concerns are hard-wired to Tauri: `AppHandle::emit`,
//! `rfd::MessageDialog`, a Win32 beep and `explorer.exe`. Behind this trait they
//! become properties of the host, so the command bodies port over unchanged.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

pub trait Host: Send + Sync + 'static {
    /// One-way Rust→UI event. Names are the desktop channel names verbatim, so
    /// the unmodified `app.js` recognises them: `mint-event`,
    /// `mint-first-confirm`, `mint-reauth`, `batch-event`.
    fn emit(&self, event: &str, payload: serde_json::Value);

    /// Out-of-band confirmation for an irreversible / fund-moving action.
    ///
    /// On the desktop this is `rfd::MessageDialog` and is *the* trust boundary
    /// for spending: the renderer can neither forge nor suppress the answer.
    /// A headless server has no equivalent, and by operator decision it is not
    /// replaced — reaching the socket already requires SSH access to the host
    /// holding `keys.vault`, so shell access *is* the authorization. The typed
    /// `LIVE` ceremony is gone too (see `PORTED_FROM.md`); misclick protection
    /// is `dry_run` plus the pinned buyer / flip wallet.
    fn confirm(&self, title: String, body: String) -> BoxFut<Result<(), String>>;

    /// Audible alert on the first on-chain confirm of a run.
    fn beep(&self) {}

    /// Reveal a directory to the operator. Headless hosts do nothing; the
    /// caller still returns the path string, which is what the UI toasts.
    fn open_path(&self, _p: &Path) -> Result<(), String> {
        Ok(())
    }

    /// May the UI name a filesystem path directly, instead of picking a file?
    ///
    /// Defaults to **false**: on a server the typed-path branch is a
    /// file-existence and size oracle over the whole filesystem, and uploading
    /// is both safer and better UX over a tunnel.
    fn allow_typed_paths(&self) -> bool {
        false
    }
}

/// Gate a live (non-dry-run) fund movement.
///
/// `dry_run == true` proceeds free: nothing is broadcast.
pub async fn confirm_live_spend(
    host: &dyn Host,
    dry_run: bool,
    action: &str,
    details: &[(&str, String)],
) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    // The headless host auto-approves (there is no dialog over HTTP), so this
    // line is the only trace of a live spend in the journal. Keep it: it is
    // what an incident review greps for, and it costs nothing.
    eprintln!(
        "LIVE spend confirmed: {action} {details:?} (no interactive ceremony on this host)"
    );
    let mut body =
        String::from("LIVE — this will broadcast real transactions and spend funds.\n\n");
    for (k, v) in details {
        body.push_str(&format!("{k}: {v}\n"));
    }
    body.push_str("\nProceed?");
    host.confirm(format!("Confirm {action}"), body).await
}

/// Discards events and approves every confirmation.
///
/// Test-only today. If a non-interactive entry point is ever added (a cron
/// mint, say), this is the host it wants.
#[cfg(test)]
pub struct NullHost;

#[cfg(test)]
impl Host for NullHost {
    fn emit(&self, _event: &str, _payload: serde_json::Value) {}
    fn confirm(&self, _title: String, _body: String) -> BoxFut<Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}
