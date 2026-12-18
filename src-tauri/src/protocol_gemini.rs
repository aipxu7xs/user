use crate::protocol_client::{
  build_protocol_http_client, extract_markdown_media, format_reqwest_error, ProtocolOutcome,
  ProtocolReply, CHROME_UA, DirectUploadAttachment,
};
use crate::storage::GroupMediaAttachment;
use base64::Engine as _;
use reqwest::header::{
  HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, ORIGIN,
  REFERER, SET_COOKIE, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
const GEMINI_GENERATE_URL: &str =
  "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate";
const GEMINI_ROTATE_URL: &str = "https://accounts.google.com/RotateCookies";
const GEMINI_UPLOAD_URL: &str = "https://content-push.googleapis.com/upload";
const GEMINI_DEFAULT_BL: &str = "boq_assistant-bard-web-server_20250101.00_p0";
const GEMINI_ROTATED_COOKIE_FILE: &str = "gemini_rotated_cookie.json";
const GEMINI_AUTH_USER_FILE: &str = "gemini_auth_user.json";
const GEMINI_SESSION_TTL: Duration = Duration::from_secs(600);
const GEMINI_ROTATE_INTERVAL_SECS: u64 = 480;
const GEMINI_MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const GEMINI_429_BACKOFF_MS: u64 = 3_600_000;

static GEMINI_REQ_COUNTER: AtomicU64 = AtomicU64::new(100_000);
static GEMINI_SESSIONS: OnceLock<Mutex<HashMap<String, CachedGeminiSession>>> = OnceLock::new();
static GEMINI_KEEPALIVE_BACKOFF: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiRotateOutcome {
  Rotated(String),
  Unchanged,
  AuthFailed(String),
  RateLimited,
  TransientError(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGeminiRotatedCookie {
  psid_hash: String,
  secure_1psidts: String,
  updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGeminiAuthUser {
  psid_hash: String,
  auth_user: u32,
}

#[derive(Debug, Clone)]
pub struct GeminiSessionInfo {
  pub snlm0e: String,
  pub bl: String,
  pub fsid: String,
  pub email: Option<String>,
  pub display_name: Option<String>,
  pub avatar_url: Option<String>,
  pub cookie_header: String,
  pub auth_user: Option<u32>,
}

#[derive(Debug, Clone)]
struct CachedGeminiSession {
  cookie_fingerprint: String,
  proxy_key: String,
  auth_user: Option<u32>,
  info: GeminiSessionInfo,
  rotated_1psidts: Option<String>,
  last_rotate_ms: u64,
  fetched_at: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct GeminiParsedFrame {
  pub cid: Option<String>,
  pub rid: Option<String>,
  pub rcid: Option<String>,
  pub text: Option<String>,
  pub thought: Option<String>,
  pub media: Vec<GroupMediaAttachment>,
  pub auth_error: bool,
  pub rate_limited: bool,
  pub rpc_error_code: Option<i64>,
}

fn sessions_map() -> &'static Mutex<HashMap<String, CachedGeminiSession>> {
  GEMINI_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_secs_u64() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0)
}

fn now_ms_u64() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_millis() as u64)
    .unwrap_or(0)
}

pub fn invalidate_account_caches(account_uuid: &str) {
  let clean = account_uuid.trim();
  if clean.is_empty() {
    return;
  }
  if let Ok(mut guard) = sessions_map().lock() {
    guard.remove(clean);
  }
}

fn keepalive_backoff_map() -> &'static Mutex<HashMap<String, u64>> {
  GEMINI_KEEPALIVE_BACKOFF.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn is_keepalive_paused(account_uuid: &str) -> bool {
  let clean = account_uuid.trim();
  if clean.is_empty() {
    return false;
  }
  let now = now_ms_u64();
  keepalive_backoff_map()
    .lock()
    .ok()
    .and_then(|g| g.get(clean).copied())
    .is_some_and(|until| until == u64::MAX || now < until)
}

pub fn reset_keepalive_backoff(account_uuid: &str) {
  let clean = account_uuid.trim();
  if clean.is_empty() {
    return;
  }
  if let Ok(mut g) = keepalive_backoff_map().lock() {
    g.remove(clean);
  }
}

fn set_keepalive_pause(account_uuid: &str, until_ms: u64) {
  let clean = account_uuid.trim();
  if clean.is_empty() {
    return;
  }
  if let Ok(mut g) = keepalive_backoff_map().lock() {
    g.insert(clean.to_string(), until_ms);
  }
}

fn psid_hash(cookie_header: &str) -> Option<String> {
  let psid = extract_cookie_value(cookie_header, "__Secure-1PSID")?;
  let digest = Sha256::digest(psid.as_bytes());
  Some(format!("{digest:x}"))
}

fn load_persisted_rotated_1psidts(profile_dir: &Path, cookie_header: &str) -> Option<String> {
  let expected_hash = psid_hash(cookie_header)?;
  let raw = std::fs::read_to_string(profile_dir.join(GEMINI_ROTATED_COOKIE_FILE)).ok()?;
  let parsed: PersistedGeminiRotatedCookie = serde_json::from_str(&raw).ok()?;
  if parsed.psid_hash != expected_hash || parsed.secure_1psidts.trim().is_empty() {
    return None;
  }
  Some(parsed.secure_1psidts)
}

fn save_persisted_rotated_1psidts(
  profile_dir: &Path,
  cookie_header: &str,
  new_1psidts: &str,
) {
  let clean_ts = new_1psidts.trim();
  if clean_ts.is_empty() {
    return;
  }
  let Some(hash) = psid_hash(cookie_header) else {
    return;
  };
  if std::fs::create_dir_all(profile_dir).is_err() {
    return;
  }
  let payload = PersistedGeminiRotatedCookie {
    psid_hash: hash,
    secure_1psidts: clean_ts.to_string(),
    updated_at_ms: now_ms_u64(),
  };
  let Ok(serialized) = serde_json::to_string_pretty(&payload) else {
    return;
  };
  let final_path = profile_dir.join(GEMINI_ROTATED_COOKIE_FILE);
  let tmp_path = profile_dir.join(format!("{GEMINI_ROTATED_COOKIE_FILE}.tmp"));
  if std::fs::write(&tmp_path, serialized.as_bytes()).is_ok() {
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::rename(&tmp_path, &final_path);
  }
}

pub fn extract_auth_user_from_url(raw: &str) -> Option<u32> {
  let parsed = url::Url::parse(raw).ok()?;
  let mut segs = parsed.path_segments()?;
  if segs.next() == Some("u") {
    let idx = segs.next()?.parse::<u32>().ok()?;
    if idx > 0 {
      return Some(idx);
    }
  }
  None
}

fn gemini_app_url(auth_user: Option<u32>) -> String {
  match auth_user {
    Some(n) if n > 0 => format!("https://gemini.google.com/u/{n}/app"),
    _ => GEMINI_APP_URL.to_string(),
  }
}

fn gemini_generate_url(auth_user: Option<u32>) -> String {
  match auth_user {
    Some(n) if n > 0 => format!(
      "https://gemini.google.com/u/{n}/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate"
    ),
    _ => GEMINI_GENERATE_URL.to_string(),
  }
}

fn load_persisted_auth_user(profile_dir: &Path, cookie_header: &str) -> Option<u32> {
  let expected_hash = psid_hash(cookie_header)?;
  let raw = std::fs::read_to_string(profile_dir.join(GEMINI_AUTH_USER_FILE)).ok()?;
  let parsed: PersistedGeminiAuthUser = serde_json::from_str(&raw).ok()?;
  if parsed.psid_hash != expected_hash || parsed.auth_user == 0 {
    return None;
  }
  Some(parsed.auth_user)
}

pub fn save_persisted_auth_user_for_psid(
  profile_dir: &Path,
  psid_value: &str,
  auth_user: Option<u32>,
) {
  let final_path = profile_dir.join(GEMINI_AUTH_USER_FILE);
  let Some(idx) = auth_user.filter(|&n| n > 0) else {
    let _ = std::fs::remove_file(&final_path);
    return;
  };
  let clean_psid = psid_value.trim();
  if clean_psid.is_empty() {
    return;
  }
  if std::fs::create_dir_all(profile_dir).is_err() {
    return;
  }
  let digest = Sha256::digest(clean_psid.as_bytes());
  let payload = PersistedGeminiAuthUser {
    psid_hash: format!("{digest:x}"),
    auth_user: idx,
  };
  let Ok(serialized) = serde_json::to_string_pretty(&payload) else {
    return;
  };
  let tmp_path = profile_dir.join(format!("{GEMINI_AUTH_USER_FILE}.tmp"));
  if std::fs::write(&tmp_path, serialized.as_bytes()).is_ok() {
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::rename(&tmp_path, &final_path);
  }
}

pub fn clear_persisted_state(profile_dir: &Path, account_uuid: &str) {
  invalidate_account_caches(account_uuid);
  reset_keepalive_backoff(account_uuid);
  let _ = std::fs::remove_file(profile_dir.join(GEMINI_ROTATED_COOKIE_FILE));
}

pub fn effective_cookie_header(profile_dir: &Path, raw_cookie: &str) -> String {
  if let Some(persisted_ts) = load_persisted_rotated_1psidts(profile_dir, raw_cookie) {
    merge_rotated_cookie_header(raw_cookie, &persisted_ts)
  } else {
    raw_cookie.to_string()
  }
}

pub fn extract_cookie_value(cookie_header: &str, name: &str) -> Option<String> {
  for part in cookie_header.split(';') {
    let trimmed = part.trim();
    if let Some((k, v)) = trimmed.split_once('=') {
      if k.trim() == name {
        let val = v.trim().trim_matches('"').trim();
        if !val.is_empty() {
          return Some(val.to_string());
        }
      }
    }
  }
  None
}

pub fn has_gemini_auth_cookie(cookie_header: &str) -> bool {
  extract_cookie_value(cookie_header, "__Secure-1PSID").is_some()
}

pub fn merge_rotated_cookie_header(raw_cookie: &str, new_1psidts: &str) -> String {
  let clean_ts = new_1psidts.trim();
  if clean_ts.is_empty() {
    return raw_cookie.trim().to_string();
  }
  let mut parts: Vec<String> = Vec::new();
  let mut replaced = false;
  for seg in raw_cookie.split(';') {
    let t = seg.trim();
    if t.is_empty() {
      continue;
    }
    if let Some((k, _)) = t.split_once('=') {
      if k.trim() == "__Secure-1PSIDTS" {
        if !replaced {
          parts.push(format!("__Secure-1PSIDTS={clean_ts}"));
          replaced = true;
        }
        continue;
      }
    }
    parts.push(t.to_string());
  }
  if !replaced {
    parts.push(format!("__Secure-1PSIDTS={clean_ts}"));
  }
  parts.join("; ")
}

fn cookie_fingerprint(cookie_header: &str) -> String {
  let psid = extract_cookie_value(cookie_header, "__Secure-1PSID").unwrap_or_default();
  let psidts = extract_cookie_value(cookie_header, "__Secure-1PSIDTS").unwrap_or_default();
  let sapisid = extract_cookie_value(cookie_header, "SAPISID").unwrap_or_default();
  format!("{psid}|{psidts}|{sapisid}")
}

fn base_headers(cookie_header: &str, referer: &str) -> HeaderMap {
  let mut h = HeaderMap::new();
  h.insert(USER_AGENT, HeaderValue::from_static(CHROME_UA));
  h.insert(
    ACCEPT,
    HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
  );
  h.insert(
    ACCEPT_LANGUAGE,
    HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
  );
  if let Ok(v) = HeaderValue::from_str(referer) {
    h.insert(REFERER, v);
  }
  if let Ok(v) = HeaderValue::from_str(cookie_header) {
    h.insert(COOKIE, v);
  }
  h
}

pub fn extract_str_token(html: &str, key: &str) -> Option<String> {
  for quote_pair in [
    (format!("\"{key}\":\""), "\""),
    (format!("\\\"{key}\\\":\\\""), "\\\""),
    (format!("'{key}':'"), "'"),
  ] {
    if let Some(idx) = html.find(&quote_pair.0) {
      let rest = &html[idx + quote_pair.0.len()..];
      if let Some(end) = rest.find(quote_pair.1) {
        let val = rest[..end].trim();
        if !val.is_empty() && val.len() < 512 {
          return Some(val.to_string());
        }
      }
    }
  }
  None
}

pub fn extract_avatar_url(html: &str) -> Option<String> {
  let marker = "https://lh3.googleusercontent.com/";
  let mut offset = 0usize;
  while let Some(pos) = html[offset..].find(marker) {
    let start = offset + pos;
    let slice = &html[start..];
    let end = slice
      .find(|c: char| matches!(c, '"' | '\'' | '\\' | '<' | '>' | ' ' | '\n' | '\r' | ','))
      .unwrap_or(slice.len());
    let candidate = slice[..end].trim();
    if candidate.len() > marker.len() + 6 && candidate.len() < 400 {
      return Some(candidate.to_string());
    }
    offset = start + marker.len();
  }
  None
}

pub async fn rotate_cookies_detailed(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
) -> GeminiRotateOutcome {
  let client = match build_protocol_http_client(proxy_url, 20) {
    Ok(c) => c,
    Err(e) => return GeminiRotateOutcome::TransientError(e),
  };
  let mut h = HeaderMap::new();
  h.insert(USER_AGENT, HeaderValue::from_static(CHROME_UA));
  h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
  h.insert(
    ORIGIN,
    HeaderValue::from_static("https://accounts.google.com"),
  );
  h.insert(
    REFERER,
    HeaderValue::from_static("https://accounts.google.com/"),
  );
  if let Ok(v) = HeaderValue::from_str(cookie_header) {
    h.insert(COOKIE, v);
  }
  let resp = match client
    .post(GEMINI_ROTATE_URL)
    .headers(h)
    .body("[000,\"-0000000000000000000\"]")
    .send()
    .await
  {
    Ok(r) => r,
    Err(err) => return GeminiRotateOutcome::TransientError(format_reqwest_error(&err)),
  };
  let status = resp.status().as_u16();
  if status == 401 || status == 403 {
    return GeminiRotateOutcome::AuthFailed(
      "Gemini 登录态已失效，请在外部浏览器重新登录后导入最新 Cookie".to_string(),
    );
  }
  if status == 429 {
    return GeminiRotateOutcome::RateLimited;
  }
  if !(200..300).contains(&status) {
    return GeminiRotateOutcome::TransientError(format!("RotateCookies HTTP {status}"));
  }
  for val in resp.headers().get_all(SET_COOKIE) {
    if let Ok(raw) = val.to_str() {
      let first = raw.split(';').next().unwrap_or("").trim();
      if let Some((k, v)) = first.split_once('=') {
        if k.trim() == "__Secure-1PSIDTS" {
          let clean = v.trim();
          if !clean.is_empty() {
            return GeminiRotateOutcome::Rotated(clean.to_string());
          }
        }
      }
    }
  }
  GeminiRotateOutcome::Unchanged
}

pub async fn keepalive_rotate_once(
  profile_dir: &Path,
  account_uuid: &str,
  proxy_url: Option<&url::Url>,
  raw_cookie_header: &str,
) -> GeminiRotateOutcome {
  if !has_gemini_auth_cookie(raw_cookie_header) {
    invalidate_account_caches(account_uuid);
    set_keepalive_pause(account_uuid, u64::MAX);
    return GeminiRotateOutcome::AuthFailed(
      "缺少 __Secure-1PSID，停止自动保活".to_string(),
    );
  }
  let fp = cookie_fingerprint(raw_cookie_header);
  let mem_rotated = sessions_map().lock().ok().and_then(|g| {
    g.get(account_uuid)
      .filter(|entry| entry.cookie_fingerprint == fp)
      .and_then(|entry| entry.rotated_1psidts.clone())
  });
  let effective_cookie = if let Some(ref mem_ts) = mem_rotated {
    merge_rotated_cookie_header(raw_cookie_header, mem_ts)
  } else {
    effective_cookie_header(profile_dir, raw_cookie_header)
  };
  let now_ms = now_ms_u64();
  let outcome = rotate_cookies_detailed(proxy_url, &effective_cookie).await;
  match &outcome {
    GeminiRotateOutcome::Rotated(new_ts) => {
      save_persisted_rotated_1psidts(profile_dir, raw_cookie_header, new_ts);
      let next_cookie = merge_rotated_cookie_header(raw_cookie_header, new_ts);
      if let Ok(mut guard) = sessions_map().lock() {
        if let Some(cur) = guard.get_mut(account_uuid) {
          cur.rotated_1psidts = Some(new_ts.clone());
          cur.last_rotate_ms = now_ms;
          cur.info.cookie_header = next_cookie;
        }
      }
    }
    GeminiRotateOutcome::Unchanged => {
      if let Ok(mut guard) = sessions_map().lock() {
        if let Some(cur) = guard.get_mut(account_uuid) {
          cur.last_rotate_ms = now_ms;
        }
      }
    }
    GeminiRotateOutcome::AuthFailed(_) => {
      invalidate_account_caches(account_uuid);
      set_keepalive_pause(account_uuid, u64::MAX);
    }
    GeminiRotateOutcome::RateLimited => {
      set_keepalive_pause(account_uuid, now_ms.saturating_add(GEMINI_429_BACKOFF_MS));
    }
    GeminiRotateOutcome::TransientError(_) => {}
  }
  outcome
}

pub async fn resolve_session_info(
  profile_dir: &Path,
  account_uuid: &str,
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  force_refresh: bool,
) -> ProtocolOutcome<GeminiSessionInfo> {
  if !has_gemini_auth_cookie(cookie_header) {
    return ProtocolOutcome::NeedsAuth(
      "缺少 Gemini 登录 Cookie（需包含 __Secure-1PSID），请在外部浏览器登录 gemini.google.com 后导入 Cookie".to_string(),
    );
  }
  if force_refresh {
    reset_keepalive_backoff(account_uuid);
  }

  let fp = cookie_fingerprint(cookie_header);
  let proxy_key = proxy_url.map(|u| u.as_str().to_string()).unwrap_or_default();
  let auth_user = load_persisted_auth_user(profile_dir, cookie_header);
  let now_ms = now_ms_u64();

  let cached = if !force_refresh {
    sessions_map().lock().ok().and_then(|g| {
      g.get(account_uuid)
        .filter(|entry| {
          entry.cookie_fingerprint == fp
            && entry.proxy_key == proxy_key
            && entry.auth_user == auth_user
            && entry.fetched_at.elapsed() < GEMINI_SESSION_TTL
        })
        .cloned()
    })
  } else {
    None
  };

  if let Some(mut entry) = cached {
    let mut effective_cookie = if let Some(ref ts) = entry.rotated_1psidts {
      merge_rotated_cookie_header(cookie_header, ts)
    } else {
      effective_cookie_header(profile_dir, cookie_header)
    };
    if now_secs_u64().saturating_sub(entry.last_rotate_ms / 1000) >= GEMINI_ROTATE_INTERVAL_SECS {
      match rotate_cookies_detailed(proxy_url, &effective_cookie).await {
        GeminiRotateOutcome::Rotated(new_ts) => {
          save_persisted_rotated_1psidts(profile_dir, cookie_header, &new_ts);
          effective_cookie = merge_rotated_cookie_header(cookie_header, &new_ts);
          if let Ok(mut guard) = sessions_map().lock() {
            if let Some(cur) = guard.get_mut(account_uuid) {
              cur.rotated_1psidts = Some(new_ts);
              cur.last_rotate_ms = now_ms;
              cur.info.cookie_header = effective_cookie.clone();
            }
          }
        }
        GeminiRotateOutcome::AuthFailed(msg) => {
          invalidate_account_caches(account_uuid);
          set_keepalive_pause(account_uuid, u64::MAX);
          return ProtocolOutcome::NeedsAuth(msg);
        }
        GeminiRotateOutcome::RateLimited => {
          set_keepalive_pause(account_uuid, now_ms.saturating_add(GEMINI_429_BACKOFF_MS));
        }
        GeminiRotateOutcome::Unchanged | GeminiRotateOutcome::TransientError(_) => {
          if let Ok(mut guard) = sessions_map().lock() {
            if let Some(cur) = guard.get_mut(account_uuid) {
              cur.last_rotate_ms = now_ms;
            }
          }
        }
      }
    }
    entry.info.cookie_header = effective_cookie;
    return ProtocolOutcome::Ok(entry.info);
  }

  let mut effective_cookie = effective_cookie_header(profile_dir, cookie_header);
  match rotate_cookies_detailed(proxy_url, &effective_cookie).await {
    GeminiRotateOutcome::Rotated(new_ts) => {
      save_persisted_rotated_1psidts(profile_dir, cookie_header, &new_ts);
      effective_cookie = merge_rotated_cookie_header(cookie_header, &new_ts);
    }
    GeminiRotateOutcome::AuthFailed(msg) => {
      invalidate_account_caches(account_uuid);
      set_keepalive_pause(account_uuid, u64::MAX);
      return ProtocolOutcome::NeedsAuth(msg);
    }
    GeminiRotateOutcome::RateLimited => {
      set_keepalive_pause(account_uuid, now_ms.saturating_add(GEMINI_429_BACKOFF_MS));
    }
    GeminiRotateOutcome::Unchanged | GeminiRotateOutcome::TransientError(_) => {}
  }

  let client = match build_protocol_http_client(proxy_url, 25) {
    Ok(c) => c,
    Err(err) => return ProtocolOutcome::FallbackWebView(err),
  };

  let app_url = gemini_app_url(auth_user);
  let resp = match client
    .get(&app_url)
    .headers(base_headers(&effective_cookie, &app_url))
    .send()
    .await
  {
    Ok(r) => r,
    Err(err) => {
      return ProtocolOutcome::FallbackWebView(format!(
        "连接 Gemini 失败: {}",
        format_reqwest_error(&err)
      ));
    }
  };

  let status = resp.status().as_u16();
  let final_host = resp
    .url()
    .host_str()
    .map(|h| h.to_ascii_lowercase())
    .unwrap_or_default();

  if status == 401 || status == 403 || final_host.contains("accounts.google.com") {
    invalidate_account_caches(account_uuid);
    return ProtocolOutcome::NeedsAuth(
      "Gemini 登录态已失效或触发 Google 安全验证，请在外部浏览器重新登录后导入最新 Cookie"
        .to_string(),
    );
  }
  if status == 429 {
    return ProtocolOutcome::FallbackWebView(
      "Gemini 当前触发频控 (HTTP 429)，已熔断请求，请稍后再试或检查固定代理 IP".to_string(),
    );
  }
  if !(200..300).contains(&status) {
    return ProtocolOutcome::FallbackWebView(format!("访问 Gemini 页面失败 (HTTP {status})"));
  }

  let html = match resp.text().await {
    Ok(t) => t,
    Err(err) => {
      return ProtocolOutcome::FallbackWebView(format!("读取 Gemini 页面响应失败: {err}"));
    }
  };

  let Some(snlm0e) = extract_str_token(&html, "SNlM0e") else {
    invalidate_account_caches(account_uuid);
    return ProtocolOutcome::NeedsAuth(
      "未能提取 Gemini 会话令牌 (SNlM0e)，Cookie 可能已过期，请从外部浏览器重新导入".to_string(),
    );
  };

  let bl = extract_str_token(&html, "cfb2h").unwrap_or_else(|| GEMINI_DEFAULT_BL.to_string());
  let fsid = extract_str_token(&html, "FdrFJe").unwrap_or_default();
  let email = extract_str_token(&html, "oPEP7c").filter(|e| e.contains('@'));
  let display_name = email
    .as_deref()
    .and_then(|e| e.split('@').next())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(ToString::to_string);
  let avatar_url = extract_avatar_url(&html);

  let rotated_1psidts = extract_cookie_value(&effective_cookie, "__Secure-1PSIDTS");
  let info = GeminiSessionInfo {
    snlm0e,
    bl,
    fsid,
    email,
    display_name,
    avatar_url,
    cookie_header: effective_cookie,
    auth_user,
  };

  if let Ok(mut guard) = sessions_map().lock() {
    guard.insert(
      account_uuid.to_string(),
      CachedGeminiSession {
        cookie_fingerprint: fp,
        proxy_key,
        auth_user,
        info: info.clone(),
        rotated_1psidts,
        last_rotate_ms: now_ms,
        fetched_at: Instant::now(),
      },
    );
  }

  ProtocolOutcome::Ok(info)
}

pub fn parse_thread_state(thread_url: Option<&str>) -> (String, String, String) {
  let Some(raw) = thread_url.map(str::trim).filter(|s| !s.is_empty()) else {
    return (String::new(), String::new(), String::new());
  };
  let Some(rest) = raw.strip_prefix("gemini://") else {
    return (String::new(), String::new(), String::new());
  };
  let mut parts = rest.splitn(3, '/');
  let cid = parts.next().unwrap_or("").trim().to_string();
  let rid = parts.next().unwrap_or("").trim().to_string();
  let rcid = parts.next().unwrap_or("").trim().to_string();
  (cid, rid, rcid)
}

pub fn format_thread_state(cid: &str, rid: &str, rcid: &str) -> Option<String> {
  let c = cid.trim();
  let r = rid.trim();
  let rc = rcid.trim();
  if c.is_empty() && r.is_empty() && rc.is_empty() {
    return None;
  }
  Some(format!("gemini://{c}/{r}/{rc}"))
}

fn read_attachment_bytes(att: &DirectUploadAttachment) -> Result<Vec<u8>, String> {
  if !att.data_base64.trim().is_empty() {
    let raw_b64 = att
      .data_base64
      .trim()
      .split_once(',')
      .map(|(_, b)| b)
      .unwrap_or(att.data_base64.trim());
    let bytes = base64::engine::general_purpose::STANDARD
      .decode(raw_b64)
      .map_err(|e| format!("解码附件「{}」失败: {e}", att.name))?;
    if bytes.len() > GEMINI_MAX_UPLOAD_BYTES {
      return Err(format!("附件「{}」超过 25MB 上传限制", att.name));
    }
    return Ok(bytes);
  }
  if let Some(ref lp) = att.local_path {
    let bytes = std::fs::read(lp).map_err(|e| format!("读取附件「{}」失败: {e}", att.name))?;
    if bytes.len() > GEMINI_MAX_UPLOAD_BYTES {
      return Err(format!("附件「{}」超过 25MB 上传限制", att.name));
    }
    return Ok(bytes);
  }
  Err(format!("附件「{}」缺少二进制内容", att.name))
}

async fn upload_attachment(
  client: &reqwest::Client,
  cookie_header: &str,
  att: &DirectUploadAttachment,
) -> Result<(String, String), String> {
  let bytes = read_attachment_bytes(att)?;
  let boundary = format!("----DiehaoGeminiUpload{}", Uuid::new_v4().simple());
  let safe_name = att
    .name
    .replace('"', "_")
    .replace(['\r', '\n'], " ");
  let mime = if att.mime_type.trim().is_empty() {
    "application/octet-stream"
  } else {
    att.mime_type.trim()
  };

  let mut body = Vec::with_capacity(bytes.len() + 256);
  body.extend_from_slice(
    format!(
      "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n"
    )
    .as_bytes(),
  );
  body.extend_from_slice(&bytes);
  body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

  let mut h = HeaderMap::new();
  h.insert(USER_AGENT, HeaderValue::from_static(CHROME_UA));
  h.insert(
    HeaderName::from_static("push-id"),
    HeaderValue::from_static("feeds/mcudyrk2a4khkz"),
  );
  if let Ok(v) = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}")) {
    h.insert(CONTENT_TYPE, v);
  }
  if let Ok(v) = HeaderValue::from_str(cookie_header) {
    h.insert(COOKIE, v);
  }

  let resp = client
    .post(GEMINI_UPLOAD_URL)
    .headers(h)
    .body(body)
    .send()
    .await
    .map_err(|e| format!("上传附件「{}」到 Gemini 失败: {}", att.name, format_reqwest_error(&e)))?;
  let status = resp.status().as_u16();
  let txt = resp
    .text()
    .await
    .map_err(|e| format!("读取 Gemini 上传回执失败: {e}"))?;
  if !(200..300).contains(&status) {
    return Err(format!("Gemini 附件上传失败 (HTTP {status})"));
  }
  let file_id = txt.trim().to_string();
  if file_id.is_empty() {
    return Err(format!("Gemini 未返回附件「{}」的文件凭证", att.name));
  }
  Ok((file_id, att.name.clone()))
}

