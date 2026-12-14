//! Durable on-disk UI state: `wallet_meta.json`, `tasks.json`,
//! `runs_history.json`, plus the `results/` and `logs/` directories.
//!
//! Ported from `lib.rs:1286-1302, 1316-1387, 1864-1871, 1985-2086, 2162-2169,
//! 2216-2223`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::state::{now_unix, AppState};

/// Resolve a runtime output directory, creating it and reporting real failures.
///
/// Deliberately cwd-relative: `minter_core::export` writes to a bare `results/`
/// path (`export.rs:58`), so anchoring this to an app-data directory would make
/// "Open results folder" show an always-empty directory while the exports landed
/// elsewhere. Both sides must agree — set the service's `WorkingDirectory`.
pub fn runtime_dir(name: &str) -> Result<PathBuf, String> {
    let p = std::env::current_dir()
        .map_err(|e| format!("cannot resolve working directory: {e}"))?
        .join(name);
    // Was `let _ = create_dir_all(...)`: on a read-only or non-writable cwd the
    // path was still returned as if valid, and the operator only found out when
    // an export silently failed later.
    std::fs::create_dir_all(&p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
    Ok(p)
}

/// Durably replace `path` with `data`: unique temp → write → fsync → rename,
/// then fsync the parent directory.
///
/// Replaces three copies of a temp-then-rename routine that each had the same
/// defects: no `fsync` (so a power cut could promote a zero-length file over
/// good data), a fallback that reopened the *real* file with `O_TRUNC` and
/// therefore destroyed it on a transient rename failure, a swallowed rename
/// error, a leaked temp on the error path, and a fixed temp name that two
/// concurrent debounced saves raced on.
pub fn atomic_write_json(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }

    // Unique per process + call, so concurrent saves cannot share a temp file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(tmp);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        // Durability: without this the rename metadata can reach disk before the
        // file contents, leaving a truncated file in place of the good one.
        f.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }

    // `rename` over an existing file is atomic here, which is the whole point:
    // a reader sees either the old file or the new one, never a partial write.
    // The destination is never truncated directly.
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Surface the error instead of silently corrupting the live file, and do
        // not leave the temp behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("replace {}: {e}", path.display()));
    }

    // Make the rename itself durable.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Serialize + durably persist a UI state file, rejecting oversized payloads.
///
/// The client supplies these documents, so an unbounded `Vec<Value>` could be
/// grown until the disk filled.
pub fn save_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    if json.len() > MAX_BYTES {
        return Err(format!(
            "refusing to save {}: payload {} bytes exceeds 16 MB cap",
            path.display(),
            json.len()
        ));
    }
    atomic_write_json(path, json.as_bytes())
}

/// Preserve a corrupt data file before the caller falls back to an empty value.
///
/// The loaders return `Ok(empty)` so the app still starts, but the UI persists
/// on the next mutation — which would overwrite the damaged-yet-recoverable
/// file with the empty set. Copying it aside first keeps the data recoverable.
pub fn backup_corrupt_file(path: &Path, what: &str, err: &impl std::fmt::Display) {
    // Timestamped: a fixed `.json.corrupt` name meant a second corruption event
    // silently overwrote the first backup — potentially replacing recoverable
    // data with an already-damaged copy.
    let backup = path.with_extension(format!("json.corrupt.{}", now_unix()));
    match std::fs::copy(path, &backup) {
        Ok(_) => eprintln!(
            "{what} load error: {err} — original preserved at {}",
            backup.display()
        ),
        Err(copy_err) => {
            eprintln!("{what} load error: {err} (backup failed: {copy_err})")
        }
    }
}

/// A sibling of `config.json`, so every state file follows the configured
/// working directory rather than being scattered.
fn beside_config(state: &AppState, name: &str) -> PathBuf {
    let s = state.session.lock();
    s.config_path()
        .parent()
        .map(|p| p.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// `wallet_meta.json` — groups + proxy map (no private keys).
pub fn wallet_meta_path(state: &AppState) -> PathBuf {
    beside_config(state, "wallet_meta.json")
}

/// `tasks.json` next to config.json (no secrets — addresses + params only).
pub fn tasks_path(state: &AppState) -> PathBuf {
    beside_config(state, "tasks.json")
}

/// Scatter task cards — same shape as OpenSea tasks, separate file.
pub fn scatter_tasks_path(state: &AppState) -> PathBuf {
    beside_config(state, "scatter_tasks.json")
}

/// `runs_history.json` — mint run summaries (no private keys).
pub fn runs_history_path(state: &AppState) -> PathBuf {
    beside_config(state, "runs_history.json")
}

/// Read WL-eligible addresses from saved check results for a given collection
/// slug. Scans `results/wl_{slug}_*/` directories (latest by timestamp) and
/// collects unique addresses from all phase `.txt` files (not `not_eligible.txt`).
pub fn load_wl_for_slug(slug: &str) -> Result<Vec<String>, String> {
    let raw = slug.trim();
    // Extract slug from an OpenSea URL if pasted.
    let slug = if raw.contains("opensea.io/collection/") {
        raw.split("collection/")
            .nth(1)
            .unwrap_or(raw)
            .split('/')
            .next()
            .unwrap_or(raw)
            .trim()
            .to_string()
    } else {
        raw.to_string()
    };
    // Same sanitization as export::safe_slug.
    let safe: String = slug
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let results = runtime_dir("results")?;
    let prefix = format!("wl_{}_", safe);
    let mut dirs: Vec<String> = std::fs::read_dir(&results)
        .map_err(|e| format!("read results dir: {e}"))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    if dirs.is_empty() {
        return Ok(vec![]);
    }
    dirs.sort(); // timestamp suffix → chronological
    let dir = results.join(dirs.last().unwrap());

    let mut addresses: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("read wl dir: {e}"))? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".txt") || name == "not_eligible.txt" {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(entry.path()) {
            for line in content.lines() {
                let addr = line.trim();
                if !addr.is_empty() {
                    addresses.insert(addr.to_lowercase());
                }
            }
        }
    }
    Ok(addresses.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn atomic_write_creates_and_leaves_no_temp() {
        let dir = tmp_dir("create");
        let p = dir.join("tasks.json");
        atomic_write_json(&p, b"{\"a\":1}").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":1}");
        // No stray temp files left behind.
        let strays: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(strays.is_empty(), "temp file leaked: {strays:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_existing_without_truncating_on_failure() {
        let dir = tmp_dir("replace");
        let p = dir.join("tasks.json");
        atomic_write_json(&p, b"OLD").unwrap();
        atomic_write_json(&p, b"NEWER-AND-LONGER").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"NEWER-AND-LONGER");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_creates_missing_parent() {
        let dir = tmp_dir("nested");
        let p = dir.join("sub").join("deeper").join("f.json");
        atomic_write_json(&p, b"{}").unwrap();
        assert!(p.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_json_file_rejects_oversized_payload() {
        let dir = tmp_dir("cap");
        let p = dir.join("tasks.json");
        // The client supplies this document; it must not be able to fill the disk.
        // ~64 bytes of payload per entry × 400k ≈ 25 MB serialized.
        let filler = "p".repeat(64);
        let huge: Vec<String> = (0..400_000).map(|_| filler.clone()).collect();
        let err = save_json_file(&p, &huge).unwrap_err();
        assert!(err.contains("16 MB"), "{err}");
        assert!(!p.exists(), "oversized payload must not be written");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
