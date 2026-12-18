use serde::{Deserialize, Serialize};
use std::sync::{OnceLock, RwLock};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderId(String);

impl ProviderId {
  pub fn muse() -> Self {
    Self("muse".to_string())
  }

  pub fn hark() -> Self {
    Self("hark".to_string())
  }

  pub fn cue() -> Self {
    Self("cue".to_string())
  }

  pub fn xiaodou() -> Self {
    Self("xiaodou".to_string())
  }

  pub fn dot() -> Self {
    Self("dot".to_string())
  }

  pub fn gemini() -> Self {
    Self("gemini".to_string())
  }

  pub fn api() -> Self {
    Self("api".to_string())
  }

  pub fn cli() -> Self {
    Self("cli".to_string())
  }

  pub fn as_str(&self) -> &str {
    &self.0
  }

  pub fn is_muse(&self) -> bool {
    self.0 == "muse"
  }

  pub fn is_hark(&self) -> bool {
    self.0 == "hark"
  }

  pub fn is_cue(&self) -> bool {
    self.0 == "cue"
  }

  pub fn is_xiaodou(&self) -> bool {
    self.0 == "xiaodou"
  }

  pub fn is_dot(&self) -> bool {
    self.0 == "dot"
  }

  pub fn is_api(&self) -> bool {
    self.0 == "api"
  }

  pub fn is_cli(&self) -> bool {
    self.0 == "cli"
  }

  pub fn is_gemini(&self) -> bool {
    self.0 == "gemini"
  }

  #[cfg_attr(not(desktop), allow(dead_code))]
  pub fn is_external(&self) -> bool {
    self.is_api() || self.is_cli()
  }

  pub fn is_builtin(&self) -> bool {
    matches!(self.as_str(), "muse" | "hark" | "cue" | "xiaodou" | "dot" | "gemini" | "instinct" | "grok")
  }

  pub fn is_custom(&self) -> bool {
    self.0.starts_with("custom-") && self.0.len() > "custom-".len()
  }