fn clean_gemini_reply_text(raw: &str) -> String {
  let mut out = Vec::new();
  for line in raw.lines() {
    let trimmed = line.trim();
    if trimmed.starts_with("http://googleusercontent.com/image_collection/")
      || trimmed.starts_with("https://googleusercontent.com/image_collection/")
    {
      continue;
    }
    out.push(line);
  }
  out.join("\n").trim().to_string()
}

pub fn parse_stream_generate_frames(raw: &str) -> GeminiParsedFrame {
  let mut parsed = GeminiParsedFrame::default();
  let stripped = raw.trim_start();
  let body = stripped.strip_prefix(")]}'").unwrap_or(stripped);

  for line in body.lines() {
    let t = line.trim();
    if !t.starts_with('[') {
      continue;
    }
    let Ok(val) = serde_json::from_str::<Value>(t) else {
      continue;
    };
    let Some(items) = val.as_array() else {
      continue;
    };
    for item in items {
      let Some(arr) = item.as_array() else {
        continue;
      };
      let tag = arr.first().and_then(Value::as_str).unwrap_or("");
      if tag == "er" || tag == "err" {
        if let Some(code) = arr.get(4).and_then(Value::as_i64) {
          parsed.rpc_error_code = Some(code);
          if matches!(code, 1013 | 1037 | 1050 | 1052) {
            parsed.auth_error = true;
          } else if code == 429 || code == 1060 {
            parsed.rate_limited = true;
          }
        }
        continue;
      }
      if tag != "wrb.fr" {
        continue;
      }
      if let Some(code) = arr
        .get(5)
        .and_then(|v| v.as_array())
        .and_then(|codes| codes.first())
        .and_then(Value::as_i64)
      {
        parsed.rpc_error_code = Some(code);
        if matches!(code, 1013 | 1037 | 1050 | 1052) {
          parsed.auth_error = true;
        } else if code == 429 || code == 1060 {
          parsed.rate_limited = true;
        }
      }
      let Some(inner_str) = arr.get(2).and_then(Value::as_str) else {
        continue;
      };
      let Ok(inner) = serde_json::from_str::<Value>(inner_str) else {
        continue;
      };
      if let Some(meta_arr) = inner.get(1).and_then(Value::as_array) {
        if let Some(cid) = meta_arr.first().and_then(Value::as_str).filter(|s| !s.is_empty()) {
          parsed.cid = Some(cid.to_string());
        }
        if let Some(rid) = meta_arr.get(1).and_then(Value::as_str).filter(|s| !s.is_empty()) {
          parsed.rid = Some(rid.to_string());
        }
      }
      let Some(cand) = inner
        .get(4)
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(Value::as_array)
      else {
        continue;
      };
      if let Some(rcid) = cand.first().and_then(Value::as_str).filter(|s| !s.is_empty()) {
        parsed.rcid = Some(rcid.to_string());
      }
      if let Some(raw_txt) = cand
        .get(1)
        .and_then(Value::as_array)
        .and_then(|t_arr| t_arr.first())
        .and_then(Value::as_str)
      {
        let cleaned = clean_gemini_reply_text(raw_txt);
        if !cleaned.is_empty() {
          parsed.text = Some(cleaned);
        }
      }
      if let Some(thought) = cand
        .get(37)
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
      {
        parsed.thought = Some(thought.to_string());
      }
      if let Some(media_slot) = cand.get(12).and_then(Value::as_array) {
        if let Some(gen_imgs) = media_slot
          .get(7)
          .and_then(Value::as_array)
          .and_then(|a| a.first())
          .and_then(Value::as_array)
        {
          for img in gen_imgs {
            let url = img
              .get(0)
              .and_then(Value::as_array)
              .and_then(|a| a.get(3))
              .and_then(Value::as_array)
              .and_then(|a| a.get(3))
              .and_then(Value::as_str)
              .map(str::trim)
              .filter(|u| u.starts_with("https://"));
            if let Some(u) = url {
              if !parsed.media.iter().any(|m| m.url == u) {
                parsed.media.push(GroupMediaAttachment {
                  kind: "image".to_string(),
                  url: u.to_string(),
                  mime_type: Some("image/png".to_string()),
                  name: None,
                  local_path: None,
                  text_preview: None,
                  size_bytes: None,
                  sync_blob_sha256: None,
                });
              }
            }
          }
        }
        if let Some(web_imgs) = media_slot.get(1).and_then(Value::as_array) {
          for img in web_imgs {
            let url = img
              .get(0)
              .and_then(Value::as_array)
              .and_then(|a| a.first())
              .and_then(Value::as_str)
              .map(str::trim)
              .filter(|u| u.starts_with("https://"));
            if let Some(u) = url {
              if !parsed.media.iter().any(|m| m.url == u) {
                parsed.media.push(GroupMediaAttachment {
                  kind: "image".to_string(),
                  url: u.to_string(),
                  mime_type: None,
                  name: None,
                  local_path: None,
                  text_preview: None,
                  size_bytes: None,
                  sync_blob_sha256: None,
                });
              }
            }
          }
        }
      }
    }
  }
  parsed
}

