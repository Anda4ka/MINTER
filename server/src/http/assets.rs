//! Serving the desktop UI.
//!
//! The UI is read from the MINTER checkout — embedded at compile time by
//! default — and **never modified on disk**. The one change it needs is a
//! `<script>` tag for the `window.__TAURI__` shim, which is spliced into the
//! served copy of `index.html` here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

use crate::http::Ctx;

/// The tag `app.js` is loaded by upstream, and our splice point.
const MARK: &str = r#"<script type="module" src="app.js"></script>"#;

/// Injected before it. A classic (non-module) script runs at parse time, while
/// both upstream tags are `type="module"` and therefore deferred — so the shim
/// is guaranteed to define `window.__TAURI__` before `app.js`'s first line,
/// which destructures it at module evaluation.
const SHIM_TAG: &str = r#"<script src="tauri-shim.js"></script>"#;

const SHIM_JS: &str = include_str!("../../assets/tauri-shim.js");

pub struct Asset {
    pub body: Bytes,
    pub mime: &'static str,
    /// Strong validator: keccak-style size+hash of the served bytes. A stale
    /// browser copy revalidates with `If-None-Match` and gets a 304.
    pub etag: String,
    /// Precomputed gzip for text assets. None for already-compressed formats.
    pub gzip: Option<Bytes>,
}

pub struct Assets {
    files: HashMap<String, Asset>,
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn is_text(mime: &str) -> bool {
    mime.starts_with("text/") || mime.contains("json") || mime.contains("javascript")
}

fn gzip_once(data: &[u8]) -> Option<Bytes> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(data).ok()?;
    Some(Bytes::from(enc.finish().ok()?))
}

fn make_asset(body: Bytes, mime: &'static str) -> Asset {
    use std::fmt::Write as _;
    // Cheap strong validator: length + FxHash-style sum is plenty here — the
    // only requirement is "changes when the bytes change".
    let mut sum: u64 = 0xcbf29ce484222325;
    for &b in body.iter() {
        sum = (sum ^ b as u64).wrapping_mul(0x100000001b3);
    }
    let mut etag = String::new();
    let _ = write!(etag, "\"{:016x}-{}\"", sum, body.len());
    let gzip = if is_text(mime) && body.len() > 1024 {
        gzip_once(&body)
    } else {
        None
    };
    Asset { body, mime, etag, gzip }
}

impl Assets {
    /// `ui_dir` overrides the embedded copy — useful while editing the UI in
    /// the MINTER checkout without rebuilding this binary.
    /// `embedded` must be `'static` so its contents can be served as
    /// zero-copy `Bytes` rather than cloned per request.
    pub fn load(
        embedded: &'static include_dir::Dir<'static>,
        ui_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let mut files: HashMap<String, Asset> = HashMap::new();

        match ui_dir {
            Some(dir) => {
                for entry in std::fs::read_dir(dir)
                    .map_err(|e| anyhow::anyhow!("read ui dir {}: {e}", dir.display()))?
                {
                    let entry = entry?;
                    if !entry.file_type()?.is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let body = std::fs::read(entry.path())?;
                    let mime = mime_for(&name);
                    files.insert(name, make_asset(Bytes::from(body), mime));
                }
            }
            None => {
                for f in embedded.files() {
                    let name = f.path().to_string_lossy().replace('\\', "/");
                    let mime = mime_for(&name);
                    files.insert(
                        name,
                        make_asset(Bytes::from_static(f.contents()), mime),
                    );
                }
            }
        }

        let index = files
            .get("index.html")
            .ok_or_else(|| anyhow::anyhow!("index.html missing from the UI assets"))?
            .body
            .clone();
        let index = std::str::from_utf8(&index)
            .map_err(|_| anyhow::anyhow!("index.html is not valid UTF-8"))?;
        // Fail at startup rather than serving a page whose `window.__TAURI__`
        // is never defined — that would look like a UI that loads and then does
        // nothing at all.
        anyhow::ensure!(
            index.contains(MARK),
            "index.html no longer contains {MARK:?} — the upstream UI changed; \
             update the shim injection point in http::assets"
        );
        let patched = index.replace(MARK, &format!("{SHIM_TAG}{MARK}"));
        files.insert(
            "index.html".into(),
            make_asset(Bytes::from(patched), "text/html; charset=utf-8"),
        );

        files.insert(
            "tauri-shim.js".into(),
            make_asset(
                Bytes::from_static(SHIM_JS.as_bytes()),
                "text/javascript; charset=utf-8",
            ),
        );

        Ok(Self { files })
    }

