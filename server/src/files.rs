//! Key-file input: path validation and token resolution.
//!
//! Ported from `lib.rs:512-583, 2121-2160`. The token contract is unchanged —
//! only the *source* of tokens differs (an HTTP upload instead of a native
//! picker), so everything downstream works as it does on the desktop.

use std::path::PathBuf;

use crate::state::AppState;

/// Largest key list we will read. 16 MB holds ~240k keys — far beyond any real
/// wallet set, while bounding the unbounded `read_to_string` these commands do.
pub const MAX_KEY_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Most files one `import_files` call may name.
pub const MAX_IMPORT_FILES: usize = 64;

/// Largest file `read_text_file` will return to the UI.
pub const MAX_TEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Validate an operator-typed import path.
///
/// The upload path (`token`) is trusted because this process produced it. A
/// typed path is frontend-controlled, so it needs the same care as any other
/// input: unvalidated it was an existence/count oracle, an unbounded read (OOM
/// on a multi-GB file or a device path) and — via UNC — an outbound SMB fetch
/// that leaks the machine's NTLM credentials while bypassing the CSP.
///
/// The network-path rejection is kept on Linux: `//host/share/...` reaches an
/// SMB mount just as well as the Windows spelling did, and a key file has no
/// business being read across one.
pub fn validate_key_file_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("No file path given".into());
    }
    // Reject network paths before touching the filesystem: resolving one is
    // itself the request we are trying to prevent.
    if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
        return Err("Network paths are not allowed — copy the file locally first".into());
    }

    // Canonicalize so `..` traversal and symlinks resolve before any check.
    let p = std::path::Path::new(trimmed)
        .canonicalize()
        .map_err(|e| format!("Cannot open {trimmed}: {e}"))?;

    let meta = std::fs::metadata(&p).map_err(|e| format!("Cannot read file: {e}"))?;
    if !meta.is_file() {
        return Err("Not a regular file".into());
    }
    if meta.len() > MAX_KEY_FILE_BYTES {
        return Err("File too large (max 16 MB)".into());
    }
    Ok(p)
}

/// Resolve one import source: an upload token (trusted) or a typed path.
///
/// The typed-path branch is gated on [`crate::host::Host::allow_typed_paths`],
/// which is false on the server: it would let the frontend probe the existence
/// and size of any file the service user can read, and uploading is the only
/// route in anyway.
pub fn resolve_import_source(
    state: &AppState,
    token: Option<String>,
    path: Option<String>,
) -> Result<PathBuf, String> {
    if let Some(tok) = token.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let p = state
            .picked_files
            .lock()
            .get(tok)
            .ok_or_else(|| String::from("Unknown file token — pick the file again"))?;
        // Still bound the size: the operator may have uploaded a huge file.
        match std::fs::metadata(&p) {
            Ok(m) if m.len() > MAX_KEY_FILE_BYTES => {
                return Err("File too large (max 16 MB)".into())
            }
            Ok(m) if !m.is_file() => return Err("Not a regular file".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("Cannot read file: {e}")),
        }
        return Ok(p);
    }
    if !state.host.allow_typed_paths() {
        return Err(
            "Typing a path is disabled on the server build — use the file picker to upload".into(),
        );
    }
    validate_key_file_path(path.as_deref().unwrap_or_default())
}

