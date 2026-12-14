//! Telegram Bot API alerts (calendar phase 2).
//!
//! The member's own bot (BotFather token + chat id in Settings). Token is a
//! secret: masked in the UI, never logged, `0600` on disk via config.json.

use anyhow::{Context, Result, bail};

const API: &str = "https://api.telegram.org";

/// Send a text message via the member's bot. Errors are for the caller to
/// surface (Test button, scan_error path) — never panic, never log the token.
pub async fn send_message(token: &str, chat_id: &str, text: &str) -> Result<()> {
    let token = token.trim();
    let chat = chat_id.trim();
    if token.is_empty() {
        bail!("Telegram bot token is not set — Settings → Telegram");
    }
    if chat.is_empty() {
        bail!("Telegram chat id is not set — /start your bot, then Settings → Telegram");
    }
    let url = format!("{API}/bot{token}/sendMessage");
    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("minter/telegram")
        .build()
        .context("telegram http")?
        .post(&url)
        // No link preview: OpenSea pages turn every alert into a fat
        // interactive card that buries the message text.
        .json(&serde_json::json!({
            "chat_id": chat,
            "text": text,
            "link_preview_options": { "is_disabled": true }
        }))
        .send()
        .await
        // The Bot API URL carries the token in its path, and a raw
        // reqwest::Error prints the whole URL. Classify by kind instead of
        // ever stringifying the error.
        .map_err(|e| {
            let kind = if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connection failed"
            } else if e.is_request() {
                "request build failed"
            } else {
                "network error"
            };
            anyhow::anyhow!("telegram {kind} (bot api unreachable)")
        })?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        // Body never echoes the token, but redact defensively anyway.
        let body = redact_token(&body);
        bail!("Telegram HTTP {status}: {}", crate::safe_truncate(&body, 200));
    }
    Ok(())
}

/// Replace anything shaped like a bot token (`123456:ABC…` or a `/bot…`
/// URL path) so a slip cannot leak it into UI toasts or logs.
pub fn redact_token(s: &str) -> String {
    // Find the token shape first, on the original text: after the URL pass
    // the raw token may already be gone, but a bare token elsewhere must
    // still be caught.
    let mut out = s.to_string();
    if let Some(tok) = token_shape(s) {
        out = out.replace(&tok, "[redacted]");
    }
    if let Some(pos) = out.find("/bot") {
        let rest = &out[pos + 4..];
        if let Some(end) = rest.find('/') {
            if &rest[..end] != "[redacted]" {
                out = format!("{}{}{}", &out[..pos + 4], "[redacted]", &rest[end..]);
            }
        }
    }
    out
}

fn token_shape(s: &str) -> Option<String> {
    // `\d+:[A-Za-z0-9_-]{30,}` — BotFather token shape.
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b':' && i + 1 < bytes.len() {
                let mut j = i + 1;
                let cstart = j;
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
                {
                    j += 1;
                }
                if j - cstart >= 30 {
                    return Some(s[start..j].to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Send a small text file (e.g. the eligible-wallet list) with a caption.
/// Multipart is hand-rolled: the `multipart` reqwest feature is not enabled
/// and one text field + one file part is all that is needed.
pub async fn send_document(
    token: &str,
    chat_id: &str,
    filename: &str,
    data: &[u8],
    caption: &str,
) -> Result<()> {
    let token = token.trim();
    let chat = chat_id.trim();
    if token.is_empty() || chat.is_empty() {
        bail!("telegram not configured");
    }
    let safe = sanitize_filename(filename);
    let url = format!("{API}/bot{token}/sendDocument");
    let boundary = "minter-cal-boundary";
    let mut body: Vec<u8> = Vec::new();
    let part = |body: &mut Vec<u8>, s: &str| body.extend_from_slice(s.as_bytes());
    part(&mut body, &format!("--{boundary}\r\n"));
    part(&mut body, "content-disposition: form-data; name=\"chat_id\"\r\n\r\n");
    part(&mut body, chat);
    part(&mut body, "\r\n");
    part(&mut body, &format!("--{boundary}\r\n"));
    part(
        &mut body,
        &format!(
            "content-disposition: form-data; name=\"document\"; filename=\"{safe}\"\r\n"
        ),
    );
    part(&mut body, "content-type: text/plain; charset=utf-8\r\n\r\n");
    body.extend_from_slice(data);
    part(&mut body, "\r\n");
    part(&mut body, &format!("--{boundary}\r\n"));
    part(&mut body, "content-disposition: form-data; name=\"caption\"\r\n\r\n");
    part(&mut body, caption);
    part(&mut body, "\r\n");
    part(&mut body, &format!("--{boundary}--\r\n"));

    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("minter/telegram")
        .build()
        .context("telegram http")?
        .post(&url)
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .map_err(|e| {
            let kind = if e.is_timeout() { "timeout" } else { "network error" };
            anyhow::anyhow!("telegram document {kind}")
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Telegram sendDocument HTTP {status}: {}",
            crate::safe_truncate(&redact_token(&text), 200)
        );
    }
    Ok(())
}

/// Filenames land inside a Content-Disposition header line: anything
/// outside [A-Za-z0-9._-] (quotes, CR/LF — a slug comes from a remote API
/// and is not trusted) could split or inject the multipart part.
fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    clean.chars().take(96).collect()
}

/// Alert kinds the operator can toggle. `mint_soon` / `stage_open` fire from
/// the phase-2 daemon; the toggles exist already so configs don't migrate.
pub const KINDS: &[&str] = &["wl_hit", "mint_soon", "stage_open", "scan_error", "vault_locked"];

pub fn kind_enabled(map: &std::collections::BTreeMap<String, bool>, kind: &str) -> bool {
    *map.get(kind).unwrap_or(&true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_default_on() {
        let m = Default::default();
        for k in KINDS {
            assert!(kind_enabled(&m, k), "{k} must default on");
        }
        let mut off = std::collections::BTreeMap::new();
        off.insert("wl_hit".to_string(), false);
        assert!(!kind_enabled(&off, "wl_hit"));
        assert!(kind_enabled(&off, "scan_error"));
    }

    #[test]
    fn filenames_are_header_safe() {
        assert_eq!(sanitize_filename("lil-unis_eligible.txt"), "lil-unis_eligible.txt");
        assert_eq!(
            sanitize_filename("ev\"il\r\n injection-x.png"),
            "ev_il___injection-x.png"
        );
        let long = "a".repeat(300);
        assert!(sanitize_filename(&long).len() == 96);
    }

    #[test]
    fn redact_never_leaves_a_token_shaped_string() {
        let token = "123456789:AAEhBO7xUbdBFn9LnP2KcPz5vI1xVfABCDEF";
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        assert!(!redact_token(&url).contains(token));
        assert!(redact_token(&url).contains("[redacted]"));
        // Bare token in free text (e.g. an echoed request body).
        let text = format!("error for token {token} while sending");
        assert!(!redact_token(&text).contains(token));
        // A colon followed by a short tail is not a token — untouched.
        assert_eq!(redact_token("ratio 3:1 ok"), "ratio 3:1 ok");
    }
}