pub async fn send_and_stream_reply(
  profile_dir: &Path,
  account_uuid: &str,
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  prompt: &str,
  attachments: &[DirectUploadAttachment],
  bound_thread_url: Option<&str>,
  progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> ProtocolOutcome<ProtocolReply> {
  let session = match resolve_session_info(profile_dir, account_uuid, proxy_url, cookie_header, false).await {
    ProtocolOutcome::Ok(s) => s,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval {
      partial_text,
      thread_url,
      approval,
    } => {
      return ProtocolOutcome::NeedsApproval {
        partial_text,
        thread_url,
        approval,
      };
    }
  };

  let client = match build_protocol_http_client(proxy_url, 150) {
    Ok(c) => c,
    Err(err) => return ProtocolOutcome::FallbackWebView(err),
  };

  let mut text_blocks = Vec::new();
  let mut uploaded_files: Vec<(String, String)> = Vec::new();
  for att in attachments {
    if let Some(ref ext) = att.extracted_text {
      let clean = ext.trim();
      if !clean.is_empty() {
        text_blocks.push(format!("[附件 {} 内容]\n{}", att.name, clean));
        continue;
      }
    }
    match upload_attachment(&client, &session.cookie_header, att).await {
      Ok(pair) => uploaded_files.push(pair),
      Err(err) => return ProtocolOutcome::FallbackWebView(err),
    }
  }

  let effective_prompt = if text_blocks.is_empty() {
    prompt.to_string()
  } else if prompt.trim().is_empty() {
    text_blocks.join("\n\n")
  } else {
    format!("{}\n\n{}", prompt.trim(), text_blocks.join("\n\n"))
  };

  let (cid, rid, rcid) = parse_thread_state(bound_thread_url);
  let msg_slot = if uploaded_files.is_empty() {
    json!([effective_prompt])
  } else {
    let files_val: Vec<Value> = uploaded_files
      .iter()
      .map(|(fid, name)| json!([[fid, 1], name]))
      .collect();
    json!([effective_prompt, 0, null, files_val])
  };
  let inner_payload = json!([msg_slot, null, [cid, rid, rcid]]).to_string();
  let f_req = json!([null, inner_payload]).to_string();

  let req_id = GEMINI_REQ_COUNTER.fetch_add(100_000, Ordering::Relaxed) % 9_000_000 + 100_000;
  let generate_url = gemini_generate_url(session.auth_user);
  let mut url = match url::Url::parse(&generate_url) {
    Ok(u) => u,
    Err(e) => return ProtocolOutcome::FallbackWebView(format!("Gemini 接口地址无效: {e}")),
  };
  {
    let mut qp = url.query_pairs_mut();
    qp.append_pair("bl", &session.bl);
    if !session.fsid.is_empty() {
      qp.append_pair("f.sid", &session.fsid);
    }
    qp.append_pair("_reqid", &req_id.to_string());
    qp.append_pair("rt", "c");
  }

  let form_body = url::form_urlencoded::Serializer::new(String::new())
    .append_pair("at", &session.snlm0e)
    .append_pair("f.req", &f_req)
    .finish();

  let mut h = HeaderMap::new();
  h.insert(USER_AGENT, HeaderValue::from_static(CHROME_UA));
  h.insert(
    CONTENT_TYPE,
    HeaderValue::from_static("application/x-www-form-urlencoded;charset=UTF-8"),
  );
  h.insert(
    ORIGIN,
    HeaderValue::from_static("https://gemini.google.com"),
  );
  h.insert(REFERER, HeaderValue::from_static("https://gemini.google.com/"));
  h.insert(
    HeaderName::from_static("x-same-domain"),
    HeaderValue::from_static("1"),
  );
  if let Ok(v) = HeaderValue::from_str(&session.cookie_header) {
    h.insert(COOKIE, v);
  }

  let mut resp = match client.post(url).headers(h).body(form_body).send().await {
    Ok(r) => r,
    Err(err) => {
      return ProtocolOutcome::FallbackWebView(format!(
        "发送 Gemini 请求失败: {}",
        format_reqwest_error(&err)
      ));
    }
  };

  let status = resp.status().as_u16();
  let final_host = resp
    .url()
    .host_str()
    .map(|x| x.to_ascii_lowercase())
    .unwrap_or_default();
  if status == 401 || status == 403 || final_host.contains("accounts.google.com") {
    invalidate_account_caches(account_uuid);
    return ProtocolOutcome::NeedsAuth(
      "Gemini 登录态已失效，请在外部浏览器重新登录并导入最新 Cookie".to_string(),
    );
  }
  if status == 429 {
    return ProtocolOutcome::FallbackWebView(
      "Gemini 触发限流 (HTTP 429)，已自动停止重试，请稍后再试".to_string(),
    );
  }
  if !(200..300).contains(&status) {
    return ProtocolOutcome::FallbackWebView(format!("Gemini 接口返回异常状态 HTTP {status}"));
  }

  let mut full_raw = String::new();
  let mut last_emitted = String::new();
  loop {
    let chunk = match resp.chunk().await {
      Ok(Some(c)) => c,
      Ok(None) => break,
      Err(err) => {
        return ProtocolOutcome::FallbackWebView(format!(
          "接收 Gemini 流式响应中断: {}",
          format_reqwest_error(&err)
        ));
      }
    };
    full_raw.push_str(&String::from_utf8_lossy(&chunk));
    let cur = parse_stream_generate_frames(&full_raw);
    if cur.auth_error {
      invalidate_account_caches(account_uuid);
      return ProtocolOutcome::NeedsAuth(
        "Gemini 返回认证异常（会话已过期），请从外部浏览器重新导入 Cookie".to_string(),
      );
    }
    if cur.rate_limited {
      return ProtocolOutcome::FallbackWebView(
        "Gemini 触发账号或 IP 限流，已熔断停止，请稍后再试".to_string(),
      );
    }
    if let Some(ref txt) = cur.text {
      if txt != &last_emitted {
        last_emitted = txt.clone();
        if let Some(ref tx) = progress_tx {
          let _ = tx.send(last_emitted.clone());
        }
      }
    }
  }

  let final_parsed = parse_stream_generate_frames(&full_raw);
  if final_parsed.auth_error {
    invalidate_account_caches(account_uuid);
    return ProtocolOutcome::NeedsAuth(
      "Gemini 返回认证失效，请重新导入 Cookie".to_string(),
    );
  }
  if final_parsed.rate_limited {
    return ProtocolOutcome::FallbackWebView(
      "Gemini 当前限流中，请稍后再试".to_string(),
    );
  }
  let final_text = final_parsed
    .text
    .or(final_parsed.thought)
    .unwrap_or_default();
  if final_text.trim().is_empty() && final_parsed.media.is_empty() {
    if let Some(code) = final_parsed.rpc_error_code {
      return ProtocolOutcome::FallbackWebView(format!("Gemini 返回服务错误码 {code}"));
    }
    return ProtocolOutcome::FallbackWebView(
      "Gemini 未返回有效内容，请检查代理或重新导入 Cookie".to_string(),
    );
  }

  let mut media = final_parsed.media;
  let md_media = extract_markdown_media(&final_text);
  for m in md_media {
    if !media.iter().any(|existing| existing.url == m.url) {
      media.push(m);
    }
  }

  let thread_url = format_thread_state(
    final_parsed.cid.as_deref().unwrap_or(&cid),
    final_parsed.rid.as_deref().unwrap_or(&rid),
    final_parsed.rcid.as_deref().unwrap_or(&rcid),
  );

  ProtocolOutcome::Ok(ProtocolReply {
    text: final_text,
    media,
    thread_url,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn cookie_detection_and_rotation_merge_work() {
    assert!(!has_gemini_auth_cookie("SID=abc; HSID=def"));
    let base = "__Secure-1PSID=psid_123; __Secure-1PSIDTS=old_ts; NID=999";
    assert!(has_gemini_auth_cookie(base));
    let merged = merge_rotated_cookie_header(base, "new_ts_456");
    assert_eq!(
      extract_cookie_value(&merged, "__Secure-1PSIDTS").as_deref(),
      Some("new_ts_456")
    );
    assert_eq!(
      extract_cookie_value(&merged, "__Secure-1PSID").as_deref(),
      Some("psid_123")
    );
    assert_eq!(
      extract_cookie_value(&merged, "NID").as_deref(),
      Some("999")
    );
  }

  #[test]
  fn html_session_token_and_email_extraction_work() {
    let html = r#"<script>window.WIZ_global_data = {"SNlM0e":"AJv123456:999","cfb2h":"boq_assistant-bard-web-server_20260101.00_p0","FdrFJe":"-1234567890","oPEP7c":"tester@gmail.com"};</script><img src="https://lh3.googleusercontent.com/a/ACg8ocAvatar123=s64-c">"#;
    assert_eq!(extract_str_token(html, "SNlM0e").as_deref(), Some("AJv123456:999"));
    assert_eq!(
      extract_str_token(html, "cfb2h").as_deref(),
      Some("boq_assistant-bard-web-server_20260101.00_p0")
    );
    assert_eq!(extract_str_token(html, "FdrFJe").as_deref(), Some("-1234567890"));
    assert_eq!(extract_str_token(html, "oPEP7c").as_deref(), Some("tester@gmail.com"));
    assert_eq!(
      extract_avatar_url(html).as_deref(),
      Some("https://lh3.googleusercontent.com/a/ACg8ocAvatar123=s64-c")
    );
  }

  #[test]
  fn thread_state_roundtrip_and_stream_frame_parsing_work() {
    let url = format_thread_state("c_abc", "r_def", "rc_ghi").unwrap();
    assert_eq!(url, "gemini://c_abc/r_def/rc_ghi");
    assert_eq!(
      parse_thread_state(Some(&url)),
      ("c_abc".to_string(), "r_def".to_string(), "rc_ghi".to_string())
    );

    let inner = json!([
      null,
      ["c_abc", "r_def"],
      null,
      null,
      [[
        "rc_ghi",
        ["你好，我是 Gemini！\nhttp://googleusercontent.com/image_collection/12345"],
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        [null, null, null, null, null, null, null, [[[[null, null, null, [null, null, null, "https://lh3.googleusercontent.com/gg/GEN123"]]]]]]
      ]]
    ])
    .to_string();
    let frame = format!(")]}}'\n123\n{}\n", json!([["wrb.fr", null, inner]]).to_string());
    let parsed = parse_stream_generate_frames(&frame);
    assert_eq!(parsed.cid.as_deref(), Some("c_abc"));
    assert_eq!(parsed.rid.as_deref(), Some("r_def"));
    assert_eq!(parsed.rcid.as_deref(), Some("rc_ghi"));
    assert_eq!(parsed.text.as_deref(), Some("你好，我是 Gemini！"));
    assert_eq!(parsed.media.len(), 1);
    assert_eq!(parsed.media[0].url, "https://lh3.googleusercontent.com/gg/GEN123");
  }

  #[test]
  fn persisted_rotated_cookie_matches_psid_and_backoff_works() {
    let dir = std::env::temp_dir().join(format!("gemini_keepalive_test_{}", Uuid::new_v4().simple()));
    let uid = "acc-gemini-test-1";
    let base = "__Secure-1PSID=psid_alpha; __Secure-1PSIDTS=old_ts_0; NID=123";
    save_persisted_rotated_1psidts(&dir, base, "rotated_ts_1");
    let restored = effective_cookie_header(&dir, base);
    assert_eq!(
      extract_cookie_value(&restored, "__Secure-1PSIDTS").as_deref(),
      Some("rotated_ts_1")
    );

    let different_login = "__Secure-1PSID=psid_beta; __Secure-1PSIDTS=fresh_ts_2";
    let not_overwritten = effective_cookie_header(&dir, different_login);
    assert_eq!(
      extract_cookie_value(&not_overwritten, "__Secure-1PSIDTS").as_deref(),
      Some("fresh_ts_2")
    );

    set_keepalive_pause(uid, u64::MAX);
    assert!(is_keepalive_paused(uid));
    clear_persisted_state(&dir, uid);
    assert!(!is_keepalive_paused(uid));
    assert!(!dir.join(GEMINI_ROTATED_COOKIE_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
  }
}

#[cfg(desktop)]
pub mod desktop_browser_login {
  use super::extract_auth_user_from_url;
  use futures_util::{SinkExt, StreamExt};
  use rusqlite::{Connection, OpenFlags};
  use serde::{Deserialize, Serialize};
  use serde_json::{json, Value};
  use sha2::{Digest, Sha256};
  use std::collections::{HashMap, HashSet};
  use std::path::{Path, PathBuf};
  use std::time::{Duration, SystemTime, UNIX_EPOCH};
  use tokio_tungstenite::tungstenite::Message;
  use url::Url;
  use uuid::Uuid;

  pub const GEMINI_BROWSER_LOGIN_URL: &str =
    "https://accounts.google.com/AccountChooser?continue=https%3A%2F%2Fgemini.google.com%2Fapp";

  const CHROME_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;
  const DEFAULT_CDP_PORT: u16 = 9222;

  #[derive(Debug, Clone)]
  pub struct CapturedGeminiBrowserCookies {
    pub cookies_json: String,
    pub psid: String,
    pub auth_user: Option<u32>,
  }

  #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
  enum BrowserEngine {
    Chromium,
    Firefox,
  }

  #[derive(Debug, Clone, PartialEq, Eq, Hash)]
  struct BrowserSpec {
    id: &'static str,
    display_name: &'static str,
    engine: BrowserEngine,
    user_data_dir: PathBuf,
    #[cfg(target_os = "macos")]
    keychain_service: &'static str,
    #[cfg(target_os = "macos")]
    keychain_account: &'static str,
  }

  #[derive(Debug, Clone)]
  struct MonitoredProfile {
    browser: BrowserSpec,
    profile_dir: PathBuf,
    history_path: PathBuf,
    cookies_path: PathBuf,
    history_sig: Option<(u64, u128)>,
    cookies_sig: Option<(u64, u128)>,
    baseline_visit_us: i64,
    baseline_cookie_us: i64,
    matched: bool,
    matched_auth_user: Option<u32>,
  }

  struct TempSqliteDir {
    dir: PathBuf,
  }

  impl Drop for TempSqliteDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.dir);
    }
  }

  fn copy_sqlite_with_sidecars(src: &Path) -> Result<(TempSqliteDir, PathBuf), String> {
    if !src.is_file() {
      return Err("SQLite 文件不存在".to_string());
    }
    let dir = std::env::temp_dir().join(format!("diehao_gemini_db_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let file_name = src
      .file_name()
      .and_then(|s| s.to_str())
      .unwrap_or("db.sqlite");
    let dst = dir.join(file_name);
    std::fs::copy(src, &dst).map_err(|e| format!("复制浏览器数据库失败: {e}"))?;
    for suffix in ["-wal", "-shm"] {
      let mut sidecar_os = src.as_os_str().to_os_string();
      sidecar_os.push(suffix);
      let sidecar_src = PathBuf::from(sidecar_os);
      if sidecar_src.is_file() {
        let mut sidecar_dst_os = dst.as_os_str().to_os_string();
        sidecar_dst_os.push(suffix);
        let _ = std::fs::copy(&sidecar_src, PathBuf::from(sidecar_dst_os));
      }
    }
    Ok((TempSqliteDir { dir }, dst))
  }

  fn open_sqlite_readonly_copy(src: &Path) -> Result<(TempSqliteDir, Connection), String> {
    let (guard, copy_path) = copy_sqlite_with_sidecars(src)?;
    let conn = Connection::open_with_flags(
      &copy_path,
      OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开浏览器数据库失败: {e}"))?;
    Ok((guard, conn))
  }

  fn file_with_wal_sig(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mut total_len = meta.len();
    let mut max_mtime = meta
      .modified()
      .ok()
      .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
      .map(|d| d.as_nanos())
      .unwrap_or(0);
    for suffix in ["-wal", "-journal"] {
      let mut sidecar_os = path.as_os_str().to_os_string();
      sidecar_os.push(suffix);
      if let Ok(wmeta) = std::fs::metadata(PathBuf::from(sidecar_os)) {
        total_len = total_len.saturating_add(wmeta.len());
        let wm = wmeta
          .modified()
          .ok()
          .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
          .map(|d| d.as_nanos())
          .unwrap_or(0);
        if wm > max_mtime {
          max_mtime = wm;
        }
      }
    }
    Some((total_len, max_mtime))
  }

  fn now_unix_us() -> i64 {
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|d| d.as_micros() as i64)
      .unwrap_or(0)
  }

  fn unix_us_to_chrome_us(unix_us: i64) -> i64 {
    unix_us.saturating_add(CHROME_EPOCH_OFFSET_SECS.saturating_mul(1_000_000))
  }

  fn chrome_us_to_unix_secs(chrome_us: i64) -> f64 {
    if chrome_us <= 0 {
      return 0.0;
    }
    let secs = (chrome_us / 1_000_000).saturating_sub(CHROME_EPOCH_OFFSET_SECS);
    if secs > 0 {
      secs as f64
    } else {
      0.0
    }
  }

  fn host_matches(domain: &str, host: &str) -> bool {
    let d = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    let h = host.trim().trim_start_matches('.').to_ascii_lowercase();
    d == h || d.ends_with(&format!(".{h}"))
  }

  fn is_gemini_page_url(raw: &str) -> bool {
    Url::parse(raw)
      .ok()
      .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("gemini.google.com")))
      .unwrap_or(false)
  }

  fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
      std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
      std::env::var_os("HOME").map(PathBuf::from)
    }
  }

  fn detect_default_browser_hint() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
      let home = user_home_dir()?;
      let plist = home.join(
        "Library/Preferences/com.apple.LaunchServices/com.apple.launchservices.secure.plist",
      );
      if !plist.is_file() {
        return None;
      }
      let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&plist)
        .output()
        .ok()?;
      if !out.status.success() {
        return None;
      }
      let val: Value = serde_json::from_slice(&out.stdout).ok()?;
      let handlers = val.get("LSHandlers")?.as_array()?;
      for scheme in ["https", "http"] {
        for h in handlers {
          if h
            .get("LSHandlerURLScheme")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
          {
            if let Some(role) = h
              .get("LSHandlerRoleAll")
              .and_then(Value::as_str)
              .map(|s| s.trim().to_ascii_lowercase())
              .filter(|s| !s.is_empty())
            {
              return Some(role);
            }
          }
        }
      }
      None
    }
    #[cfg(windows)]
    {
      use std::os::windows::process::CommandExt;
      const CREATE_NO_WINDOW: u32 = 0x0800_0000;
      let out = std::process::Command::new("reg")
        .args([
          "query",
          r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
          "/v",
          "ProgId",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
      if !out.status.success() {
        return None;
      }
      let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
      if text.contains("chrome") {
        Some("chrome".to_string())
      } else if text.contains("msedge") || text.contains("edge") {
        Some("edge".to_string())
      } else if text.contains("brave") {
        Some("brave".to_string())
      } else if text.contains("vivaldi") {
        Some("vivaldi".to_string())
      } else if text.contains("firefox") {
        Some("firefox".to_string())
      } else {
        None
      }
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
      let out = std::process::Command::new("xdg-settings")
        .args(["get", "default-web-browser"])
        .output()
        .ok()?;
      if !out.status.success() {
        return None;
      }
      let raw = String::from_utf8_lossy(&out.stdout)
        .trim()
        .to_ascii_lowercase();
      if raw.is_empty() {
        None
      } else {
        Some(raw)
      }
    }
  }

  fn browser_matches_default(spec: &BrowserSpec, default_hint: &str) -> bool {
    let h = default_hint.to_ascii_lowercase();
    match spec.id {
      "chrome" => h.contains("com.google.chrome") && !h.contains("beta") && !h.contains("canary")
        || h == "chrome"
        || h.contains("google-chrome"),
      "chrome-beta" => h.contains("chrome.beta") || h.contains("chrome-beta"),
      "chrome-canary" => h.contains("chrome.canary") || h.contains("chrome-canary"),
      "edge" => h.contains("edge"),
      "brave" => h.contains("brave"),
      "arc" => h.contains("thebrowser") || h.contains("arc"),
      "vivaldi" => h.contains("vivaldi"),
      "chromium" => h.contains("chromium"),
      "firefox" => h.contains("firefox"),
      _ => false,
    }
  }

  fn discover_installed_browsers() -> Vec<BrowserSpec> {
    let mut specs = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = user_home_dir() {
      let app_support = home.join("Library/Application Support");
      let candidates = [
        BrowserSpec {
          id: "chrome",
          display_name: "Google Chrome",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Google/Chrome"),
          keychain_service: "Chrome Safe Storage",
          keychain_account: "Chrome",
        },
        BrowserSpec {
          id: "chrome-beta",
          display_name: "Google Chrome Beta",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Google/Chrome Beta"),
          keychain_service: "Chrome Safe Storage",
          keychain_account: "Chrome",
        },
        BrowserSpec {
          id: "chrome-canary",
          display_name: "Google Chrome Canary",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Google/Chrome Canary"),
          keychain_service: "Chrome Canary Safe Storage",
          keychain_account: "Chrome Canary",
        },
        BrowserSpec {
          id: "edge",
          display_name: "Microsoft Edge",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Microsoft Edge"),
          keychain_service: "Microsoft Edge Safe Storage",
          keychain_account: "Microsoft Edge",
        },
        BrowserSpec {
          id: "brave",
          display_name: "Brave Browser",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("BraveSoftware/Brave-Browser"),
          keychain_service: "Brave Safe Storage",
          keychain_account: "Brave",
        },
        BrowserSpec {
          id: "arc",
          display_name: "Arc",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Arc/User Data"),
          keychain_service: "Arc Safe Storage",
          keychain_account: "Arc",
        },
        BrowserSpec {
          id: "vivaldi",
          display_name: "Vivaldi",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Vivaldi"),
          keychain_service: "Vivaldi Safe Storage",
          keychain_account: "Vivaldi",
        },
        BrowserSpec {
          id: "chromium",
          display_name: "Chromium",
          engine: BrowserEngine::Chromium,
          user_data_dir: app_support.join("Chromium"),
          keychain_service: "Chromium Safe Storage",
          keychain_account: "Chromium",
        },
        BrowserSpec {
          id: "firefox",
          display_name: "Firefox",
          engine: BrowserEngine::Firefox,
          user_data_dir: app_support.join("Firefox/Profiles"),
          keychain_service: "",
          keychain_account: "",
        },
      ];
      for item in candidates {
        if item.user_data_dir.is_dir() {
          specs.push(item);
        }
      }
    }

    #[cfg(windows)]
    {
      if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        for (id, display_name, rel) in [
          ("chrome", "Google Chrome", r"Google\Chrome\User Data"),
          ("edge", "Microsoft Edge", r"Microsoft\Edge\User Data"),
          ("brave", "Brave Browser", r"BraveSoftware\Brave-Browser\User Data"),
          ("vivaldi", "Vivaldi", r"Vivaldi\User Data"),
        ] {
          let dir = base.join(rel);
          if dir.is_dir() {
            specs.push(BrowserSpec {
              id,
              display_name,
              engine: BrowserEngine::Chromium,
              user_data_dir: dir,
            });
          }
        }
      }
      if let Ok(roaming) = std::env::var("APPDATA") {
        let dir = PathBuf::from(roaming).join(r"Mozilla\Firefox\Profiles");
        if dir.is_dir() {
          specs.push(BrowserSpec {
            id: "firefox",
            display_name: "Firefox",
            engine: BrowserEngine::Firefox,
            user_data_dir: dir,
          });
        }
      }
    }

    #[cfg(all(not(target_os = "macos"), not(windows)))]
    if let Some(home) = user_home_dir() {
      let cfg = home.join(".config");
      for (id, display_name, engine, dir) in [
        ("chrome", "Google Chrome", BrowserEngine::Chromium, cfg.join("google-chrome")),
        ("edge", "Microsoft Edge", BrowserEngine::Chromium, cfg.join("microsoft-edge")),
        ("brave", "Brave Browser", BrowserEngine::Chromium, cfg.join("BraveSoftware/Brave-Browser")),
        ("chromium", "Chromium", BrowserEngine::Chromium, cfg.join("chromium")),
        ("firefox", "Firefox", BrowserEngine::Firefox, home.join(".mozilla/firefox")),
      ] {
        if dir.is_dir() {
          specs.push(BrowserSpec {
            id,
            display_name,
            engine,
            user_data_dir: dir,
          });
        }
      }
    }

    if let Some(hint) = detect_default_browser_hint() {
      specs.sort_by_key(|s| if browser_matches_default(s, &hint) { 0u8 } else { 1u8 });
    }
    specs
  }

  fn resolve_chromium_cookies_path(profile_dir: &Path) -> Option<PathBuf> {
    let network = profile_dir.join("Network").join("Cookies");
    if network.is_file() {
      return Some(network);
    }
    let direct = profile_dir.join("Cookies");
    if direct.is_file() {
      return Some(direct);
    }
    None
  }

  fn discover_profiles_for_browser(spec: &BrowserSpec) -> Vec<(PathBuf, PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&spec.user_data_dir) else {
      return out;
    };
    for entry in entries.flatten() {
      let path = entry.path();
      if !path.is_dir() {
        continue;
      }
      match spec.engine {
        BrowserEngine::Chromium => {
          let name = entry.file_name().to_string_lossy().to_string();
          if name != "Default" && !name.starts_with("Profile ") {
            continue;
          }
          let history_path = path.join("History");
          let Some(cookies_path) = resolve_chromium_cookies_path(&path) else {
            continue;
          };
          out.push((path, history_path, cookies_path));
        }
        BrowserEngine::Firefox => {
          let cookies_path = path.join("cookies.sqlite");
          if !cookies_path.is_file() {
            continue;
          }
          let history_path = path.join("places.sqlite");
          out.push((path, history_path, cookies_path));
        }
      }
    }
    out
  }

  fn query_latest_gemini_visit(
    engine: BrowserEngine,
    history_path: &Path,
  ) -> Option<(i64, String)> {
    let (_guard, conn) = open_sqlite_readonly_copy(history_path).ok()?;
    let sql = match engine {
      BrowserEngine::Chromium => {
        "SELECT last_visit_time, url FROM urls WHERE url LIKE 'https://gemini.google.com/%' ORDER BY last_visit_time DESC LIMIT 1"
      }
      BrowserEngine::Firefox => {
        "SELECT last_visit_date, url FROM moz_places WHERE url LIKE 'https://gemini.google.com/%' AND last_visit_date IS NOT NULL ORDER BY last_visit_date DESC LIMIT 1"
      }
    };
    conn
      .query_row(sql, [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
      .ok()
  }

  fn query_latest_google_cookie_ts(engine: BrowserEngine, cookies_path: &Path) -> Option<i64> {
    let (_guard, conn) = open_sqlite_readonly_copy(cookies_path).ok()?;
    let sql = match engine {
      BrowserEngine::Chromium => {
        "SELECT MAX(CASE WHEN last_access_utc > creation_utc THEN last_access_utc ELSE creation_utc END) FROM cookies WHERE host_key LIKE '%google.com' AND name IN ('__Secure-1PSID', '__Secure-1PSIDTS', '__Secure-1PSIDCC')"
      }
      BrowserEngine::Firefox => {
        "SELECT MAX(CASE WHEN lastAccessed > creationTime THEN lastAccessed ELSE creationTime END) FROM moz_cookies WHERE host LIKE '%google.com' AND name IN ('__Secure-1PSID', '__Secure-1PSIDTS', '__Secure-1PSIDCC')"
      }
    };
    conn
      .query_row(sql, [], |row| row.get::<_, Option<i64>>(0))
      .ok()
      .flatten()
  }

  #[cfg(target_os = "macos")]
  mod macos_crypto {
    const K_CC_PBKDF2: u32 = 2;
    const K_CC_PRF_HMAC_ALG_SHA1: u32 = 1;
    const K_CC_DECRYPT: u32 = 1;
    const K_CC_ALGORITHM_AES: u32 = 0;
    const K_CC_OPTION_PKCS7_PADDING: u32 = 0x0001;
    const K_CC_SUCCESS: i32 = 0;

    extern "C" {
      fn CCKeyDerivationPBKDF(
        algorithm: u32,
        password: *const u8,
        password_len: usize,
        salt: *const u8,
        salt_len: usize,
        prf: u32,
        rounds: u32,
        derived_key: *mut u8,
        derived_key_len: usize,
      ) -> i32;

      fn CCCrypt(
        op: u32,
        alg: u32,
        options: u32,
        key: *const u8,
        key_length: usize,
        iv: *const u8,
        data_in: *const u8,
        data_in_length: usize,
        data_out: *mut u8,
        data_out_available: usize,
        data_out_moved: *mut usize,
      ) -> i32;
    }

    pub fn derive_chrome_key(password: &[u8]) -> Result<[u8; 16], String> {
      let salt = b"saltysalt";
      let mut key = [0u8; 16];
      let rc = unsafe {
        CCKeyDerivationPBKDF(
          K_CC_PBKDF2,
          password.as_ptr(),
          password.len(),
          salt.as_ptr(),
          salt.len(),
          K_CC_PRF_HMAC_ALG_SHA1,
          1003,
          key.as_mut_ptr(),
          key.len(),
        )
      };
      if rc != K_CC_SUCCESS {
        return Err(format!("派生浏览器密钥失败 (rc={rc})"));
      }
      Ok(key)
    }

    pub fn decrypt_aes128_cbc(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
      let iv = [0x20u8; 16];
      let mut out = vec![0u8; ciphertext.len() + 32];
      let mut out_len: usize = 0;
      let rc = unsafe {
        CCCrypt(
          K_CC_DECRYPT,
          K_CC_ALGORITHM_AES,
          K_CC_OPTION_PKCS7_PADDING,
          key.as_ptr(),
          key.len(),
          iv.as_ptr(),
          ciphertext.as_ptr(),
          ciphertext.len(),
          out.as_mut_ptr(),
          out.len(),
          &mut out_len,
        )
      };
      if rc != K_CC_SUCCESS {
        return Err(format!("解密浏览器 Cookie 失败 (rc={rc})"));
      }
      out.truncate(out_len);
      Ok(out)
    }

    pub fn read_keychain_secret(service: &str, account: &str, display_name: &str) -> Result<String, String> {
      let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-w", "-s", service, "-a", account])
        .output()
        .map_err(|e| format!("调用 macOS 钥匙串失败: {e}"))?;
      if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("User interaction is not allowed") || stderr.contains("canceled") || stderr.contains("denied") {
          return Err(format!(
            "未获得 {display_name} 钥匙串访问权限，请在系统弹窗点击「允许」后重试，或点击下方「手动粘贴 Cookie」"
          ));
        }
        return Err(format!(
          "读取 {display_name} 钥匙串密钥失败，请允许访问「{service}」后重试，或点击下方「手动粘贴 Cookie」"
        ));
      }
      let secret = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();
      if secret.is_empty() {
        return Err(format!("未找到 {display_name} 钥匙串密钥"));
      }
      Ok(secret)
    }
  }

  #[cfg(windows)]
  mod windows_crypto {
    use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
    use base64::Engine as _;
    use serde_json::Value;
    use std::ffi::c_void;
    use std::path::Path;

    #[repr(C)]
    struct DataBlob {
      cb_data: u32,
      pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
      fn CryptUnprotectData(
        p_data_in: *mut DataBlob,
        ppsz_data_descr: *mut *mut u16,
        p_optional_entropy: *mut DataBlob,
        pv_reserved: *mut c_void,
        p_prompt_struct: *mut c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
      ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
      fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub fn load_chromium_master_key(user_data_dir: &Path, display_name: &str) -> Result<[u8; 32], String> {
      let local_state = user_data_dir.join("Local State");
      let raw = std::fs::read_to_string(&local_state)
        .map_err(|e| format!("读取 {display_name} Local State 失败: {e}"))?;
      let json_val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 {display_name} Local State 失败: {e}"))?;
      let enc_b64 = json_val
        .get("os_crypt")
        .and_then(|o| o.get("encrypted_key"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("未在 {display_name} 配置中找到 Cookie 加密密钥"))?;
      let decoded = base64::engine::general_purpose::STANDARD
        .decode(enc_b64)
        .map_err(|e| format!("解码 {display_name} 密钥失败: {e}"))?;
      if decoded.len() <= 5 || &decoded[..5] != b"DPAPI" {
        return Err(format!("{display_name} 密钥格式不受支持，请使用手动粘贴 Cookie"));
      }
      let mut enc_bytes = decoded[5..].to_vec();
      let mut in_blob = DataBlob {
        cb_data: enc_bytes.len() as u32,
        pb_data: enc_bytes.as_mut_ptr(),
      };
      let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
      };
      let ok = unsafe {
        CryptUnprotectData(
          &mut in_blob,
          std::ptr::null_mut(),
          std::ptr::null_mut(),
          std::ptr::null_mut(),
          std::ptr::null_mut(),
          0,
          &mut out_blob,
        )
      };
      if ok == 0 || out_blob.pb_data.is_null() {
        return Err(format!("解密 {display_name} DPAPI 密钥失败，请使用手动粘贴 Cookie"));
      }
      let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
      let res = if slice.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(slice);
        Ok(key)
      } else {
        Err(format!("{display_name} 主密钥长度异常"))
      };
      unsafe {
        let _ = LocalFree(out_blob.pb_data as *mut c_void);
      }
      res
    }

    pub fn decrypt_aes256_gcm(key: &[u8; 32], encrypted: &[u8]) -> Result<Vec<u8>, String> {
      if encrypted.len() < 3 + 12 + 16 {
        return Err("密文长度不足".to_string());
      }
      let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "初始化解密器失败".to_string())?;
      let nonce = Nonce::from_slice(&encrypted[3..15]);
      cipher
        .decrypt(nonce, &encrypted[15..])
        .map_err(|_| "解密 Cookie 密文失败".to_string())
    }
  }

  fn strip_chrome_domain_hash_prefix<'a>(
    decrypted: &'a [u8],
    host_key: &str,
    db_version: i64,
  ) -> &'a [u8] {
    if decrypted.len() >= 32 {
      let expected = Sha256::digest(host_key.as_bytes());
      if decrypted[..32] == expected[..] {
        return &decrypted[32..];
      }
      if db_version >= 24
        && std::str::from_utf8(decrypted).is_err()
        && std::str::from_utf8(&decrypted[32..]).is_ok()
      {
        return &decrypted[32..];
      }
    }
    decrypted
  }

  fn chromium_samesite_str(v: i64) -> Option<String> {
    match v {
      0 => Some("no_restriction".to_string()),
      1 => Some("lax".to_string()),
      2 => Some("strict".to_string()),
      _ => None,
    }
  }

  fn serialize_cookies_if_valid(
    cookies: Vec<CdpCookie>,
    auth_user: Option<u32>,
  ) -> Result<Option<CapturedGeminiBrowserCookies>, String> {
    let now_secs = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|d| d.as_secs() as i64)
      .unwrap_or(0);
    let filtered: Vec<&CdpCookie> = cookies
      .iter()
      .filter(|c| {
        !c.name.trim().is_empty()
          && !c.value.trim().is_empty()
          && (c.expires <= 0.0 || (c.expires as i64) > now_secs)
          && (host_matches(&c.domain, "google.com") || host_matches(&c.domain, "gemini.google.com"))
      })
      .collect();

    let Some(psid) = filtered
      .iter()
      .find(|c| c.name == "__Secure-1PSID" && !c.value.trim().is_empty())
      .map(|c| c.value.trim().to_string())
    else {
      return Ok(None);
    };

    let out: Vec<Value> = filtered
      .into_iter()
      .map(|c| {
        let mut obj = serde_json::Map::new();
        obj.insert("name".to_string(), Value::String(c.name.clone()));
        obj.insert("value".to_string(), Value::String(c.value.clone()));
        obj.insert("domain".to_string(), Value::String(c.domain.clone()));
        obj.insert(
          "path".to_string(),
          Value::String(if c.path.is_empty() { "/".to_string() } else { c.path.clone() }),
        );
        obj.insert("httpOnly".to_string(), Value::Bool(c.http_only));
        obj.insert("secure".to_string(), Value::Bool(c.secure));
        obj.insert(
          "hostOnly".to_string(),
          Value::Bool(!c.domain.starts_with('.')),
        );
        if c.expires > 0.0 {
          obj.insert("expirationDate".to_string(), json!(c.expires));
        }
        if let Some(ref ss) = c.same_site {
          obj.insert("sameSite".to_string(), Value::String(ss.clone()));
        }
        Value::Object(obj)
      })
      .collect();

    let cookies_json =
      serde_json::to_string(&out).map_err(|e| format!("序列化 Gemini Cookie 失败: {e}"))?;
    Ok(Some(CapturedGeminiBrowserCookies {
      cookies_json,
      psid,
      auth_user,
    }))
  }

  #[derive(Debug, Deserialize)]
  struct RawCdpTarget {
    #[serde(default)]
    id: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: Option<String>,
  }

  #[derive(Debug, Deserialize)]
  struct CdpVersion {
    #[serde(rename = "webSocketDebuggerUrl", default)]
    web_socket_debugger_url: String,
  }

  #[derive(Debug, Deserialize, Serialize)]
  struct CdpCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    #[serde(default)]
    expires: f64,
    #[serde(rename = "httpOnly", default)]
    http_only: bool,
    #[serde(default)]
    secure: bool,
    #[serde(rename = "sameSite", default)]
    same_site: Option<String>,
  }

  async fn send_cdp_command(ws_url: &str, method: &str, params: Value) -> Result<Value, String> {
    let (mut ws, _) = tokio::time::timeout(
      Duration::from_secs(3),
      tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .map_err(|_| "连接浏览器 CDP 超时".to_string())?
    .map_err(|e| format!("连接浏览器 CDP 失败: {e}"))?;

    let req = json!({ "id": 1, "method": method, "params": params });
    ws.send(Message::Text(req.to_string().into()))
      .await
      .map_err(|e| format!("发送 CDP 指令失败: {e}"))?;

    let result = tokio::time::timeout(Duration::from_secs(4), async {
      while let Some(msg) = ws.next().await {
        let msg = msg.map_err(|e| format!("读取 CDP 响应失败: {e}"))?;
        let text = match msg {
          Message::Text(t) => t.to_string(),
          Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
          Message::Close(_) => return Err("CDP 连接已关闭".to_string()),
          _ => continue,
        };
        let parsed: Value = serde_json::from_str(&text)
          .map_err(|e| format!("解析 CDP 响应失败: {e}"))?;
        if parsed.get("id").and_then(Value::as_i64) == Some(1) {
          if let Some(err) = parsed.get("error") {
            let msg = err
              .get("message")
              .and_then(Value::as_str)
              .unwrap_or("未知 CDP 错误");
            return Err(format!("CDP 错误: {msg}"));
          }
          return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
        }
      }
      Err("未收到 CDP 响应".to_string())
    })
    .await
    .map_err(|_| "等待 CDP 响应超时".to_string())??;

    let _ = ws.close(None).await;
    Ok(result)
  }

  pub fn cookies_json_has_psidts(raw: &str) -> bool {
    let Ok(arr) = serde_json::from_str::<Vec<Value>>(raw) else {
      return false;
    };
    arr.iter().any(|item| {
      item.get("name").and_then(Value::as_str) == Some("__Secure-1PSIDTS")
        && item
          .get("value")
          .and_then(Value::as_str)
          .is_some_and(|v| !v.trim().is_empty())
    })
  }

  pub struct SystemBrowserLoginMonitor {
    profiles: Vec<MonitoredProfile>,
    cdp_baseline_tabs: HashSet<String>,
    cdp_available: bool,
    #[cfg(target_os = "macos")]
    macos_keys: HashMap<String, Result<[u8; 16], String>>,
    #[cfg(windows)]
    windows_keys: HashMap<String, Result<[u8; 32], String>>,
  }

  impl SystemBrowserLoginMonitor {
    pub async fn capture_baseline() -> Self {
      let now_u = now_unix_us();
      let now_c = unix_us_to_chrome_us(now_u);
      let mut profiles = Vec::new();

      for browser in discover_installed_browsers() {
        for (profile_dir, history_path, cookies_path) in discover_profiles_for_browser(&browser) {
          let history_sig = file_with_wal_sig(&history_path);
          let cookies_sig = file_with_wal_sig(&cookies_path);
          let fallback_ts = match browser.engine {
            BrowserEngine::Chromium => now_c,
            BrowserEngine::Firefox => now_u,
          };
          let baseline_visit_us = query_latest_gemini_visit(browser.engine, &history_path)
            .map(|(ts, _)| ts.max(fallback_ts.saturating_sub(2_000_000)))
            .unwrap_or(fallback_ts);
          let baseline_cookie_us = query_latest_google_cookie_ts(browser.engine, &cookies_path)
            .map(|ts| ts.max(fallback_ts.saturating_sub(2_000_000)))
            .unwrap_or(fallback_ts);
          profiles.push(MonitoredProfile {
            browser: browser.clone(),
            profile_dir,
            history_path,
            cookies_path,
            history_sig,
            cookies_sig,
            baseline_visit_us,
            baseline_cookie_us,
            matched: false,
            matched_auth_user: None,
          });
        }
      }

      let mut cdp_baseline_tabs = HashSet::new();
      let mut cdp_available = false;
      if let Ok(client) = crate::platform::new_reqwest_client_builder()
        .no_proxy()
        .timeout(Duration::from_millis(300))
        .build()
      {
        if let Ok(resp) = client
          .get(format!("http://127.0.0.1:{DEFAULT_CDP_PORT}/json/list"))
          .send()
          .await
        {
          if resp.status().is_success() {
            cdp_available = true;
            if let Ok(targets) = resp.json::<Vec<RawCdpTarget>>().await {
              for t in targets {
                if t.r#type == "page" && is_gemini_page_url(&t.url) {
                  cdp_baseline_tabs.insert(format!("{}|{}", t.id, t.url));
                }
              }
            }
          }
        }
      }

      Self {
        profiles,
        cdp_baseline_tabs,
        cdp_available,
        #[cfg(target_os = "macos")]
        macos_keys: HashMap::new(),
        #[cfg(windows)]
        windows_keys: HashMap::new(),
      }
    }

    pub fn has_monitorable_browsers(&self) -> bool {
      !self.profiles.is_empty() || self.cdp_available
    }

    async fn poll_local_cdp(&self) -> Result<Option<CapturedGeminiBrowserCookies>, String> {
      if !self.cdp_available {
        return Ok(None);
      }
      let client = crate::platform::new_reqwest_client_builder()
        .no_proxy()
        .timeout(Duration::from_millis(500))
        .build()
        .map_err(|e| format!("初始化本地调试客户端失败: {e}"))?;
      let list_resp = match client
        .get(format!("http://127.0.0.1:{DEFAULT_CDP_PORT}/json/list"))
        .send()
        .await
      {
        Ok(r) if r.status().is_success() => r,
        _ => return Ok(None),
      };
      let targets: Vec<RawCdpTarget> = list_resp.json().await.unwrap_or_default();
      let new_gemini = targets.iter().find(|t| {
        t.r#type == "page"
          && is_gemini_page_url(&t.url)
          && !self.cdp_baseline_tabs.contains(&format!("{}|{}", t.id, t.url))
      });
      let Some(target) = new_gemini else {
        return Ok(None);
      };
      let auth_user = extract_auth_user_from_url(&target.url);

      let mut raw_cookies: Option<Vec<CdpCookie>> = None;
      if let Ok(ver_resp) = client
        .get(format!("http://127.0.0.1:{DEFAULT_CDP_PORT}/json/version"))
        .send()
        .await
      {
        if let Ok(ver) = ver_resp.json::<CdpVersion>().await {
          if !ver.web_socket_debugger_url.trim().is_empty() {
            if let Ok(res) =
              send_cdp_command(&ver.web_socket_debugger_url, "Storage.getCookies", json!({})).await
            {
              if let Some(arr) = res.get("cookies") {
                if let Ok(list) = serde_json::from_value::<Vec<CdpCookie>>(arr.clone()) {
                  raw_cookies = Some(list);
                }
              }
            }
          }
        }
      }
      if raw_cookies.is_none() {
        if let Some(ws_url) = target.web_socket_debugger_url.as_deref() {
          if let Ok(res) = send_cdp_command(ws_url, "Network.getAllCookies", json!({})).await {
            if let Some(arr) = res.get("cookies") {
              if let Ok(list) = serde_json::from_value::<Vec<CdpCookie>>(arr.clone()) {
                raw_cookies = Some(list);
              }
            }
          }
        }
      }
      match raw_cookies {
        Some(list) => serialize_cookies_if_valid(list, auth_user),
        None => Ok(None),
      }
    }

    fn read_profile_cookies(
      &mut self,
      idx: usize,
    ) -> Result<Option<CapturedGeminiBrowserCookies>, String> {
      let browser = self.profiles[idx].browser.clone();
      let cookies_path = self.profiles[idx].cookies_path.clone();
      let auth_user = self.profiles[idx].matched_auth_user;

      match browser.engine {
        BrowserEngine::Firefox => {
          let (_guard, conn) = open_sqlite_readonly_copy(&cookies_path)?;
          let mut stmt = conn
            .prepare(
              "SELECT host, name, value, path, expiry, isHttpOnly, isSecure, sameSite FROM moz_cookies WHERE host LIKE '%google.com'",
            )
            .map_err(|e| format!("查询 Firefox Cookie 失败: {e}"))?;
          let rows = stmt
            .query_map([], |row| {
              let host: String = row.get(0)?;
              let name: String = row.get(1)?;
              let value: String = row.get(2)?;
              let path: String = row.get(3)?;
              let expiry: i64 = row.get(4)?;
              let is_http_only: i64 = row.get(5)?;
              let is_secure: i64 = row.get(6)?;
              let same_site: i64 = row.get(7).unwrap_or(0);
              Ok(CdpCookie {
                name,
                value,
                domain: host,
                path,
                expires: if expiry > 0 { expiry as f64 } else { 0.0 },
                http_only: is_http_only != 0,
                secure: is_secure != 0,
                same_site: chromium_samesite_str(same_site),
              })
            })
            .map_err(|e| format!("读取 Firefox Cookie 失败: {e}"))?;
          let mut list = Vec::new();
          for item in rows.flatten() {
            list.push(item);
          }
          serialize_cookies_if_valid(list, auth_user)
        }
        BrowserEngine::Chromium => {
          let (_guard, conn) = open_sqlite_readonly_copy(&cookies_path)?;
          let db_version: i64 = conn
            .query_row("SELECT value FROM meta WHERE key='version'", [], |row| {
              let raw: String = row.get(0)?;
              Ok(raw.parse::<i64>().unwrap_or(0))
            })
            .unwrap_or(0);

          let mut stmt = conn
            .prepare(
              "SELECT host_key, name, value, encrypted_value, path, expires_utc, is_httponly, is_secure, samesite FROM cookies WHERE host_key LIKE '%google.com'",
            )
            .map_err(|e| format!("查询 {} Cookie 失败: {e}", browser.display_name))?;

          struct RawRow {
            host_key: String,
            name: String,
            value: String,
            encrypted_value: Vec<u8>,
            path: String,
            expires_utc: i64,
            is_httponly: i64,
            is_secure: i64,
            samesite: i64,
          }

          let raw_rows: Vec<RawRow> = stmt
            .query_map([], |row| {
              Ok(RawRow {
                host_key: row.get(0)?,
                name: row.get(1)?,
                value: row.get(2)?,
                encrypted_value: row.get(3)?,
                path: row.get(4)?,
                expires_utc: row.get(5)?,
                is_httponly: row.get(6)?,
                is_secure: row.get(7)?,
                samesite: row.get(8).unwrap_or(-1),
              })
            })
            .map_err(|e| format!("读取 {} Cookie 失败: {e}", browser.display_name))?
            .flatten()
            .collect();

          let needs_decrypt = raw_rows
            .iter()
            .any(|r| r.value.is_empty() && !r.encrypted_value.is_empty());

          #[cfg(target_os = "macos")]
          let mac_key: Option<[u8; 16]> = if needs_decrypt {
            let cache_key = format!("{}|{}", browser.keychain_service, browser.keychain_account);
            if !self.macos_keys.contains_key(&cache_key) {
              let res = macos_crypto::read_keychain_secret(
                browser.keychain_service,
                browser.keychain_account,
                browser.display_name,
              )
              .and_then(|s| macos_crypto::derive_chrome_key(s.as_bytes()));
              self.macos_keys.insert(cache_key.clone(), res);
            }
            match self.macos_keys.get(&cache_key) {
              Some(Ok(k)) => Some(*k),
              Some(Err(e)) => return Err(e.clone()),
              None => None,
            }
          } else {
            None
          };

          #[cfg(windows)]
          let win_key: Option<[u8; 32]> = if needs_decrypt {
            let cache_key = browser.user_data_dir.to_string_lossy().to_string();
            if !self.windows_keys.contains_key(&cache_key) {
              let res = windows_crypto::load_chromium_master_key(
                &browser.user_data_dir,
                browser.display_name,
              );
              self.windows_keys.insert(cache_key.clone(), res);
            }
            match self.windows_keys.get(&cache_key) {
              Some(Ok(k)) => Some(*k),
              Some(Err(e)) => return Err(e.clone()),
              None => None,
            }
          } else {
            None
          };

          let mut list = Vec::new();
          let mut saw_v20_app_bound = false;
          for r in raw_rows {
            let final_value = if !r.value.is_empty() {
              r.value
            } else if !r.encrypted_value.is_empty() {
              if r.encrypted_value.starts_with(b"v20") {
                saw_v20_app_bound = true;
                continue;
              }
              #[cfg(target_os = "macos")]
              {
                let Some(key) = mac_key.as_ref() else {
                  continue;
                };
                if r.encrypted_value.len() <= 3
                  || (!r.encrypted_value.starts_with(b"v10") && !r.encrypted_value.starts_with(b"v11"))
                {
                  continue;
                }
                let Ok(plain) = macos_crypto::decrypt_aes128_cbc(key, &r.encrypted_value[3..]) else {
                  continue;
                };
                let stripped = strip_chrome_domain_hash_prefix(&plain, &r.host_key, db_version);
                match String::from_utf8(stripped.to_vec()) {
                  Ok(s) => s,
                  Err(_) => continue,
                }
              }
              #[cfg(windows)]
              {
                let Some(key) = win_key.as_ref() else {
                  continue;
                };
                if !r.encrypted_value.starts_with(b"v10") && !r.encrypted_value.starts_with(b"v11") {
                  continue;
                }
                let Ok(plain) = windows_crypto::decrypt_aes256_gcm(key, &r.encrypted_value) else {
                  continue;
                };
                let stripped = strip_chrome_domain_hash_prefix(&plain, &r.host_key, db_version);
                match String::from_utf8(stripped.to_vec()) {
                  Ok(s) => s,
                  Err(_) => continue,
                }
              }
              #[cfg(all(not(target_os = "macos"), not(windows)))]
              {
                let _ = db_version;
                continue;
              }
            } else {
              continue;
            };

            if final_value.trim().is_empty() {
              continue;
            }
            list.push(CdpCookie {
              name: r.name,
              value: final_value,
              domain: r.host_key,
              path: r.path,
              expires: chrome_us_to_unix_secs(r.expires_utc),
              http_only: r.is_httponly != 0,
              secure: r.is_secure != 0,
              same_site: chromium_samesite_str(r.samesite),
            });
          }

          if saw_v20_app_bound && list.iter().all(|c| c.name != "__Secure-1PSID") {
            return Err(format!(
              "{} 启用了系统应用绑定加密 (v20)，无法直接从磁盘解密 Cookie，请点击下方「手动粘贴 Cookie」导入",
              browser.display_name
            ));
          }
          #[cfg(all(not(target_os = "macos"), not(windows)))]
          if needs_decrypt && list.iter().all(|c| c.name != "__Secure-1PSID") {
            return Err(format!(
              "当前 Linux 环境暂不支持自动解密 {} 加密 Cookie，请使用 Firefox 或点击下方「手动粘贴 Cookie」导入",
              browser.display_name
            ));
          }

          serialize_cookies_if_valid(list, auth_user)
        }
      }
    }

    pub async fn poll(&mut self) -> Result<Option<CapturedGeminiBrowserCookies>, String> {
      if let Ok(Some(captured)) = self.poll_local_cdp().await {
        return Ok(Some(captured));
      }

      let count = self.profiles.len();
      let mut last_fatal_err: Option<String> = None;

      for idx in 0..count {
        let mut newly_matched = false;
        let cur_history_sig = file_with_wal_sig(&self.profiles[idx].history_path);
        if cur_history_sig != self.profiles[idx].history_sig {
          self.profiles[idx].history_sig = cur_history_sig;
          if let Some((visit_us, url)) =
            query_latest_gemini_visit(self.profiles[idx].browser.engine, &self.profiles[idx].history_path)
          {
            if visit_us > self.profiles[idx].baseline_visit_us {
              self.profiles[idx].baseline_visit_us = visit_us;
              self.profiles[idx].matched = true;
              self.profiles[idx].matched_auth_user = extract_auth_user_from_url(&url);
              newly_matched = true;
            }
          }
        }

        let cur_cookies_sig = file_with_wal_sig(&self.profiles[idx].cookies_path);
        let cookies_changed = cur_cookies_sig != self.profiles[idx].cookies_sig;
        if cookies_changed {
          self.profiles[idx].cookies_sig = cur_cookies_sig;
          if !self.profiles[idx].matched {
            if let Some(cookie_us) = query_latest_google_cookie_ts(
              self.profiles[idx].browser.engine,
              &self.profiles[idx].cookies_path,
            ) {
              if cookie_us > self.profiles[idx].baseline_cookie_us {
                self.profiles[idx].baseline_cookie_us = cookie_us;
                self.profiles[idx].matched = true;
                newly_matched = true;
              }
            }
          }
        }

        if self.profiles[idx].matched && (newly_matched || cookies_changed || self.profiles[idx].profile_dir.exists()) {
          match self.read_profile_cookies(idx) {
            Ok(Some(captured)) => return Ok(Some(captured)),
            Ok(None) => {}
            Err(err) => {
              last_fatal_err = Some(err);
              self.profiles[idx].matched = false;
            }
          }
        }
      }

      if let Some(err) = last_fatal_err {
        return Err(err);
      }
      Ok(None)
    }
  }
}
