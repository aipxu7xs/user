use crate::protocol_client::{
  build_protocol_http_client, extract_markdown_media, fetch_media_as_data_url, ProtocolOutcome,
  ProtocolReply,
};
use crate::storage::{GroupMediaAttachment, QuotaDetail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::{
  client::IntoClientRequest, http::HeaderValue, Message,
};
use uuid::Uuid;

const CUE_WEB_ORIGIN: &str = "https://cue.im";
const CUE_API_ORIGIN: &str = "https://api.manus.im";
const CUE_WS_URL: &str = "wss://api.manus.im/socket.io/";
const CUE_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 本地读不到 Cookie / Token 时的提示文案。
///
/// 这类失败**不代表**登录已失效：调用方必须保留原有的 `authState`，
/// 不能据此调用 `apply_logged_out_state`（见 cue-fix-a）。
pub const CUE_LOCAL_READ_FAILED_HINT: &str = "读取本地登录态失败，请重试或重启应用";

/// 判断一条 `NeedsAuth` 文案是否真的来自服务端判定。
///
/// 只有服务端明确返回 HTTP 401/403、`unauthenticated` / `permission_denied`，
/// 或 Socket.IO 44 鉴权拒绝，才算登录失效；本地空读一律不算。
pub fn is_server_auth_rejection(message: &str) -> bool {
  let msg = message.trim();
  if msg.is_empty() {
    return false;
  }
  const SERVER_MARKERS: [&str; 5] = [
    "HTTP 401",
    "HTTP 403",
    "unauthenticated",
    "permission_denied",
    "鉴权失败",
  ];
  SERVER_MARKERS.iter().any(|marker| msg.contains(marker))
}

/// 只解析 Cookie header 里的 Cookie 名字（诊断日志用，绝不返回值）。
pub fn cookie_names_from_header(cookie_header: &str) -> Vec<String> {
  cookie_header
    .split(';')
    .filter_map(|part| part.split_once('=').map(|(name, _)| name.trim().to_string()))
    .filter(|name| !name.is_empty())
    .collect()
}

/// 诊断用摘要：Cookie 枚数 / 名字 / header 长度。不包含任何 Cookie 值。
pub fn describe_cookie_header(cookie_header: &str) -> String {
  let names = cookie_names_from_header(cookie_header);
  format!("count={} names={:?} len={}", names.len(), names, cookie_header.len())
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CueIdentity {
  pub user_id: String,
  pub email: Option<String>,
  pub name: Option<String>,
  pub avatar: Option<String>,
  pub quota_text: Option<String>,
  pub quota_percent: Option<u8>,
  pub quota_detail: Option<QuotaDetail>,
}

fn gen_cue_id22() -> String {
  use rand::Rng;
  const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  let mut rng = rand::thread_rng();
  (0..22)
    .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
    .collect()
}

fn now_ms() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_millis() as u64)
    .unwrap_or(0)
}

fn decode_cookie_value(raw: &str) -> String {
  let bytes = raw.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%' && i + 2 < bytes.len() {
      if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
        if let Ok(val) = u8::from_str_radix(hex, 16) {
          out.push(val);
          i += 3;
          continue;
        }
      }
    }
    out.push(bytes[i]);
    i += 1;
  }
  String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

pub fn extract_cookie_value(cookie_header: &str, target_name: &str) -> Option<String> {
  for part in cookie_header.split(';') {
    let trimmed = part.trim();
    let Some((name, val)) = trimmed.split_once('=') else {
      continue;
    };
    if name.trim().eq_ignore_ascii_case(target_name) {
      let clean = val.trim().trim_matches('"');
      if !clean.is_empty() {
        return Some(decode_cookie_value(clean));
      }
    }
  }
  None
}

pub fn extract_cue_token(cookie_header: &str) -> Option<String> {
  extract_cookie_value(cookie_header, "cue_session_id")
    .or_else(|| extract_cookie_value(cookie_header, "session_id"))
}

pub fn extract_cue_callback_token(callback_url: &str, expected_nonce: Option<&str>) -> Result<String, String> {
  let parsed = url::Url::parse(callback_url.trim())
    .map_err(|_| "Cue 回调地址格式无效".to_string())?;
  if !matches!(parsed.scheme(), "cue" | "cuedev") {
    return Err("Cue 回调协议不匹配".to_string());
  }
  if let Some(err) = parsed
    .query_pairs()
    .find(|(k, _)| k == "error")
    .map(|(_, v)| v.trim().to_string())
    .filter(|s| !s.is_empty())
  {
    return Err(format!("Cue 登录未完成: {err}"));
  }
  if let Some(expected) = expected_nonce.filter(|s| !s.is_empty()) {
    let actual = parsed
      .query_pairs()
      .find(|(k, _)| k == "nonce")
      .map(|(_, v)| v.trim().to_string())
      .unwrap_or_default();
    if actual != expected {
      return Err("Cue 登录回调 nonce 校验失败".to_string());
    }
  }
  parsed
    .query_pairs()
    .find(|(k, _)| k == "token" || k == "login_code")
    .map(|(_, v)| decode_cookie_value(v.trim()))
    .filter(|s| !s.is_empty())
    .ok_or_else(|| "Cue 登录回调缺少 token".to_string())
}

pub fn extract_cue_token_from_input(raw: &str) -> Option<String> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return None;
  }
  if trimmed.starts_with("cue://") || trimmed.starts_with("cuedev://") {
    return extract_cue_callback_token(trimmed, None).ok();
  }
  if let Some(tok) = extract_cue_token(trimmed) {
    return Some(tok);
  }
  if !trimmed.starts_with('[')
    && !trimmed.starts_with('{')
    && !trimmed.contains('\n')
    && !trimmed.contains('\t')
    && !trimmed.contains(' ')
    && !trimmed.contains(';')
    && !trimmed.contains('=')
    && trimmed.len() >= 16
  {
    return Some(trimmed.to_string());
  }
  None
}

pub fn build_cue_cookie_specs(token: &str) -> Vec<crate::platform::ImportedCookieSpec> {
  let clean = token.trim().to_string();
  let max_age = Some(90 * 86_400);
  vec![
    crate::platform::ImportedCookieSpec {
      name: "cue_session_id".to_string(),
      value: clean.clone(),
      domain: ".cue.im".to_string(),
      path: "/".to_string(),
      secure: true,
      http_only: false,
      same_site: Some("lax".to_string()),
      max_age_secs: max_age,
    },
    crate::platform::ImportedCookieSpec {
      name: "session_id".to_string(),
      value: clean.clone(),
      domain: ".manus.im".to_string(),
      path: "/".to_string(),
      secure: true,
      http_only: false,
      same_site: Some("lax".to_string()),
      max_age_secs: max_age,
    },
    crate::platform::ImportedCookieSpec {
      name: "session_id".to_string(),
      value: clean,
      domain: "api.manus.im".to_string(),
      path: "/".to_string(),
      secure: true,
      http_only: false,
      same_site: Some("lax".to_string()),
      max_age_secs: max_age,
    },
  ]
}

/// 账号级 token 落盘文件名（`<app_data>/profiles/<uuid>/cue-session.json`）。
pub const CUE_SESSION_FILE: &str = "cue-session.json";

/// 落盘格式：`{"version":1,"token":"...","issuedAtMs":<now>}`。
///
/// 只保留最小字段，不写任何身份信息；字段缺失 / 类型不符一律视为无 token。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CueSessionFile {
  #[serde(default)]
  version: u32,
  #[serde(default)]
  token: String,
  #[serde(default, rename = "issuedAtMs")]
  issued_at_ms: u64,
}

pub fn cue_session_token_path(profile_dir: &Path) -> PathBuf {
  profile_dir.join(CUE_SESSION_FILE)
}

/// 用落盘 token 构造与 WK store 读取完全一致的 Cookie header。
pub fn build_cue_cookie_header_from_token(token: &str) -> String {
  let clean = token.trim();
  format!("cue_session_id={clean}; session_id={clean}")
}

/// 把 token 原子写到账号目录，权限 0600（非 unix 平台跳过）。
///
/// 写盘失败只返回 Err 交给调用方记日志，**不能**让登录失败。
pub fn save_cue_session_token(profile_dir: &Path, token: &str) -> Result<(), String> {
  let clean = token.trim();
  if clean.is_empty() {
    return Err("Cue 会话 Token 为空".to_string());
  }
  fs::create_dir_all(profile_dir).map_err(|e| format!("创建 Cue 会话目录失败: {e}"))?;
  let path = cue_session_token_path(profile_dir);
  let payload = CueSessionFile {
    version: 1,
    token: clean.to_string(),
    issued_at_ms: now_ms(),
  };
  let bytes = serde_json::to_vec(&payload).map_err(|e| format!("序列化 Cue 会话失败: {e}"))?;
  let tmp = profile_dir.join(format!(".{CUE_SESSION_FILE}.{}.tmp", Uuid::new_v4().simple()));

  {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
      use std::os::unix::fs::OpenOptionsExt;
      options.mode(0o600);
    }
    let mut file = options
      .open(&tmp)
      .map_err(|e| format!("创建 Cue 会话临时文件失败: {e}"))?;
    if let Err(err) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
      let _ = fs::remove_file(&tmp);
      return Err(format!("写入 Cue 会话临时文件失败: {err}"));
    }
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)) {
      let _ = fs::remove_file(&tmp);
      return Err(format!("设置 Cue 会话文件权限失败: {err}"));
    }
  }
  fs::rename(&tmp, &path).map_err(|e| {
    let _ = fs::remove_file(&tmp);
    format!("原子替换 Cue 会话文件失败: {e}")
  })
}

/// 读回落盘 token；文件不存在 / 损坏 / 字段缺失 / 版本不符都安全返回 `None`。
pub fn load_cue_session_token(profile_dir: &Path) -> Option<String> {
  let bytes = fs::read(cue_session_token_path(profile_dir)).ok()?;
  let parsed = serde_json::from_slice::<CueSessionFile>(&bytes).ok()?;
  if parsed.version != 1 {
    return None;
  }
  let token = parsed.token.trim().to_string();
  if token.is_empty() {
    None
  } else {
    Some(token)
  }
}

/// 删除落盘 token（登出 / 删除账号 / 服务端判定失效 / UUID 冲突清理）。
///
/// 删除失败只记日志并返回 `false`，绝不中断调用方流程；日志不含 token。
pub fn clear_cue_session_token(profile_dir: &Path) -> bool {
  let path = cue_session_token_path(profile_dir);
  match fs::remove_file(&path) {
    Ok(()) => true,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
    Err(err) => {
      eprintln!(
        "[cue-diag] cue-session-clear result=err file={CUE_SESSION_FILE} msg={err}"
      );
      false
    }
  }
}

pub fn extract_session_uid_from_url(raw: &str) -> Option<String> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return None;
  }
  if let Ok(parsed) = url::Url::parse(trimmed) {
    let segs: Vec<&str> = parsed
      .path_segments()
      .map(|s| s.filter(|p| !p.is_empty()).collect())
      .unwrap_or_default();
    if let Some(pos) = segs.iter().position(|s| *s == "chat" || *s == "session") {
      if let Some(uid) = segs.get(pos + 1) {
        if !uid.trim().is_empty() {
          return Some(uid.trim().to_string());
        }
      }
    }
    if let Some(q_uid) = parsed
      .query_pairs()
      .find(|(k, _)| k == "sessionId" || k == "sessionUid")
      .map(|(_, v)| v.trim().to_string())
      .filter(|v| !v.is_empty())
    {
      return Some(q_uid);
    }
  }
  if !trimmed.contains('/') && !trimmed.contains(':') && trimmed.len() >= 6 {
    return Some(trimmed.to_string());
  }
  None
}

