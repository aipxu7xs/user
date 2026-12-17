//! OpenAI 兼容本地 API（对标 muse2grid 的本地 API 层）：
//! 把 Muse 账号池暴露为 `POST /v1/chat/completions`，供 Cursor / Claude Code /
//! Antigravity 等外部 AI 编辑器通过 OpenAI SDK 直接调用。
//!
//! 请求路由：自动挑选额度健康的 Muse 账号（走安全配额保护 + 协议直连）。

use crate::browser_bridge::{constant_time_eq, generate_bridge_token};
use crate::storage::OpenAiApiConfig;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex as TokioMutex};
use tokio::time::Duration;

fn default_openai_api_port() -> u16 {
  crate::storage::default_openai_api_port()
}

pub struct OpenAiApiRuntime {
  config: StdMutex<OpenAiApiConfig>,
  running: AtomicBool,
  last_error: StdMutex<Option<String>>,
  server_stop: StdMutex<Option<oneshot::Sender<()>>>,
  server_handle: TokioMutex<Option<tauri::async_runtime::JoinHandle<()>>>,
  lifecycle_lock: TokioMutex<()>,
}

#[derive(Debug, Clone)]
pub struct OpenAiApiStatus {
  pub enabled: bool,
  pub running: bool,
  pub port: u16,
  pub api_key: String,
  pub endpoint: String,
  pub last_error: Option<String>,
}

impl OpenAiApiRuntime {
  pub fn new(initial_cfg: OpenAiApiConfig) -> Arc<Self> {
    let mut cfg = initial_cfg;
    if cfg.port < 1024 {
      cfg.port = default_openai_api_port();
    }
    if cfg.api_key.trim().is_empty() {
      cfg.api_key = format!("m2a_{}", generate_bridge_token());
    }
    Arc::new(Self {
      config: StdMutex::new(cfg),
      running: AtomicBool::new(false),
      last_error: StdMutex::new(None),
      server_stop: StdMutex::new(None),
      server_handle: TokioMutex::new(None),
      lifecycle_lock: TokioMutex::new(()),
    })
  }

  pub fn status(&self) -> OpenAiApiStatus {
    let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
    let port = if cfg.port >= 1024 {
      cfg.port
    } else {
      default_openai_api_port()
    };
    let last_error = self.last_error.lock().ok().and_then(|g| g.clone());
    OpenAiApiStatus {
      enabled: cfg.enabled,
      running: self.running.load(Ordering::SeqCst),
      port,
      api_key: cfg.api_key,
      endpoint: format!("http://127.0.0.1:{port}/v1"),
      last_error,
    }
  }

  pub fn stop(&self) {
    if let Ok(mut stop_guard) = self.server_stop.lock() {
      if let Some(tx) = stop_guard.take() {
        let _ = tx.send(());
      }
    }
    self.running.store(false, Ordering::SeqCst);
  }

  pub async fn sync_with_config(
    self: &Arc<Self>,
    mgr: Arc<crate::session_manager::SessionManager>,
    app: tauri::AppHandle,
    mut next_cfg: OpenAiApiConfig,
  ) {
    let _guard = self.lifecycle_lock.lock().await;
    self.stop();
    if let Some(prev) = self.server_handle.lock().await.take() {
      let _ = tokio::time::timeout(Duration::from_millis(600), prev).await;
    }
    if next_cfg.port < 1024 {
      next_cfg.port = default_openai_api_port();
    }
    if next_cfg.api_key.trim().is_empty() {
      next_cfg.api_key = format!("m2a_{}", generate_bridge_token());
    }
    if let Ok(mut g) = self.config.lock() {
      *g = next_cfg.clone();
    }
    if let Ok(mut err_g) = self.last_error.lock() {
      *err_g = None;
    }
    if !next_cfg.enabled {
      return;
    }
    let bind_addr = format!("127.0.0.1:{}", next_cfg.port);
    let listener = match TcpListener::bind(&bind_addr).await {
      Ok(l) => l,
      Err(err) => {
        if let Ok(mut err_g) = self.last_error.lock() {
          *err_g = Some(format!("绑定 OpenAI API 端口 {bind_addr} 失败: {err}"));
        }
        return;
      }
    };

    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    if let Ok(mut sg) = self.server_stop.lock() {
      *sg = Some(stop_tx);
    }
    self.running.store(true, Ordering::SeqCst);
    let rt = Arc::clone(self);
    let expected_key = next_cfg.api_key.clone();
    let handle = tauri::async_runtime::spawn(async move {
      loop {
        tokio::select! {
          _ = &mut stop_rx => break,
          accepted = listener.accept() => {
            match accepted {
              Ok((stream, _)) => {
                let mgr_conn = Arc::clone(&mgr);
                let app_conn = app.clone();
                let key_conn = expected_key.clone();
                tauri::async_runtime::spawn(async move {
                  let _ = handle_openai_http(stream, mgr_conn, &app_conn, &key_conn).await;
                });
              }
              Err(err) => {
                if let Ok(mut err_g) = rt.last_error.lock() {
                  *err_g = Some(format!("OpenAI API 接收连接失败: {err}"));
                }
                break;
              }
            }
          }
        }
      }
      rt.running.store(false, Ordering::SeqCst);
    });
    *self.server_handle.lock().await = Some(handle);
  }
}

