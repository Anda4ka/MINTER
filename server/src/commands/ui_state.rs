//! Client-owned state documents and output directories.
//! Ported from `lib.rs:1304-1320, 1410-1415, 2088-2119, 2178-2274`.

use std::sync::Arc;

use crate::dto::{RunsHistoryFile, TasksFile, WalletMetaFile};
use crate::state::AppState;
use crate::statefiles::{
    backup_corrupt_file, runs_history_path, runtime_dir, save_json_file, scatter_tasks_path,
    tasks_path, wallet_meta_path,
};

pub fn load_wallet_meta(state: &Arc<AppState>) -> Result<WalletMetaFile, String> {
    let path = wallet_meta_path(state);
    if !path.exists() {
        return Ok(WalletMetaFile::empty());
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    match serde_json::from_str::<WalletMetaFile>(&raw) {
        Ok(mut f) => {
            // Migrates v1 → v2. The file itself is only rewritten on the next
            // save, so a read never touches disk.
            f.normalize();
            Ok(f)
        }
        Err(e) => {
            backup_corrupt_file(&path, "wallet_meta.json", &e);
            Ok(WalletMetaFile::empty())
        }
    }
}

pub fn save_wallet_meta(state: &Arc<AppState>, file: WalletMetaFile) -> Result<(), String> {
    let path = wallet_meta_path(state);
    let mut out = file;
    // Accepts either shape from the client and always writes v2, so a stale
    // frontend can't downgrade the file.
    out.normalize();
    // Serialize saves so two debounced writes cannot interleave.
    let _w = state.save_lock.lock();
    save_json_file(&path, &out)
}

pub fn load_tasks(state: &Arc<AppState>) -> Result<TasksFile, String> {
    let path = tasks_path(state);
    if !path.exists() {
        return Ok(TasksFile {
            version: 1,
            tasks: vec![],
        });
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    match serde_json::from_str::<TasksFile>(&raw) {
        Ok(mut f) => {
            if f.version == 0 {
                f.version = 1;
            }
            Ok(f)
        }
        Err(e) => {
            // Corrupt file: return empty, but keep a copy so the next
            // debounced save cannot destroy it.
            backup_corrupt_file(&path, "tasks.json", &e);
            Ok(TasksFile {
                version: 1,
                tasks: vec![],
            })
        }
    }
}

pub fn save_tasks(state: &Arc<AppState>, file: TasksFile) -> Result<(), String> {
    let path = tasks_path(state);
    let mut out = file;
    out.version = 1;
    let _w = state.save_lock.lock();
    save_json_file(&path, &out)
}

pub fn load_scatter_tasks(state: &Arc<AppState>) -> Result<TasksFile, String> {
    let path = scatter_tasks_path(state);
    if !path.exists() {
        return Ok(TasksFile {
            version: 1,
            tasks: vec![],
        });
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    match serde_json::from_str::<TasksFile>(&raw) {
        Ok(mut f) => {
            if f.version == 0 {
                f.version = 1;
            }
            Ok(f)
        }
        Err(e) => {
            backup_corrupt_file(&path, "scatter_tasks.json", &e);
            Ok(TasksFile {
                version: 1,
                tasks: vec![],
            })
        }
    }
}

pub fn save_scatter_tasks(state: &Arc<AppState>, file: TasksFile) -> Result<(), String> {
    let path = scatter_tasks_path(state);
    let mut out = file;
    out.version = 1;
    let _w = state.save_lock.lock();
    save_json_file(&path, &out)
}

pub fn load_runs_history(state: &Arc<AppState>) -> Result<RunsHistoryFile, String> {
    let path = runs_history_path(state);
    if !path.exists() {
        return Ok(RunsHistoryFile {
            version: 1,
            runs: vec![],
        });
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    match serde_json::from_str::<RunsHistoryFile>(&raw) {
        Ok(mut f) => {
            if f.version == 0 {
                f.version = 1;
            }
            // Cap for safety
            if f.runs.len() > 200 {
                f.runs.truncate(200);
            }
            Ok(f)
        }
        Err(e) => {
            backup_corrupt_file(&path, "runs_history.json", &e);
            Ok(RunsHistoryFile {
                version: 1,
                runs: vec![],
            })
        }
    }
}

pub fn save_runs_history(state: &Arc<AppState>, file: RunsHistoryFile) -> Result<(), String> {
    let path = runs_history_path(state);
    let mut out = file;
    out.version = 1;
    if out.runs.len() > 200 {
        out.runs.truncate(200);
    }
    let _w = state.save_lock.lock();
    save_json_file(&path, &out)
}

pub fn results_dir() -> Result<String, String> {
    Ok(runtime_dir("results")?.display().to_string())
}

/// On the desktop this pops a file manager. Headless, `Host::open_path` is a
/// no-op and the returned path is the useful part — it is what the operator
/// needs for `scp`, and it is what the UI toasts.
pub fn open_results_folder(state: &Arc<AppState>) -> Result<String, String> {
    let p = runtime_dir("results")?;
    state.host.open_path(&p)?;
    Ok(p.display().to_string())
}

pub fn open_logs_folder(state: &Arc<AppState>) -> Result<String, String> {
    let p = runtime_dir("logs")?;
    state.host.open_path(&p)?;
    Ok(p.display().to_string())
}

pub fn load_wl_for_slug(slug: String) -> Result<Vec<String>, String> {
    crate::statefiles::load_wl_for_slug(&slug)
}