  pub fn parse(value: &str) -> Option<Self> {
    let clean = value.trim().to_ascii_lowercase();
    let id = Self(clean);
    if id.is_builtin() || id.is_external() {
      Some(id)
    } else if let Some(suffix) = id.as_str().strip_prefix("custom-") {
      if (2..=40).contains(&suffix.len())
        && suffix
          .bytes()
          .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
      {
        Some(id)
      } else {
        None
      }
    } else {
      None
    }
  }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
  pub id: ProviderId,
  pub name: String,
  pub short_name: String,
  pub enabled: bool,
  pub status_text: String,
  pub entry_url: String,
  pub homepage_url: String,
  pub callback_origins: Vec<String>,
  pub verified_methods: Vec<String>,
  #[serde(default)]
  pub is_custom: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderSpec {
  pub info: ProviderInfo,
  pub allowed_hosts: Vec<String>,
}

impl ProviderSpec {
  pub fn cookie_hosts(&self) -> Vec<String> {
    let mut hosts = self.allowed_hosts.clone();
    if Url::parse(&self.info.entry_url).is_ok_and(|url| url.host_str() == Some("gemini.google.com"))
      && !hosts.iter().any(|host| host == "google.com")
    {
      hosts.push("google.com".to_string());
    }
    hosts
  }
}

fn builtin_web_provider(id: &str, name: &str, entry: &str, allowed_hosts: &[&str]) -> ProviderSpec {
  let entry_url = Url::parse(entry).expect("valid built-in provider entry");
  ProviderSpec {
    info: ProviderInfo {
      id: ProviderId(id.to_string()),
      name: name.to_string(),
      short_name: name.to_string(),
      enabled: true,
      status_text: "网页隔离".to_string(),
      entry_url: entry.to_string(),
      homepage_url: entry.to_string(),
      callback_origins: vec![entry_url.origin().ascii_serialization()],
      verified_methods: vec!["cookie".to_string()],
      is_custom: false,
    },
    allowed_hosts: allowed_hosts.iter().map(ToString::to_string).collect(),
  }
}

pub fn builtin_provider_specs() -> Vec<ProviderSpec> {
  vec![
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::muse(),
        name: "Muse · Meta".to_string(),
        short_name: "Muse".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://muse.ai/".to_string(),
        homepage_url: "https://muse.ai/".to_string(),
        callback_origins: vec![
          "https://muse.ai".to_string(),
          "https://www.muse.ai".to_string(),
        ],
        verified_methods: vec!["email".to_string(), "phone".to_string()],
        is_custom: false,
      },
      allowed_hosts: vec![
        "muse.ai".to_string(),
        "metaaivm.com".to_string(),
        "meta.com".to_string(),
        "meta.ai".to_string(),
        "metaaiusercontent.com".to_string(),
        "ecto1usercontent.com".to_string(),
        "meta-agents-apps.workers.dev".to_string(),
        "facebook.com".to_string(),
        "fbsbx.com".to_string(),
        "fbcdn.net".to_string(),
        "instagram.com".to_string(),
        "cdninstagram.com".to_string(),
        "fb.com".to_string(),
        "appleid.apple.com".to_string(),
        "idmsa.apple.com".to_string(),
      ],
    },
    builtin_web_provider("instinct", "Instinct", "https://app.instinct.com/", &["instinct.com"]),
    builtin_web_provider(
      "grok",
      "Grok Bot",
      "https://x.com/i/chat",
      &[
        "x.com", "twitter.com", "grok.com", "x.ai", "cursor.com", "accounts.google.com",
        "appleid.apple.com", "idmsa.apple.com", "github.com",
      ],
    ),
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::hark(),
        name: "Hark".to_string(),
        short_name: "Hark".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://app.hark.com/".to_string(),
        homepage_url: "https://hark.com/".to_string(),
        callback_origins: vec![
          "https://app.hark.com".to_string(),
          "https://hark.com".to_string(),
        ],
        verified_methods: vec![
          "email".to_string(),
          "phone".to_string(),
          "apple".to_string(),
        ],
        is_custom: false,
      },
      allowed_hosts: vec![
        "app.hark.com".to_string(),
        "hark.com".to_string(),
        "appleid.apple.com".to_string(),
        "idmsa.apple.com".to_string(),
      ],
    },
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::cue(),
        name: "Cue · Manus".to_string(),
        short_name: "Cue".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://cue.im/login?from=desktop&type=signIn&desktopAgents=1&redirectUrl=https%3A%2F%2Fcue.im%2Flogin-success%3FdesktopAgents%3D1%26agentsScheme%3Dcuedev".to_string(),
        homepage_url: "https://cue.im/".to_string(),
        callback_origins: vec![
          "https://cue.im".to_string(),
          "https://www.cue.im".to_string(),
          "https://manus.im".to_string(),
          "https://www.manus.im".to_string(),
        ],
        verified_methods: vec![
          "email".to_string(),
          "google".to_string(),
          "apple".to_string(),
        ],
        is_custom: false,
      },
      allowed_hosts: vec![
        "cue.im".to_string(),
        "manus.im".to_string(),
        "api.manus.im".to_string(),
        "manuscdn.com".to_string(),
        "manus.space".to_string(),
        "appleid.apple.com".to_string(),
        "idmsa.apple.com".to_string(),
      ],
    },
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::xiaodou(),
        name: "小豆 · 豆包".to_string(),
        short_name: "小豆".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://www.doubao.com/".to_string(),
        homepage_url: "https://www.doubao.com/".to_string(),
        callback_origins: vec![
          "https://www.doubao.com".to_string(),
          "https://doubao.com".to_string(),
        ],
        verified_methods: vec![
          "phone".to_string(),
          "douyin".to_string(),
          "cookie".to_string(),
        ],
        is_custom: false,
      },
      allowed_hosts: vec![
        "doubao.com".to_string(),
        "bytedance.com".to_string(),
        "snssdk.com".to_string(),
        "feishu.cn".to_string(),
        "douyin.com".to_string(),
        "byteimg.com".to_string(),
        "bytednsdoc.com".to_string(),
        "bytegecko.com".to_string(),
        "cmpassport.com".to_string(),
        "zjbyte.com".to_string(),
        "zijieapi.com".to_string(),
        "toutiao.com".to_string(),
      ],
    },
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::dot(),
        name: "ChatGPT · Dot".to_string(),
        short_name: "Dot".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://chatgpt.com/dots".to_string(),
        homepage_url: "https://chatgpt.com/dots".to_string(),
        callback_origins: vec![
          "https://chatgpt.com".to_string(),
          "https://chat.openai.com".to_string(),
        ],
        verified_methods: vec![
          "email".to_string(),
          "google".to_string(),
          "apple".to_string(),
          "cookie".to_string(),
        ],
        is_custom: false,
      },
      allowed_hosts: vec![
        "chatgpt.com".to_string(),
        "chat.openai.com".to_string(),
        "openai.com".to_string(),
        "auth.openai.com".to_string(),
        "auth0.openai.com".to_string(),
        "codex-cloud-backend.chatgpt.com".to_string(),
        "oaistatic.com".to_string(),
        "oaiusercontent.com".to_string(),
        "cdn.oaistatic.com".to_string(),
        "appleid.apple.com".to_string(),
        "idmsa.apple.com".to_string(),
      ],
    },
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId::gemini(),
        name: "Gemini · Google".to_string(),
        short_name: "Gemini".to_string(),
        enabled: true,
        status_text: "已启用".to_string(),
        entry_url: "https://gemini.google.com/app".to_string(),
        homepage_url: "https://gemini.google.com/app".to_string(),
        callback_origins: vec!["https://gemini.google.com".to_string()],
        verified_methods: vec!["cookie".to_string()],
        is_custom: false,
      },
      allowed_hosts: vec![
        "gemini.google.com".to_string(),
        "google.com".to_string(),
        "accounts.google.com".to_string(),
        "googleusercontent.com".to_string(),
        "lh3.googleusercontent.com".to_string(),
        "content-push.googleapis.com".to_string(),
      ],
    },
  ]
}