fn cue_rpc_headers(cookie_header: &str, token: Option<&str>) -> reqwest::header::HeaderMap {
  let mut h = reqwest::header::HeaderMap::new();
  if !cookie_header.trim().is_empty() {
    if let Ok(v) = reqwest::header::HeaderValue::from_str(cookie_header) {
      h.insert(reqwest::header::COOKIE, v);
    }
  }
  if let Some(tok) = token.filter(|s| !s.trim().is_empty()) {
    if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {tok}")) {
      h.insert(reqwest::header::AUTHORIZATION, v);
    }
  }
  h.insert(
    reqwest::header::ORIGIN,
    reqwest::header::HeaderValue::from_static(CUE_WEB_ORIGIN),
  );
  h.insert(
    reqwest::header::REFERER,
    reqwest::header::HeaderValue::from_static("https://cue.im/"),
  );
  h.insert(
    reqwest::header::CONTENT_TYPE,
    reqwest::header::HeaderValue::from_static("application/json"),
  );
  h.insert(
    reqwest::header::ACCEPT,
    reqwest::header::HeaderValue::from_static("application/json"),
  );
  h.insert(
    reqwest::header::USER_AGENT,
    reqwest::header::HeaderValue::from_static(CUE_UA),
  );
  h.insert(
    reqwest::header::HeaderName::from_static("connect-protocol-version"),
    reqwest::header::HeaderValue::from_static("1"),
  );
  h.insert(
    reqwest::header::HeaderName::from_static("x-product-name"),
    reqwest::header::HeaderValue::from_static("manus-agents"),
  );
  h.insert(
    reqwest::header::HeaderName::from_static("x-client-type"),
    reqwest::header::HeaderValue::from_static("web"),
  );
  h.insert(
    reqwest::header::HeaderName::from_static("x-client-locale"),
    reqwest::header::HeaderValue::from_static("zh-CN"),
  );
  if let Ok(cid) = reqwest::header::HeaderValue::from_str(&Uuid::new_v4().to_string()) {
    h.insert(reqwest::header::HeaderName::from_static("x-client-id"), cid);
  }
  h
}

async fn cue_rpc_post(
  client: &reqwest::Client,
  cookie_header: &str,
  token: Option<&str>,
  service_method: &str,
  body: Value,
) -> ProtocolOutcome<Value> {
  let url = format!("{CUE_API_ORIGIN}/{service_method}");
  // 诊断：只记录「是否真的发出请求」，不打印 URL / Cookie / Token。
  eprintln!(
    "[cue-diag] rpc-request method={service_method} sent=true {}",
    describe_cookie_header(cookie_header)
  );
  let resp = match client
    .post(&url)
    .headers(cue_rpc_headers(cookie_header, token))
    .json(&body)
    .send()
    .await
  {
    Ok(r) => r,
    Err(e) => {
      // 只记失败类别（超时 / 连接 / 其它），不打印可能带 URL 的错误原文。
      let kind = if e.is_timeout() {
        "timeout"
      } else if e.is_connect() {
        "connect"
      } else if e.is_body() || e.is_decode() {
        "body"
      } else {
        "other"
      };
      // 沿错误链抓根因：reqwest 的外层只是 "error sending request for url"，
      // 真正的 TLS / 连接被拒 / 代理失败原因都在 source() 里。
      let mut chain: Vec<String> = Vec::new();
      let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
      while let Some(c) = cur {
        let msg = c.to_string();
        // 脱敏：URL 里的查询串与路径片段一律去掉，只保留主机与错误语义
        chain.push(sanitize_err_msg(&msg));
        cur = c.source();
        if chain.len() >= 6 {
          break;
        }
      }
      let cause = if chain.is_empty() {
        "unknown".to_string()
      } else {
        chain.join(" <- ")
      };
      let line = format!(
        "[cue-diag] rpc-response method={service_method} transport={kind} cause={cause}"
      );
      eprintln!("{line}");
      // 同时落到用户数据目录，GUI 场景下 eprintln 看不到
      if let Some(dir) = dirs_data_dir() {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
          .create(true)
          .append(true)
          .open(dir.join("cue-trace.log"))
        {
          let _ = writeln!(f, "{line}");
        }
      }
      let short = match kind {
        "timeout" => "连接超时",
        "connect" => "连接被拒绝",
        "body" => "响应体异常",
        _ => "网络错误",
      };
      return ProtocolOutcome::FallbackWebView(format!(
        "Cue RPC 请求失败（{short}）: {service_method}"
      ));
    }
  };

  let status = resp.status();
  eprintln!(
    "[cue-diag] rpc-response method={service_method} http_status={}",
    status.as_u16()
  );
  let text = resp.text().await.unwrap_or_default();
  if status.as_u16() == 401 || status.as_u16() == 403 {
    return ProtocolOutcome::NeedsAuth(format!("Cue 登录已失效 (HTTP {})", status.as_u16()));
  }

  let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
  if !status.is_success() {
    let code = parsed
      .get("code")
      .and_then(|v| v.as_str())
      .unwrap_or("");
    let msg = parsed
      .get("message")
      .and_then(|v| v.as_str())
      .unwrap_or("");
    if code == "unauthenticated" || code == "permission_denied" {
      return ProtocolOutcome::NeedsAuth(if msg.is_empty() {
        format!("Cue 认证失效 ({code})")
      } else {
        format!("Cue 认证失效: {msg}")
      });
    }
    return ProtocolOutcome::FallbackWebView(if msg.is_empty() {
      format!("Cue RPC {service_method} 返回 HTTP {}", status.as_u16())
    } else {
      format!("Cue RPC {service_method}: {msg}")
    });
  }

  ProtocolOutcome::Ok(parsed)
}

#[cfg_attr(not(any(desktop, mobile)), allow(dead_code))]
pub async fn check_session(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
) -> ProtocolOutcome<CueIdentity> {
  if cookie_header.trim().is_empty() {
    return ProtocolOutcome::NeedsAuth(CUE_LOCAL_READ_FAILED_HINT.to_string());
  }
  let token = extract_cue_token(cookie_header);
  let client = match build_protocol_http_client(proxy_url, 20) {
    Ok(c) => c,
    Err(e) => return ProtocolOutcome::FallbackWebView(e),
  };
  let data = match cue_rpc_post(
    &client,
    cookie_header,
    token.as_deref(),
    "user.v1.UserService/UserInfo",
    serde_json::json!({}),
  )
  .await
  {
    ProtocolOutcome::Ok(v) => v,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  let user_id = data
    .get("userId")
    .or_else(|| data.get("user_id"))
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());
  let Some(user_id) = user_id else {
    return ProtocolOutcome::NeedsAuth("Cue 用户登录态无效".to_string());
  };

  let email = data
    .get("email")
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_lowercase())
    .filter(|s| s.contains('@'));
  let name = data
    .get("displayname")
    .or_else(|| data.get("nickname"))
    .or_else(|| data.get("firstname"))
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());
  let avatar = data
    .get("avatar")
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .filter(|s| s.starts_with("http://") || s.starts_with("https://") || s.starts_with("data:"));

  // 默认开启：GUI 没有控制台，日志落到用户数据目录的 cue-trace.log；设 MAAM_CUE_TRACE=0 关闭。
  let trace = std::env::var("MAAM_CUE_TRACE").as_deref() != Ok("0");
  let credits_val = match cue_rpc_post(
    &client,
    cookie_header,
    token.as_deref(),
    "user.v1.UserService/GetAvailableCredits",
    serde_json::json!({}),
  )
  .await
  {
    ProtocolOutcome::Ok(v) => Some(v),
    _ => None,
  };
  let free_quota_val = if credits_val.is_none() {
    match cue_rpc_post(
      &client,
      cookie_header,
      token.as_deref(),
      "user.v1.UserService/GetFreeQuota",
      serde_json::json!({}),
    )
    .await
    {
      ProtocolOutcome::Ok(v) => Some(v),
      _ => None,
    }
  } else {
    None
  };
  if trace {
    // GUI 程序没有控制台，eprintln 会被丢弃；同时写一份到用户数据目录，方便排查。
    let mut dump = String::new();
    dump.push_str(&format!("[cue-trace] UserInfo={data}\n"));
    if let Some(ref cv) = credits_val {
      dump.push_str(&format!("[cue-trace] GetAvailableCredits={cv}\n"));
    }
    if let Some(ref fq) = free_quota_val {
      dump.push_str(&format!("[cue-trace] GetFreeQuota={fq}\n"));
    }
    eprint!("{dump}");
    if let Some(dir) = dirs_data_dir() {
      let path = dir.join("cue-trace.log");
      // 只保留最近一次，避免无限增长
      let _ = std::fs::write(&path, dump);
    }
  }

  let (quota_text, quota_percent, quota_detail) =
    build_cue_quota(&data, credits_val.as_ref(), free_quota_val.as_ref());

  ProtocolOutcome::Ok(CueIdentity {
    user_id,
    email,
    name,
    avatar,
    quota_text,
    quota_percent,
    quota_detail,
  })
}

/// 用户数据目录，用于落一份诊断日志（GUI 没有控制台，eprintln 看不到）。
fn dirs_data_dir() -> Option<PathBuf> {
  #[cfg(windows)]
  {
    std::env::var_os("APPDATA")
      .map(PathBuf::from)
      .map(|p| p.join("com.ldjx.accountmanager"))
  }
  #[cfg(target_os = "macos")]
  {
    std::env::var_os("HOME").map(PathBuf::from).map(|p| {
      p.join("Library")
        .join("Application Support")
        .join("com.ldjx.accountmanager")
    })
  }
  #[cfg(not(any(windows, target_os = "macos")))]
  {
    None
  }
}

/// 错误链脱敏：保留主机名与错误语义，去掉可能泄露凭据的路径/查询串。
fn sanitize_err_msg(msg: &str) -> String {
  // "https://api.manus.im/user.v1.X" -> "https://api.manus.im/"
  // "..." -> 原样保留（不带 URL 的错误信息本身就是语义）
  let mut out = String::with_capacity(msg.len());
  let mut in_path = false;
  let mut seen_scheme = false;
  for ch in msg.chars() {
    if !seen_scheme {
      out.push(ch);
      if out.ends_with("://") {
        seen_scheme = true;
      }
      continue;
    }
    match ch {
      '?' if in_path => break,
      '/' => {
        if !in_path {
          out.push('/');
          in_path = true;
        }
      }
      ' ' | '\t' | ',' | ';' => {
        in_path = false;
        out.push(ch);
      }
      _ => {
        if !in_path {
          out.push(ch);
        }
      }
    }
  }
  out.trim().to_string()
}

fn json_num(val: &Value, keys: &[&str]) -> Option<f64> {  // 先查顶层，再递归一层常见包裹字段（gRPC-Gateway 常把结果包在
  // {credits:{...}} / {data:{...}} / {result:{...}} 里）。
  const WRAPPERS: &[&str] = &["credits", "data", "result", "quota", "freeQuota", "free_quota"];
  fn find_in(val: &Value, keys: &[&str], depth: u8) -> Option<f64> {
    for k in keys {
      if let Some(v) = val.get(*k) {
        if let Some(n) = v.as_f64() {
          return Some(n);
        }
        if let Some(s) = v.as_str() {
          if let Ok(n) = s.trim().parse::<f64>() {
            return Some(n);
          }
        }
      }
    }
    if depth == 0 {
      return None;
    }
    for w in WRAPPERS {
      if let Some(inner) = val.get(*w) {
        if inner.is_object() {
          if let Some(n) = find_in(inner, keys, depth - 1) {
            return Some(n);
          }
        }
      }
    }
    None
  }
  find_in(val, keys, 2)
}