async fn write_http(
  stream: &mut tokio::net::TcpStream,
  status: &str,
  content_type: &str,
  body: &str,
  extra_headers: &[(&str, &str)],
) -> Result<(), std::io::Error> {
  let bytes = body.as_bytes();
  let mut header = format!(
    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
    bytes.len()
  );
  for (k, v) in extra_headers {
    header.push_str(&format!("{k}: {v}\r\n"));
  }
  header.push_str("\r\n");
  stream.write_all(header.as_bytes()).await?;
  stream.write_all(bytes).await?;
  stream.flush().await
}

async fn write_json_response(
  stream: &mut tokio::net::TcpStream,
  status: &str,
  body: &str,
) -> Result<(), std::io::Error> {
  write_http(
    stream,
    status,
    "application/json; charset=utf-8",
    body,
    &[("Access-Control-Allow-Origin", "*")],
  )
  .await
}

async fn write_sse_chunk(
  stream: &mut tokio::net::TcpStream,
  payload: &str,
) -> Result<(), std::io::Error> {
  stream.write_all(b"data: ").await?;
  stream.write_all(payload.as_bytes()).await?;
  stream.write_all(b"\n\n").await?;
  stream.flush().await
}

async fn read_http_request(
  stream: &mut tokio::net::TcpStream,
) -> Result<(String, HashMap<String, String>, Vec<u8>), String> {
  let mut buf = vec![0u8; 65536];
  let mut total = 0usize;
  let header_end;
  loop {
    if total >= buf.len() {
      return Err("请求过大".to_string());
    }
    let n = stream
      .read(&mut buf[total..])
      .await
      .map_err(|e| format!("读取请求失败: {e}"))?;
    if n == 0 {
      return Err("连接关闭".to_string());
    }
    total += n;
    if let Some(pos) = find_header_end(&buf[..total]) {
      header_end = pos;
      break;
    }
  }
  let raw = String::from_utf8_lossy(&buf[..header_end]).to_string();
  let mut lines = raw.split("\r\n");
  let request_line = lines.next().unwrap_or("").to_string();
  let mut headers = HashMap::new();
  for line in lines {
    if let Some((k, v)) = line.split_once(':') {
      headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
  }
  let content_length = headers
    .get("content-length")
    .and_then(|v| v.parse::<usize>().ok())
    .unwrap_or(0);
  let body_start = header_end + 4;
  let mut body = buf[body_start.min(total)..total].to_vec();
  while body.len() < content_length {
    let n = stream
      .read(&mut buf)
      .await
      .map_err(|e| format!("读取请求体失败: {e}"))?;
    if n == 0 {
      break;
    }
    body.extend_from_slice(&buf[..n]);
  }
  body.truncate(content_length);
  Ok((request_line, headers, body))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
  buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn json_error(code: &str, message: &str) -> String {
  serde_json::json!({
    "error": { "message": message, "type": code, "code": code.to_lowercase() }
  })
  .to_string()
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
  #[serde(default)]
  messages: Vec<ChatMessage>,
  #[serde(default)]
  stream: bool,
  #[allow(dead_code)]
  #[serde(default)]
  model: Option<String>,
  #[allow(dead_code)]
  #[serde(default)]
  temperature: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
  #[serde(default)]
  role: String,
  #[serde(default)]
  content: serde_json::Value,
}

impl ChatMessage {
  fn content_text(&self) -> String {
    match &self.content {
      serde_json::Value::String(s) => s.clone(),
      serde_json::Value::Array(items) => items
        .iter()
        .filter_map(|it| {
          if it.get("type").and_then(|t| t.as_str()) == Some("text") {
            it.get("text").and_then(|t| t.as_str()).map(ToString::to_string)
          } else {
            None
          }
        })
        .collect::<Vec<_>>()
        .join("\n"),
      _ => String::new(),
    }
  }
}

/// 把 OpenAI messages 数组拼接为单条 prompt 发给 Muse。
fn build_prompt_from_messages(messages: &[ChatMessage]) -> String {
  let mut parts: Vec<String> = Vec::new();
  for msg in messages {
    let text = msg.content_text();
    if text.trim().is_empty() {
      continue;
    }
    match msg.role.as_str() {
      "system" | "developer" => parts.push(format!("【系统设定】\n{text}")),
      "user" => parts.push(text),
      "assistant" => parts.push(format!("【上一轮助手回复（供参考）】\n{text}")),
      _ => parts.push(text),
    }
  }
  parts.join("\n\n")
}

async fn handle_openai_http(
  mut stream: tokio::net::TcpStream,
  mgr: Arc<crate::session_manager::SessionManager>,
  app: &tauri::AppHandle,
  expected_key: &str,
) {
  let (request_line, headers, body) = match read_http_request(&mut stream).await {
    Ok(v) => v,
    Err(_) => return,
  };
  let method = request_line.split_whitespace().next().unwrap_or("");
  let path = request_line.split_whitespace().nth(1).unwrap_or("/");
  let path = path.split('?').next().unwrap_or(path);

  // CORS 预检
  if method == "OPTIONS" {
    let _ = write_http(
      &mut stream,
      "204 No Content",
      "text/plain",
      "",
      &[
        ("Access-Control-Allow-Origin", "*"),
        ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
        ("Access-Control-Allow-Headers", "Authorization, Content-Type"),
      ],
    )
    .await;
    return;
  }

  // Bearer 鉴权：/v1/models 免鉴权（本机服务、仅列模型名、无敏感信息，
  // 对齐「本机 Ollama 可留空」体验，方便直连成员界面拉取模型）；
  // /v1/chat/completions 仍需鉴权。
  let is_models_endpoint = matches!((method, path), ("GET", "/v1/models") | ("GET", "/models"));
  if !is_models_endpoint {
    let auth_ok = headers
      .get("authorization")
      .and_then(|v| v.strip_prefix("Bearer "))
      .map(|tok| constant_time_eq(tok.trim(), expected_key))
      .unwrap_or(false);
    if !auth_ok {
      let _ = write_json_response(&mut stream, "401 Unauthorized", &json_error("invalid_api_key", "Invalid or missing API key（请在内置大脑 → MCP 扩展 → OpenAI 兼容 API 里复制 Key）")).await;
      return;
    }
  }

  match (method, path) {
    ("GET", "/v1/models") | ("GET", "/models") => {
      let models = serde_json::json!({
        "object": "list",
        "data": [
          { "id": "muse-auto", "object": "model", "owned_by": "maam" }
        ]
      });
      let _ = write_json_response(&mut stream, "200 OK", &models.to_string()).await;
    }
    ("POST", "/v1/chat/completions") | ("POST", "/chat/completions") => {
      let req: ChatCompletionRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
          let _ = write_json_response(&mut stream, "400 Bad Request", &json_error("invalid_request_error", &format!("请求解析失败: {e}"))).await;
          return;
        }
      };
      let prompt = build_prompt_from_messages(&req.messages);
      if prompt.trim().is_empty() {
        let _ = write_json_response(&mut stream, "400 Bad Request", &json_error("invalid_request_error", "messages 不能为空")).await;
        return;
      }

      let started = std::time::Instant::now();
      match mgr.openai_route_chat(app, &prompt).await {
        Ok((used_account, reply_text)) => {
          let completion_id = format!("chatcmpl-{}", uuid::Uuid::new_v4().simple());
          let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
          let model_name = format!("muse-auto ({used_account})");
          if req.stream {
            // 兼容流式客户端：整体回复作为单个 SSE delta 输出
            let _ = write_http(&mut stream, "200 OK", "text/event-stream", "", &[("Access-Control-Allow-Origin", "*")]).await;
            let role_chunk = serde_json::json!({
              "id": completion_id, "object": "chat.completion.chunk", "created": created, "model": model_name,
              "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" }, "finish_reason": serde_json::Value::Null }]
            });
            let _ = write_sse_chunk(&mut stream, &role_chunk.to_string()).await;
            if !reply_text.is_empty() {
              let content_chunk = serde_json::json!({
                "id": completion_id, "object": "chat.completion.chunk", "created": created, "model": model_name,
                "choices": [{ "index": 0, "delta": { "content": reply_text }, "finish_reason": serde_json::Value::Null }]
              });
              let _ = write_sse_chunk(&mut stream, &content_chunk.to_string()).await;
            }
            let finish_chunk = serde_json::json!({
              "id": completion_id, "object": "chat.completion.chunk", "created": created, "model": model_name,
              "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            });
            let _ = write_sse_chunk(&mut stream, &finish_chunk.to_string()).await;
            let _ = stream.write_all(b"data: [DONE]\n\n").await;
            let _ = stream.flush().await;
          } else {
            let resp = serde_json::json!({
              "id": completion_id,
              "object": "chat.completion",
              "created": created,
              "model": model_name,
              "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": reply_text },
                "finish_reason": "stop"
              }],
              "usage": {
                "prompt_tokens": prompt.chars().count() / 4,
                "completion_tokens": reply_text.chars().count() / 4,
                "total_tokens": (prompt.chars().count() + reply_text.chars().count()) / 4
              }
            });
            let _ = write_json_response(&mut stream, "200 OK", &resp.to_string()).await;
          }
          eprintln!(
            "[openai-api] chat completed account={used_account} elapsed={}s len={}",
            started.elapsed().as_secs(),
            reply_text.chars().count()
          );
        }
        Err(err) => {
          let _ = write_json_response(&mut stream, "502 Bad Gateway", &json_error("upstream_error", &err)).await;
        }
      }
    }
    _ => {
      let _ = write_json_response(&mut stream, "404 Not Found", &json_error("not_found", "仅支持 GET /v1/models 与 POST /v1/chat/completions")).await;
    }
  }
}
