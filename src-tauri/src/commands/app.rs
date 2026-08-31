//! App-level odds and ends: storage locations and image proxying.

use crate::mcp::config::Settings;
use serde::Serialize;
use anyhow::Result;
use tauri::Manager;

#[derive(Clone, Serialize)]
pub struct StoragePaths {
    config_dir: String,
    settings_path: String,
    sqlite_db: String,
    message_index: String,
    docs_dir: String,
    docs_index: String,
    skills_dir: String,
}

/// Return the resolved filesystem paths for every place Nebula writes data on
/// this machine. Surfaced in Settings → Long-term Memory → Storage locations.
#[tauri::command]
pub async fn get_storage_paths(app: tauri::AppHandle) -> Result<StoragePaths, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let memory = config_dir.join("memory");
    Ok(StoragePaths {
        config_dir: config_dir.to_string_lossy().into_owned(),
        settings_path: config_dir.join("settings.json").to_string_lossy().into_owned(),
        sqlite_db: config_dir.join("nebula.db").to_string_lossy().into_owned(),
        message_index: config_dir
            .join("fulltext_index")
            .to_string_lossy()
            .into_owned(),
        docs_dir: memory.join("docs").to_string_lossy().into_owned(),
        docs_index: memory.join("docs_index").to_string_lossy().into_owned(),
        skills_dir: config_dir.join("skills").to_string_lossy().into_owned(),
    })
}

/// Fetches a remote image through the backend so the renderer never connects to
/// the remote host directly (no IP/cookie leak) and arbitrary outbound requests
/// are impossible (anti-exfiltration). The CSP keeps `img-src` at `'self' data:`;
/// this returns a base64 `data:` URI the webview can render.
///
/// Security controls: the URL must pass `image_url_allowed` against the
/// configured allowlist (https-only, host + optional path prefix), every
/// redirect hop is re-validated against the same allowlist, the response must
/// be `image/*`, and the payload is capped.
#[tauri::command]
pub async fn fetch_proxied_image(app: tauri::AppHandle, url: String) -> Result<String, String> {
    use base64::Engine;

    const MAX_BYTES: u64 = 10 * 1024 * 1024;

    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);
    let allowlist = settings.image_proxy_allowlist;

    if !crate::mcp::config::image_url_allowed(&url, &allowlist) {
        return Err(format!("Image not allowed by proxy allowlist: {}", url));
    }

    // Re-validate the destination on every redirect hop: a 3xx must not be able
    // to bounce the fetch to a non-allowlisted host (SSRF / exfiltration).
    let redirect_allowlist = allowlist.clone();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 5 {
                attempt.error("too many redirects")
            } else if crate::mcp::config::image_url_allowed(attempt.url().as_str(), &redirect_allowlist) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Image fetch failed: HTTP {}", resp.status()));
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !content_type.starts_with("image/") {
        return Err(format!(
            "Refusing to proxy non-image content (content-type: {})",
            if content_type.is_empty() { "unknown" } else { &content_type }
        ));
    }

    if let Some(len) = resp.content_length() {
        if len > MAX_BYTES {
            return Err("Image exceeds 10 MB proxy limit".to_string());
        }
    }

    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Image exceeds 10 MB proxy limit".to_string());
    }

    let mime = content_type
        .split(';')
        .next()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{};base64,{}", mime, encoded))
}