fn build_cue_quota(
  user_info: &Value,
  credits: Option<&Value>,
  free_quota: Option<&Value>,
) -> (Option<String>, Option<u8>, Option<QuotaDetail>) {
  let Some(c) = credits else {
    if let Some(fq) = free_quota {
      if let Some(left) = json_num(fq, &["leftQuota", "left_quota"]) {
        let left_i = left.max(0.0).round() as i64;
        // 免费额度接口通常是「left/total」成对出现；能拿到 total 就算出真实消耗比，
        // 拿不到才保持未知（不能让前端把未知画成满格）。
        let fq_total = json_num(
          fq,
          &[
            "totalQuota",
            "total_quota",
            "maxQuota",
            "max_quota",
            "quota",
            "total",
          ],
        )
        .map(|t| t.max(0.0));
        let used_pct = match fq_total {
          Some(t) if t > 0.0 => Some(
            ((((t - left as f64).max(0.0)) / t) * 100.0)
              .round()
              .clamp(0.0, 100.0) as u8,
          ),
          _ if left_i <= 0 => Some(100),
          _ => None,
        };
        let rem_pct = used_pct.map(|u| 100u8.saturating_sub(u));
        let plan_value = match used_pct {
          _ if left_i <= 0 => "已用尽（剩余 0）".to_string(),
          Some(u) => format!("{u}%（剩余 {left_i}）"),
          None => format!("余 {left_i} 积分"),
        };
        let detail = QuotaDetail {
          plan_label: "免费额度".to_string(),
          plan_value: plan_value.clone(),
          plan_subtext: Some(format!("剩余 {left_i}")),
          plan_used_percent: used_pct,
          extra_label: None,
          extra_value: None,
          extra_subtext: None,
          extra_used_percent: None,
          reset_epoch_secs: None,
        };
        return (Some(plan_value), rem_pct, Some(detail));
      }
    }
    return (None, None, None);
  };
  let total = json_num(c, &["totalCredits", "total_credits"]);
  let refresh = json_num(c, &["refreshCredits", "refresh_credits"]);
  let max_refresh = json_num(c, &["maxRefreshCredits", "max_refresh_credits"]);
  let periodic = json_num(
    c,
    &[
      "periodicCredits",
      "periodic_credits",
      "proMonthlyCredits",
      "pro_monthly_credits",
    ],
  );
  let free = json_num(c, &["freeCredits", "free_credits"]);
  let addon = json_num(
    c,
    &[
      "addonCredits",
      "addon_credits",
      "eventCredits",
      "event_credits",
      "giftCardCredits",
      "gift_card_credits",
    ],
  );
  let refresh_interval = c
    .get("refreshInterval")
    .or_else(|| c.get("refresh_interval"))
    .and_then(|v| v.as_str())
    .unwrap_or("")
    .trim();
  let membership = user_info
    .get("membershipVersion")
    .or_else(|| user_info.get("membership_version"))
    .and_then(|v| v.as_str())
    .unwrap_or("")
    .trim();

  let cap_daily = max_refresh.unwrap_or(0.0).max(0.0);
  if cap_daily > 0.0 {
    let rem_daily = refresh.unwrap_or(0.0).max(0.0);
    // 每日层已用百分比（只描述 refreshCredits/maxRefreshCredits 这一层）
    let daily_used_pct = (((cap_daily - rem_daily).max(0.0) / cap_daily) * 100.0)
      .round()
      .clamp(0.0, 100.0) as u8;
    let rem_i = rem_daily.round() as i64;
    let cap_i = cap_daily.round() as i64;
    let plan_label = if refresh_interval == "daily" {
      "每日积分".to_string()
    } else if !membership.is_empty() {
      format!("{} 积分", membership.to_ascii_uppercase())
    } else {
      "周期积分".to_string()
    };
    // Cue 的额度是两层结构：
    //   refreshCredits/maxRefreshCredits = 每日重置的那部分（会归零重发）
    //   freeCredits                      = 账户级长期积分池（不随每日重置）
    //   totalCredits                     = 两者之和，即"现在总共还能用多少"
    // 之前把 total - rem_daily 笼统标成"额外积分"且不给百分比，
    // 导致每日额度满格时整个账号看起来是 100%，掩盖了长期池其实也可能见底。
    let longterm_rem = total
      .map(|t| (t - rem_daily).max(0.0))
      .unwrap_or_else(|| free.unwrap_or(0.0) + periodic.unwrap_or(0.0) + addon.unwrap_or(0.0));
    let longterm_i = longterm_rem.round() as i64;
    let total_i = total.map(|t| t.round() as i64).unwrap_or(rem_i + longterm_i);

    // 百分比口径必须和文字口径一致，否则会出现「95%（剩余 12）」这种同一行自打脸：
    //   plan_used_percent  = 每日层已用率（前端主进度条读它，语义固定 = 每日层）
    //   quota_percent      = 每日层剩余率 = 100 - plan_used_percent
    // 两层同时存在时，文字必须把「总数」或「长期层」显式写出来，不能让用户以为
    // 进度条满格=账户满血；两层都空才是真的用尽。
    let plan_value = if rem_i <= 0 && longterm_i <= 0 {
      // 真正的用尽：两层都是 0，百分比必须是 100，文字才对得上
      "已用尽".to_string()
    } else if rem_i <= 0 {
      // 每日额度用尽，但长期池还有：不能说"用尽"，也不能画成 0% 已用
      format!("每日用尽 · 余 {longterm_i}")
    } else if longterm_i > 0 {
      // 两层都还有：把总数摆出来，别只显示每日那层
      format!("余 {total_i}（每日 {rem_i}+{longterm_i}）")
    } else if daily_used_pct == 0 {
      // 每日满格、长期池为空：总数就等于每日剩余，直接给剩余值，避免"0%"误导
      format!("满额（剩余 {rem_i}）")
    } else {
      format!("{daily_used_pct}%（剩余 {rem_i}）")
    };

    // 主进度条对应的已用率：只有两层全空时才是 100，其余都按每日层口径。
    // 之前这里恒取 daily_used_pct，导致「已用尽」文案配 0% 已用的 bar。
    let used_pct = if rem_i <= 0 && longterm_i <= 0 {
      100u8
    } else {
      daily_used_pct
    };
    let rem_pct = 100u8.saturating_sub(used_pct);

    // 长期层单独一条明细；它没有"发放总量"参考，百分比如实留 None（不给假数字）。
    // 不再把每日层重复塞进 extra（旧实现 extra_label="每日" + extra_used_percent=daily_used_pct，
    // 前端会画两根同义的条，且盖住了真正需要暴露的长期池）。
    let (extra_label, extra_value, extra_used_percent, extra_subtext) = if longterm_i > 0 {
      (
        Some("长期积分".to_string()),
        Some(format!("余 {longterm_i}")),
        None,
        Some(format!("不随每日重置 · 每日额度 {rem_i}/{cap_i}")),
      )
    } else {
      // 长期池为空：显式说出来，别让"每日满格"被读成账户健康
      (
        Some("长期积分".to_string()),
        Some("已用完".to_string()),
        Some(100),
        Some(format!("每日额度 {rem_i}/{cap_i}")),
      )
    };

    let detail = QuotaDetail {
      plan_label,
      plan_value: plan_value.clone(),
      plan_subtext: Some(format!("每日 {rem_i}/{cap_i} · 长期 {longterm_i} · 共 {total_i}")),
      plan_used_percent: Some(used_pct),
      extra_label,
      extra_value,
      extra_subtext,
      extra_used_percent,
      reset_epoch_secs: None,
    };
    return (Some(plan_value), Some(rem_pct), Some(detail));
  }

  let rem_total = total
    .unwrap_or_else(|| free.unwrap_or(0.0) + periodic.unwrap_or(0.0) + addon.unwrap_or(0.0))
    .max(0.0);
  if total.is_none() && free.is_none() && periodic.is_none() && addon.is_none() {
    return (None, None, None);
  }
  let rem_i = rem_total.round() as i64;
  let plan_label = if !membership.is_empty() {
    format!("{} 积分", membership.to_ascii_uppercase())
  } else {
    "可用积分".to_string()
  };
  // 没有 maxRefreshCredits（周期上限）时无法给出精确的"周期已用百分比"。
  // 早期实现直接返回 plan_used_percent=None / quota_percent=None，
  // 前端在 barPct 为空时按满格渲染，于是"额度只剩几个点"的账号反而显示 100%。
  //
  // 这里的估算必须建立在两个"独立来源"上，否则恒等式会让消耗比永远为 0：
  //   - 池字段（free/periodic/addon）通常是"本期发放总额"
  //   - total 通常是"当前剩余可用总额"
  // 两者都有才谈得上消耗比；只有一个字段时直接算不出，交给上层显示文字。
  let replenished = match (free, periodic, addon) {
    (None, None, None) => None,
    _ => Some(free.unwrap_or(0.0) + periodic.unwrap_or(0.0) + addon.unwrap_or(0.0)),
  };
  let est_used_pct = match (replenished, total) {
    // 有「发放总额」也有「剩余总额」：这才是真正的消耗比
    (Some(pool), Some(rem)) if pool > 0.0 => {
      let consumed = (pool - rem).max(0.0);
      Some((((consumed / pool) * 100.0).round().clamp(0.0, 100.0)) as u8)
    }
    // 只有剩余值且已经为 0：必然用尽
    _ if rem_i <= 0 => Some(100),
    // 其余情况总额不可知，宁可显示文字也不猜数字
    _ => None,
  };
  let (plan_value, used_pct, rem_pct) = if rem_i <= 0 {
    ("已用尽（剩余 0）".to_string(), Some(100), Some(0))
  } else {
    match est_used_pct {
      Some(p) => (
        format!("{p}%（剩余 {rem_i}）"),
        Some(p),
        Some(100u8.saturating_sub(p)),
      ),
      None => (format!("余 {rem_i} 积分"), None, None),
    }
  };
  let detail = QuotaDetail {
    plan_label,
    plan_value: plan_value.clone(),
    plan_subtext: Some(format!("剩余 {rem_i} 积分")),
    plan_used_percent: used_pct,
    extra_label: None,
    extra_value: None,
    extra_subtext: None,
    extra_used_percent: None,
    reset_epoch_secs: None,
  };
  (Some(plan_value), rem_pct, Some(detail))
}

fn parse_cue_agent_object(a: &Value) -> Option<crate::storage::CueAgentProfile> {
  let obj = a.as_object()?;
  let session_uid = obj
    .get("sessionUid")
    .or_else(|| obj.get("session_uid"))
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())?
    .to_string();
  let agent_uid = obj
    .get("uid")
    .or_else(|| obj.get("agentUid"))
    .or_else(|| obj.get("agent_uid"))
    .or_else(|| obj.get("id"))
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .unwrap_or(&session_uid)
    .to_string();
  let is_manus = obj
    .get("isManus")
    .or_else(|| obj.get("is_manus"))
    .and_then(|v| v.as_bool())
    .unwrap_or(false);
  let name = obj
    .get("name")
    .or_else(|| obj.get("displayName"))
    .or_else(|| obj.get("display_name"))
    .or_else(|| obj.get("title"))
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| s.chars().take(48).collect::<String>())
    .unwrap_or_else(|| {
      if is_manus {
        "Manus".to_string()
      } else {
        "Cue Agent".to_string()
      }
    });
  let description = obj
    .get("description")
    .or_else(|| obj.get("bio"))
    .or_else(|| obj.get("role"))
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| s.chars().take(160).collect::<String>());
  let avatar_url = obj
    .get("avatarUrl")
    .or_else(|| obj.get("avatar_url"))
    .or_else(|| obj.get("avatar"))
    .or_else(|| obj.get("iconUrl"))
    .and_then(|v| v.as_str())
    .map(str::trim)
    .filter(|s| s.starts_with("http://") || s.starts_with("https://") || s.starts_with("data:"))
    .map(ToString::to_string);
  Some(crate::storage::CueAgentProfile {
    agent_uid,
    session_uid,
    name,
    description,
    avatar_url,
    is_manus,
    is_custom: false,
    role_prompt: None,
  })
}

pub fn parse_cue_agents_list(list_val: &Value) -> Vec<crate::storage::CueAgentProfile> {
  let mut out: Vec<crate::storage::CueAgentProfile> = Vec::new();
  let mut seen_sessions = HashSet::new();
  if let Some(arr) = list_val.get("agents").and_then(|v| v.as_array()) {
    for item in arr {
      if let Some(prof) = parse_cue_agent_object(item) {
        if seen_sessions.insert(prof.agent_uid.clone()) {
          out.push(prof);
        }
      }
    }
  }
  out.sort_by_key(|p| !p.is_manus);
  out
}

