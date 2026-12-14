//! `POST /api/upload` — the browser's replacement for the native file picker.
//!
//! Files land in `upload_dir` under crypto-random names and are registered
//! as **upload-owned** tokens via [`crate::state::register_upload_file`].
//! The registry is shared with the desktop's picked-file flow, but only
//! upload-owned entries are ever unlinked (eviction, failed-request cleanup,
//! `lock_vault`) — operator-picked paths are only ever forgotten.
//! Downstream, `import_file`, `import_files` and `read_text_file` work
//! unmodified: a token is a token regardless of origin.

use std::io::Write as _;
use std::sync::Arc;

use axum::extract::{Multipart, State};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::dto::PickedFile;
use crate::files::{MAX_IMPORT_FILES, MAX_KEY_FILE_BYTES};
use crate::http::{Ctx, Envelope};
use crate::state::AppState;

/// Keep only characters that cannot confuse a path, and bound the length.
/// The result is decoration on a token-addressed file — it never has to
/// round-trip to the client's filesystem.
fn safe_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.trim_matches('.').is_empty() {
        "upload.txt".into()
    } else {
        cleaned
    }
}

/// Create the file with owner-only permissions from the start.
///
/// Uploaded key lists are cleartext private keys on the server's disk. A
/// create-then-chmod would leave a window where they are world-readable.
fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Cryptographically random upload id (audit B2).
///
/// The old name was `unix-second + field index + client name`: two requests
/// in the same second with the same filename collided and the second upload
/// failed outright on `create_new`. 128 random bits make a collision
/// impossible in practice and keep the name unguessable, which matters
/// because these files are cleartext keys in a possibly-persistent
/// `uploads/` directory.
fn random_id() -> std::io::Result<String> {
    let mut buf = [0u8; 16];
    getrandom::getrandom(&mut buf)
        .map_err(|e| std::io::Error::other(format!("rng failure: {e}")))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

pub async fn upload(State(ctx): State<Arc<Ctx>>, mp: Multipart) -> Response {
    ctx.state.touch_activity();
    upload_inner(ctx.state.clone(), mp).await
}

/// The whole flow, against a bare [`AppState`] so tests can drive it without
/// booting the full server context.
async fn upload_inner(state: Arc<AppState>, mut mp: Multipart) -> Response {
    let mut out: Vec<PickedFile> = Vec::new();
    // Every (token, server path) this request has written and registered so
    // far. On ANY failure the whole request is rejected: its partial writes
    // must not stay behind as cleartext on disk, and their tokens must not
    // survive as dangling registrations pointing at deleted files (audit B2).
    let mut written: Vec<(String, std::path::PathBuf)> = Vec::new();

    let outcome: Result<(), String> = async {
        loop {
            let mut field = match mp.next_field().await {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => return Err(format!("upload failed: {e}")),
            };

            let client_name = field.file_name().unwrap_or("upload.txt").to_string();
            if out.len() >= MAX_IMPORT_FILES {
                return Err(format!("Too many files (max {MAX_IMPORT_FILES})"));
            }

            // Unique on disk even if two uploads share a filename — and now
            // even if they land in the same second (random id, `create_new`).
            let unique = match random_id() {
                Ok(id) => format!("{id}-{}", safe_name(&client_name)),
                Err(e) => return Err(format!("cannot name {client_name}: {e}")),
            };
            let path = state.upload_dir.join(unique);

            // Streamed, not buffered: `field.bytes()` read the whole part into
            // RAM and only then compared it against the 16 MB cap, so a 64 MB
            // multipart body (the route's own limit) could be held in memory
            // several times over — once per part — before being rejected. Write
            // as the bytes arrive and stop at the cap.
            let mut file = match create_private(&path) {
                Ok(f) => f,
                Err(e) => return Err(format!("cannot store {client_name}: {e}")),
            };
            let mut written_bytes: u64 = 0;
            loop {
                let chunk = match field.chunk().await {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        // The partial file is ours and holds cleartext keys.
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(format!("upload failed: {e}"));
                    }
                };
                written_bytes = written_bytes.saturating_add(chunk.len() as u64);
                if written_bytes > MAX_KEY_FILE_BYTES {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("{client_name}: file too large (max 16 MB)"));
                }
                if let Err(e) = file.write_all(&chunk) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("cannot store {client_name}: {e}"));
                }
            }
            drop(file);
            if written_bytes == 0 {
                let _ = std::fs::remove_file(&path);
                return Err(format!("{client_name}: empty file"));
            }

            let token = crate::state::register_upload_file(&state, &path);
            written.push((token.clone(), path));
            out.push(PickedFile {
                token,
                // The *client's* filename, not the server path: `app.js` puts this
                // in the import field for display, and prefers the token whenever
                // one exists. A `/run/minter/uploads/...` path would be noise.
                path: client_name,
            });
        }
        if out.is_empty() {
            return Err("no files in upload".to_string());
        }
        Ok(())
    }
    .await;

    match outcome {
        Ok(()) => match serde_json::to_value(&out) {
            Ok(v) => Json(Envelope::ok(v)).into_response(),
            Err(e) => Json(Envelope::err(e.to_string())).into_response(),
        },
        Err(e) => {
            // Deregister first, then the files are already gone with their
            // tokens: forget_upload_file unlinks upload-owned paths. A token
            // left behind would resolve to a deleted file and surface as a
            // confusing IO error instead of "Unknown file token".
            for (token, _) in written.drain(..) {
                crate::state::forget_upload_file(&state, &token);
            }
            Json(Envelope::err(e)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{test_state, AppState};
    use axum::extract::{FromRequest, Multipart as AxumMultipart};
    use axum::http::{header, Request};

    #[test]
    fn safe_name_strips_paths_and_specials() {
        assert_eq!(safe_name("keys.txt"), "keys.txt");
        assert_eq!(safe_name("/etc/passwd"), "passwd");
        assert_eq!(safe_name(r"C:\Users\me\keys.txt"), "keys.txt");
        assert_eq!(safe_name("../../keys.txt"), "keys.txt");
        assert_eq!(safe_name("my keys (1).txt"), "my_keys__1_.txt");
    }

    #[test]
    fn safe_name_never_yields_a_dot_only_name() {
        // "." and ".." must not survive as a filename component.
        assert_eq!(safe_name(".."), "upload.txt");
        assert_eq!(safe_name("."), "upload.txt");
        assert_eq!(safe_name(""), "upload.txt");
    }

    #[test]
    fn safe_name_is_length_bounded() {
        let long = "a".repeat(500);
        assert!(safe_name(&long).len() <= 64);
    }

    #[test]
    fn random_ids_are_unique_and_hex() {
        let a = random_id().unwrap();
        let b = random_id().unwrap();
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_eq!(a.len(), 32, "128 random bits, hex-encoded");
    }

    // ---- multipart plumbing -------------------------------------------------

    fn tmp_state(label: &str) -> Arc<AppState> {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "minter_upload_test_{}_{}_{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = test_state();
        st.upload_dir = dir;
        Arc::new(st)
    }

    /// Build a raw multipart/form-data body with the given (name, bytes)
    /// parts — the wire format multer/the browser produces.
    fn multipart_body(boundary: &str, parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, data) in parts {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\ncontent-disposition: form-data; \
                     name=\"files\"; filename=\"{name}\"\r\n\
                     content-type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        body
    }

    async fn run_upload(
        state: &Arc<AppState>,
        parts: &[(&str, &[u8])],
    ) -> (bool, serde_json::Value) {
        let boundary = "testboundary42";
        let body = multipart_body(boundary, parts);
        let stream = futures_util::stream::iter(vec![Ok::<_, std::convert::Infallible>(
            axum::body::Bytes::from(body),
        )]);
        let req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        // Outside the router there is no `DefaultBodyLimit` layer, so axum's
        // extractor falls back to its own 2 MB default and would reject a
        // legitimate 16 MB key list before the handler runs. The real route
        // sets `MAX_UPLOAD_BODY`; mirror that here.
        let mut req = req;
        axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024).apply(&mut req);
        let mp = AxumMultipart::from_request(req, &())
            .await
            .expect("multipart");
        let resp = upload_inner(state.clone(), mp).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        let env: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (env["ok"].as_bool().unwrap(), env)
    }

    fn disk_files(state: &AppState) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(&state.upload_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        v.sort();
        v
    }

    /// Audit B2: two requests with the same filename inside the same second
    /// used to collide on `create_new` and fail the second upload. The
    /// random id makes both land as distinct files.
    #[tokio::test]
    async fn same_second_same_name_uploads_both_succeed() {
        let st = tmp_state("same-second");
        let (ok1, v1) = run_upload(&st, &[("keys.txt", b"0xaaa\n")]).await;
        let (ok2, v2) = run_upload(&st, &[("keys.txt", b"0xbbb\n")]).await;
        assert!(ok1, "{}", v1);
        assert!(ok2, "second same-second upload must not collide: {}", v2);
        let files = disk_files(&st);
        assert_eq!(files.len(), 2, "two distinct files on disk");
        assert_ne!(files[0], files[1]);
        // Each token reads back its own content.
        let t1 = v1["data"][0]["token"].as_str().unwrap();
        let t2 = v2["data"][0]["token"].as_str().unwrap();
        assert_ne!(t1, t2);
        let p1 = st.picked_files.lock().get(t1).unwrap();
        let p2 = st.picked_files.lock().get(t2).unwrap();
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "0xaaa\n");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "0xbbb\n");
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// Audit B2: a multi-file request that fails partway (second file too
    /// large) must not leave the first file behind — it is cleartext keys
    /// nobody holds a usable answer for, because the whole request errored.
    #[tokio::test]
    async fn partial_failure_deletes_files_written_by_this_request() {
        let st = tmp_state("partial");
        let huge = vec![b'k'; (MAX_KEY_FILE_BYTES + 1) as usize];
        let (ok, v) = run_upload(&st, &[("good.txt", b"0xgood\n"), ("huge.txt", &huge)]).await;
        assert!(!ok, "request must fail on the oversized part: {}", v);
        assert!(
            disk_files(&st).is_empty(),
            "no partial writes may survive a failed request"
        );
        assert_eq!(
            st.picked_files.lock().len(),
            0,
            "no dangling tokens: the registry must not resolve to deleted files"
        );
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// The cap is checked as bytes arrive, so an off-by-one in the streaming
    /// loop would reject a file that is exactly at the limit. The desktop
    /// accepts `<= MAX_KEY_FILE_BYTES`; so must this.
    #[tokio::test]
    async fn a_part_exactly_at_the_cap_is_accepted() {
        let st = tmp_state("at-cap");
        let at_cap = vec![b'k'; MAX_KEY_FILE_BYTES as usize];
        let (ok, v) = run_upload(&st, &[("cap.txt", &at_cap)]).await;
        assert!(ok, "a file exactly at the cap must pass: {}", v);
        let files = disk_files(&st);
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::metadata(&files[0]).unwrap().len(),
            MAX_KEY_FILE_BYTES
        );
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// Audit B2: a multipart stream that dies mid-request (truncated body,
    /// no closing boundary) must also clean up whatever was already written.
    #[tokio::test]
    async fn truncated_multipart_cleans_up_written_files() {
        let st = tmp_state("truncated");
        let boundary = "cutboundary";
        let mut body = multipart_body(boundary, &[("a.txt", b"0xa\n")]);
        // Drop the terminating boundary and cut mid-field of a second part.
        body.truncate(body.len() - (boundary.len() + 6));
        body.extend_from_slice(b"--cutboundary\r\ncontent-disposition: ");
        let stream = futures_util::stream::iter(vec![Ok::<_, std::convert::Infallible>(
            axum::body::Bytes::from(body),
        )]);
        let req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        let mp = AxumMultipart::from_request(req, &())
            .await
            .expect("multipart");
        let resp = upload_inner(st.clone(), mp).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let env: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!env["ok"].as_bool().unwrap(), "truncated body must fail");
        assert!(
            disk_files(&st).is_empty(),
            "cleartext from a failed request must not linger"
        );
        assert_eq!(
            st.picked_files.lock().len(),
            0,
            "no dangling tokens after a truncated request"
        );
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// Audit B2: eviction from the 256-token registry must unlink the file —
    /// before, the token died but the cleartext key list accumulated forever.
    #[tokio::test]
    async fn registry_eviction_deletes_the_oldest_upload_files() {
        let st = tmp_state("evict");
        let mut paths = Vec::new();
        for i in 0..(crate::state::MAX_PICKED_FILES + 5) {
            let p = st.upload_dir.join(format!("evict-{i:03}.txt"));
            std::fs::write(&p, b"0xz\n").unwrap();
            crate::state::register_upload_file(&st, &p);
            paths.push(p);
        }
        // The oldest five files are gone from disk…
        let gone = (0..5).filter(|i| !paths[*i].exists()).count();
        assert_eq!(gone, 5, "evicted tokens' files must be unlinked");
        // …the rest are intact and still resolvable.
        for p in &paths[5..] {
            assert!(p.exists(), "{} must survive", p.display());
        }
        assert_eq!(disk_files(&st).len(), crate::state::MAX_PICKED_FILES);
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// Re-verify (already implemented): a manual `lock_vault` drains the
    /// registry and unlinks every registered upload.
    #[tokio::test]
    async fn manual_lock_removes_all_registered_uploads() {
        let st = tmp_state("lock");
        for i in 0..3 {
            let p = st.upload_dir.join(format!("lock-{i}.txt"));
            std::fs::write(&p, b"0xl\n").unwrap();
            crate::state::register_upload_file(&st, &p);
        }
        assert_eq!(disk_files(&st).len(), 3);
        crate::commands::vault::lock_vault(&st).expect("lock");
        assert!(
            disk_files(&st).is_empty(),
            "locking the vault must take the uploads with it"
        );
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }

    /// Follow-up review: the registry is shared with the desktop's
    /// picked-file flow. Origin-tagged entries make eviction and lock_vault
    /// unlink ONLY upload-owned files — an operator file registered through
    /// `register_picked_file` (which the server did not create, and which
    /// can live outside upload_dir) must be forgotten at most, never
    /// deleted. The pre-tagging code would have silently removed it.
    #[tokio::test]
    async fn operator_picked_files_survive_eviction_and_lock() {
        // (a) Eviction: an old operator entry pushed out by uploads stays
        // on disk while the evicted uploads are unlinked.
        let st = tmp_state("origin-evict");
        let op_dir = st.upload_dir.parent().unwrap().join("operator-files");
        std::fs::create_dir_all(&op_dir).unwrap();
        let op_file = op_dir.join("my-seeds.txt");
        std::fs::write(&op_file, b"operator's own file\n").unwrap();
        let op_token = crate::state::register_picked_file(&st, &op_file);

        for i in 0..(crate::state::MAX_PICKED_FILES + 5) {
            let p = st.upload_dir.join(format!("u-{i:03}.txt"));
            std::fs::write(&p, b"0xu\n").unwrap();
            crate::state::register_upload_file(&st, &p);
        }
        // The operator entry was the oldest — it IS evicted from the registry…
        assert!(
            st.picked_files.lock().get(&op_token).is_none(),
            "oldest entry evicted from the registry"
        );
        // …but its file survives, while the five evicted uploads are gone.
        assert!(op_file.exists(), "an operator file must NEVER be deleted");
        assert_eq!(disk_files(&st).len(), crate::state::MAX_PICKED_FILES);
        let _ = std::fs::remove_dir_all(&st.upload_dir);
        let _ = std::fs::remove_dir_all(&op_dir);

        // (b) lock_vault: registry drained, uploads unlinked, operator file
        // only forgotten.
        let st2 = tmp_state("origin-lock");
        let op_dir2 = st2.upload_dir.parent().unwrap().join("operator-files-2");
        std::fs::create_dir_all(&op_dir2).unwrap();
        let op_file2 = op_dir2.join("keys-on-desktop-path.txt");
        std::fs::write(&op_file2, b"still mine\n").unwrap();
        let op_token2 = crate::state::register_picked_file(&st2, &op_file2);
        for i in 0..2 {
            let p = st2.upload_dir.join(format!("up-{i}.txt"));
            std::fs::write(&p, b"0xup\n").unwrap();
            crate::state::register_upload_file(&st2, &p);
        }
        crate::commands::vault::lock_vault(&st2).expect("lock");
        assert!(disk_files(&st2).is_empty(), "uploads go with the lock");
        assert!(op_file2.exists(), "lock must not delete operator files");
        assert!(
            st2.picked_files.lock().get(&op_token2).is_none(),
            "the token is forgotten (registry drained)"
        );
        let _ = std::fs::remove_dir_all(&st2.upload_dir);
        let _ = std::fs::remove_dir_all(&op_dir2);
    }

    /// Follow-up review: a failed upload request must not leave dangling
    /// tokens. Proven end-to-end here: the token handed out for the first
    /// (successfully written) file stops resolving after the request fails.
    #[tokio::test]
    async fn failed_request_tokens_stop_resolving() {
        let st = tmp_state("dangling");
        // First part fine, second part dies mid-stream: the handler wrote and
        // registered part 1 before the multipart error.
        let boundary = "danglingb";
        let mut body = multipart_body(boundary, &[("first.txt", b"0xfirst\n")]);
        body.truncate(body.len() - (boundary.len() + 6));
        body.extend_from_slice(b"--danglingb\r\ncontent-disposition: ");
        let stream = futures_util::stream::iter(vec![Ok::<_, std::convert::Infallible>(
            axum::body::Bytes::from(body),
        )]);
        let req = Request::builder()
            .method("POST")
            .uri("/api/upload")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        let mp = AxumMultipart::from_request(req, &())
            .await
            .expect("multipart");
        let resp = upload_inner(st.clone(), mp).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let env: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!env["ok"].as_bool().unwrap());
        // No token from the failed request survives in the registry —
        // resolving one later must yield "Unknown file token", not an IO
        // error on a deleted path.
        assert_eq!(
            st.picked_files.lock().len(),
            0,
            "registry holds nothing from the failed request"
        );
        let err =
            crate::files::resolve_import_source(&st, Some("anything".into()), None).unwrap_err();
        assert!(err.contains("Unknown file token"), "{err}");
        let _ = std::fs::remove_dir_all(&st.upload_dir);
    }
}