static CUSTOM_PROVIDERS_REGISTRY: OnceLock<RwLock<Vec<ProviderSpec>>> = OnceLock::new();

fn custom_registry() -> &'static RwLock<Vec<ProviderSpec>> {
  CUSTOM_PROVIDERS_REGISTRY.get_or_init(|| RwLock::new(Vec::new()))
}

pub fn sync_custom_providers(records: &[crate::storage::CustomProviderRecord]) {
  let specs = records
    .iter()
    .filter_map(|rec| {
      let id = ProviderId::parse(&rec.id).filter(|p| p.is_custom())?;
      let parsed = Url::parse(rec.entry_url.trim()).ok()?;
      if parsed.scheme() != "https" {
        return None;
      }
      let host = parsed.host_str()?.trim().to_ascii_lowercase();
      if host.is_empty() {
        return None;
      }
      let origin = parsed.origin().ascii_serialization();
      let mut allowed = vec![host];
      for extra in &rec.allowed_hosts {
        let clean = extra.trim().trim_start_matches('.').to_ascii_lowercase();
        if !clean.is_empty() && !allowed.contains(&clean) {
          allowed.push(clean);
        }
      }
      if !allowed.iter().any(|h| h == "*") {
        allowed.push("*".to_string());
      }
      let short_name = if rec.short_name.trim().is_empty() {
        rec.name.trim().to_string()
      } else {
        rec.short_name.trim().to_string()
      };
      Some(ProviderSpec {
        info: ProviderInfo {
          id,
          name: rec.name.trim().to_string(),
          short_name,
          enabled: true,
          status_text: "自定义站点".to_string(),
          entry_url: parsed.to_string(),
          homepage_url: origin.clone(),
          callback_origins: vec![origin],
          verified_methods: vec!["email".to_string(), "cookie".to_string()],
          is_custom: true,
        },
        allowed_hosts: allowed,
      })
    })
    .collect::<Vec<_>>();
  if let Ok(mut guard) = custom_registry().write() {
    *guard = specs;
  }
}

pub fn resolve_provider(id: &ProviderId) -> Option<ProviderSpec> {
  if id.is_builtin() {
    return builtin_provider_specs()
      .into_iter()
      .find(|p| &p.info.id == id);
  }
  if id.is_custom() {
    if let Ok(guard) = custom_registry().read() {
      return guard.iter().find(|p| &p.info.id == id).cloned();
    }
  }
  None
}