pub async fn list_cue_agents(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
) -> ProtocolOutcome<Vec<crate::storage::CueAgentProfile>> {
  let token = extract_cue_token(cookie_header);
  if token.is_none() && cookie_header.trim().is_empty() {
    return ProtocolOutcome::NeedsAuth(CUE_LOCAL_READ_FAILED_HINT.to_string());
  }
  let client = match build_protocol_http_client(proxy_url, 20) {
    Ok(c) => c,
    Err(e) => return ProtocolOutcome::FallbackWebView(e),
  };
  let list_val = match cue_rpc_post(
    &client,
    cookie_header,
    token.as_deref(),
    "agents.v1.AgentsService/ListAgentsV2",
    serde_json::json!({
      "agentsOffset": 0,
      "agentsLimit": 100,
      "channelsOffset": 0,
      "channelsLimit": 1
    }),
  )
  .await
  {
    ProtocolOutcome::Ok(v) => v,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  let mut agents = parse_cue_agents_list(&list_val);
  if agents.is_empty() {
    if let ProtocolOutcome::Ok(init_val) = cue_rpc_post(
      &client,
      cookie_header,
      token.as_deref(),
      "agents.v1.AgentsService/InitManusAgent",
      serde_json::json!({}),
    )
    .await
    {
      if let Some(prof) = init_val.get("agent").and_then(parse_cue_agent_object) {
        agents.push(prof);
      }
    }
  }
  ProtocolOutcome::Ok(agents)
}

async fn resolve_session_uid(
  client: &reqwest::Client,
  cookie_header: &str,
  token: Option<&str>,
  bound_thread_url: Option<&str>,
) -> ProtocolOutcome<(String, String)> {
  if let Some(bound) = bound_thread_url.and_then(extract_session_uid_from_url) {
    let url = format!("{CUE_WEB_ORIGIN}/chat/{bound}");
    return ProtocolOutcome::Ok((bound, url));
  }

  let list_val = match cue_rpc_post(
    client,
    cookie_header,
    token,
    "agents.v1.AgentsService/ListAgentsV2",
    serde_json::json!({
      "agentsOffset": 0,
      "agentsLimit": 100,
      "channelsOffset": 0,
      "channelsLimit": 1
    }),
  )
  .await
  {
    ProtocolOutcome::Ok(v) => v,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  let agents = list_val
    .get("agents")
    .and_then(|v| v.as_array())
    .cloned()
    .unwrap_or_default();
  let preferred = agents
    .iter()
    .find(|a| {
      a.get("isManus").and_then(|v| v.as_bool()).unwrap_or(false)
        && a
          .get("sessionUid")
          .and_then(|v| v.as_str())
          .map(|s| !s.trim().is_empty())
          .unwrap_or(false)
    })
    .or_else(|| {
      agents.iter().find(|a| {
        a.get("sessionUid")
          .and_then(|v| v.as_str())
          .map(|s| !s.trim().is_empty())
          .unwrap_or(false)
      })
    });

  if let Some(uid) = preferred
    .and_then(|a| a.get("sessionUid"))
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
  {
    let url = format!("{CUE_WEB_ORIGIN}/chat/{uid}");
    return ProtocolOutcome::Ok((uid, url));
  }

  let init_val = match cue_rpc_post(
    client,
    cookie_header,
    token,
    "agents.v1.AgentsService/InitManusAgent",
    serde_json::json!({}),
  )
  .await
  {
    ProtocolOutcome::Ok(v) => v,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  if let Some(uid) = init_val
    .get("agent")
    .and_then(|a| a.get("sessionUid"))
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
  {
    let url = format!("{CUE_WEB_ORIGIN}/chat/{uid}");
    return ProtocolOutcome::Ok((uid, url));
  }

  ProtocolOutcome::FallbackWebView("Cue 未找到可用 Agent 会话".to_string())
}

#[derive(Debug, Clone)]
pub struct CueRemoteMessage {
  pub id: String,
  pub role: String,
  pub content: String,
  pub created_at_ms: u64,
  pub attachments: Vec<(String, Option<String>, Option<String>)>,
}

#[derive(Debug, Clone)]
pub struct CueSendResult {
  pub reply: ProtocolReply,
  pub last_event_id: Option<String>,
  pub user_remote_id: Option<String>,
  pub assistant_remote_id: Option<String>,
}

fn extract_event_content(ev: &serde_json::Map<String, Value>) -> String {
  let raw = ev.get("content").and_then(|v| v.as_str()).unwrap_or("");
  if !raw.is_empty() {
    return raw.to_string();
  }
  if let Some(arr) = ev.get("contents").and_then(|v| v.as_array()) {
    let mut parts = Vec::new();
    for item in arr {
      if item.get("noRender").and_then(|v| v.as_bool()).unwrap_or(false) {
        continue;
      }
      if let Some(val) = item.get("value").or_else(|| item.get("text")).and_then(|v| v.as_str()) {
        let clean = val.trim();
        if !clean.is_empty() {
          parts.push(clean);
        }
      }
    }
    if !parts.is_empty() {
      return parts.join("\n");
    }
  }
  String::new()
}

fn extract_event_attachments(
  ev: &serde_json::Map<String, Value>,
) -> Vec<(String, Option<String>, Option<String>)> {
  let mut out = Vec::new();
  let mut seen = HashSet::new();
  let mut push_att = |obj: &serde_json::Map<String, Value>| {
    let url = obj
      .get("publicUrl")
      .or_else(|| obj.get("url"))
      .or_else(|| obj.get("fileUrl"))
      .or_else(|| obj.get("downloadUrl"))
      .or_else(|| obj.get("imageUrl"))
      .and_then(|v| v.as_str())
      .map(str::trim)
      .filter(|s| {
        s.starts_with("http://") || s.starts_with("https://") || s.starts_with("data:image/")
      });
    if let Some(u) = url {
      if seen.insert(u.to_string()) {
        let name = obj
          .get("filename")
          .or_else(|| obj.get("fileName"))
          .or_else(|| obj.get("name"))
          .and_then(|v| v.as_str())
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .map(ToString::to_string);
        let mime = obj
          .get("mimeType")
          .or_else(|| obj.get("contentType"))
          .and_then(|v| v.as_str())
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .map(ToString::to_string);
        out.push((u.to_string(), mime, name));
      }
    }
  };
  if let Some(atts) = ev.get("attachments").and_then(|v| v.as_array()) {
    for att in atts {
      if let Some(obj) = att.as_object() {
        push_att(obj);
      }
    }
  }
  if let Some(contents) = ev.get("contents").and_then(|v| v.as_array()) {
    for item in contents {
      let Some(obj) = item.as_object() else {
        continue;
      };
      if obj.get("noRender").and_then(|v| v.as_bool()).unwrap_or(false) {
        continue;
      }
      push_att(obj);
    }
  }
  out
}

#[derive(Debug, Default)]
pub(crate) struct CueStreamAccumulator {
  streams: BTreeMap<String, String>,
  active_order: Vec<String>,
  seen_deltas: HashSet<String>,
  seen_attachments: HashSet<String>,
  attachments: Vec<(String, Option<String>, Option<String>)>,
  expected_user_msg_id: Option<String>,
  send_started_ms: u64,
  user_msg_acked: bool,
  user_msg_ack_ts: Option<u64>,
  last_event_id: Option<String>,
  assistant_msg_ids: Vec<String>,
  seen_running: bool,
  settled: bool,
  error_msg: Option<String>,
}

impl CueStreamAccumulator {
  fn record_event_id(&mut self, ev: &serde_json::Map<String, Value>, top_id: Option<&str>) {
    if let Some(eid) = ev
      .get("id")
      .and_then(|v| v.as_str())
      .or(top_id)
      .map(str::trim)
      .filter(|s| !s.is_empty())
    {
      self.last_event_id = Some(eid.to_string());
    }
  }

  fn push_single_event(&mut self, ev: &serde_json::Map<String, Value>, top_id: Option<&str>) -> bool {
    let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let ev_ts = ev.get("timestamp").and_then(|v| v.as_u64());
    let awaiting_ack = self.expected_user_msg_id.is_some() && !self.user_msg_acked;
    let stale_before_send = self.send_started_ms > 0
      && ev_ts.is_some_and(|ts| ts < self.send_started_ms.saturating_sub(2_000));
    match ev_type {
      "chatDelta" => {
        if awaiting_ack || stale_before_send {
          return false;
        }
        if let (Some(ack_ts), Some(ts)) = (self.user_msg_ack_ts, ev_ts) {
          if ts < ack_ts {
            return false;
          }
        }
        let delta_id = ev.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if !delta_id.is_empty() && !self.seen_deltas.insert(delta_id.to_string()) {
          return false;
        }
        let sender = ev.get("sender").and_then(|v| v.as_str()).unwrap_or("assistant");
        if sender != "assistant" {
          return false;
        }
        let target_id = ev
          .get("targetEventId")
          .and_then(|v| v.as_str())
          .unwrap_or("_default")
          .to_string();
        let chunk = ev
          .get("delta")
          .and_then(|d| d.get("content"))
          .and_then(|c| c.as_str())
          .unwrap_or("");
        if chunk.is_empty() {
          return false;
        }
        self.seen_running = true;
        self.settled = false;
        if target_id != "_default" && !self.assistant_msg_ids.contains(&target_id) {
          self.assistant_msg_ids.push(target_id.clone());
        }
        if !self.streams.contains_key(&target_id) {
          self.active_order.push(target_id.clone());
        }
        self.streams.entry(target_id).or_default().push_str(chunk);
        true
      }
      "chat" => {
        let sender = ev.get("sender").and_then(|v| v.as_str()).unwrap_or("");
        if sender == "user" {
          let ev_id = ev.get("id").and_then(|v| v.as_str()).unwrap_or("");
          if self.expected_user_msg_id.as_deref() == Some(ev_id) && !ev_id.is_empty() {
            self.user_msg_acked = true;
            if let Some(ts) = ev_ts {
              self.user_msg_ack_ts = Some(ts);
            }
            self.record_event_id(ev, top_id);
          } else if !awaiting_ack && !stale_before_send {
            self.record_event_id(ev, top_id);
          }
          return false;
        }
        if awaiting_ack || stale_before_send || sender != "assistant" {
          return false;
        }
        self.record_event_id(ev, top_id);
        if ev.get("noRender").and_then(|v| v.as_bool()).unwrap_or(false)
          || ev.get("userCanceled").and_then(|v| v.as_bool()).unwrap_or(false)
          || ev.get("fromSnapshot").and_then(|v| v.as_bool()).unwrap_or(false)
        {
          return false;
        }
        if let (Some(ack_ts), Some(ts)) = (self.user_msg_ack_ts, ev_ts) {
          if ts < ack_ts {
            return false;
          }
        }
        let msg_id = ev
          .get("id")
          .and_then(|v| v.as_str())
          .or(top_id)
          .unwrap_or("_default")
          .to_string();
        let content = extract_event_content(ev);
        let mut changed = false;
        if !content.is_empty() {
          self.seen_running = true;
          self.settled = false;
          if msg_id != "_default" && !self.assistant_msg_ids.contains(&msg_id) {
            self.assistant_msg_ids.push(msg_id.clone());
          }
          if !self.streams.contains_key(&msg_id) {
            self.active_order.push(msg_id.clone());
          }
          let entry = self.streams.entry(msg_id).or_default();
          if content != entry.as_str() {
            *entry = content;
            changed = true;
          }
        }
        for (u, mime, name) in extract_event_attachments(ev) {
          if self.seen_attachments.insert(u.clone()) {
            self.settled = false;
            self.attachments.push((u, mime, name));
            changed = true;
          }
        }
        if let Some(err_type) = ev.get("errorType").and_then(|v| v.as_str()) {
          if !err_type.trim().is_empty() && self.error_msg.is_none() {
            self.error_msg = Some(format!("Cue 响应异常: {err_type}"));
          }
        }
        changed
      }
      "statusUpdate" => {
        if awaiting_ack || stale_before_send {
          return false;
        }
        self.record_event_id(ev, top_id);
        if ev.get("fromSnapshot").and_then(|v| v.as_bool()).unwrap_or(false) {
          return false;
        }
        let st = ev.get("agentStatus").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(st, "running" | "thinking" | "working" | "pending") {
          self.seen_running = true;
          self.settled = false;
          return false;
        }
        if matches!(st, "stopped" | "error") {
          if let (Some(ack_ts), Some(ts)) = (self.user_msg_ack_ts, ev_ts) {
            if ts < ack_ts {
              return false;
            }
          }
          if st == "error" {
            let desc = ev
              .get("description")
              .and_then(|v| v.as_str())
              .unwrap_or("Cue 任务运行出错")
              .trim()
              .to_string();
            if !desc.is_empty() {
              self.error_msg = Some(desc);
            }
            self.settled = true;
            return true;
          }
          if self.seen_running
            || self.user_msg_acked
            || !self.streams.is_empty()
            || !self.attachments.is_empty()
          {
            self.settled = true;
            return true;
          }
          return false;
        }
        false
      }
      _ => false,
    }
  }

  pub fn push_frame(&mut self, json_payload: &Value, target_session_id: &str) -> bool {
    let Some(obj) = json_payload.as_object() else {
      return false;
    };
    if let Some(sid) = obj.get("sessionId").and_then(|v| v.as_str()) {
      if !sid.is_empty() && sid != target_session_id {
        return false;
      }
    }

    let top_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if top_type == "agent_error" {
      let msg = obj
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("Cue Agent 返回错误")
        .trim()
        .to_string();
      if !msg.is_empty() {
        self.error_msg = Some(msg);
      }
      self.settled = true;
      return true;
    }

    if top_type != "event" {
      return false;
    }

    let top_id = obj.get("id").and_then(|v| v.as_str());
    let Some(ev) = obj.get("event").and_then(|v| v.as_object()) else {
      return false;
    };
    let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if ev_type == "eventsNotifyEventsAfter" {
      let mut any_changed = false;
      if let Some(arr) = ev
        .get("events")
        .or_else(|| ev.get("items"))
        .and_then(|v| v.as_array())
      {
        for item in arr {
          let inner_obj = item
            .get("event")
            .and_then(|v| v.as_object())
            .or_else(|| item.as_object());
          if let Some(inner) = inner_obj {
            let inner_top_id = item.get("id").and_then(|v| v.as_str());
            if self.push_single_event(inner, inner_top_id) {
              any_changed = true;
            }
          }
        }
      }
      return any_changed;
    }
    self.push_single_event(ev, top_id)
  }

  pub fn combined_text(&self) -> String {
    let parts: Vec<&str> = self
      .active_order
      .iter()
      .filter_map(|id| self.streams.get(id))
      .map(|s| s.trim())
      .filter(|s| !s.is_empty())
      .collect();
    parts.join("\n\n")
  }
}

pub(crate) fn parse_socketio_event_payload(text: &str) -> Option<(&str, Value)> {
  let rest = text.strip_prefix("42")?;
  let json_start = rest.find('[')?;
  let arr = serde_json::from_str::<Vec<Value>>(&rest[json_start..]).ok()?;
  if arr.len() >= 2 {
    let ev_name = arr[0].as_str()?;
    let ev_box = match ev_name {
      "message" => ("message", arr[1].clone()),
      _ => return None,
    };
    return Some(ev_box);
  }
  None
}

type CueWsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn cue_should_send_cookie(target_url: &str) -> bool {
  crate::protocol_client::is_provider_first_party_media_url(&crate::providers::ProviderId::cue(), target_url)
}

fn classify_cue_attachment_kind(
  url: &str,
  mime: Option<&str>,
  name: Option<&str>,
) -> &'static str {
  let classified = crate::protocol_client::classify_media_kind(url, mime, name);
  if classified != "file" {
    return classified;
  }
  let has_non_image_mime = mime
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .is_some_and(|m| !m.to_ascii_lowercase().starts_with("image/"));
  let path_low = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
  let name_low = name.unwrap_or("").trim().to_ascii_lowercase();
  let has_known_non_image_ext = [
    ".pdf", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".txt", ".md", ".csv",
    ".json", ".zip", ".tar", ".gz", ".tgz", ".7z", ".rar",
  ]
  .iter()
  .any(|ext| path_low.ends_with(ext) || name_low.ends_with(ext));
  if has_non_image_mime || has_known_non_image_ext {
    "file"
  } else {
    "image"
  }
}

pub async fn convert_attachments_to_media(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  text: &str,
  attachments: Vec<(String, Option<String>, Option<String>)>,
) -> Vec<GroupMediaAttachment> {
  let mut media: Vec<GroupMediaAttachment> = Vec::new();
  for (url, mut mime, name) in attachments {
    let kind = classify_cue_attachment_kind(&url, mime.as_deref(), name.as_deref());
    let final_url = if kind == "image" {
      let fetch_cookie = if cue_should_send_cookie(&url) {
        cookie_header
      } else {
        ""
      };
      fetch_media_as_data_url(
        proxy_url,
        &crate::providers::ProviderId::cue(),
        fetch_cookie,
        &url,
        mime.as_deref().unwrap_or("image/png"),
        12 * 1024 * 1024,
      )
      .await
      .unwrap_or_else(|| url.clone())
    } else {
      url.clone()
    };
    if mime.is_none() {
      if let Some(rest) = final_url.strip_prefix("data:") {
        if let Some((ct, _)) = rest.split_once(";base64,") {
          let ct = ct.trim();
          if !ct.is_empty() {
            mime = Some(ct.to_string());
          }
        }
      }
    }
    media.push(GroupMediaAttachment {
      kind: kind.to_string(),
      url: final_url,
      mime_type: mime,
      name,
      local_path: None,
      text_preview: None,
      size_bytes: None,
      sync_blob_sha256: None,
    });
  }
  for item in extract_markdown_media(text) {
    if !media.iter().any(|m| m.url == item.url) {
      media.push(item);
    }
  }
  media
}

async fn open_cue_socketio_ws(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  token: Option<&str>,
  timezone: Option<&str>,
  session_uid: &str,
  last_remote_event_id: Option<&str>,
) -> ProtocolOutcome<CueWsStream> {
  let mut ws_url = url::Url::parse(CUE_WS_URL).unwrap();
  {
    let tz = timezone
      .map(str::trim)
      .filter(|s| !s.is_empty())
      .unwrap_or("Asia/Shanghai");
    let mut q = ws_url.query_pairs_mut();
    q.append_pair("EIO", "4");
    q.append_pair("transport", "websocket");
    q.append_pair("locale", "zh-CN");
    q.append_pair("tz", tz);
    q.append_pair("clientType", "web");
    q.append_pair("x-product-name", "manus-agents");
    q.append_pair("branch", "");
    q.append_pair("maxSessionSubscriptions", "16");
    q.append_pair("sessionViewUpdates", "1");
  }

  let mut req = match ws_url.as_str().into_client_request() {
    Ok(r) => r,
    Err(e) => return ProtocolOutcome::FallbackWebView(format!("Cue WS 请求构造失败: {e}")),
  };
  {
    let headers = req.headers_mut();
    if let Ok(v) = HeaderValue::from_str(cookie_header) {
      headers.insert("Cookie", v);
    }
    headers.insert("Origin", HeaderValue::from_static(CUE_WEB_ORIGIN));
    headers.insert("User-Agent", HeaderValue::from_static(CUE_UA));
  }

  let tcp_stream = match crate::proxy_bridge::connect_proxied_tcp(proxy_url, "api.manus.im", 443).await
  {
    Ok(s) => s,
    Err(e) => return ProtocolOutcome::FallbackWebView(format!("Cue WS 代理连接失败: {e}")),
  };

  let (mut ws, _) = match tokio::time::timeout(
    Duration::from_secs(15),
    tokio_tungstenite::client_async_tls(req, tcp_stream),
  )
  .await
  {
    Ok(Ok(pair)) => pair,
    Ok(Err(e)) => return ProtocolOutcome::FallbackWebView(format!("Cue WS 握手失败: {e}")),
    Err(_) => return ProtocolOutcome::FallbackWebView("Cue WS 握手超时".to_string()),
  };

  let open_deadline = Instant::now() + Duration::from_secs(10);
  loop {
    let rem = open_deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
      return ProtocolOutcome::FallbackWebView("Cue Engine.IO open 超时".to_string());
    }
    match tokio::time::timeout(rem, ws.next()).await {
      Ok(Some(Ok(Message::Text(t)))) => {
        if t.starts_with('0') {
          break;
        }
        if t == "2" {
          let _ = ws.send(Message::Text("3".into())).await;
        }
      }
      Ok(Some(Ok(Message::Ping(p)))) => {
        let _ = ws.send(Message::Pong(p)).await;
      }
      Ok(Some(Ok(_))) => continue,
      _ => return ProtocolOutcome::FallbackWebView("Cue Engine.IO open 读取失败".to_string()),
    }
  }

  let connect_pkt = if let Some(tok) = token {
    format!("40{}", serde_json::json!({ "token": tok }))
  } else {
    "40".to_string()
  };
  if ws.send(Message::Text(connect_pkt.into())).await.is_err() {
    return ProtocolOutcome::FallbackWebView("Cue Socket.IO CONNECT 发送失败".to_string());
  }

  let ack_deadline = Instant::now() + Duration::from_secs(10);
  loop {
    let rem = ack_deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
      return ProtocolOutcome::FallbackWebView("Cue Socket.IO CONNECT 确认超时".to_string());
    }
    match tokio::time::timeout(rem, ws.next()).await {
      Ok(Some(Ok(Message::Text(t)))) => {
        if t == "2" {
          let _ = ws.send(Message::Text("3".into())).await;
          continue;
        }
        if t.starts_with("40") {
          break;
        }
        if t.starts_with("44") {
          return ProtocolOutcome::NeedsAuth(format!("Cue Socket.IO 鉴权失败: {t}"));
        }
      }
      Ok(Some(Ok(Message::Ping(p)))) => {
        let _ = ws.send(Message::Pong(p)).await;
      }
      Ok(Some(Ok(_))) => continue,
      _ => return ProtocolOutcome::FallbackWebView("Cue Socket.IO CONNECT Ack 失败".to_string()),
    }
  }

  let last_msg_id = last_remote_event_id
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .unwrap_or("new_session");
  let join_pkt = serde_json::json!([
    "message",
    {
      "id": gen_cue_id22(),
      "type": "join_session",
      "sessionId": session_uid,
      "lastMessageId": last_msg_id,
      "version": 2,
      "timestamp": now_ms()
    }
  ]);
  if ws
    .send(Message::Text(format!("42{join_pkt}").into()))
    .await
    .is_err()
  {
    return ProtocolOutcome::FallbackWebView("Cue join_session 发送失败".to_string());
  }

  ProtocolOutcome::Ok(ws)
}