    fn get(&self, name: &str) -> Option<&Asset> {
        self.files.get(name)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }
}

/// Everything not under `/api` is a UI asset.
pub async fn serve(
    State(ctx): State<Arc<Ctx>>,
    uri: Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    let raw = uri.path().trim_start_matches('/');
    let name = if raw.is_empty() { "index.html" } else { raw };

    // The asset map is flat and keyed by exact filename, so traversal has
    // nowhere to go — but reject it explicitly rather than relying on that.
    if name.contains("..") || name.contains('\\') {
        return (StatusCode::BAD_REQUEST, "bad path").into_response();
    }

    let Some(asset) = ctx.assets.get(name) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };

    respond(asset, &headers)
}

/// The cache decision for one asset, split out from [`serve`] so it can be
/// tested without building a whole [`Ctx`].
///
/// Revalidation: unchanged assets must not cross the tunnel twice.
/// `no-cache` + a strong ETag turns every reload after the first into a 304
/// with no body.
fn respond(asset: &Asset, headers: &axum::http::HeaderMap) -> Response {
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(tag) = inm {
        if tag
            .split(',')
            .map(str::trim)
            .any(|t| t == asset.etag || t == "*")
        {
            // `Vary` belongs on the 304 too: the ETag is the same for the gzip
            // and identity representations, so a shared cache that saw only
            // this response would reuse it for a client with a different
            // `Accept-Encoding`.
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, asset.etag.as_str()),
                    (header::CACHE_CONTROL, "no-cache"),
                    (header::VARY, "Accept-Encoding"),
                ],
            )
                .into_response();
        }
    }

    let accept_gz = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false);

    if let (true, Some(gz)) = (accept_gz, &asset.gzip) {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, asset.mime),
                (header::CACHE_CONTROL, "no-cache"),
                (header::ETAG, asset.etag.as_str()),
                (header::CONTENT_ENCODING, "gzip"),
                (header::VARY, "Accept-Encoding"),
            ],
            gz.clone(),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, asset.mime),
            (header::CACHE_CONTROL, "no-cache"),
            (header::ETAG, asset.etag.as_str()),
            (header::VARY, "Accept-Encoding"),
        ],
        asset.body.clone(),
    )
        .into_response()
}

/// Path passed to [`Assets::load`] from `MINTER_UI_DIR`, if set.
pub fn ui_dir_override() -> Option<PathBuf> {
    std::env::var_os("MINTER_UI_DIR").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    /// Text over the 1 KiB gzip threshold, so both representations exist.
    fn text_asset() -> Asset {
        let body = "console.log('a fairly long line of javascript');\n".repeat(64);
        make_asset(Bytes::from(body), "text/javascript; charset=utf-8")
    }

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn vary(resp: &Response) -> Option<&str> {
        resp.headers().get(header::VARY).and_then(|v| v.to_str().ok())
    }

    /// The ETag is computed over the identity bytes, so it is identical for the
    /// gzip and identity representations. Every response that carries it must
    /// say `Vary: Accept-Encoding` — including the 304, or a shared cache that
    /// only ever saw the 304 would serve the gzip body to an identity client.
    #[test]
    fn every_response_carrying_an_etag_varies_on_accept_encoding() {
        let asset = text_asset();

        let fresh = respond(&asset, &HeaderMap::new());
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(vary(&fresh), Some("Accept-Encoding"));

        let gz = respond(&asset, &headers(&[(header::ACCEPT_ENCODING, "gzip")]));
        assert_eq!(gz.status(), StatusCode::OK);
        assert_eq!(
            gz.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(vary(&gz), Some("Accept-Encoding"));

        let revalidated = respond(
            &asset,
            &headers(&[(header::IF_NONE_MATCH, asset.etag.as_str())]),
        );
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(vary(&revalidated), Some("Accept-Encoding"));
    }

    /// A non-matching validator must serve the body again, not a 304.
    #[test]
    fn a_stale_validator_gets_the_body() {
        let asset = text_asset();
        let resp = respond(
            &asset,
            &headers(&[(header::IF_NONE_MATCH, "\"stale\"")]),
        );
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