pub fn all_provider_infos() -> Vec<ProviderInfo> {
  let mut list: Vec<ProviderInfo> = builtin_provider_specs()
    .into_iter()
    .map(|p| p.info)
    .collect();
  if let Ok(guard) = custom_registry().read() {
    list.extend(guard.iter().map(|p| p.info.clone()));
  }
  list
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDecision {
  AllowBlank,
  AllowHttps,
  ExternalGoogleOAuth,
  Deny,
}

pub fn host_matches(host: &str, domain: &str) -> bool {
  if host.eq_ignore_ascii_case(domain) {
    return true;
  }
  let suffix = format!(".{}", domain.to_ascii_lowercase());
  host.to_ascii_lowercase().ends_with(&suffix)
}

/// 读取隔离容器 Cookie 时的域名匹配。
///
/// 与「导航白名单」不同：Cookie 常写在父域（如 `.google.com`），
/// 而自定义站点入口是子域（`www.google.com`）。浏览器会把父域 Cookie 发给子域，
/// 只做「cookie 是允许域或子域」的单向匹配会把父域 Cookie 全部滤掉，
/// 表现为「网页已登录但列表显示待登录」。
/// 因此这里做双向匹配，并支持自定义站点携带的 `*` 通配（放行全部域名）。
pub fn cookie_host_matches(cookie_domain: &str, allowed_hosts: &[String]) -> bool {
  if allowed_hosts.is_empty() {
    return true;
  }
  let host = cookie_domain.trim().trim_start_matches('.').to_ascii_lowercase();
  if host.is_empty() {
    return false;
  }
  allowed_hosts.iter().any(|allowed| {
    let a = allowed.trim().trim_start_matches('.').to_ascii_lowercase();
    if a.is_empty() {
      return false;
    }
    a == "*" || host_matches(&host, &a) || host_matches(&a, &host)
  })
}

pub(crate) const EMBEDDED_WIDGET_HOSTS: &[&str] = &[
  "challenges.cloudflare.com",
  "turnstile.cloudflare.com",
  "hcaptcha.com",
  "recaptcha.net",
  "recaptcha.google.com",
  "gstatic.com",
  "fbsbx.com",
  "arkoselabs.com",
  "funcaptcha.com",
  "friendlycaptcha.com",
  "geetest.com",
  "captcha-delivery.com",
  "firebaseapp.com",
  "stripe.com",
  "stripecdn.com",
];

fn is_embedded_widget_url(url: &Url, host: &str) -> bool {
  if EMBEDDED_WIDGET_HOSTS.iter().any(|allowed| host_matches(host, allowed)) {
    return true;
  }
  (host.eq_ignore_ascii_case("www.google.com") || host.eq_ignore_ascii_case("google.com"))
    && url.path().starts_with("/recaptcha")
}

pub fn classify_top_level_url(spec: &ProviderSpec, url: &Url, allow_blank: bool) -> NavigationDecision {
  let raw = url.as_str();
  if raw == "about:srcdoc"
    || raw.starts_with("blob:https://")
    || raw.starts_with("blob:null/")
  {
    return NavigationDecision::AllowBlank;
  }
  if allow_blank && raw == "about:blank" {
    return NavigationDecision::AllowBlank;
  }
  if url.scheme() != "https" {
    return NavigationDecision::Deny;
  }
  let Some(host) = url.host_str() else {
    return NavigationDecision::Deny;
  };
  // 自定义站点是用户自己填的任意网站，没有固定协议面：登录往往要跳到第三方 IdP
  // （accounts.google.com / github.com / appleid.apple.com …）。
  // 下面的 accounts.google.com 分支会把这类跳转判成 ExternalGoogleOAuth，
  // 交给 open_account_login_in_browser 用系统浏览器打开 —— 于是出现
  // 「点登录跳到了我自己电脑的浏览器」，Cookie 也就永远进不了隔离容器。
  // 自定义站点统一在容器内放行（仍拦非 https），登录页和弹窗都留在应用里。
  if spec.info.is_custom {
    return NavigationDecision::AllowHttps;
  }
  if host_matches(host, "accounts.google.com") {
    return NavigationDecision::ExternalGoogleOAuth;
  }
  if spec
    .allowed_hosts
    .iter()
    .any(|allowed| allowed == "*" || host_matches(host, allowed))
    || is_embedded_widget_url(url, host)
  {
    NavigationDecision::AllowHttps
  } else {
    NavigationDecision::Deny
  }
}

pub fn is_verified_callback_origin(spec: &ProviderSpec, url: &Url) -> bool {
  if url.scheme() != "https" {
    return false;
  }
  let origin = url.origin().ascii_serialization();
  spec
    .info
    .callback_origins
    .iter()
    .any(|allowed| allowed.eq_ignore_ascii_case(&origin))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn spec_with(is_custom: bool, id: &str, entry_url: &str, allowed_hosts: &[&str]) -> ProviderSpec {
    ProviderSpec {
      info: ProviderInfo {
        id: ProviderId(id.to_string()),
        name: id.to_string(),
        short_name: id.to_string(),
        enabled: true,
        status_text: String::new(),
        entry_url: entry_url.to_string(),
        homepage_url: entry_url.to_string(),
        callback_origins: vec![entry_url.trim_end_matches('/').to_string()],
        verified_methods: vec!["cookie".to_string()],
        is_custom,
      },
      allowed_hosts: allowed_hosts.iter().map(|h| h.to_string()).collect(),
    }
  }

  fn custom_spec(allowed_hosts: &[&str]) -> ProviderSpec {
    spec_with(
      true,
      "custom-my-ai",
      "https://my-ai.example.com/login",
      allowed_hosts,
    )
  }

  fn classify(spec: &ProviderSpec, raw: &str, allow_blank: bool) -> NavigationDecision {
    let url = Url::parse(raw).expect("test url should parse");
    classify_top_level_url(spec, &url, allow_blank)
  }

  #[test]
  fn custom_provider_allows_google_oauth_in_container() {
    let spec = custom_spec(&["my-ai.example.com"]);
    assert_eq!(
      classify(
        &spec,
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=x",
        false
      ),
      NavigationDecision::AllowHttps
    );
  }

  #[test]
  fn custom_provider_allows_arbitrary_https_idp() {
    let spec = custom_spec(&["my-ai.example.com"]);
    assert_eq!(
      classify(&spec, "https://github.com/login/oauth/authorize", false),
      NavigationDecision::AllowHttps
    );
  }

  #[test]
  fn custom_provider_still_denies_non_https() {
    let spec = custom_spec(&["my-ai.example.com"]);
    assert_eq!(
      classify(&spec, "http://example.com/", false),
      NavigationDecision::Deny
    );
  }

  #[test]
  fn custom_provider_with_empty_allowed_hosts_still_allows_https() {
    let spec = custom_spec(&[]);
    assert_eq!(
      classify(&spec, "https://accounts.google.com/signin", false),
      NavigationDecision::AllowHttps
    );
    assert_eq!(
      classify(&spec, "http://accounts.google.com/signin", false),
      NavigationDecision::Deny
    );
  }

  #[test]
  fn builtin_cue_keeps_external_google_oauth() {
    let spec = spec_with(false, "cue", "https://cue.im/", &["cue.im", "manus.im"]);
    assert_eq!(
      classify(&spec, "https://accounts.google.com/signin/oauth", false),
      NavigationDecision::ExternalGoogleOAuth
    );
    assert_eq!(
      classify(&spec, "https://cue.im/login", false),
      NavigationDecision::AllowHttps
    );
    assert_eq!(
      classify(&spec, "https://evil.example.net/", false),
      NavigationDecision::Deny
    );
  }

  #[test]
  fn blank_urls_allowed_only_when_requested() {
    let spec = custom_spec(&["my-ai.example.com"]);
    assert_eq!(
      classify(&spec, "about:blank", true),
      NavigationDecision::AllowBlank
    );
    assert_eq!(
      classify(&spec, "about:blank", false),
      NavigationDecision::Deny
    );
  }

  #[test]
  fn blob_urls_always_allow_blank() {
    let spec = custom_spec(&["my-ai.example.com"]);
    assert_eq!(
      classify(&spec, "blob:https://x/y", false),
      NavigationDecision::AllowBlank
    );
  }
}