pub async fn send_and_stream_reply(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  timezone: Option<&str>,
  prompt: &str,
  bound_thread_url: Option<&str>,
  progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> ProtocolOutcome<ProtocolReply> {
  match send_and_stream_reply_with_meta(
    proxy_url,
    cookie_header,
    timezone,
    prompt,
    bound_thread_url,
    None,
    progress_tx,
  )
  .await
  {
    ProtocolOutcome::Ok(res) => ProtocolOutcome::Ok(res.reply),
    ProtocolOutcome::NeedsAuth(m) => ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval {
      partial_text,
      thread_url,
      approval,
    } => ProtocolOutcome::NeedsApproval {
      partial_text,
      thread_url,
      approval,
    },
  }
}

pub async fn send_and_stream_reply_with_meta(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  timezone: Option<&str>,
  prompt: &str,
  bound_thread_url: Option<&str>,
  last_remote_event_id: Option<&str>,
  progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> ProtocolOutcome<CueSendResult> {
  if cookie_header.trim().is_empty() {
    return ProtocolOutcome::NeedsAuth(CUE_LOCAL_READ_FAILED_HINT.to_string());
  }
  let token = extract_cue_token(cookie_header);
  let client = match build_protocol_http_client(proxy_url, 25) {
    Ok(c) => c,
    Err(e) => return ProtocolOutcome::FallbackWebView(e),
  };

  let (session_uid, thread_url) =
    match resolve_session_uid(&client, cookie_header, token.as_deref(), bound_thread_url).await {
      ProtocolOutcome::Ok(pair) => pair,
      ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
      ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
      ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
    };
  let trace = std::env::var("MAAM_CUE_TRACE").as_deref() == Ok("1");
  if trace {
    eprintln!(
      "[cue-trace] session_uid={} thread_url={} token_len={}",
      session_uid,
      thread_url,
      token.as_deref().map_or(0, |s| s.len())
    );
  }

  let mut ws = match open_cue_socketio_ws(
    proxy_url,
    cookie_header,
    token.as_deref(),
    timezone,
    &session_uid,
    last_remote_event_id,
  )
  .await
  {
    ProtocolOutcome::Ok(s) => s,
    ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  let msg_id = gen_cue_id22();
  let sent_at_ms = now_ms();
  let user_msg_pkt = serde_json::json!([
    "message",
    {
      "id": msg_id,
      "type": "user_message",
      "sessionId": session_uid,
      "timestamp": sent_at_ms,
      "agentVersion": "agent",
      "messageType": "text",
      "content": prompt
    }
  ]);
  if ws
    .send(Message::Text(format!("42{user_msg_pkt}").into()))
    .await
    .is_err()
  {
    return ProtocolOutcome::FallbackWebView("Cue user_message 发送失败".to_string());
  }

  let mut acc = CueStreamAccumulator {
    expected_user_msg_id: Some(msg_id.clone()),
    send_started_ms: sent_at_ms,
    ..CueStreamAccumulator::default()
  };
  let total_deadline = Instant::now() + Duration::from_secs(600);
  let mut settle_grace_deadline: Option<Instant> = None;
  let mut last_activity = Instant::now();
  let mut last_emitted = String::new();

  loop {
    let now = Instant::now();
    if now >= total_deadline {
      break;
    }
    let step_timeout = if let Some(grace) = settle_grace_deadline {
      if now >= grace {
        break;
      }
      grace.saturating_duration_since(now)
    } else {
      total_deadline.saturating_duration_since(now).min(Duration::from_secs(30))
    };

    match tokio::time::timeout(step_timeout, ws.next()).await {
      Ok(Some(Ok(Message::Text(t)))) => {
        last_activity = Instant::now();
        if trace {
          eprintln!("[cue-trace] ws-in: {}", &t[..t.len().min(500)]);
        }
        if t == "2" {
          let _ = ws.send(Message::Text("3".into())).await;
          continue;
        }
        if let Some(("message", payload)) = parse_socketio_event_payload(&t) {
          let changed = acc.push_frame(&payload, &session_uid);
          if changed {
            let cur = acc.combined_text();
            if !cur.is_empty() && cur != last_emitted {
              last_emitted = cur.clone();
              if let Some(ref tx) = progress_tx {
                let _ = tx.send(cur);
              }
            }
          }
          if acc.settled {
            if settle_grace_deadline.is_none() {
              let cur = acc.combined_text();
              if cur.is_empty() && acc.attachments.is_empty() {
                settle_grace_deadline = Some(Instant::now() + Duration::from_millis(800));
              } else {
                settle_grace_deadline = Some(Instant::now() + Duration::from_millis(600));
              }
            }
          } else {
            settle_grace_deadline = None;
          }
        }
      }
      Ok(Some(Ok(Message::Ping(p)))) => {
        last_activity = Instant::now();
        let _ = ws.send(Message::Pong(p)).await;
      }
      Ok(Some(Ok(Message::Pong(_)))) => {
        last_activity = Instant::now();
        continue;
      }
      Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
      Ok(Some(Ok(_))) => continue,
      Ok(Some(Err(_))) => break,
      Err(_) => {
        if settle_grace_deadline.is_some() {
          break;
        }
        if last_activity.elapsed() >= Duration::from_secs(90) {
          break;
        }
      }
    }
  }

  let _ = ws.close(None).await;

  let text = acc.combined_text();
  if text.is_empty() && acc.attachments.is_empty() {
    if let Some(err) = acc.error_msg {
      return ProtocolOutcome::FallbackWebView(err);
    }
    eprintln!(
      "[cue-ws] empty reply for session={} user_acked={} seen_running={} settled={}",
      session_uid, acc.user_msg_acked, acc.seen_running, acc.settled
    );
    return ProtocolOutcome::FallbackWebView("Cue 未返回有效回复".to_string());
  }

  let last_event_id = acc.last_event_id.clone();
  let assistant_remote_id = acc.assistant_msg_ids.last().cloned();
  let media = convert_attachments_to_media(proxy_url, cookie_header, &text, acc.attachments).await;

  ProtocolOutcome::Ok(CueSendResult {
    reply: ProtocolReply {
      text,
      media,
      thread_url: Some(thread_url),
    },
    last_event_id,
    user_remote_id: acc.expected_user_msg_id,
    assistant_remote_id,
  })
}

fn scan_session_view_node(
  node: &Value,
  msgs: &mut BTreeMap<String, CueRemoteMessage>,
  latest_event_id: &mut Option<String>,
  latest_ts: &mut u64,
  pending_parent: bool,
) {
  match node {
    Value::Array(arr) => {
      for item in arr {
        scan_session_view_node(item, msgs, latest_event_id, latest_ts, pending_parent);
      }
    }
    Value::Object(map) => {
      let msg_status = map
        .get("messageStatus")
        .and_then(|v| v.as_str())
        .unwrap_or("");
      let is_pending = pending_parent || msg_status == "pending";
      let ev_type = map.get("type").and_then(|v| v.as_str()).unwrap_or("");
      let ev_ts = map.get("timestamp").and_then(|v| v.as_u64()).unwrap_or(0);
      if let Some(id) = map
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
      {
        if ev_type != "chatDelta" && ev_ts >= *latest_ts && ev_type != "" {
          *latest_ts = ev_ts;
          *latest_event_id = Some(id.to_string());
        }
      }
      if ev_type == "chat" && !is_pending {
        let sender = map.get("sender").and_then(|v| v.as_str()).unwrap_or("");
        let role = if sender == "user" {
          Some("user")
        } else if sender == "assistant" {
          Some("assistant")
        } else {
          None
        };
        let hidden = map.get("noRender").and_then(|v| v.as_bool()).unwrap_or(false)
          || map.get("userCanceled").and_then(|v| v.as_bool()).unwrap_or(false);
        if let (Some(role_str), Some(id)) = (
          role,
          map
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        ) {
          if !hidden {
            let content = extract_event_content(map);
            let attachments = extract_event_attachments(map);
            if !content.trim().is_empty() || !attachments.is_empty() {
              let replace = match msgs.get(id) {
                None => true,
                Some(prev) => {
                  content.len() > prev.content.len()
                    || attachments.len() > prev.attachments.len()
                    || ev_ts > prev.created_at_ms
                }
              };
              if replace {
                msgs.insert(
                  id.to_string(),
                  CueRemoteMessage {
                    id: id.to_string(),
                    role: role_str.to_string(),
                    content,
                    created_at_ms: ev_ts,
                    attachments,
                  },
                );
              }
            }
          }
        }
      }
      for (k, v) in map {
        if k == "turns" || k == "events" || k == "event" || k == "blocks" || k == "items" || k == "page" || k == "result" || k == "results" {
          scan_session_view_node(v, msgs, latest_event_id, latest_ts, is_pending);
        }
      }
    }
    _ => {}
  }
}

pub fn parse_session_view_messages(root: &Value) -> (Vec<CueRemoteMessage>, Option<String>) {
  let mut by_id: BTreeMap<String, CueRemoteMessage> = BTreeMap::new();
  let mut latest_event_id: Option<String> = None;
  let mut latest_ts: u64 = 0;
  scan_session_view_node(root, &mut by_id, &mut latest_event_id, &mut latest_ts, false);
  let mut list: Vec<CueRemoteMessage> = by_id.into_values().collect();
  list.sort_by(|a, b| {
    a.created_at_ms
      .cmp(&b.created_at_ms)
      .then_with(|| a.id.cmp(&b.id))
  });
  (list, latest_event_id)
}

pub async fn fetch_session_messages(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  bound_thread_url: Option<&str>,
) -> ProtocolOutcome<(String, String, Vec<CueRemoteMessage>, Option<String>)> {
  if cookie_header.trim().is_empty() {
    return ProtocolOutcome::NeedsAuth(CUE_LOCAL_READ_FAILED_HINT.to_string());
  }
  let token = extract_cue_token(cookie_header);
  let client = match build_protocol_http_client(proxy_url, 20) {
    Ok(c) => c,
    Err(e) => return ProtocolOutcome::FallbackWebView(e),
  };

  let (session_uid, thread_url) =
    match resolve_session_uid(&client, cookie_header, token.as_deref(), bound_thread_url).await {
      ProtocolOutcome::Ok(pair) => pair,
      ProtocolOutcome::NeedsAuth(m) => return ProtocolOutcome::NeedsAuth(m),
      ProtocolOutcome::FallbackWebView(m) => return ProtocolOutcome::FallbackWebView(m),
      ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
    };

  let mut last_err = None;
  for suffix in ["&layout=events", ""] {
    let url = format!(
      "{CUE_API_ORIGIN}/api/chat/getSessionView?sessionId={session_uid}&type=private{suffix}"
    );
    let resp = match client
      .get(&url)
      .headers(cue_rpc_headers(cookie_header, token.as_deref()))
      .send()
      .await
    {
      Ok(r) => r,
      Err(e) => {
        last_err = Some(format!("Cue 会话拉取失败: {e}"));
        continue;
      }
    };
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
      return ProtocolOutcome::NeedsAuth(format!("Cue 登录已失效 (HTTP {})", status.as_u16()));
    }
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
      last_err = Some(format!("Cue getSessionView HTTP {}", status.as_u16()));
      continue;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
      last_err = Some("Cue getSessionView JSON 无效".to_string());
      continue;
    };
    let (msgs, latest_event_id) = parse_session_view_messages(&parsed);
    if !msgs.is_empty() || suffix.is_empty() {
      return ProtocolOutcome::Ok((session_uid, thread_url, msgs, latest_event_id));
    }
  }

  ProtocolOutcome::FallbackWebView(last_err.unwrap_or_else(|| "Cue getSessionView 请求失败".to_string()))
}

#[allow(dead_code)]
pub enum CueListenerOutcome {
  Stopped,
  NeedsAuth(String),
  Disconnected(String),
}

pub async fn run_cue_session_listener(
  proxy_url: Option<&url::Url>,
  cookie_header: &str,
  timezone: Option<&str>,
  bound_thread_url: Option<&str>,
  last_remote_event_id: Option<&str>,
  mut cancel_rx: tokio::sync::watch::Receiver<bool>,
  event_tx: tokio::sync::mpsc::UnboundedSender<(String, Option<String>, Vec<CueRemoteMessage>)>,
) -> CueListenerOutcome {
  if cookie_header.trim().is_empty() {
    return CueListenerOutcome::NeedsAuth(CUE_LOCAL_READ_FAILED_HINT.to_string());
  }
  let token = extract_cue_token(cookie_header);
  let client = match build_protocol_http_client(proxy_url, 20) {
    Ok(c) => c,
    Err(e) => return CueListenerOutcome::Disconnected(e),
  };

  let (session_uid, thread_url) =
    match resolve_session_uid(&client, cookie_header, token.as_deref(), bound_thread_url).await {
      ProtocolOutcome::Ok(pair) => pair,
      ProtocolOutcome::NeedsAuth(m) => return CueListenerOutcome::NeedsAuth(m),
      ProtocolOutcome::FallbackWebView(m) => return CueListenerOutcome::Disconnected(m),
      ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
    };

  let mut ws = match open_cue_socketio_ws(
    proxy_url,
    cookie_header,
    token.as_deref(),
    timezone,
    &session_uid,
    last_remote_event_id,
  )
  .await
  {
    ProtocolOutcome::Ok(s) => s,
    ProtocolOutcome::NeedsAuth(m) => return CueListenerOutcome::NeedsAuth(m),
    ProtocolOutcome::FallbackWebView(m) => return CueListenerOutcome::Disconnected(m),
    ProtocolOutcome::NeedsApproval { .. } => unreachable!(),
  };

  let mut acc = CueStreamAccumulator::default();
  let mut emitted_sigs: std::collections::HashMap<String, (usize, usize)> =
    std::collections::HashMap::new();
  let mut delta_ts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
  let mut last_activity = Instant::now();

  loop {
    if *cancel_rx.borrow() {
      let _ = ws.close(None).await;
      return CueListenerOutcome::Stopped;
    }
    tokio::select! {
      _ = cancel_rx.changed() => {
        if *cancel_rx.borrow() {
          let _ = ws.close(None).await;
          return CueListenerOutcome::Stopped;
        }
      }
      frame = tokio::time::timeout(Duration::from_secs(35), ws.next()) => {
        match frame {
          Ok(Some(Ok(Message::Text(t)))) => {
            last_activity = Instant::now();
            if t == "2" {
              let _ = ws.send(Message::Text("3".into())).await;
              continue;
            }
            if let Some(("message", payload)) = parse_socketio_event_payload(&t) {
              let mut direct_msgs: BTreeMap<String, CueRemoteMessage> = BTreeMap::new();
              let mut latest_id = acc.last_event_id.clone();
              let mut latest_ts = 0u64;
              if let Some(sid) = payload.get("sessionId").and_then(|v| v.as_str()) {
                if !sid.is_empty() && sid != session_uid {
                  continue;
                }
              }
              if let Some(ev) = payload.get("event").and_then(|v| v.as_object()) {
                if ev.get("type").and_then(|v| v.as_str()) == Some("chatDelta") {
                  if let (Some(tid), Some(ts)) = (
                    ev.get("targetEventId").and_then(|v| v.as_str()),
                    ev.get("timestamp").and_then(|v| v.as_u64()),
                  ) {
                    delta_ts.entry(tid.to_string()).or_insert(ts);
                  }
                }
              }
              acc.push_frame(&payload, &session_uid);
              if let Some(id) = acc.last_event_id.as_ref() {
                latest_id = Some(id.clone());
              }
              scan_session_view_node(&payload, &mut direct_msgs, &mut latest_id, &mut latest_ts, false);

              let mut out_batch: Vec<CueRemoteMessage> = Vec::new();
              for (_, msg) in direct_msgs {
                if msg.role == "assistant" {
                  let sig = (msg.content.len(), msg.attachments.len());
                  if emitted_sigs.get(&msg.id) != Some(&sig) {
                    emitted_sigs.insert(msg.id.clone(), sig);
                    out_batch.push(msg);
                  }
                }
              }
              if acc.settled {
                for id in &acc.active_order {
                  if id == "_default" || emitted_sigs.contains_key(id) {
                    continue;
                  }
                  if let Some(txt) = acc.streams.get(id) {
                    let clean = txt.trim();
                    if !clean.is_empty() {
                      emitted_sigs.insert(id.clone(), (clean.len(), 0));
                      out_batch.push(CueRemoteMessage {
                        id: id.clone(),
                        role: "assistant".to_string(),
                        content: clean.to_string(),
                        created_at_ms: delta_ts.get(id).copied().unwrap_or_else(now_ms),
                        attachments: Vec::new(),
                      });
                    }
                  }
                }
                acc.streams.clear();
                acc.active_order.clear();
                acc.settled = false;
              }
              if !out_batch.is_empty() {
                if event_tx.send((thread_url.clone(), latest_id, out_batch)).is_err() {
                  let _ = ws.close(None).await;
                  return CueListenerOutcome::Stopped;
                }
              }
            }
          }
          Ok(Some(Ok(Message::Ping(p)))) => {
            last_activity = Instant::now();
            let _ = ws.send(Message::Pong(p)).await;
          }
          Ok(Some(Ok(Message::Pong(_)))) => {
            last_activity = Instant::now();
          }
          Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
            return CueListenerOutcome::Disconnected("Cue WS 已关闭".to_string());
          }
          Ok(Some(Ok(_))) => {}
          Ok(Some(Err(e))) => {
            return CueListenerOutcome::Disconnected(format!("Cue WS 读取出错: {e}"));
          }
          Err(_) => {
            if last_activity.elapsed() >= Duration::from_secs(90) {
              let _ = ws.close(None).await;
              return CueListenerOutcome::Disconnected("Cue WS 心跳超时".to_string());
            }
          }
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn extracts_session_id_cookie_and_uid_from_url() {
    assert_eq!(
      extract_cue_token("foo=1; cue_session_id=tok_cue%3D1; bar=2").as_deref(),
      Some("tok_cue=1")
    );
    assert_eq!(
      extract_cue_token("foo=1; session_id=tok_abc123; bar=2").as_deref(),
      Some("tok_abc123")
    );
    assert_eq!(
      extract_cue_callback_token(
        "cue://oauth/desktop-callback?token=tok_xyz&nonce=n123",
        Some("n123")
      )
      .unwrap(),
      "tok_xyz"
    );
    assert!(
      extract_cue_callback_token("cue://oauth/desktop-callback?token=tok_xyz&nonce=wrong", Some("n123")).is_err()
    );
    assert_eq!(
      extract_cue_token_from_input("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc.def").as_deref(),
      Some("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc.def")
    );
    assert_eq!(
      extract_session_uid_from_url("https://cue.im/chat/sess_987").as_deref(),
      Some("sess_987")
    );
    assert_eq!(
      extract_session_uid_from_url("sess_987").as_deref(),
      Some("sess_987")
    );
  }

  #[test]
  fn parses_socketio_message_and_accumulates_deltas() {
    let delta_pkt = r#"42["message",{"type":"event","sessionId":"s1","event":{"type":"chatDelta","id":"d1","targetEventId":"m1","sender":"assistant","delta":{"content":"Hello"}}}]"#;
    let (_, val1) = parse_socketio_event_payload(delta_pkt).unwrap();
    let delta_pkt2 = r#"42["message",{"type":"event","sessionId":"s1","event":{"type":"chatDelta","id":"d2","targetEventId":"m1","sender":"assistant","delta":{"content":" Cue"}}}]"#;
    let (_, val2) = parse_socketio_event_payload(delta_pkt2).unwrap();
    let done_pkt = r#"42["message",{"type":"event","sessionId":"s1","event":{"type":"statusUpdate","agentStatus":"stopped"}}]"#;
    let (_, val3) = parse_socketio_event_payload(done_pkt).unwrap();

    let mut acc = CueStreamAccumulator::default();
    assert!(acc.push_frame(&val1, "s1"));
    assert!(!acc.push_frame(&val1, "s1"));
    assert!(acc.push_frame(&val2, "s1"));
    assert_eq!(acc.combined_text(), "Hello Cue");
    assert!(acc.push_frame(&val3, "s1"));
    assert!(acc.settled);
  }

  #[test]
  fn ignores_waiting_snapshot_and_stale_status_updates() {
    let mut acc = CueStreamAccumulator {
      expected_user_msg_id: Some("u1".to_string()),
      ..CueStreamAccumulator::default()
    };
    let ack = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "chat", "id": "u1", "sender": "user", "timestamp": 2000, "content": "hi" }
    });
    assert!(!acc.push_frame(&ack, "s1"));
    assert!(acc.user_msg_acked);
    assert_eq!(acc.user_msg_ack_ts, Some(2000));

    let stale_stop = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "statusUpdate", "id": "st0", "agentStatus": "stopped", "timestamp": 1500 }
    });
    assert!(!acc.push_frame(&stale_stop, "s1"));
    assert!(!acc.settled);

    let snapshot_stop = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "statusUpdate", "id": "st1", "agentStatus": "stopped", "fromSnapshot": true, "timestamp": 2100 }
    });
    assert!(!acc.push_frame(&snapshot_stop, "s1"));
    assert!(!acc.settled);

    let waiting = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "statusUpdate", "id": "st2", "agentStatus": "waiting", "timestamp": 2200 }
    });
    assert!(!acc.push_frame(&waiting, "s1"));
    assert!(!acc.settled);

    let notify = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": {
        "type": "eventsNotifyEventsAfter",
        "events": [
          { "type": "chat", "id": "a1", "sender": "assistant", "timestamp": 2300, "content": "详细结果已送达" }
        ]
      }
    });
    assert!(acc.push_frame(&notify, "s1"));
    assert_eq!(acc.combined_text(), "详细结果已送达");

    let real_stop = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "statusUpdate", "id": "st3", "agentStatus": "stopped", "timestamp": 2400 }
    });
    assert!(acc.push_frame(&real_stop, "s1"));
    assert!(acc.settled);
    assert_eq!(acc.last_event_id.as_deref(), Some("st3"));
  }

  #[test]
  fn parses_session_view_events_and_turns_deduped_sorted() {
    let payload = serde_json::json!({
      "status": "ready",
      "events": [
        { "id": "m2", "type": "chat", "sender": "assistant", "timestamp": 200, "content": "还没完全整理完。" },
        { "id": "m2", "type": "chat", "sender": "assistant", "timestamp": 200, "content": "还没完全整理完。" },
        { "id": "m_hid", "type": "chat", "sender": "assistant", "timestamp": 250, "noRender": true, "content": "internal" },
        { "id": "m1", "type": "chat", "sender": "user", "timestamp": 100, "content": "看完了吗" }
      ],
      "turns": [
        {
          "events": [
            { "id": "m3", "type": "chat", "sender": "assistant", "timestamp": 300, "content": "整理完毕的详细结果" }
          ]
        }
      ]
    });
    let (msgs, latest) = parse_session_view_messages(&payload);
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0].id, "m1");
    assert_eq!(msgs[1].id, "m2");
    assert_eq!(msgs[2].id, "m3");
    assert_eq!(latest.as_deref(), Some("m3"));
  }

  #[test]
  fn parses_list_agents_v2_profiles() {
    let payload = serde_json::json!({
      "agents": [
        {
          "uid": "ag-research",
          "sessionUid": "sess-research",
          "name": "调研助手",
          "description": "负责深挖资料",
          "isManus": false
        },
        {
          "uid": "ag-manus",
          "sessionUid": "sess-manus",
          "name": "Manus 主角",
          "isManus": true
        },
        {
          "uid": "ag-empty",
          "sessionUid": "   ",
          "name": "无效"
        }
      ]
    });
    let list = parse_cue_agents_list(&payload);
    assert_eq!(list.len(), 2);
    assert!(list[0].is_manus);
    assert_eq!(list[0].agent_uid, "ag-manus");
    assert_eq!(list[1].agent_uid, "ag-research");
    assert_eq!(list[1].description.as_deref(), Some("负责深挖资料"));
  }

  #[test]
  fn ignores_replayed_history_before_user_msg_ack() {
    let mut acc = CueStreamAccumulator {
      expected_user_msg_id: Some("u_new".to_string()),
      send_started_ms: 50_000,
      ..CueStreamAccumulator::default()
    };

    // Snapshot / history replay pushed right after join_session("new_session") before user_msg ack
    let replay = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": {
        "type": "eventsNotifyEventsAfter",
        "events": [
          { "type": "chat", "id": "old_a1", "sender": "assistant", "timestamp": 10_000, "content": "历史回复 A" },
          { "type": "chat", "id": "old_a2", "sender": "assistant", "timestamp": 20_000, "content": "历史回复 B" },
          { "type": "statusUpdate", "id": "old_st", "agentStatus": "stopped", "timestamp": 20_001 }
        ]
      }
    });
    assert!(!acc.push_frame(&replay, "s1"));
    assert_eq!(acc.combined_text(), "");
    assert!(!acc.settled);
    assert!(acc.last_event_id.is_none());

    // Actual ack of newly sent user message
    let ack = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": { "type": "chat", "id": "u_new", "sender": "user", "timestamp": 50_100, "content": "你好" }
    });
    assert!(!acc.push_frame(&ack, "s1"));
    assert!(acc.user_msg_acked);

    // Current turn reply after ack
    let delta = serde_json::json!({
      "type": "event",
      "sessionId": "s1",
      "event": {
        "type": "chatDelta",
        "id": "d_new",
        "targetEventId": "a_new",
        "sender": "assistant",
        "timestamp": 50_200,
        "delta": { "content": "新角色当前回复" }
      }
    });
    assert!(acc.push_frame(&delta, "s1"));
    assert_eq!(acc.combined_text(), "新角色当前回复");
  }

  #[test]
  fn cue_cookie_origin_and_attachment_kind_classification() {
    assert!(cue_should_send_cookie("https://api.manus.im/files/img.png"));
    assert!(cue_should_send_cookie("https://cue.im/assets/a.png"));
    assert!(cue_should_send_cookie("https://files.cue.ai/a.png"));
    assert!(!cue_should_send_cookie("https://s3.amazonaws.com/bucket/a.png?X-Amz-Signature=123"));

    assert_eq!(
      classify_cue_attachment_kind("https://cdn.example.com/signed-blob-no-ext", None, None),
      "image"
    );
    assert_eq!(
      classify_cue_attachment_kind("https://cdn.example.com/report.pdf", Some("application/pdf"), Some("report.pdf")),
      "document"
    );
    assert_eq!(
      classify_cue_attachment_kind("https://cdn.example.com/clip.mp4", Some("video/mp4"), Some("clip.mp4")),
      "video"
    );
  }

  #[test]
  fn only_server_side_rejections_count_as_logged_out() {
    // 本地空读 / 本地读取失败都不是登录失效
    assert!(!is_server_auth_rejection(CUE_LOCAL_READ_FAILED_HINT));
    assert!(!is_server_auth_rejection("Cue 用户登录态无效"));
    assert!(!is_server_auth_rejection(""));
    assert!(!is_server_auth_rejection("Cue RPC 请求失败: connection reset"));
    // 服务端明确 401/403 / unauthenticated 才算
    assert!(is_server_auth_rejection("Cue 登录已失效 (HTTP 401)"));
    assert!(is_server_auth_rejection("Cue 登录已失效 (HTTP 403)"));
    assert!(is_server_auth_rejection("Cue 认证失效 (unauthenticated)"));
    assert!(is_server_auth_rejection("Cue Socket.IO 鉴权失败: 44{}"));
    // 只解析名字，不碰值
    assert_eq!(
      cookie_names_from_header("cue_session_id=secret_a; session_id=secret_b; ; broken"),
      vec!["cue_session_id".to_string(), "session_id".to_string()]
    );
    let summary = describe_cookie_header("cue_session_id=secret_a; session_id=secret_b");
    assert_eq!(summary, "count=2 names=[\"cue_session_id\", \"session_id\"] len=44");
    assert!(!summary.contains("secret"));
  }

  #[test]
  fn extracts_attachments_from_fallback_fields_and_contents() {
    let ev = serde_json::json!({
      "type": "chat",
      "attachments": [
        { "imageUrl": "https://files.manus.im/gen1.png", "fileName": "gen1.png", "contentType": "image/png" },
        { "downloadUrl": "https://cdn.example.com/report.pdf", "name": "report.pdf", "mimeType": "application/pdf" }
      ],
      "contents": [
        { "type": "image", "publicUrl": "https://files.manus.im/gen2.png", "filename": "gen2.png" },
        { "type": "image", "publicUrl": "https://files.manus.im/hidden.png", "noRender": true }
      ]
    });
    let atts = extract_event_attachments(ev.as_object().unwrap());
    assert_eq!(atts.len(), 3);
    assert_eq!(atts[0].0, "https://files.manus.im/gen1.png");
    assert_eq!(atts[0].1.as_deref(), Some("image/png"));
    assert_eq!(atts[0].2.as_deref(), Some("gen1.png"));
    assert_eq!(atts[1].0, "https://cdn.example.com/report.pdf");
    assert_eq!(atts[2].0, "https://files.manus.im/gen2.png");
  }

  // ── Cue 额度两层语义（每日重置层 + 账户长期池） ───────────────────────────

  #[test]
  fn cue_quota_daily_full_with_longterm_pool_exposes_total() {
    // 真实抓包形态：每日 300/300 满，长期池 1000，total 1300
    let credits = serde_json::json!({
      "freeCredits": 1000,
      "maxRefreshCredits": 300,
      "refreshCredits": 300,
      "totalCredits": 1300,
      "refreshInterval": "daily",
      "nextRefreshTime": "2026-12-14T16:00:00Z",
      "userFlag": { "drc16": false }
    });
    let user_info = serde_json::json!({ "membershipVersion": "pro" });
    let (text, percent, detail) = build_cue_quota(&user_info, Some(&credits), None);

    let text = text.expect("daily 分支必须给出文案");
    let percent = percent.expect("daily 分支必须给出剩余百分比");
    let detail = detail.expect("daily 分支必须给出明细");

    // 每日层满 → 已用 0%，剩余 100%
    assert_eq!(detail.plan_used_percent, Some(0));
    assert_eq!(percent, 100);
    // 不能显示"用尽"
    assert!(!text.contains("用尽"), "文案不应出现用尽: {text}");
    // 文案必须把总数/长期层摆出来，不能只说每日那层
    assert!(text.contains("1300"), "文案应含总数 1300: {text}");
    assert!(text.contains("1000"), "文案应含长期池 1000: {text}");
    assert_eq!(text, "余 1300（每日 300+1000）");
    // 长期层单独一条，且没有发放总量就不给假百分比
    assert_eq!(detail.extra_label.as_deref(), Some("长期积分"));
    assert_eq!(detail.extra_value.as_deref(), Some("余 1000"));
    assert_eq!(detail.extra_used_percent, None);
    // label 优先级：refreshInterval == "daily" 时直接叫「每日积分」，不用 membership 名
    assert_eq!(detail.plan_label, "每日积分");
    assert_eq!(detail.plan_subtext.as_deref(), Some("每日 300/300 · 长期 1000 · 共 1300"));
  }

  #[test]
  fn cue_quota_daily_exhausted_but_longterm_pool_alive_is_not_exhausted() {
    // 每日 0/300 打空，长期池还剩 500
    let credits = serde_json::json!({
      "freeCredits": 500,
      "maxRefreshCredits": 300,
      "refreshCredits": 0,
      "totalCredits": 500,
      "refreshInterval": "daily"
    });
    let (text, percent, detail) = build_cue_quota(&serde_json::json!({}), Some(&credits), None);
    let text = text.expect("应给出文案");
    let percent = percent.expect("应给出剩余百分比");
    let detail = detail.expect("应给出明细");

    assert!(!text.contains("已用尽"), "长期池还有 500，不能说已用尽: {text}");
    assert_eq!(text, "每日用尽 · 余 500");
    // 主进度条口径 = 每日层：每日已用 100%、剩余 0%
    assert_eq!(detail.plan_used_percent, Some(100));
    assert_eq!(percent, 0);
    assert_eq!(detail.extra_label.as_deref(), Some("长期积分"));
    assert_eq!(detail.extra_value.as_deref(), Some("余 500"));
    assert_eq!(detail.extra_used_percent, None);
  }

  #[test]
  fn cue_quota_all_zero_is_exhausted_with_matching_percent() {
    // 每日 0/300，长期池 0，total 0 —— 真的用尽
    let credits = serde_json::json!({
      "freeCredits": 0,
      "maxRefreshCredits": 300,
      "refreshCredits": 0,
      "totalCredits": 0
    });
    let (text, percent, detail) = build_cue_quota(&serde_json::json!({}), Some(&credits), None);
    let text = text.expect("应给出文案");
    let detail = detail.expect("应给出明细");
    assert_eq!(text, "已用尽");
    assert_eq!(detail.plan_used_percent, Some(100), "文案已用尽时百分比必须是 100，不能是 0");
    assert_eq!(percent, Some(0));
    assert_eq!(detail.extra_value.as_deref(), Some("已用完"));
    assert_eq!(detail.extra_used_percent, Some(100));

    // 另一形态：没有周期上限，只剩 total=0
    let no_cap = serde_json::json!({ "freeCredits": 0, "totalCredits": 0 });
    let (text2, percent2, detail2) = build_cue_quota(&serde_json::json!({}), Some(&no_cap), None);
    assert_eq!(text2.as_deref(), Some("已用尽（剩余 0）"));
    assert_eq!(percent2, Some(0));
    assert_eq!(detail2.and_then(|d| d.plan_used_percent), Some(100));
  }

  #[test]
  fn cue_quota_without_any_source_returns_all_none() {
    let (text, percent, detail) = build_cue_quota(&serde_json::json!({}), None, None);
    assert_eq!(text, None);
    assert_eq!(percent, None);
    assert_eq!(detail, None);
  }

  #[test]
  fn cue_quota_reads_nested_credits_wrapper() {
    // gRPC-Gateway 把结果包在 {"credits": {...}} 里，json_num 的递归包裹要能命中
    let wrapped = serde_json::json!({
      "credits": {
        "freeCredits": 1000,
        "refreshCredits": 300,
        "maxRefreshCredits": 300,
        "totalCredits": 1300,
        "refreshInterval": "daily"
      }
    });
    let (text, percent, detail) = build_cue_quota(&serde_json::json!({}), Some(&wrapped), None);
    let text = text.expect("包裹形态必须被解析");
    let detail = detail.expect("包裹形态必须给出明细");
    assert_eq!(text, "余 1300（每日 300+1000）");
    assert_eq!(percent, Some(100));
    assert_eq!(detail.plan_used_percent, Some(0));
    assert_eq!(detail.extra_value.as_deref(), Some("余 1000"));

    // 同样的包裹出现在 freeQuota 路径（无 credits 时）也应命中
    let wrapped_free = serde_json::json!({
      "freeQuota": { "leftQuota": 40, "totalQuota": 100 }
    });
    let (t2, p2, d2) = build_cue_quota(&serde_json::json!({}), None, Some(&wrapped_free));
    assert_eq!(t2.as_deref(), Some("60%（剩余 40）"));
    assert_eq!(p2, Some(40));
    assert_eq!(d2.and_then(|d| d.plan_used_percent), Some(60));
  }

  #[test]
  fn cue_quota_daily_full_but_longterm_empty_is_not_all_good() {
    // 每日 300/300 满格，但长期池已经见底 —— 不能整条显示成"一切正常"
    let credits = serde_json::json!({
      "freeCredits": 0,
      "maxRefreshCredits": 300,
      "refreshCredits": 300,
      "totalCredits": 300,
      "refreshInterval": "daily"
    });
    let (text, percent, detail) = build_cue_quota(&serde_json::json!({}), Some(&credits), None);
    let text = text.expect("应给出文案");
    let detail = detail.expect("应给出明细");
    assert_eq!(text, "满额（剩余 300）");
    assert_eq!(percent, Some(100));
    assert_eq!(detail.plan_used_percent, Some(0));
    // 长期层必须显式暴露为已用完，而不是被省略
    assert_eq!(detail.extra_label.as_deref(), Some("长期积分"));
    assert_eq!(detail.extra_value.as_deref(), Some("已用完"));
    assert_eq!(detail.extra_used_percent, Some(100));
  }
}
