//! MINTER headless server.
//!
//! Serves the desktop UI over HTTP so it can be driven from a browser through
//! an SSH tunnel. All business logic lives in `minter-core` (a path dependency
//! on the MINTER checkout, never a copy); the command layer here is ported from
//! the Tauri shell — see PORTED_FROM.md.

mod calendar_daemon;
mod commands;
mod copy_mint;
mod dto;
mod files;
mod host;
mod http;
mod idle;
mod market_agg;
mod market_db;
mod market_sync;
mod reporters;
mod server_host;
mod state;
mod statefiles;

#[cfg(windows)]
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use http::assets::Assets;
use http::events::Bus;
use http::{Config, Ctx};
use server_host::ServerHost;
use state::AppState;

/// The desktop UI, embedded at compile time.
///
/// A copy of MINTER's `crates/minter-desktop/ui`, vendored so this tree builds
/// standalone — see PORTED_FROM.md. It is served **unmodified**: the shim
/// `<script>` tag is spliced into the served copy of `index.html` at startup,
/// never written to disk, so re-syncing is a plain file copy.
static UI: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/ui");

const DEFAULT_BIND: &str = "127.0.0.1:7777";

/// Where uploaded key lists land.
///
/// Should be tmpfs: unlike the desktop, which reads the operator's own file in
/// place, an upload puts cleartext private keys on the server's disk until the
/// vault is locked. systemd's `RuntimeDirectory=minter` gives us `/run/minter`,
/// which is tmpfs, 0700, and removed when the service stops.
fn upload_dir() -> PathBuf {
    std::env::var_os("MINTER_UPLOAD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("uploads"))
}

/// The filesystem type `path` lives on, per `/proc/mounts`.
///
/// Longest mount point wins: `/run/user/1000` is its own tmpfs sitting under
/// `/`, and only the longest prefix names the filesystem the file is actually
/// on. Split out from the I/O so the matching can be tested.
fn fs_type_for(mounts: &str, path: &std::path::Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in mounts.lines() {
        let mut f = line.split_whitespace();
        let (Some(_dev), Some(point), Some(kind)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        // /proc/mounts octal-escapes the few characters that would break the
        // field split; a space in a mount point is the one we might really meet.
        let point = point.replace("\\040", " ");
        if path.starts_with(&point) && best.as_ref().is_none_or(|(len, _)| point.len() > *len) {
            best = Some((point.len(), kind.to_string()));
        }
    }
    best.map(|(_, kind)| kind)
}

/// Warn when uploaded key files would land on a disk that survives a reboot.
///
/// An upload writes cleartext private keys; on tmpfs they die with the machine,
/// on ext4 they are recoverable from the block device long after the file is
/// unlinked. This is a warning and not a refusal on purpose — the operator may
/// have a good reason, and refusing to start would be worse than saying so.
fn warn_if_uploads_persist(dir: &std::path::Path) {
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    match fs_type_for(&mounts, &canonical).as_deref() {
        Some("tmpfs") | Some("ramfs") => {}
        other => {
            let what = other.unwrap_or("unknown filesystem");
            let advice = if cfg!(windows) {
                "периодически удаляй содержимое uploads и залочивай vault, \
                 когда он не нужен (lock стирает uploads)."
            } else {
                "Set MINTER_UPLOAD_DIR to a tmpfs path (systemd: RuntimeDirectory=minter \
                 gives /run/minter)."
            };
            eprintln!(
                "WARNING: uploads go to {} ({what}), which survives a reboot. \
                 An uploaded key list is cleartext private keys on that disk. {advice}",
                canonical.display()
            );
        }
    }
}

/// Remove anything left over from a previous run before accepting new uploads.
///
/// Directories are removed too: only files are ever written here today, but a
/// stale subdirectory (an operator's manual copy, a future feature) would
/// otherwise survive every restart with cleartext keys inside it.
fn wipe_upload_dir(dir: &std::path::Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let path = e.path();
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

fn random_session_id() -> anyhow::Result<String> {
    let mut buf = [0u8; 24];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Host header values we accept, derived from the bind address.
///
/// `Host` is the one check that stops DNS rebinding: an attacker controls the
/// name a victim's browser resolves, but not the literal string the browser
/// then sends here.
///
/// `MINTER_ALLOWED_HOSTS` entries must be `host:port` — the header carries the
/// port, so a bare name never matches and the operator would see an
/// unexplained 421. Such entries are dropped with a warning instead of being
/// silently accepted into a list they can never satisfy.
fn allowed_hosts(bind: &SocketAddr, extra: Option<String>) -> Vec<String> {
    let port = bind.port();
    let mut v = vec![
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        bind.to_string(),
    ];
    if let Some(e) = extra {
        for raw in e.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let entry = raw.to_ascii_lowercase();
            if host_entry_is_usable(&entry) {
                v.push(entry);
            } else {
                eprintln!(
                    "WARNING: MINTER_ALLOWED_HOSTS entry {raw:?} is not host:port — ignored \
                     (the Host header always carries the port)"
                );
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

/// `host:port`, with an IPv6 literal in brackets. Deliberately strict: this
/// list is the rebinding defence, so a typo must be loud, not permissive.
fn host_entry_is_usable(entry: &str) -> bool {
    let (host, port) = if let Some(rest) = entry.strip_prefix('[') {
        // `[::1]:7777`
        match rest.split_once(']') {
            Some((h, tail)) => match tail.strip_prefix(':') {
                Some(p) => (h, p),
                None => return false,
            },
            None => return false,
        }
    } else {
        // Exactly one colon: more than one is an unbracketed IPv6 literal,
        // which the browser would have sent bracketed.
        match entry.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, p),
            _ => return false,
        }
    };
    !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p != 0)
}

fn build_config() -> anyhow::Result<Config> {
    let bind: SocketAddr = std::env::var("MINTER_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_string())
        .parse()
        .map_err(|e| anyhow::anyhow!("MINTER_BIND is not a valid address: {e}"))?;

    let token = std::env::var("MINTER_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());

    // Refuse to serve the vault to the network by accident. A mistyped
    // `0.0.0.0` is the realistic catastrophic misconfiguration here, and it
    // must not be something the binary quietly accepts.
    if !bind.ip().is_loopback() && token.is_none() {
        anyhow::bail!(
            "refusing to bind {bind}: a non-loopback address exposes an unlocked vault to \
             the network. Set MINTER_TOKEN to override, or keep the default {DEFAULT_BIND} \
             and reach it over an SSH tunnel."
        );
    }

    let session_id = match token {
        Some(_) => Some(random_session_id()?),
        None => None,
    };

    Ok(Config {
        allowed_hosts: allowed_hosts(&bind, std::env::var("MINTER_ALLOWED_HOSTS").ok()),
        bind,
        token,
        session_id,
    })
}

#[tokio::main]
async fn main() {
    // A double-clicked Windows console closes with the process, eating the
    // error text — the operator sees a flash and nothing else. Pause before
    // exit there (and mirror the error into a log file), keep Unix behavior
    // unchanged: there stderr goes to a journal/systemd and is preserved.
    if let Err(e) = run().await {
        eprintln!("Error: {e:#}");
        #[cfg(windows)]
        {
            let _ = std::fs::write(
                "minter-server-error.log",
                format!("minter-server stopped\n\nError: {e:#}\n"),
            );
            if std::io::stdin().is_terminal() {
                eprintln!("\nНажми Enter, чтобы закрыть…");
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            }
        }
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    // Panics bypass main's error handling; on Windows the console would
    // flash-close the same way.
    #[cfg(windows)]
    {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default_hook(info);
            eprintln!("\nНажми Enter, чтобы закрыть…");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }));
    }

    // Unlike the desktop, do NOT force QUIET=1: core logs belong in the
    // journal. `QUIET` / `DEBUG` are honoured from the environment as
    // minter-core reads them.

    let cfg = build_config()?;

    let uploads = upload_dir();
    std::fs::create_dir_all(&uploads)
        .map_err(|e| anyhow::anyhow!("cannot create upload dir {}: {e}", uploads.display()))?;
    wipe_upload_dir(&uploads);

    let assets = Assets::load(&UI, http::assets::ui_dir_override().as_deref())?;
    let bus = Arc::new(Bus::new());
    let state = Arc::new(AppState::new(
        Arc::new(ServerHost { bus: bus.clone() }),
        uploads.clone(),
    ));
    idle::spawn_idle_lock_watchdog(state.clone());
    calendar_daemon::spawn(state.clone());
    copy_mint::spawn(state.clone());
    // MARKET: local SQLite history next to the binary + background sync.
    state.market.attach_db(&market_db::db_default_path());
    market_sync::spawn(state.clone());

    let bind = cfg.bind;
    let authed = cfg.token.is_some();
    let ctx = Arc::new(Ctx {
        state,
        bus,
        assets,
        cfg,
    });

    let listener = bind_with_retry(bind)
        .await
        .map_err(|e| {
            let hint = if cfg!(windows) {
                "\nПохоже, уже запущена другая копия minter-server (проверь: tasklist | findstr minter) \
                 — закрой её (taskkill /IM minter-server.exe /F) или перезагрузи ПК.\n\
                 Если копии нет — Windows зарезервировала диапазон портов \
                 (netsh interface ipv4 show excludedportrange protocol=tcp): \
                 запусти на другом порту, создав рядом файл minter.env строкой \
                 MINTER_BIND=127.0.0.1:7788, и открывай http://127.0.0.1:7788"
            } else {
                "\nКто-то уже слушает этот порт (ss -ltnp | grep 7777) — стопни \
                 старую копию или задай MINTER_BIND"
            };
            anyhow::anyhow!("cannot bind {bind}: {e}{hint}")
        })?;

    eprintln!("minter-server {}", commands::misc::app_version());
    // The vault is PBKDF2-HMAC-SHA256 at 600k iterations. Unoptimized that is
    // ~20 s per unlock or key import, which reads as a hang rather than as a
    // build flag — so say it out loud.
    #[cfg(debug_assertions)]
    eprintln!(
        "WARNING: debug build — vault unlock and key import take ~20s each. \
         Use `cargo run --release` for real use."
    );
    eprintln!("listening on http://{bind}");
    eprintln!("ui: {} assets (shim injected)", ctx.assets.len());
    eprintln!("working directory: {}", std::env::current_dir()?.display());
    eprintln!("uploads: {}", uploads.display());
    warn_if_uploads_persist(&uploads);
    eprintln!(
        "auth: {}",
        if authed {
            "shared token (open /?t=<MINTER_TOKEN> once)"
        } else {
            "none — loopback + Host check only"
        }
    );
    eprintln!("the vault is locked; unlock it in the browser");

    axum::serve(listener, http::router(ctx)).await?;
    Ok(())
}

/// Bind with a retry window for `AddrInUse` only: after a self-update on
/// Windows the new process is spawned before the old one exits, so the port
/// is busy for a moment. Anything else (permission, bad address) fails fast.
async fn bind_with_retry(bind: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    const ATTEMPTS: u32 = 20;
    const DELAY_MS: u64 = 500;
    for attempt in 0..ATTEMPTS {
        match tokio::net::TcpListener::bind(bind).await {
            Ok(l) => {
                if attempt > 0 {
                    eprintln!("port {bind} освободился (попытка {})", attempt + 1);
                }
                return Ok(l);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt + 1 < ATTEMPTS => {
                eprintln!("port {bind} ещё занят (старый процесс умирает) — ждём…");
                tokio::time::sleep(std::time::Duration::from_millis(DELAY_MS)).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("loop returns or errors before exhausting attempts")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowed_hosts_cover_the_ways_a_browser_names_loopback() {
        let bind: SocketAddr = "127.0.0.1:7777".parse().unwrap();
        let hosts = allowed_hosts(&bind, None);
        assert!(hosts.contains(&"127.0.0.1:7777".to_string()));
        assert!(hosts.contains(&"localhost:7777".to_string()));
        // A rebinding attacker's own name must not be in there.
        assert!(!hosts.iter().any(|h| h.contains("evil")));
    }

    #[test]
    fn upload_dir_filesystem_is_the_longest_matching_mount() {
        let mounts = "\
/dev/sda1 / ext4 rw,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev 0 0
tmpfs /run/user/1000 tmpfs rw,nosuid,nodev,relatime 0 0
/dev/sdb1 /mnt/my\\040disk ext4 rw 0 0";

        // `/` also matches, so a shortest-prefix match would call this ext4 and
        // stay quiet about keys landing on a real disk.
        assert_eq!(
            fs_type_for(
                mounts,
                std::path::Path::new("/run/user/1000/minter-uploads")
            )
            .as_deref(),
            Some("tmpfs")
        );
        assert_eq!(
            fs_type_for(mounts, std::path::Path::new("/home/ubuntu/uploads")).as_deref(),
            Some("ext4")
        );
        // Escaped space in the mount point still matches.
        assert_eq!(
            fs_type_for(mounts, std::path::Path::new("/mnt/my disk/uploads")).as_deref(),
            Some("ext4")
        );
        assert_eq!(fs_type_for("", std::path::Path::new("/anything")), None);
    }

    #[test]
    fn allowed_hosts_accepts_an_operator_supplied_extra() {
        let bind: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let hosts = allowed_hosts(&bind, Some("minter.internal:9000, Other:9000".into()));
        assert!(hosts.contains(&"minter.internal:9000".to_string()));
        // Lowercased, because the Host header is compared case-insensitively.
        assert!(hosts.contains(&"other:9000".to_string()));
    }

    /// An entry without a port can never match: the browser always sends
    /// `Host: name:port`. Accepting it silently produced a 421 the operator
    /// could not explain, so it is dropped (with a warning on stderr).
    #[test]
    fn allowed_hosts_drops_entries_the_host_header_can_never_equal() {
        let bind: SocketAddr = "127.0.0.1:7777".parse().unwrap();
        let hosts = allowed_hosts(
            &bind,
            Some("no-port, minter.ts.net:7777, [fd7a::1]:7777, bad:port, :7777, [::1]".into()),
        );
        assert!(hosts.contains(&"minter.ts.net:7777".to_string()));
        assert!(hosts.contains(&"[fd7a::1]:7777".to_string()));
        assert!(!hosts.contains(&"no-port".to_string()));
        assert!(!hosts.contains(&"bad:port".to_string()));
        assert!(!hosts.contains(&":7777".to_string()));
        assert!(!hosts.contains(&"[::1]".to_string()));
        // Unbracketed IPv6 is not what a browser sends.
        assert!(!hosts.contains(&"fd7a::1:7777".to_string()));
    }

    #[test]
    fn session_ids_are_random_and_hex() {
        let a = random_session_id().unwrap();
        let b = random_session_id().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 48);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