/// Read an uploaded text file, given a token this process issued.
///
/// Opens once, then stats and reads through that same handle, so the file
/// cannot be swapped between the size check and the read (TOCTOU).
pub fn read_text_file_blocking(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len > MAX_TEXT_FILE_BYTES {
        return Err("File too large (max 8 MB)".into());
    }
    let mut buf = String::new();
    file.take(MAX_TEXT_FILE_BYTES)
        .read_to_string(&mut buf)
        .map_err(|_| String::from("File is not valid UTF-8 text"))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{BoxFut, Host, NullHost};
    use crate::state::{register_picked_file, AppState};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    fn tmp_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "minter_server_test_{}_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            label
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn state() -> AppState {
        AppState::new(Arc::new(NullHost), std::env::temp_dir())
    }

    /// A host that behaves like the desktop, where typing a path is allowed.
    struct TypedPathHost;
    impl Host for TypedPathHost {
        fn emit(&self, _e: &str, _p: serde_json::Value) {}
        fn confirm(&self, _t: String, _b: String) -> BoxFut<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn allow_typed_paths(&self) -> bool {
            true
        }
    }

    #[test]
    fn typed_import_path_rejects_network_paths() {
        // A network path is an outbound fetch that bypasses the CSP entirely.
        // Must be refused before touching the FS.
        for p in [
            r"\\attacker.tld\share\keys.txt",
            r"//attacker.tld/share/keys.txt",
        ] {
            let err = validate_key_file_path(p).unwrap_err();
            assert!(err.contains("Network"), "{p} => {err}");
        }
    }

    #[test]
    fn typed_import_path_rejects_blank_and_missing() {
        assert!(validate_key_file_path("").is_err());
        assert!(validate_key_file_path("   ").is_err());
        assert!(validate_key_file_path(r"Z:\definitely\missing\keys.txt").is_err());
        assert!(validate_key_file_path("/definitely/missing/keys.txt").is_err());
    }

    #[test]
    fn typed_import_path_rejects_directory_and_accepts_file() {
        let dir = tmp_dir("import");
        // A directory is not a key list.
        assert!(validate_key_file_path(&dir.display().to_string()).is_err());

        let f = dir.join("keys.txt");
        std::fs::write(&f, b"0xabc\n").expect("write test key file");
        let ok = validate_key_file_path(&f.display().to_string()).unwrap();
        assert!(ok.is_absolute(), "path must be canonicalized");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_import_path_rejects_oversized_file() {
        let dir = tmp_dir("import_big");
        let f = dir.join("big.txt");
        std::fs::write(&f, vec![b'a'; (MAX_KEY_FILE_BYTES + 1) as usize])
            .expect("write oversized key file");
        let err = validate_key_file_path(&f.display().to_string()).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_import_path_resolves_traversal() {
        // `..` must resolve before validation, not be taken at face value.
        let dir = tmp_dir("traverse");
        let f = dir.join("keys.txt");
        std::fs::write(&f, b"0xabc\n").expect("write test key file");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let sneaky = dir.join("sub").join("..").join("keys.txt");
        let ok = validate_key_file_path(&sneaky.display().to_string()).unwrap();
        assert!(ok.ends_with("keys.txt"));
        assert!(!ok.to_string_lossy().contains(".."), "{ok:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_source_prefers_token_and_rejects_unknown() {
        let state = state();
        let dir = tmp_dir("src");
        let f = dir.join("keys.txt");
        std::fs::write(&f, b"0xabc\n").expect("write test key file");

        let tok = register_picked_file(&state, &f);
        let got = resolve_import_source(&state, Some(tok), None).expect("resolve known file token");
        assert_eq!(got, f);

        // An invented token must not fall through to any path handling.
        let err = resolve_import_source(&state, Some("bogus".into()), None).unwrap_err();
        assert!(err.contains("Unknown file token"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_path_is_refused_when_the_host_forbids_it() {
        let state = state();
        let dir = tmp_dir("typed_off");
        let f = dir.join("keys.txt");
        std::fs::write(&f, b"0xabc\n").expect("write test key file");

        // Server host: even a real, readable file must not be reachable by name,
        // or the frontend gains a filesystem oracle.
        let err = resolve_import_source(&state, None, Some(f.display().to_string())).unwrap_err();
        assert!(err.contains("disabled on the server build"), "{err}");

        // Desktop-shaped host: the same path resolves.
        let desktop = AppState::new(Arc::new(TypedPathHost), std::env::temp_dir());
        let got = resolve_import_source(&desktop, None, Some(f.display().to_string())).unwrap();
        assert_eq!(got, f.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_text_file_rejects_oversized() {
        let dir = tmp_dir("read_big");
        let f = dir.join("big.txt");
        std::fs::write(&f, vec![b'a'; (MAX_TEXT_FILE_BYTES + 1) as usize])
            .expect("write oversized text file");
        let err = read_text_file_blocking(&f).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
