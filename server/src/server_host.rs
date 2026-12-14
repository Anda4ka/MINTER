//! The headless [`Host`] implementation.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::host::{BoxFut, Host};
use crate::http::events::Bus;

pub struct ServerHost {
    pub bus: Arc<Bus>,
}

impl Host for ServerHost {
    fn emit(&self, event: &str, payload: Value) {
        self.bus.publish(event, payload);
    }

    /// Approves everything.
    ///
    /// On the desktop this is an OS dialog and is the trust boundary for
    /// spending. Headless there is no equivalent, and by operator decision it
    /// is not replaced: reaching this socket already requires SSH access to the
    /// host that holds `keys.vault`, so shell access *is* the authorization.
    ///
    /// The typed-`LIVE` ceremony is **not** a second line of defence here: by
    /// the same operator decision it is gone (`live_confirm_required` returns
    /// `false`, `require_live_confirm` defaults off). Misclick protection is
    /// `dry_run` — on by default for every fund-moving command — plus the
    /// pinned buyer / flip wallet.
    fn confirm(&self, _title: String, _body: String) -> BoxFut<Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// No-op. The desktop plays a Win32 sound because the WebView2 audio
    /// context is unreliable; a real browser does it itself, so the shim
    /// handles this client-side. Notably this does *not* fall back to writing
    /// `\x07` to stdout the way the desktop's non-Windows branch does — under
    /// systemd that puts a control byte in the journal.
    fn beep(&self) {}

    /// No-op: there is no file manager, and `xdg-open` on a headless box would
    /// block or fail. Callers still return the path string, which is what the
    /// operator actually needs (it is the `scp` target).
    fn open_path(&self, _p: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Uploading is the only way in. Allowing a typed path would hand the
    /// frontend an existence/size oracle over every file the service user can
    /// read, for no gain over a tunnel.
    fn allow_typed_paths(&self) -> bool {
        false
    }
}
