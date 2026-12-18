#[cfg(desktop)]
use std::path::Path;
#[cfg(desktop)]
use uuid::Uuid;

pub fn current_platform_name() -> &'static str {
  #[cfg(target_os = "macos")]
  {
    "macos"
  }
  #[cfg(windows)]
  {
    "windows"
  }
  #[cfg(target_os = "android")]
  {
    "android"
  }
  #[cfg(target_os = "ios")]
  {
    "ios"
  }
  #[cfg(all(
    not(target_os = "macos"),
    not(windows),
    not(target_os = "android"),
    not(target_os = "ios")
  ))]
  {
    "linux"
  }
}

#[cfg(desktop)]
/// 用隔离的 Chromium 用户目录打开登录页。
///
/// 默认浏览器共享同一份 Cookie 存储：登录第二个账号会顶掉第一个。
/// 每个账号给一份独立的 `--user-data-dir`，两边互不影响。
/// `app` 为 `None` 时按内置顺序自动探测；为 `Some(name)` 时固定用该 App。
/// 找不到对应浏览器时返回 Err，调用方按兜底链降级。
#[cfg(target_os = "macos")]
pub fn open_isolated_browser(
  url: &str,
  profile_key: &str,
  app: Option<&str>,
) -> Result<(), String> {
  let (bundle, app_name) = match app.map(str::trim).filter(|s| !s.is_empty()) {
    Some(name) => {
      // 只有 Chromium 系认 `--user-data-dir`，别把参数硬塞给 Safari。
      let Some((path, known)) = CUE_CHROMIUM_APPS.iter().find(|(_, known)| *known == name) else {
        return Err(format!("{name} 不支持独立实例（不认 --user-data-dir）"));
      };
      (*path, *known)
    }
    None => {
      let Some((path, detected)) = CUE_CHROMIUM_APPS
        .iter()
        .find(|(path, _)| std::path::Path::new(path).exists())
      else {
        return Err("未找到 Chromium 系浏览器".to_string());
      };
      (*path, *detected)
    }
  };
  let safe_key: String = profile_key
    .chars()
    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
    .collect();
  let dir = std::env::var("HOME")
    .map(std::path::PathBuf::from)
    .unwrap_or_else(|_| std::path::PathBuf::from("/tmp"))
    .join("Library/Application Support/com.ldjx.accountmanager/browser-profiles")
    .join(if safe_key.is_empty() { "default".to_string() } else { safe_key });
  let _ = std::fs::create_dir_all(&dir);
  let Some(exe) = chromium_executable(std::path::Path::new(bundle), app_name) else {
    return Err(format!("找不到 {app_name} 的可执行文件，请确认已安装"));
  };
  // 关键：**不能**用 `open -na <App> --args --user-data-dir=... <url>`。
  // 实测（macOS 26, Chrome 159）：那样只会让 Chrome 带新配置起一个进程，
  // 而 URL 会被 LaunchServices 当成「打开文档」交给**已经在运行的那个实例**，
  // 于是登录页落进别的账号的 profile —— 两个 Cue 账号会登成同一个人。
  // 直接执行 bundle 内的可执行文件可绕开这条投递路径。
  //
  // 用 `sh -c 'exec "$0" "$@" &'` 让子进程脱离并交给 launchd 收养（ppid=1），
  // 避免长期挂着的 Chrome 变成僵尸进程；sh 自己立刻退出，不会阻塞调用方。
  let status = std::process::Command::new("/bin/sh")
    .arg("-c")
    .arg(r#"exec "$0" "$@" >/dev/null 2>&1 &"#)
    .arg(&exe)
    .arg(format!("--user-data-dir={}", dir.display()))
    .arg("--no-first-run")
    .arg("--no-default-browser-check")
    .arg(url.trim())
    .status()
    .map_err(|err| format!("启动隔离浏览器失败: {err}"))?;
  if !status.success() {
    return Err("启动隔离浏览器失败：拉起子进程异常退出".to_string());
  }
  Ok(())
}

/// 从 app bundle 推出可执行文件路径：优先 `<bundle>/Contents/MacOS/<app 名>`，
/// 取不到再读 Info.plist 的 CFBundleExecutable。两者都取不到返回 None。
#[cfg(target_os = "macos")]
fn chromium_executable(bundle: &std::path::Path, app_name: &str) -> Option<std::path::PathBuf> {
  let direct = chromium_executable_in(bundle, app_name);
  if direct.exists() {
    return Some(direct);
  }
  let exec_name = bundle_plist_executable(bundle)?;
  let from_plist = chromium_executable_in(bundle, &exec_name);
  from_plist.exists().then_some(from_plist)
}

/// 纯路径推导，方便单测。
#[cfg(target_os = "macos")]
fn chromium_executable_in(bundle: &std::path::Path, exec_name: &str) -> std::path::PathBuf {
  bundle.join("Contents").join("MacOS").join(exec_name)
}

#[cfg(target_os = "macos")]
fn bundle_plist_executable(bundle: &std::path::Path) -> Option<String> {
  let plist = bundle.join("Contents").join("Info.plist");
  let out = std::process::Command::new("/usr/bin/plutil")
    .args(["-extract", "CFBundleExecutable", "raw", "-o", "-"])
    .arg(&plist)
    .output()
    .ok()?;
  if !out.status.success() {
    return None;
  }
  let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
  (!name.is_empty()).then_some(name)
}

#[cfg(not(target_os = "macos"))]
pub fn open_isolated_browser(
  _url: &str,
  _profile_key: &str,
  _app: Option<&str>,
) -> Result<(), String> {
  Err("当前平台不支持隔离浏览器".to_string())
}

pub fn open_external_browser(url: &str) -> Result<(), String> {
  let clean = url.trim();
  if clean.is_empty() {
    return Err("目标链接为空".to_string());
  }
  #[cfg(target_os = "macos")]
  {
    let out = std::process::Command::new("/usr/bin/open")
      .arg("-u")
      .arg(clean)
      .output();
    match out {
      Ok(o) if o.status.success() => return Ok(()),
      Ok(o) => {
        let out2 = std::process::Command::new("/usr/bin/open")
          .arg(clean)
          .output();
        if matches!(out2, Ok(ref o2) if o2.status.success()) {
          return Ok(());
        }
        let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
        let out3 = std::process::Command::new("/usr/bin/osascript")
          .arg("-e")
          .arg(format!("open location \"{escaped}\""))
          .output();
        if matches!(out3, Ok(ref o3) if o3.status.success()) {
          return Ok(());
        }
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        return Err(if err.is_empty() {
          format!("打开系统浏览器失败 (exit {})", o.status)
        } else {
          format!("打开系统浏览器失败: {err}")
        });
      }
      Err(_) => {}
    }
  }
  open::that_detached(clean).map_err(|e| format!("打开系统浏览器失败: {e}"))
}

/// Cue 登录方式的默认值：保持 0.9.9 以来的行为（独立实例 + 自动探测 Chromium 系）。
pub const DEFAULT_CUE_LOGIN_MODE: &str = "isolated:Google Chrome";
/// 自动探测兜底顺序里的第一个 App 名（与 `DEFAULT_CUE_LOGIN_MODE` 对齐）。
const DEFAULT_CUE_CHROMIUM_APP: &str = "Google Chrome";
/// 预留值：本版本不实现内嵌 webview 登录，读到它按隔离实例处理。
pub const CUE_LOGIN_MODE_IN_APP: &str = "in_app";
pub const CUE_LOGIN_MODE_SYSTEM_DEFAULT: &str = "system_default";

/// 支持 `--user-data-dir` 的 Chromium 系浏览器，顺序即自动探测优先级。
const CUE_CHROMIUM_APPS: &[(&str, &str)] = &[
  ("/Applications/Google Chrome.app", "Google Chrome"),
  ("/Applications/Microsoft Edge.app", "Microsoft Edge"),
  ("/Applications/Brave Browser.app", "Brave Browser"),
  ("/Applications/Chromium.app", "Chromium"),
  ("/Applications/Arc.app", "Arc"),
];

/// 只支持「已开浏览器」（不支持独立 profile）的 App。
const CUE_BROWSER_ONLY_APPS: &[(&str, &str)] = &[("/Applications/Safari.app", "Safari")];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CueBrowserOption {
  /// 可直接写进 `cue_login_mode` 的完整值。
  pub id: String,
  /// 给人看的标题，例如「独占实例 · Google Chrome」。
  pub label: String,
  /// 补充说明，例如「每个账号一份独立配置」。
  pub detail: String,
  /// 未安装时仍返回，前端置灰。
  pub available: bool,
  /// 该浏览器「默认配置」里已经登录的显示名（读不到就是 None）。
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub logged_in_as: Option<String>,
}

fn cue_app_installed<F: Fn(&str) -> bool>(installed: &F, path: &str) -> bool {
  installed(path)
}

/// Chromium 系浏览器「默认配置」里 `Local State` 的相对路径（相对 `~/Library/Application Support`）。
///
/// 表里没有的 App（例如 Safari）读不到已登录态，直接返回 None。
const CUE_LOCAL_STATE_RELATIVE_PATHS: &[(&str, &str)] = &[
  ("Google Chrome", "Google/Chrome/Local State"),
  ("Microsoft Edge", "Microsoft Edge/Local State"),
  ("Brave Browser", "BraveSoftware/Brave-Browser/Local State"),
  ("Chromium", "Chromium/Local State"),
];

/// Chromium 系浏览器存放 `Local State` 的根目录；拿不到 HOME 就返回 None（不报错）。
fn cue_user_data_root() -> Option<std::path::PathBuf> {
  let home = std::env::var_os("HOME")?;
  if home.is_empty() {
    return None;
  }
  Some(
    std::path::PathBuf::from(home)
      .join("Library")
      .join("Application Support"),
  )
}

/// 从 `Local State` 的 JSON 文本里取已登录账号：`user_name` 优先，回退 `gaia_name`。
///
/// 解析失败、字段缺失、值全为空都返回 None，绝不 panic。
pub fn cue_logged_in_from_local_state(text: &str) -> Option<String> {
  let value: serde_json::Value = serde_json::from_str(text).ok()?;
  let cache = value.get("profile")?.get("info_cache")?.as_object()?;
  let mut fallback: Option<String> = None;
  for entry in cache.values() {
    let user_name = entry
      .get("user_name")
      .and_then(|v| v.as_str())
      .map(str::trim)
      .filter(|s| !s.is_empty());
    if let Some(name) = user_name {
      return Some(name.to_string());
    }
    if fallback.is_none() {
      fallback = entry
        .get("gaia_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    }
  }
  fallback
}

/// 读某个浏览器「默认配置」里已登录的显示名。
///
/// `root` 是 `Local State` 的根目录（生产环境是 `~/Library/Application Support`，测试传临时目录）。
/// 文件不存在、无权限、JSON 非法都返回 None，任何失败都不能让调用方失败。
pub fn cue_logged_in_for_app_in(root: &std::path::Path, app: &str) -> Option<String> {
  let relative = CUE_LOCAL_STATE_RELATIVE_PATHS
    .iter()
    .find(|(name, _)| *name == app)
    .map(|(_, relative)| *relative)?;
  let text = std::fs::read_to_string(root.join(relative)).ok()?;
  cue_logged_in_from_local_state(&text)
}

/// 按 `cue_login_mode` 的取值读「这个浏览器里已经登的是谁」。
///
/// `isolated:*` 每次都是全新配置，恒为 None 且**不做任何磁盘 IO**；
/// `system_default` 退化成「依次尝试已安装的 Chromium 系，返回第一个读到的账号」。
pub fn cue_logged_in_for_mode_in<F>(
  root: Option<&std::path::Path>,
  installed: &F,
  mode: &str,
) -> Option<String>
where
  F: Fn(&str) -> bool,
{
  let trimmed = mode.trim();
  if trimmed.starts_with("isolated:") {
    return None;
  }
  if let Some(app) = trimmed.strip_prefix("browser:") {
    return cue_logged_in_for_app_in(root?, app.trim());
  }
  if trimmed.eq_ignore_ascii_case(CUE_LOGIN_MODE_SYSTEM_DEFAULT) {
    let root = root?;
    for (path, name) in CUE_CHROMIUM_APPS {
      if !cue_app_installed(installed, path) {
        continue;
      }
      if let Some(found) = cue_logged_in_for_app_in(root, name) {
        return Some(found);
      }
    }
  }
  None
}

/// 枚举可选的 Cue 登录方式（真实探测本机 `/Applications`）。
pub fn cue_browser_options() -> Vec<CueBrowserOption> {
  cue_browser_options_with(|path| std::path::Path::new(path).exists())
}

/// 枚举可选的 Cue 登录方式；`installed` 决定某个 App 路径是否可用（便于测试）。
pub fn cue_browser_options_with<F>(installed: F) -> Vec<CueBrowserOption>
where
  F: Fn(&str) -> bool,
{
  cue_browser_options_with_root(installed, cue_user_data_root().as_deref())
}

/// 枚举可选的 Cue 登录方式；`root` 决定去哪里读「已登录」信息（None 表示不读磁盘）。
pub fn cue_browser_options_with_root<F>(
  installed: F,
  root: Option<&std::path::Path>,
) -> Vec<CueBrowserOption>
where
  F: Fn(&str) -> bool,
{
  let mut out = Vec::new();
  for (path, name) in CUE_CHROMIUM_APPS {
    let available = cue_app_installed(&installed, path);
    out.push(CueBrowserOption {
      id: format!("isolated:{name}"),
      label: format!("独占实例 · {name}"),
      detail: "每个账号一份独立配置，多账号 Cookie 互不覆盖".to_string(),
      available,
      // 隔离实例永远是全新配置，不需要读磁盘。
      logged_in_as: None,
    });
    out.push(CueBrowserOption {
      id: format!("browser:{name}"),
      label: format!("已开浏览器 · {name}"),
      detail: "复用当前已打开的窗口，只新开标签页（不隔离配置）".to_string(),
      available,
      logged_in_as: root.and_then(|base| cue_logged_in_for_app_in(base, name)),
    });
  }
  for (path, name) in CUE_BROWSER_ONLY_APPS {
    out.push(CueBrowserOption {
      id: format!("browser:{name}"),
      label: format!("已开浏览器 · {name}"),
      detail: "不支持独立配置，只能打开新标签页".to_string(),
      available: cue_app_installed(&installed, path),
      logged_in_as: root.and_then(|base| cue_logged_in_for_app_in(base, name)),
    });
  }
  out.push(CueBrowserOption {
    id: CUE_LOGIN_MODE_SYSTEM_DEFAULT.to_string(),
    label: "系统默认浏览器".to_string(),
    detail: "交给系统决定，通常是当前的默认浏览器".to_string(),
    available: true,
    logged_in_as: cue_logged_in_for_mode_in(root, &installed, CUE_LOGIN_MODE_SYSTEM_DEFAULT),
  });
  out
}

/// 第一个可用的 Chromium 系 App 名。
pub fn first_available_chromium_with<F>(installed: F) -> Option<&'static str>
where
  F: Fn(&str) -> bool,
{
  CUE_CHROMIUM_APPS
    .iter()
    .find(|(path, _)| cue_app_installed(&installed, path))
    .map(|(_, name)| *name)
}

/// 一次打开登录页的具体方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CueOpenStep {
  /// `isolated:<App>`：独立 `--user-data-dir` 实例。
  Isolated(String),
  /// `browser:<App>`：用已安装浏览器开新标签页（`open -a`，不加 `-n`）。
  Named(String),
  /// `system_default`：交给系统默认浏览器。
  SystemDefault,
}

impl CueOpenStep {
  /// 该步骤对应的 `cue_login_mode` 完整值。
  pub fn mode_id(&self) -> String {
    match self {
      CueOpenStep::Isolated(app) => format!("isolated:{app}"),
      CueOpenStep::Named(app) => format!("browser:{app}"),
      CueOpenStep::SystemDefault => CUE_LOGIN_MODE_SYSTEM_DEFAULT.to_string(),
    }
  }

  /// 给 notice 用的中文短名。
  pub fn label(&self) -> String {
    match self {
      CueOpenStep::Isolated(app) => format!("独占实例 · {app}"),
      CueOpenStep::Named(app) => format!("{app}（已开浏览器）"),
      CueOpenStep::SystemDefault => "系统默认浏览器".to_string(),
    }
  }
}

/// 把设置值归一化成合法取值；非法值退回默认，绝不 panic。
pub fn normalize_cue_login_mode(raw: &str) -> String {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return DEFAULT_CUE_LOGIN_MODE.to_string();
  }
  if trimmed.eq_ignore_ascii_case(CUE_LOGIN_MODE_SYSTEM_DEFAULT) {
    return CUE_LOGIN_MODE_SYSTEM_DEFAULT.to_string();
  }
  if trimmed.eq_ignore_ascii_case(CUE_LOGIN_MODE_IN_APP) {
    // 预留值：保留原样，打开时按 isolated:<第一个可用 Chromium 系> 处理。
    return CUE_LOGIN_MODE_IN_APP.to_string();
  }
  for prefix in ["isolated:", "browser:"] {
    if let Some(app) = trimmed.strip_prefix(prefix) {
      let app = app.trim();
      if !app.is_empty() && app.chars().count() <= 80 && !app.chars().any(|c| c.is_control()) {
        return format!("{prefix}{app}");
      }
    }
  }
  eprintln!("[cue-login] 非法 cue_login_mode={trimmed:?}，回退到 {DEFAULT_CUE_LOGIN_MODE}");
  DEFAULT_CUE_LOGIN_MODE.to_string()
}

/// 解析 `cue_login_mode`：`isolated:X` / `browser:X` / `system_default` / 预留的 `in_app`。
///
/// 非法值与预留值都给确定行为（回退到隔离实例），不 panic、不报错。
pub fn parse_cue_login_mode_with<F>(raw: &str, installed: F) -> CueOpenStep
where
  F: Fn(&str) -> bool,
{
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return CueOpenStep::Isolated(DEFAULT_CUE_CHROMIUM_APP.to_string());
  }
  if trimmed.eq_ignore_ascii_case(CUE_LOGIN_MODE_SYSTEM_DEFAULT) {
    return CueOpenStep::SystemDefault;
  }
  if trimmed.eq_ignore_ascii_case(CUE_LOGIN_MODE_IN_APP) {
    let app = first_available_chromium_with(&installed).unwrap_or(DEFAULT_CUE_CHROMIUM_APP);
    eprintln!("[cue-login] cue_login_mode=in_app 本版本未实现，按 isolated:{app} 处理");
    return CueOpenStep::Isolated(app.to_string());
  }
  if let Some(app) = trimmed.strip_prefix("isolated:") {
    let app = app.trim();
    if !app.is_empty() {
      return CueOpenStep::Isolated(app.to_string());
    }
  }
  if let Some(app) = trimmed.strip_prefix("browser:") {
    let app = app.trim();
    if !app.is_empty() {
      return CueOpenStep::Named(app.to_string());
    }
  }
  eprintln!("[cue-login] 无法识别的 cue_login_mode={trimmed:?}，回退到 {DEFAULT_CUE_LOGIN_MODE}");
  CueOpenStep::Isolated(DEFAULT_CUE_CHROMIUM_APP.to_string())
}

/// 兜底链：用户选的方式 → `isolated:<第一个可用 Chromium 系>` → `system_default`。
pub fn cue_open_steps(raw: &str) -> Vec<CueOpenStep> {
  cue_open_steps_with(raw, |path| std::path::Path::new(path).exists())
}

pub fn cue_open_steps_with<F>(raw: &str, installed: F) -> Vec<CueOpenStep>
where
  F: Fn(&str) -> bool,
{
  let primary = parse_cue_login_mode_with(raw, &installed);
  let mut steps: Vec<CueOpenStep> = Vec::new();
  if !matches!(primary, CueOpenStep::SystemDefault) {
    steps.push(primary);
    if let Some(app) = first_available_chromium_with(&installed) {
      let isolated = CueOpenStep::Isolated(app.to_string());
      if !steps.contains(&isolated) {
        steps.push(isolated);
      }
    }
  }
  steps.push(CueOpenStep::SystemDefault);
  steps
}

/// 实际用了哪一级兜底，供调用方写 notice。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueOpenReport {
  pub mode: String,
  pub label: String,
  pub fell_back: bool,
}

impl CueOpenReport {
  /// 兜底发生时给用户的提示；没兜底则为 None。
  pub fn fallback_notice(&self) -> Option<String> {
    self
      .fell_back
      .then(|| format!("已用 {} 打开登录页（你选的方式不可用）", self.label))
  }
}

/// 按设置打开 Cue 登录页，失败时按兜底链逐级降级。
#[cfg(desktop)]
pub fn open_cue_login_page(
  url: &str,
  profile_key: &str,
  raw_mode: &str,
) -> Result<CueOpenReport, String> {
  let steps = cue_open_steps(raw_mode);
  let mut errors: Vec<String> = Vec::new();
  for (idx, step) in steps.iter().enumerate() {
    let result = match step {
      CueOpenStep::Isolated(app) => open_isolated_browser(url, profile_key, Some(app.as_str())),
      CueOpenStep::Named(app) => open_named_browser(url, app),
      CueOpenStep::SystemDefault => open_external_browser(url),
    };
    match result {
      Ok(()) => {
        if idx > 0 {
          eprintln!(
            "[cue-login] cue_login_mode={raw_mode:?} 不可用（{}），已降级为 {}",
            errors.join("；"),
            step.mode_id()
          );
        }
        return Ok(CueOpenReport {
          mode: step.mode_id(),
          label: step.label(),
          fell_back: idx > 0,
        });
      }
      Err(err) => errors.push(format!("{}: {err}", step.mode_id())),
    }
  }
  Err(format!("打开 Cue 登录页失败（{}）", errors.join("；")))
}

/// 用指定的已安装浏览器打开链接：`open -a <App> <url>`（不加 `-n`，即复用已开窗口开新标签页）。
#[cfg(desktop)]
#[cfg(target_os = "macos")]
pub fn open_named_browser(url: &str, app: &str) -> Result<(), String> {
  let clean = url.trim();
  let app_name = app.trim();
  if clean.is_empty() {
    return Err("目标链接为空".to_string());
  }
  if app_name.is_empty() {
    return Err("未指定浏览器".to_string());
  }
  let out = std::process::Command::new("/usr/bin/open")
    .arg("-a")
    .arg(app_name)
    .arg(clean)
    .output();
  match out {
    Ok(o) if o.status.success() => Ok(()),
    Ok(o) => Err(format!(
      "用 {app_name} 打开失败: {}",
      String::from_utf8_lossy(&o.stderr).trim()
    )),
    Err(err) => Err(format!("用 {app_name} 打开失败: {err}")),
  }
}

#[cfg(desktop)]
#[cfg(not(target_os = "macos"))]
pub fn open_named_browser(_url: &str, app: &str) -> Result<(), String> {
  Err(format!("当前平台不支持指定浏览器（{app}）"))
}

pub const SUPPORTS_ACCOUNT_PROXY: bool = true;

pub fn parse_account_timezone(raw: &str) -> Result<Option<String>, String> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return Ok(None);
  }
  let invalid = || {
    "时区格式无效，请使用 IANA 时区名称（例如 America/New_York、Asia/Tokyo）".to_string()
  };
  if trimmed.len() > 64
    || !trimmed
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'/'))
  {
    return Err(invalid());
  }
  if trimmed.eq_ignore_ascii_case("UTC") || trimmed.eq_ignore_ascii_case("GMT") {
    return Ok(Some(trimmed.to_ascii_uppercase()));
  }
  if !trimmed.contains('/')
    || trimmed.starts_with('/')
    || trimmed.ends_with('/')
    || trimmed.contains("//")
    || trimmed.contains("..")
  {
    return Err(invalid());
  }
  Ok(Some(trimmed.to_string()))
}

#[cfg_attr(all(not(desktop), not(mobile)), allow(dead_code))]
pub fn build_timezone_override_init_js(timezone: &str) -> String {
  let tz_json = serde_json::to_string(timezone).unwrap_or_else(|_| "\"UTC\"".to_string());
  format!(
    r#"(() => {{
  const TZ = {tz_json};
  if (!TZ || window.__maamTimezoneOverride === TZ) return;
  const NativeDate = window.Date;
  const NativeIntl = window.Intl;
  if (!NativeDate || !NativeIntl || !NativeIntl.DateTimeFormat) return;
  const NativeDTF = NativeIntl.DateTimeFormat;
  try {{
    new NativeDTF('en-US', {{ timeZone: TZ }});
  }} catch (_) {{
    return;
  }}
  window.__maamTimezoneOverride = TZ;

  const nativeResolvedOptions = NativeDTF.prototype.resolvedOptions;
  const nativeFormat = NativeDTF.prototype.format;
  const nativeFormatToParts = NativeDTF.prototype.formatToParts;
  const nativeValueOf = NativeDate.prototype.valueOf;
  const nativeGetUTCFullYear = NativeDate.prototype.getUTCFullYear;
  const nativeGetUTCMonth = NativeDate.prototype.getUTCMonth;
  const nativeGetUTCDate = NativeDate.prototype.getUTCDate;
  const nativeGetUTCDay = NativeDate.prototype.getUTCDay;
  const nativeGetUTCHours = NativeDate.prototype.getUTCHours;
  const nativeGetUTCMinutes = NativeDate.prototype.getUTCMinutes;
  const nativeGetUTCSeconds = NativeDate.prototype.getUTCSeconds;
  const nativeGetUTCMilliseconds = NativeDate.prototype.getUTCMilliseconds;
  const nativeSetTime = NativeDate.prototype.setTime;
  const nativeToLocaleString = NativeDate.prototype.toLocaleString;
  const nativeToLocaleDateString = NativeDate.prototype.toLocaleDateString;
  const nativeToLocaleTimeString = NativeDate.prototype.toLocaleTimeString;

  const partsFmt = new NativeDTF('en-US', {{
    timeZone: TZ,
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23'
  }});

  let longNameFmt = null;
  try {{
    longNameFmt = new NativeDTF('en-US', {{ timeZone: TZ, timeZoneName: 'long' }});
  }} catch (_) {{}}

  const getOffsetMinutes = (ms) => {{
    if (!Number.isFinite(ms)) return 0;
    const parts = nativeFormatToParts.call(partsFmt, new NativeDate(ms));
    let y = 1970, mo = 1, d = 1, h = 0, mi = 0, s = 0;
    for (let i = 0; i < parts.length; i++) {{
      const p = parts[i];
      if (p.type === 'year') y = Number(p.value);
      else if (p.type === 'month') mo = Number(p.value);
      else if (p.type === 'day') d = Number(p.value);
      else if (p.type === 'hour') h = Number(p.value) % 24;
      else if (p.type === 'minute') mi = Number(p.value);
      else if (p.type === 'second') s = Number(p.value);
    }}
    const wallUtc = NativeDate.UTC(y, mo - 1, d, h, mi, s);
    const realSec = Math.floor(ms / 1000) * 1000;
    return Math.round((realSec - wallUtc) / 60000);
  }};

  const shiftedUtcDate = (dateObj) => {{
    const ms = nativeValueOf.call(dateObj);
    if (!Number.isFinite(ms)) return null;
    const offsetMin = getOffsetMinutes(ms);
    return new NativeDate(ms - offsetMin * 60000);
  }};

  const injectTzOpt = (options) => {{
    if (!options || typeof options !== 'object') return {{ timeZone: TZ }};
    if (options.timeZone === undefined) return Object.assign({{}}, options, {{ timeZone: TZ }});
    return options;
  }};

  const WrappedDTF = function DateTimeFormat(locales, options) {{
    const nextOpts = injectTzOpt(options);
    if (new.target) {{
      return new NativeDTF(locales, nextOpts);
    }}
    return NativeDTF(locales, nextOpts);
  }};
  WrappedDTF.prototype = NativeDTF.prototype;
  WrappedDTF.supportedLocalesOf = NativeDTF.supportedLocalesOf.bind(NativeDTF);
  try {{
    Object.defineProperty(NativeIntl, 'DateTimeFormat', {{
      configurable: true,
      writable: true,
      value: WrappedDTF
    }});
  }} catch (_) {{}}

  const pad2 = (n) => (n < 10 ? '0' + n : String(n));
  const pad4 = (n) => {{
    const sign = n < 0 ? '-' : '';
    const abs = String(Math.abs(n)).padStart(4, '0');
    return sign + abs;
  }};
  const WEEKDAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

  const formatGmtSuffix = (ms) => {{
    const offsetMin = getOffsetMinutes(ms);
    const west = offsetMin;
    const total = Math.abs(west);
    const hh = pad2(Math.floor(total / 60));
    const mm = pad2(total % 60);
    const sign = west <= 0 ? '+' : '-';
    let tzLabel = TZ;
    if (longNameFmt) {{
      try {{
        const ps = nativeFormatToParts.call(longNameFmt, new NativeDate(ms));
        const tn = ps.find((x) => x.type === 'timeZoneName');
        if (tn && tn.value) tzLabel = tn.value;
      }} catch (_) {{}}
    }}
    return 'GMT' + sign + hh + mm + ' (' + tzLabel + ')';
  }};

  const dp = NativeDate.prototype;
  dp.getTimezoneOffset = function () {{
    const ms = nativeValueOf.call(this);
    if (!Number.isFinite(ms)) return NaN;
    return getOffsetMinutes(ms);
  }};
  dp.getFullYear = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCFullYear.call(s) : NaN; }};
  dp.getMonth = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCMonth.call(s) : NaN; }};
  dp.getDate = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCDate.call(s) : NaN; }};
  dp.getDay = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCDay.call(s) : NaN; }};
  dp.getHours = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCHours.call(s) : NaN; }};
  dp.getMinutes = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCMinutes.call(s) : NaN; }};
  dp.getSeconds = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCSeconds.call(s) : NaN; }};
  dp.getMilliseconds = function () {{ const s = shiftedUtcDate(this); return s ? nativeGetUTCMilliseconds.call(s) : NaN; }};

  const applyWallUpdate = (targetDate, y, m, d, h, mi, sec, msPart) => {{
    const guess = NativeDate.UTC(y, m, d, h, mi, sec, msPart);
    if (!Number.isFinite(guess)) return nativeSetTime.call(targetDate, NaN);
    const off1 = getOffsetMinutes(guess);
    const utc1 = guess + off1 * 60000;
    const off2 = getOffsetMinutes(utc1);
    return nativeSetTime.call(targetDate, guess + off2 * 60000);
  }};
  dp.setFullYear = function (y, m, d) {{
    const s = shiftedUtcDate(this);
    if (!s) return NaN;
    return applyWallUpdate(
      this,
      y,
      m === undefined ? nativeGetUTCMonth.call(s) : m,
      d === undefined ? nativeGetUTCDate.call(s) : d,
      nativeGetUTCHours.call(s),
      nativeGetUTCMinutes.call(s),
      nativeGetUTCSeconds.call(s),
      nativeGetUTCMilliseconds.call(s)
    );
  }};
  dp.setMonth = function (m, d) {{
    const s = shiftedUtcDate(this);
    if (!s) return NaN;
    return applyWallUpdate(
      this,
      nativeGetUTCFullYear.call(s),
      m,
      d === undefined ? nativeGetUTCDate.call(s) : d,
      nativeGetUTCHours.call(s),
      nativeGetUTCMinutes.call(s),
      nativeGetUTCSeconds.call(s),
      nativeGetUTCMilliseconds.call(s)
    );
  }};
  dp.setDate = function (d) {{
    const s = shiftedUtcDate(this);
    if (!s) return NaN;
    return applyWallUpdate(
      this,
      nativeGetUTCFullYear.call(s),
      nativeGetUTCMonth.call(s),
      d,
      nativeGetUTCHours.call(s),
      nativeGetUTCMinutes.call(s),
      nativeGetUTCSeconds.call(s),
      nativeGetUTCMilliseconds.call(s)
    );
  }};
  dp.setHours = function (h, mi, sec, msPart) {{
    const s = shiftedUtcDate(this);
    if (!s) return NaN;
    return applyWallUpdate(
      this,
      nativeGetUTCFullYear.call(s),
      nativeGetUTCMonth.call(s),
      nativeGetUTCDate.call(s),
      h,
      mi === undefined ? nativeGetUTCMinutes.call(s) : mi,
      sec === undefined ? nativeGetUTCSeconds.call(s) : sec,
      msPart === undefined ? nativeGetUTCMilliseconds.call(s) : msPart
    );
  }};
  dp.setMinutes = function (mi, sec, msPart) {{
    const s = shiftedUtcDate(this);
    if (!s) return NaN;
    return applyWallUpdate(
      this,
      nativeGetUTCFullYear.call(s),
      nativeGetUTCMonth.call(s),
      nativeGetUTCDate.call(s),
      nativeGetUTCHours.call(s),
      mi,
      sec === undefined ? nativeGetUTCSeconds.call(s) : sec,
      msPart === undefined ? nativeGetUTCMilliseconds.call(s) : msPart
    );
  }};

  dp.toDateString = function () {{
    const s = shiftedUtcDate(this);
    if (!s) return 'Invalid Date';
    return WEEKDAYS[nativeGetUTCDay.call(s)] + ' ' + MONTHS[nativeGetUTCMonth.call(s)] + ' ' + pad2(nativeGetUTCDate.call(s)) + ' ' + pad4(nativeGetUTCFullYear.call(s));
  }};
  dp.toTimeString = function () {{
    const ms = nativeValueOf.call(this);
    const s = shiftedUtcDate(this);
    if (!s || !Number.isFinite(ms)) return 'Invalid Date';
    return pad2(nativeGetUTCHours.call(s)) + ':' + pad2(nativeGetUTCMinutes.call(s)) + ':' + pad2(nativeGetUTCSeconds.call(s)) + ' ' + formatGmtSuffix(ms);
  }};
  dp.toString = function () {{
    const s = shiftedUtcDate(this);
    if (!s) return 'Invalid Date';
    return dp.toDateString.call(this) + ' ' + dp.toTimeString.call(this);
  }};
  dp.toLocaleString = function (locales, options) {{
    return nativeToLocaleString.call(this, locales, injectTzOpt(options));
  }};
  dp.toLocaleDateString = function (locales, options) {{
    return nativeToLocaleDateString.call(this, locales, injectTzOpt(options));
  }};
  dp.toLocaleTimeString = function (locales, options) {{
    return nativeToLocaleTimeString.call(this, locales, injectTzOpt(options));
  }};

  const _origResolved = nativeResolvedOptions;
  if (typeof _origResolved === 'function') {{
    NativeDTF.prototype.resolvedOptions = function () {{
      return _origResolved.call(this);
    }};
  }}
  void nativeFormat;
}})();"#
  )
}

pub fn parse_account_proxy(raw: &str) -> Result<Option<url::Url>, String> {
  let raw = raw.trim();
  if raw.is_empty() {
    return Ok(None);
  }
  if !SUPPORTS_ACCOUNT_PROXY {
    return Err("当前平台不支持账号代理".to_string());
  }
  let invalid = || "请输入有效的代理地址（http://、https:// 或 socks5://，支持 user:pass@主机:端口）".to_string();
  if raw.bytes().any(|byte| byte.is_ascii_whitespace()) {
    return Err(invalid());
  }
  let scheme_alias_owned;
  let raw = if raw
    .get(..10)
    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socket5://"))
  {
    scheme_alias_owned = format!("socks5://{}", &raw[10..]);
    scheme_alias_owned.as_str()
  } else if raw
    .get(..8)
    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks://"))
  {
    scheme_alias_owned = format!("socks5://{}", &raw[8..]);
    scheme_alias_owned.as_str()
  } else {
    raw
  };
  let normalized_owned;
  let raw = if !raw.contains("://") {
    if !raw.contains('@') && !raw.starts_with('[') {
      let parts: Vec<&str> = raw.split(':').collect();
      if parts.len() == 4
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && parts[1].bytes().all(|b| b.is_ascii_digit())
        && !parts[2].is_empty()
        && !parts[3].is_empty()
      {
        normalized_owned = format!("http://{}:{}@{}:{}", parts[2], parts[3], parts[0], parts[1]);
      } else {
        normalized_owned = format!("http://{raw}");
      }
    } else {
      normalized_owned = format!("http://{raw}");
    }
    normalized_owned.as_str()
  } else {
    raw
  };
  let scheme_len = if raw.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://")) {
    7
  } else if raw.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://")) {
    8
  } else if raw.get(..9).is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5://")) {
    9
  } else if raw.get(..10).is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5h://")) {
    10
  } else {
    return Err(invalid());
  };
  let rest = &raw[scheme_len..];
  let authority_with_auth = rest.strip_suffix('/').unwrap_or(rest);
  let authority = authority_with_auth
    .rsplit_once('@')
    .map(|(_, host_port)| host_port)
    .unwrap_or(authority_with_auth);
  let explicit_port = if let Some(after_bracket) = authority.strip_prefix('[') {
    after_bracket.split_once("]:").map(|(_, port)| port)
  } else {
    authority.split_once(':').map(|(_, port)| port)
  };
  let has_explicit_port = explicit_port
    .is_some_and(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()));
  if !has_explicit_port {
    return Err(invalid());
  }
  let parsed = url::Url::parse(raw).map_err(|_| invalid())?;
  if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h")
    || parsed.host().is_none()
    || !parsed.port_or_known_default().is_some_and(|port| port != 0)
    || !matches!(parsed.path(), "" | "/")
    || parsed.query().is_some()
    || parsed.fragment().is_some()
  {
    return Err(invalid());
  }
  if let Some(url::Host::Domain(host)) = parsed.host() {
    if !host
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
      return Err(invalid());
    }
  }
  Ok(Some(parsed))
}

fn sanitize_proxy_session_part(raw: &str, fallback: &str) -> String {
  let clean: String = raw
    .trim()
    .chars()
    .map(|ch| {
      if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
        ch
      } else {
        '_'
      }
    })
    .collect();
  let trimmed = clean.trim_matches('_');
  if trimmed.is_empty() {
    fallback.to_string()
  } else {
    trimmed.to_string()
  }
}

pub fn proxy_url_has_rand_template(raw: &str) -> bool {
  let lower = unescape_template_braces(raw).to_ascii_lowercase();
  lower.contains("{rand}")
}

pub fn proxy_url_has_account_template(raw: &str) -> bool {
  let lower = unescape_template_braces(raw).to_ascii_lowercase();
  [
    "{session}",
    "{rand}",
    "{account}",
    "{provider}",
    "{uuid}",
    "{short_uuid}",
    "{alias}",
  ]
  .iter()
  .any(|pat| lower.contains(pat))
}

pub fn resolve_proxy_url_template_with_session(
  raw: &str,
  provider_id: &str,
  account_uuid: &str,
  account_alias: Option<&str>,
  session_nonce: Option<&str>,
  expand_rand: bool,
) -> String {
  let restored = unescape_template_braces(raw);
  if !restored.contains('{') {
    return restored;
  }
  let prov = sanitize_proxy_session_part(&provider_id.to_ascii_lowercase(), "agent");
  let uid = sanitize_proxy_session_part(account_uuid, "00000000");
  let short_uid: String = uid.chars().filter(|c| *c != '-').take(8).collect();
  let short_uid = if short_uid.is_empty() {
    uid.clone()
  } else {
    short_uid
  };
  let account_slug = format!("{prov}.{short_uid}");
  let alias_slug = account_alias
    .map(|a| sanitize_proxy_session_part(a, &short_uid))
    .unwrap_or_else(|| short_uid.clone());
  let session_slug: String = session_nonce
    .map(|s| {
      s.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase()
    })
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| short_uid.clone());

  let mut out = restored
    .replace("{session}", &session_slug)
    .replace("{account}", &account_slug)
    .replace("{provider}", &prov)
    .replace("{uuid}", &uid)
    .replace("{short_uuid}", &short_uid)
    .replace("{alias}", &alias_slug);

  if expand_rand && (out.contains("{rand}") || out.contains("{RAND}")) {
    let rand_hex: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
    out = out.replace("{rand}", &rand_hex).replace("{RAND}", &rand_hex);
  }
  out
}

pub fn resolve_proxy_url_template(
  raw: &str,
  provider_id: &str,
  account_uuid: &str,
  account_alias: Option<&str>,
) -> String {
  resolve_proxy_url_template_with_session(
    raw,
    provider_id,
    account_uuid,
    account_alias,
    None,
    true,
  )
}

fn unescape_template_braces(s: &str) -> String {
  s.replace("%7B", "{")
    .replace("%7b", "{")
    .replace("%7D", "}")
    .replace("%7d", "}")
}

#[allow(dead_code)]
pub fn format_account_proxy(proxy: &url::Url) -> String {
  let scheme = match proxy.scheme() {
    "https" => "https",
    "socks5" | "socks5h" => "socks5",
    _ => "http",
  };
  let host = proxy.host_str().expect("validated proxy host");
  let port = proxy.port_or_known_default().expect("validated proxy port");
  if !proxy.username().is_empty() || proxy.password().is_some() {
    let user = unescape_template_braces(proxy.username());
    if let Some(pass) = proxy.password() {
      let pass = unescape_template_braces(pass);
      format!("{scheme}://{user}:{pass}@{host}:{port}")
    } else {
      format!("{scheme}://{user}@{host}:{port}")
    }
  } else {
    format!("{scheme}://{host}:{port}")
  }
}

#[cfg(windows)]
pub fn windows_proxy_browser_args(proxy: &url::Url) -> String {
  format!(
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
     --autoplay-policy=no-user-gesture-required --proxy-server={}",
    format_account_proxy(proxy)
  )
}

#[cfg(windows)]
pub fn with_windows_account_proxy(
  builder: tauri::webview::WebviewBuilder<tauri::Wry>,
  proxy: Option<&url::Url>,
  app_id: &str,
) -> Result<tauri::webview::WebviewBuilder<tauri::Wry>, String> {
  let Some(proxy) = proxy else {
    return Ok(builder);
  };
  check_windows_proxy_overrides(app_id)?;
  let effective = crate::proxy_bridge::resolve_local_http_proxy(proxy)?;
  Ok(if effective.port().is_some() {
    builder.proxy_url(effective)
  } else {
    builder.additional_browser_args(&windows_proxy_browser_args(&effective))
  })
}

#[cfg(windows)]
fn windows_browser_switch(arg: &str) -> Option<(&str, &str)> {
  let arg = arg.trim();
  let switch = arg.strip_prefix("--").or_else(|| arg.strip_prefix(['-', '/']))?;
  Some(switch.split_once('=').unwrap_or((switch, "")))
}

#[cfg(windows)]
fn check_windows_proxy_arguments(args: &str, source: &str) -> Result<(), String> {
  use windows::core::HSTRING;
  use windows::Win32::Foundation::{LocalFree, HLOCAL};
  use windows::Win32::UI::Shell::CommandLineToArgvW;

  if args.trim().is_empty() {
    return Ok(());
  }
  let command = HSTRING::from(format!("webview2 {args}"));
  let mut count = 0;
  let argv = unsafe { CommandLineToArgvW(&command, &mut count) };
  if argv.is_null() {
    return Err(format!("无法核对 Windows WebView2 启动参数（{source}），已阻止打开账号"));
  }
  let conflicts = unsafe { std::slice::from_raw_parts(argv, count as usize) }
    .iter()
    .skip(1)
    .any(|arg| {
      let arg = String::from_utf16_lossy(unsafe { arg.as_wide() });
      windows_browser_switch(&arg).is_some_and(|(name, _)| {
        let name = name.to_ascii_lowercase();
        name.starts_with("proxy-")
          || matches!(
            name.as_str(),
            "no-proxy-server" | "winhttp-proxy-resolver" | "edge-webview-switches"
          )
      })
    });
  unsafe { LocalFree(Some(HLOCAL(argv.cast()))) };
  if conflicts {
    return Err(format!(
      "Windows WebView2 启动参数（{source}）可能覆盖账号代理，已阻止打开账号"
    ));
  }
  Ok(())
}

#[cfg(windows)]
fn check_windows_proxy_overrides(app_id: &str) -> Result<(), String> {
  use windows::core::HSTRING;
  use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
  use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
  };
  use windows::Win32::UI::Shell::GetCurrentProcessExplicitAppUserModelID;

  const ENV_ARGS: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
  const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\Edge\WebView2\AdditionalBrowserArguments";

  if let Some(args) = std::env::var_os(ENV_ARGS) {
    check_windows_proxy_arguments(&args.to_string_lossy(), ENV_ARGS)?;
  }
  for arg in std::env::args_os().skip(1) {
    if let Some((name, value)) = windows_browser_switch(&arg.to_string_lossy()) {
      if name.eq_ignore_ascii_case("edge-webview-switches") {
        check_windows_proxy_arguments(value, "--edge-webview-switches")?;
      }
    }
  }

  let exe = std::env::current_exe().map_err(|err| format!("无法核对 Windows 应用名称: {err}"))?;
  let exe_name = exe.file_name().ok_or_else(|| "无法核对 Windows 应用名称".to_string())?;
  let explicit_id = unsafe { GetCurrentProcessExplicitAppUserModelID() }
    .ok()
    .map(|id| HSTRING::from(webview2_com::take_pwstr(id)));
  let names = [HSTRING::from(app_id), HSTRING::from(exe_name), HSTRING::from("*")];
  let policy_key = HSTRING::from(POLICY_KEY);
  let mut buffer = vec![0u16; 32_768];
  for (root, hive) in [(HKEY_LOCAL_MACHINE, "HKLM"), (HKEY_CURRENT_USER, "HKCU")] {
    for name in explicit_id.iter().chain(names.iter()).filter(|name| !name.is_empty()) {
      let mut size = (buffer.len() * size_of::<u16>()) as u32;
      let result = unsafe {
        RegGetValueW(
          root,
          &policy_key,
          name,
          RRF_RT_REG_SZ,
          None,
          Some(buffer.as_mut_ptr().cast()),
          Some(&mut size),
        )
      };
      if matches!(result, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        continue;
      }
      let source = format!("{hive}\\{POLICY_KEY}\\{name}");
      result
        .ok()
        .map_err(|err| format!("无法核对 Windows WebView2 启动参数（{source}）: {err}"))?;
      let args = String::from_utf16_lossy(&buffer[..size as usize / size_of::<u16>()]);
      check_windows_proxy_arguments(args.trim_end_matches('\0'), &source)?;
    }
  }
  Ok(())
}

#[cfg(windows)]
pub fn windows_webview_options_in_use(error: &tauri::Error) -> bool {
  use windows::Win32::Foundation::ERROR_INVALID_STATE;

  let tauri::Error::Runtime(tauri_runtime::Error::CreateWebview(inner)) = error else {
    return false;
  };
  matches!(
    inner.downcast_ref::<wry::Error>(),
    Some(wry::Error::WebView2Error(webview2_com::Error::WindowsError(inner)))
      if inner.code() == ERROR_INVALID_STATE.to_hresult()
  )
}

#[cfg(windows)]
pub async fn on_windows_navigation_completed(
  webview: &tauri::Webview,
  on_completed: impl Fn(Result<url::Url, ()>) + Send + 'static,
) -> Result<(), String> {
  use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2NavigationCompletedEventArgs2, COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
    COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN,
    COREWEBVIEW2_WEB_ERROR_STATUS_VALID_PROXY_AUTHENTICATION_REQUIRED,
  };
  use webview2_com::{take_pwstr, NavigationCompletedEventHandler};
  use windows::core::{Interface, BOOL, PWSTR};

  let (sender, receiver) = tokio::sync::oneshot::channel();
  webview
    .with_webview(move |platform_view| unsafe {
      let result = platform_view.controller().CoreWebView2().and_then(|core| {
        let handler = NavigationCompletedEventHandler::create(Box::new(move |view, args| {
          let (Some(view), Some(args)) = (view, args) else {
            return Ok(());
          };
          let mut success = BOOL::default();
          args.IsSuccess(&mut success)?;
          let mut status = Default::default();
          args.WebErrorStatus(&mut status)?;
          let mut http_status = 0;
          if !success.as_bool() {
            let _ = args
              .cast::<ICoreWebView2NavigationCompletedEventArgs2>()
              .and_then(|args| args.HttpStatusCode(&mut http_status));
          }
          if http_status == 407
            || status == COREWEBVIEW2_WEB_ERROR_STATUS_VALID_PROXY_AUTHENTICATION_REQUIRED
          {
            on_completed(Err(()));
          } else if success.as_bool() || http_status != 0 {
            let mut source = PWSTR::null();
            view.Source(&mut source)?;
            if let Ok(url) = url::Url::parse(&take_pwstr(source)) {
              if url.as_str() != "about:blank" {
                on_completed(Ok(url));
              }
            }
          } else if !matches!(
            status,
            COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN | COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
          ) {
            on_completed(Err(()));
          }
          Ok(())
        }));
        core.add_NavigationCompleted(&handler, &mut 0)
      });
      let _ = sender.send(result);
    })
    .map_err(|err| format!("访问 Windows WebView2 失败: {err}"))?;
  receiver
    .await
    .map_err(|_| "注册 Windows WebView2 导航事件中断".to_string())?
    .map_err(|err| format!("注册 Windows WebView2 导航事件失败: {err}"))
}

#[cfg(target_os = "macos")]
unsafe fn apply_macos_proxy_to_wkwebview(
  view: &objc2_web_kit::WKWebView,
  proxy_url: Option<&url::Url>,
) -> Result<(), String> {
  use objc2_foundation::NSArray;

  let store = view.configuration().websiteDataStore();
  let configurations = proxy_url
    .map(create_http_connect_proxy)
    .transpose()?
    .map(|proxy| NSArray::arrayWithObject(&*proxy));
  let _: () = objc2::msg_send![&*store, setProxyConfigurations: configurations.as_deref()];
  Ok(())
}

#[cfg(target_os = "macos")]
pub async fn configure_desktop_proxy(
  webview: &tauri::Webview,
  proxy_url: Option<url::Url>,
) -> Result<(), String> {
  use objc2_web_kit::WKWebView;

  let resolved_proxy = proxy_url
    .as_ref()
    .map(crate::proxy_bridge::resolve_local_http_proxy)
    .transpose()?;
  let (sender, receiver) = tokio::sync::oneshot::channel();
  webview
    .with_webview(move |platform_view| unsafe {
      let view: &WKWebView = &*platform_view.inner().cast();
      let result = apply_macos_proxy_to_wkwebview(view, resolved_proxy.as_ref());
      let _ = sender.send(result);
    })
    .map_err(|err| format!("访问 macOS WebView 失败: {err}"))?;
  receiver
    .await
    .map_err(|_| "macOS 账号代理配置中断".to_string())?
}

#[cfg(target_os = "macos")]
fn should_fail_macos_navigation(domain: &str, code: isize) -> bool {
  !((domain == "NSURLErrorDomain" && code == -999)
    || (domain == "WebKitErrorDomain" && code == 102))
}

#[cfg(target_os = "macos")]
mod macos_nav_delegate {
  use super::should_fail_macos_navigation;
  use objc2::rc::{Retained, Weak};
  use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, Sel};
  use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
  use objc2_foundation::NSError;
  use objc2_web_kit::WKWebView;

  struct MaamNavigationDelegateIvars {
    inner: Option<Weak<AnyObject>>,
    on_fail: Box<dyn Fn()>,
  }

  define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MaamNavigationDelegateIvars]
    struct MaamNavigationDelegateProxy;

    unsafe impl NSObjectProtocol for MaamNavigationDelegateProxy {}

    impl MaamNavigationDelegateProxy {
      #[unsafe(method(respondsToSelector:))]
      fn responds_to_selector(&self, sel: Sel) -> Bool {
        let base: Bool = unsafe { msg_send![super(self), respondsToSelector: sel] };
        if base.as_bool() {
          return Bool::YES;
        }
        if let Some(inner) = self.ivars().inner.as_ref().and_then(Weak::load) {
          let inner_responds: Bool = unsafe { msg_send![&*inner, respondsToSelector: sel] };
          return inner_responds;
        }
        Bool::NO
      }

      #[unsafe(method(forwardingTargetForSelector:))]
      fn forwarding_target_for_selector(&self, sel: Sel) -> *mut AnyObject {
        if let Some(inner) = self.ivars().inner.as_ref().and_then(Weak::load) {
          let inner_responds: Bool = unsafe { msg_send![&*inner, respondsToSelector: sel] };
          if inner_responds.as_bool() {
            return Retained::autorelease_return(inner);
          }
        }
        std::ptr::null_mut()
      }

      #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
      fn did_fail_provisional_navigation(
        &self,
        webview: *mut AnyObject,
        navigation: *mut AnyObject,
        error: *mut NSError,
      ) {
        if !error.is_null() {
          let err = unsafe { &*error };
          if should_fail_macos_navigation(&err.domain().to_string(), err.code()) {
            (self.ivars().on_fail)();
          }
        }
        if let Some(inner) = self.ivars().inner.as_ref().and_then(Weak::load) {
          let sel = objc2::sel!(webView:didFailProvisionalNavigation:withError:);
          let inner_responds: Bool = unsafe { msg_send![&*inner, respondsToSelector: sel] };
          if inner_responds.as_bool() {
            let _: () = unsafe {
              msg_send![&*inner, webView: webview, didFailProvisionalNavigation: navigation, withError: error]
            };
          }
        }
      }

      #[unsafe(method(webView:didFailNavigation:withError:))]
      fn did_fail_navigation(
        &self,
        webview: *mut AnyObject,
        navigation: *mut AnyObject,
        error: *mut NSError,
      ) {
        if !error.is_null() {
          let err = unsafe { &*error };
          if should_fail_macos_navigation(&err.domain().to_string(), err.code()) {
            (self.ivars().on_fail)();
          }
        }
        if let Some(inner) = self.ivars().inner.as_ref().and_then(Weak::load) {
          let sel = objc2::sel!(webView:didFailNavigation:withError:);
          let inner_responds: Bool = unsafe { msg_send![&*inner, respondsToSelector: sel] };
          if inner_responds.as_bool() {
            let _: () = unsafe {
              msg_send![&*inner, webView: webview, didFailNavigation: navigation, withError: error]
            };
          }
        }
      }

      #[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
      fn did_receive_authentication_challenge(
        &self,
        _webview: *mut AnyObject,
        challenge: *mut AnyObject,
        completion_handler: &block2::Block<dyn Fn(isize, *mut AnyObject)>,
      ) {
        let is_proxy = if !challenge.is_null() {
          let space: Option<Retained<AnyObject>> =
            unsafe { msg_send![challenge, protectionSpace] };
          if let Some(space) = space {
            let proxy_flag: Bool = unsafe { msg_send![&*space, isProxy] };
            proxy_flag.as_bool()
          } else {
            false
          }
        } else {
          false
        };
        if is_proxy {
          completion_handler.call((2, std::ptr::null_mut()));
          (self.ivars().on_fail)();
        } else {
          completion_handler.call((1, std::ptr::null_mut()));
        }
      }
    }
  );

  static PROXY_DELEGATE_ASSOC_KEY: u8 = 0;

  pub(super) unsafe fn attach_macos_nav_failed_delegate(
    view: &WKWebView,
    on_failed: impl Fn() + Send + 'static,
  ) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or_else(|| "当前不在 macOS 主线程".to_string())?;
    let prev: Option<Retained<AnyObject>> = msg_send![view, navigationDelegate];
    let inner = prev.as_deref().map(Weak::new);
    let allocated = mtm.alloc::<MaamNavigationDelegateProxy>();
    let set = allocated.set_ivars(MaamNavigationDelegateIvars {
      inner,
      on_fail: Box::new(on_failed),
    });
    let proxy: Retained<MaamNavigationDelegateProxy> = msg_send![super(set), init];
    objc2::ffi::objc_setAssociatedObject(
      (view as *const WKWebView) as *mut AnyObject,
      (&raw const PROXY_DELEGATE_ASSOC_KEY).cast::<std::ffi::c_void>(),
      Retained::as_ptr(&proxy) as *mut AnyObject,
      objc2::ffi::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
    );
    let _: () = msg_send![view, setNavigationDelegate: &*proxy];
    Ok(())
  }
}

#[cfg(target_os = "macos")]
pub fn raise_macos_webview_to_front(webview: &tauri::Webview) {
  let _ = webview.with_webview(|platform_wv| unsafe {
    let ns_view: &objc2_app_kit::NSView = &*platform_wv.inner().cast();
    if let Some(superview) = ns_view.superview() {
      superview.addSubview(ns_view);
    }
  });
}

#[cfg(windows)]
pub fn raise_windows_webview_to_front(webview: &tauri::Webview) {
  let _ = webview.with_webview(|platform_wv| unsafe {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
      SetWindowPos, HWND_TOP, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
      SWP_NOSIZE,
    };

    let mut hwnd = HWND::default();
    if platform_wv.controller().ParentWindow(&mut hwnd).is_ok() && !hwnd.is_invalid() {
      let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOP),
        0,
        0,
        0,
        0,
        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOOWNERZORDER | SWP_NOSIZE,
      );
    }
  });
}

#[cfg(desktop)]
pub fn raise_desktop_webview_to_front(webview: &tauri::Webview) {
  #[cfg(target_os = "macos")]
  raise_macos_webview_to_front(webview);
  #[cfg(windows)]
  raise_windows_webview_to_front(webview);
  #[cfg(not(any(target_os = "macos", windows)))]
  let _ = webview;
}

#[cfg(target_os = "macos")]
pub async fn is_macos_webview_loading(webview: &tauri::Webview) -> bool {
  let (tx, rx) = tokio::sync::oneshot::channel();
  if webview
    .with_webview(move |platform_wv| unsafe {
      let wk: &objc2_web_kit::WKWebView = &*platform_wv.inner().cast();
      let _ = tx.send(wk.isLoading());
    })
    .is_err()
  {
    return false;
  }
  match tokio::time::timeout(std::time::Duration::from_millis(300), rx).await {
    Ok(Ok(loading)) => loading,
    _ => false,
  }
}

#[cfg(target_os = "macos")]
pub async fn on_macos_navigation_failed(
  webview: &tauri::Webview,
  on_failed: impl Fn() + Send + 'static,
) -> Result<(), String> {
  use objc2_web_kit::WKWebView;

  let (sender, receiver) = tokio::sync::oneshot::channel();
  webview
    .with_webview(move |platform_view| unsafe {
      let view: &WKWebView = &*platform_view.inner().cast();
      let result = macos_nav_delegate::attach_macos_nav_failed_delegate(view, on_failed);
      let _ = sender.send(result);
    })
    .map_err(|err| format!("访问 macOS WebView 失败: {err}"))?;
  receiver
    .await
    .map_err(|_| "注册 macOS WebView 导航失败回调中断".to_string())?
}

#[cfg(target_os = "macos")]
fn create_http_connect_proxy(
  url: &url::Url,
) -> Result<objc2::rc::Retained<objc2_foundation::NSObject>, String> {
  use objc2::rc::Retained;
  use objc2_foundation::NSObject;
  use std::ffi::{c_char, CString};

  #[link(name = "Network", kind = "framework")]
  unsafe extern "C" {
    fn nw_endpoint_create_host(host: *const c_char, port: *const c_char) -> *mut NSObject;
    fn nw_proxy_config_create_http_connect(
      endpoint: *const NSObject,
      tls_options: *const NSObject,
    ) -> *mut NSObject;
    fn nw_proxy_config_set_failover_allowed(proxy: *const NSObject, allowed: bool);
  }

  let host = url.host_str().ok_or_else(|| "缺少代理主机".to_string())?;
  let port = url
    .port_or_known_default()
    .ok_or_else(|| "缺少代理端口".to_string())?;
  let host = CString::new(host.trim_matches(['[', ']'])).map_err(|_| "代理主机无效".to_string())?;
  let port = CString::new(port.to_string()).map_err(|_| "代理端口无效".to_string())?;
  unsafe {
    let endpoint = Retained::from_raw(nw_endpoint_create_host(host.as_ptr(), port.as_ptr()))
      .ok_or_else(|| "无法创建代理端点".to_string())?;
    let proxy = Retained::from_raw(nw_proxy_config_create_http_connect(&*endpoint, std::ptr::null()))
      .ok_or_else(|| "无法创建 HTTP CONNECT 代理配置".to_string())?;
    nw_proxy_config_set_failover_allowed(&*proxy, false);
    Ok(proxy)
  }
}

#[cfg(desktop)]
pub fn verify_desktop_profile_binding(
  webview: &tauri::Webview,
  expected_uuid: Uuid,
  expected_dir: &Path,
) -> impl std::future::Future<Output = Result<(), String>> + Send {
  #[cfg(target_os = "macos")]
  {
    let _ = expected_dir;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let res = webview
      .with_webview(move |platform_wv| unsafe {
        let wk: &objc2_web_kit::WKWebView = &*platform_wv.inner().cast();
        let store = wk.configuration().websiteDataStore();
        let check = match store.identifier() {
          Some(ns_uuid) => {
            let actual = ns_uuid.UUIDString().to_string();
            let expected = expected_uuid.hyphenated().to_string();
            if actual.eq_ignore_ascii_case(&expected) {
              Ok(())
            } else {
              Err(format!(
                "WKWebsiteDataStore 标识不匹配（期望 {expected}，实际 {actual}）"
              ))
            }
          }
          None => Err("WKWebsiteDataStore 未绑定独立 UUID（落入默认资料），已阻止加载".to_string()),
        };
        let _ = tx.send(check);
      });

    async move {
      res.map_err(|e| format!("访问 macOS WebView 失败: {e}"))?;
      rx
        .await
        .map_err(|_| "核对 macOS WKWebsiteDataStore 超时或中断".to_string())?
    }
  }

  #[cfg(windows)]
  {
    let _ = expected_uuid;
    let expected_owned = expected_dir.to_path_buf();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let res = webview
      .with_webview(move |platform_wv| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
          ICoreWebView2Controller4, ICoreWebView2Environment7, ICoreWebView2_2,
        };
        use windows::core::Interface;

        let check = (|| -> Result<(), String> {
          let controller = platform_wv.controller();
          if let Ok(controller4) = controller.cast::<ICoreWebView2Controller4>() {
            let _ = controller4.SetAllowExternalDrop(true);
          }
          let core = controller
            .CoreWebView2()
            .map_err(|e| format!("获取 CoreWebView2 失败: {e}"))?;
          let core2: ICoreWebView2_2 = core
            .cast()
            .map_err(|e| format!("转换 ICoreWebView2_2 失败: {e}"))?;
          let env = core2
            .Environment()
            .map_err(|e| format!("获取 WebView2 Environment 失败: {e}"))?;
          let env7: ICoreWebView2Environment7 = env
            .cast()
            .map_err(|e| format!("转换 ICoreWebView2Environment7 失败: {e}"))?;
          let mut raw_folder = windows::core::PWSTR::null();
          env7
            .UserDataFolder(&mut raw_folder)
            .map_err(|e| format!("读取 WebView2 UserDataFolder 失败: {e}"))?;
          let actual_str = raw_folder
            .to_string()
            .map_err(|e| format!("解析 UserDataFolder 失败: {e}"))?;
          windows::Win32::System::Com::CoTaskMemFree(Some(raw_folder.0 as *const _));

          let actual_norm = normalize_win_path(Path::new(&actual_str));
          let expected_norm = normalize_win_path(&expected_owned);
          if actual_norm == expected_norm {
            Ok(())
          } else {
            Err(format!(
              "Windows WebView2 实际数据目录被系统配置覆盖（实际: {actual_str}），已阻止打开以防串号"
            ))
          }
        })();
        let _ = tx.send(check);
      });

    async move {
      res.map_err(|e| format!("访问 Windows WebView2 失败: {e}"))?;
      rx
        .await
        .map_err(|_| "核对 Windows WebView2 数据目录中断".to_string())?
    }
  }

  #[cfg(all(not(target_os = "macos"), not(windows)))]
  {
    let _ = (webview, expected_uuid, expected_dir);
    async move { Ok(()) }
  }
}

#[cfg(windows)]
pub async fn configure_windows_timezone(
  webview: &tauri::Webview,
  timezone: Option<&str>,
) -> Result<(), String> {
  let Some(tz) = timezone.map(str::trim).filter(|s| !s.is_empty()) else {
    return Ok(());
  };
  let params_json = serde_json::json!({ "timezoneId": tz }).to_string();
  let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
  let tx_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));

  webview
    .with_webview(move |platform_wv| unsafe {
      use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
      use windows::core::{HSTRING, PCWSTR};

      let core = match platform_wv.controller().CoreWebView2() {
        Ok(core) => core,
        Err(e) => {
          if let Some(sender) = tx_slot.lock().unwrap().take() {
            let _ = sender.send(Err(format!("获取 CoreWebView2 失败: {e}")));
          }
          return;
        }
      };

      let method_w = HSTRING::from("Emulation.setTimezoneOverride");
      let params_w = HSTRING::from(params_json);
      let tx_cb = std::sync::Arc::clone(&tx_slot);
      let handler =
        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |err_code, _res_json| {
          let outcome = if err_code.is_ok() {
            Ok(())
          } else {
            Err(format!("设置 WebView2 时区失败: {err_code:?}"))
          };
          if let Some(sender) = tx_cb.lock().unwrap().take() {
            let _ = sender.send(outcome);
          }
          Ok(())
        }));

      let method_ptr = PCWSTR(method_w.as_ptr());
      let params_ptr = PCWSTR(params_w.as_ptr());
      if let Err(e) = core.CallDevToolsProtocolMethod(method_ptr, params_ptr, &handler) {
        if let Some(sender) = tx_slot.lock().unwrap().take() {
          let _ = sender.send(Err(format!("调用 WebView2 时区接口失败: {e}")));
        }
      }
    })
    .map_err(|e| format!("访问 Windows WebView2 失败: {e}"))?;

  match tokio::time::timeout(std::time::Duration::from_secs(3), rx).await {
    Ok(Ok(res)) => res,
    Ok(Err(_)) => Err("Windows WebView2 时区设置回调中断".to_string()),
    Err(_) => Err("Windows WebView2 时区设置超时".to_string()),
  }
}

#[cfg(windows)]
fn normalize_win_path(path: &Path) -> String {
  let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
  resolved
    .to_string_lossy()
    .trim_start_matches(r"\\?\")
    .trim_end_matches(['\\', '/'])
    .to_ascii_lowercase()
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieMeta {
  pub name: String,
  pub http_only: bool,
  pub session_only: bool,
  pub expires_at_ms: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CookieExpirySummary {
  pub expires_at_ms: Option<u64>,
  pub session_only: bool,
}

#[allow(dead_code)]
pub fn unix_secs_f64_to_ms(secs: f64) -> Option<u64> {
  if !secs.is_finite() || secs <= 0.0 {
    return None;
  }
  let ms = secs * 1000.0;
  if ms >= (u64::MAX as f64) {
    Some(u64::MAX)
  } else {
    Some(ms as u64)
  }
}

#[allow(dead_code)]
pub fn unix_secs_i64_to_ms(secs: i64) -> Option<u64> {
  if secs <= 0 {
    return None;
  }
  Some((secs as u64).saturating_mul(1000))
}

#[allow(dead_code)]
fn is_noise_cookie_name(name: &str) -> bool {
  let lower = name.trim().to_ascii_lowercase();
  if lower.is_empty() {
    return true;
  }
  const EXACT: &[&str] = &[
    "_ga",
    "_gid",
    "_gat",
    "_fbp",
    "_fbc",
    "_ttclid",
    "_uetsid",
    "_uetvid",
    "_clck",
    "_clsk",
    "__cf_bm",
    "cf_clearance",
    "__cfduid",
    "_cfuvid",
    "__cflb",
    "ak_bmsc",
    "bm_sz",
    "bm_sv",
    "_abck",
    "aws-waf-token",
    "hubspotutk",
    "_rdt_uuid",
    "_pin_unauth",
    "muc_ads",
    "locale",
    "lang",
    "theme",
    "color_scheme",
    "tz",
    "timezone",
    "dpr",
    "wd",
    "viewport",
    "datr",
    "sb",
    "fr",
    "oai-did",
    "device_id",
    "did",
    "client_id",
    "guest_id",
    "anon_id",
  ];
  if EXACT.contains(&lower.as_str()) {
    return true;
  }
  const PREFIXES: &[&str] = &[
    "_ga_",
    "_gid_",
    "_gat_",
    "_gcl_",
    "_hj",
    "_pk_",
    "_ym_",
    "_dd_s",
    "ajs_",
    "amplitude_",
    "mp_",
    "ph_",
    "intercom-",
    "__hs",
    "__cf",
    "cf_",
    "incap_ses_",
    "visid_incap_",
  ];
  if PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
    return true;
  }
  const SUBSTRINGS: &[&str] = &[
    "csrf",
    "xsrf",
    "analytics",
    "telemetry",
    "sentry",
    "datadog",
    "intercom",
  ];
  SUBSTRINGS.iter().any(|part| lower.contains(part))
}

#[allow(dead_code)]
fn is_auth_cookie_name(name: &str) -> bool {
  let lower = name.trim().to_ascii_lowercase();
  const KEYWORDS: &[&str] = &[
    "session",
    "sess",
    "token",
    "auth",
    "jwt",
    "refresh",
    "oauth",
    "oidc",
    "sso",
    "login",
    "credential",
    "bearer",
  ];
  if KEYWORDS.iter().any(|kw| lower.contains(kw)) {
    return true;
  }
  matches!(lower.as_str(), "sid" | "c_user" | "xs")
    || lower.ends_with(".sid")
    || lower.ends_with("_sid")
    || lower.ends_with("-sid")
    || lower.starts_with("__secure-")
    || lower.starts_with("__host-")
}

#[allow(dead_code)]
pub fn summarize_cookie_expiry(cookies: &[CookieMeta], now_ms: u64) -> CookieExpirySummary {
  let valid: Vec<(bool, bool, Option<u64>)> = cookies
    .iter()
    .filter_map(|cookie| {
      let expires_at_ms = if cookie.session_only {
        None
      } else {
        cookie.expires_at_ms
      };
      if expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        return None;
      }
      if is_noise_cookie_name(&cookie.name) {
        return None;
      }
      Some((cookie.http_only, is_auth_cookie_name(&cookie.name), expires_at_ms))
    })
    .collect();

  if valid.is_empty() {
    return CookieExpirySummary::default();
  }

  let pick_tier = |predicate: &dyn Fn(bool, bool) -> bool| -> Option<CookieExpirySummary> {
    let mut matched = false;
    let mut max_exp: Option<u64> = None;
    for &(http_only, auth, expires_at_ms) in &valid {
      if predicate(http_only, auth) {
        matched = true;
        if let Some(exp) = expires_at_ms {
          max_exp = Some(max_exp.map_or(exp, |prev| prev.max(exp)));
        }
      }
    }
    if !matched {
      return None;
    }
    Some(CookieExpirySummary {
      expires_at_ms: max_exp,
      session_only: max_exp.is_none(),
    })
  };

  pick_tier(&|http_only, auth| http_only && auth)
    .or_else(|| pick_tier(&|_, auth| auth))
    .or_else(|| pick_tier(&|http_only, _| http_only))
    .or_else(|| pick_tier(&|_, _| true))
    .unwrap_or_default()
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacosCookieRecord {
  pub name: String,
  pub value: String,
  pub domain: String,
  pub path: String,
  pub secure: bool,
  pub http_only: bool,
  pub same_site: Option<String>,
  pub session_only: bool,
  pub expires_at_ms: Option<u64>,
}

#[cfg(any(target_os = "macos", test))]
fn macos_cookie_is_expired(rec: &MacosCookieRecord, now_ms: u64) -> bool {
  !rec.session_only && rec.expires_at_ms.is_some_and(|exp| exp <= now_ms)
}

#[cfg(any(target_os = "macos", test))]
pub fn filter_macos_cookies_for_url(
  records: &[MacosCookieRecord],
  url: &url::Url,
  now_ms: u64,
) -> Result<(String, CookieExpirySummary), String> {
  let host = url
    .host_str()
    .ok_or_else(|| "服务域名无效".to_string())?
    .to_ascii_lowercase();
  let path = url.path();
  let is_https = url.scheme().eq_ignore_ascii_case("https");
  let mut pairs = Vec::new();
  let mut metas = Vec::new();

  for rec in records {
    if rec.name.trim().is_empty() || macos_cookie_is_expired(rec, now_ms) {
      continue;
    }
    if rec.secure && !is_https {
      continue;
    }
    let domain = rec.domain.trim().to_ascii_lowercase();
    let domain_matches = match domain.strip_prefix('.') {
      Some(bare) => {
        host == bare || host.strip_suffix(bare).is_some_and(|prefix| prefix.ends_with('.'))
      }
      None => host == domain,
    };
    let cookie_path = if rec.path.is_empty() { "/" } else { rec.path.as_str() };
    let path_matches = path == cookie_path
      || path
        .strip_prefix(cookie_path)
        .is_some_and(|suffix| cookie_path.ends_with('/') || suffix.starts_with('/'));
    if domain_matches && path_matches {
      metas.push(CookieMeta {
        name: rec.name.clone(),
        http_only: rec.http_only,
        session_only: rec.session_only,
        expires_at_ms: rec.expires_at_ms,
      });
      pairs.push((cookie_path.len(), format!("{}={}", rec.name, rec.value)));
    }
  }

  pairs.sort_by_key(|(path_len, _)| std::cmp::Reverse(*path_len));
  let header = pairs
    .into_iter()
    .map(|(_, pair)| pair)
    .collect::<Vec<_>>()
    .join("; ");
  let summary = summarize_cookie_expiry(&metas, now_ms);
  Ok((header, summary))
}

#[cfg(any(target_os = "macos", test))]
pub fn filter_macos_cookie_specs_for_hosts(
  records: &[MacosCookieRecord],
  allowed_hosts: &[String],
  now_ms: u64,
) -> Vec<ImportedCookieSpec> {
  let mut out = Vec::new();
  for rec in records {
    if rec.name.trim().is_empty() || macos_cookie_is_expired(rec, now_ms) {
      continue;
    }
    let raw_domain = rec.domain.trim();
    let domain_norm = raw_domain.trim_start_matches('.').to_ascii_lowercase();
    if domain_norm.is_empty()
      || !crate::providers::cookie_host_matches(&domain_norm, allowed_hosts)
    {
      continue;
    }
    let max_age_secs = if rec.session_only {
      None
    } else {
      rec
        .expires_at_ms
        .map(|exp| ((exp.saturating_sub(now_ms)) / 1000).clamp(1, 365 * 86_400) as i64)
    };
    out.push(ImportedCookieSpec {
      name: rec.name.clone(),
      value: rec.value.clone(),
      domain: if raw_domain.starts_with('.') {
        raw_domain.to_ascii_lowercase()
      } else {
        domain_norm
      },
      path: if rec.path.is_empty() {
        "/".to_string()
      } else {
        rec.path.clone()
      },
      secure: rec.secure,
      http_only: rec.http_only,
      same_site: rec.same_site.clone(),
      max_age_secs,
    });
  }
  out
}

#[cfg(any(target_os = "macos", test))]
fn read_cstr_at(buf: &[u8], offset: usize) -> Option<String> {
  if offset < 56 || offset >= buf.len() {
    return None;
  }
  let end_rel = buf[offset..].iter().position(|&b| b == 0)?;
  Some(String::from_utf8_lossy(&buf[offset..offset + end_rel]).into_owned())
}

/// 解析 macOS WebKit `Cookies.binarycookies` 二进制文件。
///
/// 当 `WKWebsiteDataStore` 没有附着活跃 `WKWebView` 时（如切换为轻量协议、
/// 冷启动、热池窗口被回收后），`WKHTTPCookieStore::getAllCookies` 在 macOS
/// 上经常返回空列表；直接读取磁盘上的 `Cookies.binarycookies` 可作为兜底。
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_binarycookies(bytes: &[u8]) -> Result<Vec<MacosCookieRecord>, String> {
  const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
  if bytes.len() < 8 || &bytes[0..4] != b"cook" {
    return Err("无效的 binarycookies 文件头".to_string());
  }
  let num_pages = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
  if num_pages > 65_536 {
    return Err("binarycookies 页数异常".to_string());
  }
  let header_end = 8usize
    .checked_add(num_pages.saturating_mul(4))
    .ok_or_else(|| "binarycookies 头部溢出".to_string())?;
  if header_end > bytes.len() {
    return Err("binarycookies 页表被截断".to_string());
  }

  let mut page_sizes = Vec::with_capacity(num_pages);
  for i in 0..num_pages {
    let pos = 8 + i * 4;
    page_sizes.push(u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize);
  }

  let mut out = Vec::new();
  let mut offset = header_end;
  for page_size in page_sizes {
    let page_end = offset
      .checked_add(page_size)
      .ok_or_else(|| "binarycookies 页偏移溢出".to_string())?;
    if page_size < 8 || page_end > bytes.len() {
      return Err("binarycookies 页数据被截断".to_string());
    }
    let page = &bytes[offset..page_end];
    offset = page_end;
    if page[0..4] != [0x00, 0x00, 0x01, 0x00] {
      return Err("binarycookies 页标识无效".to_string());
    }
    let num_cookies = u32::from_le_bytes(page[4..8].try_into().unwrap()) as usize;
    let table_end = 8usize
      .checked_add(num_cookies.saturating_mul(4))
      .ok_or_else(|| "binarycookies Cookie 表溢出".to_string())?;
    if table_end > page.len() {
      return Err("binarycookies Cookie 偏移表被截断".to_string());
    }

    for i in 0..num_cookies {
      let pos = 8 + i * 4;
      let co = u32::from_le_bytes(page[pos..pos + 4].try_into().unwrap()) as usize;
      if co + 56 > page.len() {
        continue;
      }
      let slice = &page[co..];
      let rec_size = u32::from_le_bytes(slice[0..4].try_into().unwrap()) as usize;
      let rec_len = rec_size.min(slice.len());
      if rec_len < 56 {
        continue;
      }
      let rec = &slice[..rec_len];
      let flags = u32::from_le_bytes(rec[8..12].try_into().unwrap());
      let url_off = u32::from_le_bytes(rec[16..20].try_into().unwrap()) as usize;
      let name_off = u32::from_le_bytes(rec[20..24].try_into().unwrap()) as usize;
      let path_off = u32::from_le_bytes(rec[24..28].try_into().unwrap()) as usize;
      let val_off = u32::from_le_bytes(rec[28..32].try_into().unwrap()) as usize;
      let exp_cf = f64::from_le_bytes(rec[40..48].try_into().unwrap());

      let (Some(raw_domain), Some(name), Some(path), Some(value)) = (
        read_cstr_at(rec, url_off),
        read_cstr_at(rec, name_off),
        read_cstr_at(rec, path_off),
        read_cstr_at(rec, val_off),
      ) else {
        continue;
      };
      let domain = raw_domain.trim().to_ascii_lowercase();
      if domain.is_empty() || name.trim().is_empty() {
        continue;
      }
      let (session_only, expires_at_ms) = if !exp_cf.is_finite() || exp_cf == 0.0 {
        (true, None)
      } else {
        let unix_secs = exp_cf + APPLE_EPOCH_OFFSET_SECS;
        if unix_secs <= 0.0 {
          (false, Some(0))
        } else {
          (false, unix_secs_f64_to_ms(unix_secs))
        }
      };
      out.push(MacosCookieRecord {
        name,
        value,
        domain,
        path: if path.is_empty() { "/".to_string() } else { path },
        secure: (flags & 0x01) != 0,
        http_only: (flags & 0x04) != 0,
        same_site: None,
        session_only,
        expires_at_ms,
      });
    }
  }
  Ok(out)
}

#[cfg(target_os = "macos")]
fn macos_binarycookies_candidates(app: &tauri::AppHandle, uuid: Uuid) -> Vec<std::path::PathBuf> {
  use tauri::Manager;

  let mut webkit_roots = Vec::new();
  if let Ok(data_dir) = app.path().data_dir() {
    if let Some(lib_dir) = data_dir.parent() {
      webkit_roots.push(lib_dir.join("WebKit"));
    }
  }
  if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
    let fallback_root = home.join("Library").join("WebKit");
    if !webkit_roots.contains(&fallback_root) {
      webkit_roots.push(fallback_root);
    }
  }
  let cfg_id = app.config().identifier.trim().to_string();
  if cfg_id.is_empty() {
    return Vec::new();
  }
  let uuid_lower = uuid.hyphenated().to_string().to_ascii_lowercase();
  let uuid_upper = uuid.hyphenated().to_string().to_ascii_uppercase();
  let mut out = Vec::new();
  for webkit_dir in webkit_roots {
    for u in [&uuid_lower, &uuid_upper] {
      let path = webkit_dir
        .join(&cfg_id)
        .join("WebsiteDataStore")
        .join(u)
        .join("Cookies")
        .join("Cookies.binarycookies");
      if !out.contains(&path) {
        out.push(path);
      }
    }
  }
  out
}

#[cfg(target_os = "macos")]
pub fn macos_binarycookies_mtime_ms(app: &tauri::AppHandle, uuid: Uuid) -> Option<u64> {
  for path in macos_binarycookies_candidates(app, uuid) {
    if let Ok(meta) = std::fs::metadata(&path) {
      if let Ok(mtime) = meta.modified() {
        if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
          return Some(dur.as_millis() as u64);
        }
      }
    }
  }
  None
}

#[cfg(target_os = "macos")]
fn read_macos_binarycookies_from_disk(
  app: &tauri::AppHandle,
  uuid: Uuid,
) -> Option<Vec<MacosCookieRecord>> {
  for path in macos_binarycookies_candidates(app, uuid) {
    let Ok(bytes) = std::fs::read(&path) else {
      continue;
    };
    if let Ok(records) = parse_macos_binarycookies(&bytes) {
      if !records.is_empty() {
        return Some(records);
      }
    }
  }
  None
}

#[cfg(target_os = "macos")]
fn convert_ns_cookies_to_records(
  cookies: &objc2_foundation::NSArray<objc2_foundation::NSHTTPCookie>,
) -> Vec<MacosCookieRecord> {
  let now_ms = crate::storage::now_ms();
  let mut out = Vec::new();
  for cookie in cookies.to_vec() {
    let raw_domain = cookie.domain().to_string();
    let domain_norm = raw_domain.trim().trim_start_matches('.').to_ascii_lowercase();
    let name = cookie.name().to_string();
    if domain_norm.is_empty() || name.trim().is_empty() {
      continue;
    }
    let expires_at_ms = cookie
      .expiresDate()
      .and_then(|date| unix_secs_f64_to_ms(date.timeIntervalSince1970()));
    let expired = expires_at_ms.is_some_and(|exp| exp <= now_ms)
      || cookie.expiresDate().is_some_and(|date| date.timeIntervalSinceNow() <= 0.0);
    let path = cookie.path().to_string();
    out.push(MacosCookieRecord {
      name,
      value: cookie.value().to_string(),
      domain: if raw_domain.starts_with('.') {
        raw_domain.to_ascii_lowercase()
      } else {
        domain_norm
      },
      path: if path.is_empty() { "/".to_string() } else { path },
      secure: cookie.isSecure(),
      http_only: cookie.isHTTPOnly(),
      same_site: normalize_same_site(
        cookie
          .sameSitePolicy()
          .as_ref()
          .map(ToString::to_string)
          .as_deref(),
      ),
      session_only: cookie.isSessionOnly(),
      expires_at_ms: if expired { Some(0) } else { expires_at_ms },
    });
  }
  out
}

#[cfg(target_os = "macos")]
async fn read_macos_wkstore_records(
  app: &tauri::AppHandle,
  uuid: Uuid,
) -> Result<Vec<MacosCookieRecord>, String> {
  use objc2::{AnyThread, MainThreadMarker};
  use objc2_foundation::{NSArray, NSHTTPCookie, NSString, NSUUID};
  use objc2_web_kit::WKWebsiteDataStore;
  use std::cell::RefCell;
  use std::ptr::NonNull;

  let (sender, receiver) = tokio::sync::oneshot::channel();
  app
    .run_on_main_thread(move || {
      let identifier = NSString::from_str(&uuid.to_string());
      let Some(identifier) = NSUUID::initWithUUIDString(NSUUID::alloc(), &identifier) else {
        let _ = sender.send(Err("账号资料标识无效".to_string()));
        return;
      };
      let Some(main_thread) = MainThreadMarker::new() else {
        let _ = sender.send(Err("读取账号 Cookie 失败".to_string()));
        return;
      };
      let store = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&identifier, main_thread) };
      let sender = RefCell::new(Some(sender));
      let callback = block2::RcBlock::new(move |cookies: NonNull<NSArray<NSHTTPCookie>>| {
        let records = convert_ns_cookies_to_records(unsafe { cookies.as_ref() });
        if let Some(sender) = sender.borrow_mut().take() {
          let _ = sender.send(Ok(records));
        }
      });
      unsafe { store.httpCookieStore().getAllCookies(&callback) };
    })
    .map_err(|_| "读取账号 Cookie 失败".to_string())?;
  receiver.await.map_err(|_| "读取账号 Cookie 中断".to_string())?
}

#[cfg(target_os = "macos")]
pub async fn read_macos_webview_cookie_records(
  webview: &tauri::Webview,
) -> Result<Vec<MacosCookieRecord>, String> {
  use objc2_foundation::{NSArray, NSHTTPCookie};
  use std::cell::RefCell;
  use std::ptr::NonNull;

  let (sender, receiver) = tokio::sync::oneshot::channel();
  let sender_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(sender)));
  let sender_cb = std::sync::Arc::clone(&sender_slot);
  webview
    .with_webview(move |platform_wv| unsafe {
      let wk: &objc2_web_kit::WKWebView = &*platform_wv.inner().cast();
      let cookie_store = wk.configuration().websiteDataStore().httpCookieStore();
      let sender = RefCell::new(sender_cb.lock().ok().and_then(|mut g| g.take()));
      let callback = block2::RcBlock::new(move |cookies: NonNull<NSArray<NSHTTPCookie>>| {
        let records = convert_ns_cookies_to_records(cookies.as_ref());
        if let Some(tx) = sender.borrow_mut().take() {
          let _ = tx.send(Ok(records));
        }
      });
      cookie_store.getAllCookies(&callback);
    })
    .map_err(|_| "读取 WebView Cookie 失败".to_string())?;
  receiver.await.map_err(|_| "读取 WebView Cookie 中断".to_string())?
}

#[cfg(target_os = "macos")]
pub fn imported_specs_to_macos_records(
  specs: &[ImportedCookieSpec],
  now_ms: u64,
) -> Vec<MacosCookieRecord> {
  specs
    .iter()
    .filter(|s| !s.name.trim().is_empty())
    .map(|s| {
      let expires_at_ms = s.max_age_secs.map(|secs| {
        if secs <= 0 {
          0
        } else {
          now_ms.saturating_add((secs as u64).saturating_mul(1000))
        }
      });
      MacosCookieRecord {
        name: s.name.clone(),
        value: s.value.clone(),
        domain: s.domain.to_ascii_lowercase(),
        path: if s.path.is_empty() { "/".to_string() } else { s.path.clone() },
        secure: s.secure,
        http_only: s.http_only,
        same_site: s.same_site.clone(),
        session_only: expires_at_ms.is_none(),
        expires_at_ms,
      }
    })
    .collect()
}

#[cfg(target_os = "macos")]
pub async fn read_macos_cookie_records_with_fallback(
  app: &tauri::AppHandle,
  uuid: Uuid,
) -> Result<Vec<MacosCookieRecord>, String> {
  match read_macos_wkstore_records(app, uuid).await {
    Ok(records) if !records.is_empty() => Ok(records),
    wk_res => {
      if let Some(disk_records) = read_macos_binarycookies_from_disk(app, uuid) {
        return Ok(disk_records);
      }
      wk_res
    }
  }
}

#[cfg(target_os = "macos")]
pub async fn read_macos_cookies_for_url(
  app: &tauri::AppHandle,
  uuid: Uuid,
  url: url::Url,
) -> Result<(String, CookieExpirySummary), String> {
  let records = read_macos_cookie_records_with_fallback(app, uuid).await?;
  filter_macos_cookies_for_url(&records, &url, crate::storage::now_ms())
}

#[cfg(target_os = "macos")]
pub async fn write_macos_cookies_to_store(
  app: &tauri::AppHandle,
  uuid: Uuid,
  specs: &[ImportedCookieSpec],
) -> Result<(), String> {
  use objc2::runtime::AnyObject;
  use objc2::{AnyThread, MainThreadMarker};
  use objc2_foundation::{
    ns_string, NSArray, NSDate, NSHTTPCookie, NSHTTPCookieDomain, NSHTTPCookieExpires,
    NSHTTPCookieName, NSHTTPCookiePath, NSHTTPCookiePropertyKey, NSHTTPCookieSameSiteLax,
    NSHTTPCookieSameSitePolicy, NSHTTPCookieSameSiteStrict, NSHTTPCookieSecure,
    NSHTTPCookieValue, NSMutableDictionary, NSString, NSUUID,
  };
  use objc2_web_kit::WKWebsiteDataStore;
  use std::cell::RefCell;
  use std::ptr::NonNull;

  if specs.is_empty() {
    return Ok(());
  }
  let specs_owned = specs.to_vec();
  let (sender, receiver) = tokio::sync::oneshot::channel();
  app
    .run_on_main_thread(move || {
      let identifier = NSString::from_str(&uuid.to_string());
      let Some(identifier) = NSUUID::initWithUUIDString(NSUUID::alloc(), &identifier) else {
        let _ = sender.send(Err("账号资料标识无效".to_string()));
        return;
      };
      let Some(main_thread) = MainThreadMarker::new() else {
        let _ = sender.send(Err("写入账号 Cookie 失败".to_string()));
        return;
      };
      let store = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&identifier, main_thread) };
      let cookie_store = unsafe { store.httpCookieStore() };

      let mut ns_cookies = Vec::with_capacity(specs_owned.len());
      let mut replace_conflicts = Vec::new();
      for spec in &specs_owned {
        let name = NSString::from_str(&spec.name);
        let value = NSString::from_str(&spec.value);
        let path = NSString::from_str(&spec.path);
        let domain = NSString::from_str(&spec.domain);
        let domain_lower = spec.domain.to_ascii_lowercase();
        let opposite_domain = match domain_lower.strip_prefix('.') {
          Some(bare) => bare.to_string(),
          None => format!(".{domain_lower}"),
        };
        if !specs_owned.iter().any(|candidate| {
          candidate.name == spec.name
            && candidate.domain.eq_ignore_ascii_case(&opposite_domain)
            && candidate.path == spec.path
        }) {
          replace_conflicts.push((spec.name.clone(), opposite_domain, spec.path.clone()));
        }

        let props: objc2::rc::Retained<NSMutableDictionary<NSHTTPCookiePropertyKey, AnyObject>> =
          unsafe {
            NSMutableDictionary::from_slices(
              &[
                NSHTTPCookieName,
                NSHTTPCookieValue,
                NSHTTPCookiePath,
                NSHTTPCookieDomain,
              ],
              &[&*name, &*value, &*path, &*domain],
            )
          };
        let ttl = spec
          .max_age_secs
          .unwrap_or(SESSION_COOKIE_FALLBACK_MAX_AGE_SECS)
          .clamp(60, 365 * 86_400);
        let expires_date = NSDate::dateWithTimeIntervalSinceNow(ttl as f64);
        unsafe {
          props.insert(NSHTTPCookieExpires, &*expires_date);
          if spec.secure {
            props.insert(NSHTTPCookieSecure, ns_string!("TRUE"));
          }
          if spec.http_only {
            props.insert(ns_string!("HttpOnly"), ns_string!("TRUE"));
          }
          if let Some(ss) = spec.same_site.as_deref() {
            match ss {
              "lax" => props.insert(NSHTTPCookieSameSitePolicy, NSHTTPCookieSameSiteLax),
              "strict" => props.insert(NSHTTPCookieSameSitePolicy, NSHTTPCookieSameSiteStrict),
              "none" => props.insert(NSHTTPCookieSameSitePolicy, ns_string!("none")),
              _ => {}
            }
          }
        }
        let Some(ck) = (unsafe { NSHTTPCookie::cookieWithProperties(&props) }) else {
          eprintln!("[cookie-import] macOS cookieWithProperties skipped: {} ({})", spec.name, spec.domain);
          continue;
        };
        ns_cookies.push(ck);
      }

      if ns_cookies.len() != specs_owned.len() {
        let _ = sender.send(Err("未能构造有效的 macOS Cookie，请检查粘贴格式".to_string()));
        return;
      }

      let ns_array = NSArray::from_retained_slice(&ns_cookies);
      let sender_cell = RefCell::new(Some(sender));
      let cookie_store_for_set = cookie_store.clone();
      let set_all_cb = block2::RcBlock::new(move |existing: NonNull<NSArray<NSHTTPCookie>>| {
        for old in unsafe { existing.as_ref() }.to_vec() {
          let old_name = old.name().to_string();
          let old_dom = old.domain().to_string().to_ascii_lowercase();
          let old_path = old.path().to_string();
          if replace_conflicts
            .iter()
            .any(|(name, domain, path)| name == &old_name && domain == &old_dom && path == &old_path)
          {
            unsafe { cookie_store_for_set.deleteCookie_completionHandler(&old, None) };
          }
        }
        let sender_done = RefCell::new(sender_cell.borrow_mut().take());
        let done_cb = block2::RcBlock::new(move || {
          if let Some(tx) = sender_done.borrow_mut().take() {
            let _ = tx.send(Ok(()));
          }
        });
        unsafe { cookie_store_for_set.setCookies_completionHandler(&ns_array, Some(&done_cb)) };
      });
      unsafe { cookie_store.getAllCookies(&set_all_cb) };
    })
    .map_err(|_| "写入账号 Cookie 失败".to_string())?;
  receiver.await.map_err(|_| "写入账号 Cookie 中断".to_string())?
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub async fn read_macos_cookie_header(
  app: &tauri::AppHandle,
  uuid: Uuid,
  url: url::Url,
) -> Result<String, String> {
  read_macos_cookies_for_url(app, uuid, url)
    .await
    .map(|(header, _)| header)
}

#[cfg(target_os = "macos")]
pub async fn read_macos_cookie_specs_for_hosts(
  app: &tauri::AppHandle,
  uuid: Uuid,
  allowed_hosts: Vec<String>,
) -> Result<Vec<ImportedCookieSpec>, String> {
  let records = read_macos_cookie_records_with_fallback(app, uuid).await?;
  Ok(filter_macos_cookie_specs_for_hosts(
    &records,
    &allowed_hosts,
    crate::storage::now_ms(),
  ))
}

#[cfg(any(target_os = "macos", windows))]
pub async fn write_cookie_clipboard(app: &tauri::AppHandle, header: String) -> Result<(), String> {
  #[cfg(target_os = "macos")]
  use arboard::SetExtApple;
  #[cfg(windows)]
  use arboard::SetExtWindows;

  if header.is_empty() {
    return Err("该账号暂无可复制的 Cookie，请先登录".to_string());
  }
  let (sender, receiver) = tokio::sync::oneshot::channel();
  app
    .run_on_main_thread(move || {
      let result = arboard::Clipboard::new().and_then(|mut clipboard| {
        let text = clipboard.set().exclude_from_history();
        #[cfg(windows)]
        let text = text.exclude_from_cloud().exclude_from_monitoring();
        text.text(header)
      });
      let _ = sender.send(result.map_err(|_| "无法写入系统剪贴板，请重试".to_string()));
    })
    .map_err(|_| "无法写入系统剪贴板，请重试".to_string())?;
  receiver.await.map_err(|_| "写入系统剪贴板中断".to_string())?
}

const SESSION_COOKIE_FALLBACK_MAX_AGE_SECS: i64 = 7 * 86_400;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedCookieSpec {
  pub name: String,
  pub value: String,
  pub domain: String,
  pub path: String,
  pub secure: bool,
  pub http_only: bool,
  pub same_site: Option<String>,
  pub max_age_secs: Option<i64>,
}

fn normalize_same_site(raw: Option<&str>) -> Option<String> {
  let s = raw?.trim().to_ascii_lowercase();
  match s.as_str() {
    "lax" => Some("lax".to_string()),
    "strict" => Some("strict".to_string()),
    "none" | "no_restriction" => Some("none".to_string()),
    _ => None,
  }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
  let y = y - i64::from(m <= 2);
  let era = if y >= 0 { y } else { y - 399 } / 400;
  let yoe = y - era * 400;
  let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
  let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
  era * 146_097 + doe - 719_468
}

fn parse_iso8601_utc_secs(raw: &str) -> Option<i64> {
  let s = raw.trim();
  let (date_part, rest) = s.split_once('T')?;
  let mut dp = date_part.split('-');
  let y = dp.next()?.parse::<i64>().ok()?;
  let m = dp.next()?.parse::<i64>().ok()?;
  let d = dp.next()?.parse::<i64>().ok()?;
  if dp.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
    return None;
  }
  let time_core = rest.trim_end_matches('Z').split(['+', '-', '.']).next()?;
  let mut tp = time_core.split(':');
  let hh = tp.next()?.parse::<i64>().ok()?;
  let mm = tp.next()?.parse::<i64>().ok()?;
  let ss = tp.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
  if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
    return None;
  }
  Some(days_from_civil(y, m, d) * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn parse_cookie_expiry_secs(val: &serde_json::Value) -> Option<i64> {
  if let Some(raw_exp) = val.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
    return Some(if raw_exp > 1_000_000_000_000.0 {
      (raw_exp / 1000.0) as i64
    } else {
      raw_exp as i64
    });
  }
  if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
    if let Ok(raw_exp) = s.parse::<f64>() {
      if raw_exp.is_finite() && raw_exp > 0.0 {
        return Some(if raw_exp > 1_000_000_000_000.0 {
          (raw_exp / 1000.0) as i64
        } else {
          raw_exp as i64
        });
      }
    }
    return parse_iso8601_utc_secs(s);
  }
  None
}

#[allow(clippy::too_many_arguments)]
fn push_validated_imported_cookie(
  out: &mut Vec<ImportedCookieSpec>,
  seen: &mut std::collections::HashMap<(String, String, String), usize>,
  default_host: &str,
  allowed_hosts: &[String],
  raw_name: &str,
  raw_value: &str,
  raw_domain: Option<&str>,
  domain_cookie: Option<bool>,
  raw_path: Option<&str>,
  mut secure: bool,
  http_only: bool,
  same_site: Option<String>,
  max_age_secs: Option<i64>,
) {
  let name = raw_name.trim();
  if name.is_empty()
    || !name
      .bytes()
      .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b'='))
  {
    return;
  }
  if raw_value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
    return;
  }
  let value = raw_value.to_string();

  let default_clean = default_host.trim().to_ascii_lowercase();
  let mut domain = raw_domain
    .map(|d| d.trim().to_ascii_lowercase())
    .filter(|d| !d.is_empty())
    .unwrap_or_else(|| default_clean.clone());
  let check_host = domain.trim_start_matches('.');
  if check_host.is_empty()
    || (!crate::providers::host_matches(check_host, &default_clean)
      && !crate::providers::host_matches(&default_clean, check_host)
      && !crate::providers::cookie_host_matches(check_host, allowed_hosts))
  {
    return;
  }

  let raw_p = raw_path.map(|p| p.trim()).unwrap_or("/");
  let mut path = if raw_p.is_empty() {
    "/".to_string()
  } else if raw_p.starts_with('/') {
    raw_p.to_string()
  } else {
    format!("/{raw_p}")
  };

  if same_site.as_deref() == Some("none") {
    secure = true;
  }

  if name.starts_with("__Host-") {
    domain = check_host.to_string();
    path = "/".to_string();
    secure = true;
  } else {
    let includes_subdomains = domain_cookie.unwrap_or_else(|| {
      domain.starts_with('.')
        || (raw_domain.is_some()
          && !check_host.eq_ignore_ascii_case(&default_clean)
          && crate::providers::host_matches(&default_clean, check_host))
    });
    domain = if includes_subdomains {
      format!(".{check_host}")
    } else {
      check_host.to_string()
    };
    if name.starts_with("__Secure-") {
      secure = true;
    }
  }

  let spec = ImportedCookieSpec {
    name: name.to_string(),
    value,
    domain: domain.clone(),
    path: path.clone(),
    secure,
    http_only,
    same_site,
    max_age_secs,
  };
  let key = (name.to_string(), domain, path);
  if let Some(&idx) = seen.get(&key) {
    out[idx] = spec;
  } else {
    let idx = out.len();
    seen.insert(key, idx);
    out.push(spec);
  }
}

pub fn format_exported_cookies_json(specs: &[ImportedCookieSpec], now_secs: i64) -> String {
  let items: Vec<serde_json::Value> = specs
    .iter()
    .map(|spec| {
      let mut obj = serde_json::Map::new();
      obj.insert("name".to_string(), serde_json::Value::from(spec.name.clone()));
      obj.insert("value".to_string(), serde_json::Value::from(spec.value.clone()));
      obj.insert("domain".to_string(), serde_json::Value::from(spec.domain.clone()));
      obj.insert(
        "hostOnly".to_string(),
        serde_json::Value::from(!spec.domain.starts_with('.')),
      );
      obj.insert("path".to_string(), serde_json::Value::from(spec.path.clone()));
      obj.insert("secure".to_string(), serde_json::Value::from(spec.secure));
      obj.insert("httpOnly".to_string(), serde_json::Value::from(spec.http_only));
      if let Some(ref ss) = spec.same_site {
        let mapped = if ss == "none" { "no_restriction" } else { ss.as_str() };
        obj.insert("sameSite".to_string(), serde_json::Value::from(mapped));
      }
      if let Some(max_age) = spec.max_age_secs {
        obj.insert("expirationDate".to_string(), serde_json::Value::from(now_secs + max_age));
      }
      serde_json::Value::Object(obj)
    })
    .collect();
  serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
}

pub fn parse_imported_cookies(
  raw: &str,
  default_host: &str,
  allowed_hosts: &[String],
  now_secs: i64,
) -> Result<Vec<ImportedCookieSpec>, String> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return Err("请先粘贴要导入的 Cookie 内容".to_string());
  }

  let mut out = Vec::new();
  let mut seen = std::collections::HashMap::new();

  if trimmed.starts_with('[') || trimmed.starts_with('{') {
    let val: serde_json::Value = serde_json::from_str(trimmed)
      .map_err(|_| "JSON 格式 Cookie 无法解析，请检查是否复制完整".to_string())?;
    let arr = if let Some(list) = val.as_array() {
      list.as_slice()
    } else if let Some(list) = val.get("cookies").and_then(|v| v.as_array()) {
      list.as_slice()
    } else {
      return Err("JSON Cookie 必须是数组或包含 cookies 数组的对象".to_string());
    };
    for item in arr {
      let Some(obj) = item.as_object() else {
        continue;
      };
      let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
        continue;
      };
      let Some(value) = obj.get("value").and_then(|v| v.as_str()) else {
        continue;
      };
      let exp_val = obj
        .get("expirationDate")
        .or_else(|| obj.get("expires"))
        .or_else(|| obj.get("expiry"));
      let max_age_secs = if let Some(exp_secs) = exp_val
        .and_then(parse_cookie_expiry_secs)
        .filter(|expiry| *expiry > 0)
      {
        if exp_secs <= now_secs {
          continue;
        }
        Some((exp_secs - now_secs).clamp(60, 365 * 86_400))
      } else {
        None
      };
      let domain = obj.get("domain").and_then(|v| v.as_str());
      let domain_cookie = obj
        .get("hostOnly")
        .or_else(|| obj.get("host_only"))
        .and_then(|v| v.as_bool())
        .map(|host_only| !host_only);
      let path = obj.get("path").and_then(|v| v.as_str());
      let secure = obj.get("secure").and_then(|v| v.as_bool()).unwrap_or(true);
      let http_only = obj
        .get("httpOnly")
        .or_else(|| obj.get("http_only"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
      let same_site = normalize_same_site(
        obj
          .get("sameSite")
          .or_else(|| obj.get("same_site"))
          .and_then(|v| v.as_str()),
      );
      push_validated_imported_cookie(
        &mut out,
        &mut seen,
        default_host,
        allowed_hosts,
        name,
        value,
        domain,
        domain_cookie,
        path,
        secure,
        http_only,
        same_site,
        max_age_secs,
      );
    }
  } else {
    let has_netscape_tabs = raw.lines().any(|line| {
      let l = line.trim_start_matches(' ');
      if l.is_empty() {
        return false;
      }
      let effective = l.strip_prefix("#HttpOnly_").unwrap_or(l);
      if effective.starts_with('#') {
        return false;
      }
      effective.matches('\t').count() >= 6
    });

    if has_netscape_tabs {
      for line in raw.lines() {
        let l = line.trim_start_matches(' ');
        if l.is_empty() {
          continue;
        }
        let (http_only, effective) = if let Some(rest) = l.strip_prefix("#HttpOnly_") {
          (true, rest)
        } else {
          if l.starts_with('#') {
            continue;
          }
          (false, l)
        };
        let parts: Vec<&str> = effective.splitn(7, '\t').collect();
        if parts.len() != 7 {
          continue;
        }
        let domain = parts[0].trim();
        let domain_cookie = parts[1].trim().eq_ignore_ascii_case("true");
        let path = parts[2].trim();
        let secure = parts[3].trim().eq_ignore_ascii_case("true") || parts[3].trim() == "1";
        let expiry = parts[4].trim().parse::<i64>().unwrap_or(0);
        if expiry > 0 && expiry <= now_secs {
          continue;
        }
        let max_age_secs = if expiry > now_secs {
          Some((expiry - now_secs).clamp(60, 365 * 86_400))
        } else {
          None
        };
        let name = parts[5];
        let value = parts[6];
        push_validated_imported_cookie(
          &mut out,
          &mut seen,
          default_host,
          allowed_hosts,
          name,
          value,
          Some(domain),
          Some(domain_cookie),
          Some(path),
          secure,
          http_only,
          None,
          max_age_secs,
        );
      }
    } else {
      for segment in trimmed.split([';', '\r', '\n']) {
        let mut s = segment.trim();
        if s.is_empty() {
          continue;
        }
        if s.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("cookie:")) {
          s = s[7..].trim();
        }
        let Some((raw_name, raw_val)) = s.split_once('=') else {
          continue;
        };
        let name_low = raw_name.trim().to_ascii_lowercase();
        if matches!(
          name_low.as_str(),
          "path"
            | "domain"
            | "expires"
            | "max-age"
            | "samesite"
            | "priority"
            | "partitioned"
            | "version"
            | "comment"
        ) {
          continue;
        }
        push_validated_imported_cookie(
          &mut out,
          &mut seen,
          default_host,
          allowed_hosts,
          raw_name,
          raw_val.trim(),
          None,
          Some(false),
          Some("/"),
          true,
          false,
          Some("lax".to_string()),
          Some(30 * 86_400),
        );
      }
    }
  }

  if out.is_empty() {
    return Err("未解析到适用于当前服务的有效 Cookie，请检查粘贴格式或域名".to_string());
  }
  Ok(out)
}

fn is_valid_identity_email_str(s: &str) -> bool {
  let Some((local, domain)) = s.split_once('@') else {
    return false;
  };
  if local.is_empty() || domain.len() < 4 || !domain.contains('.') {
    return false;
  }
  if !local
    .bytes()
    .all(|b| b.is_ascii_alphanumeric() || b"._%+-".contains(&b))
  {
    return false;
  }
  let mut parts = domain.split('.');
  let Some(last) = parts.clone().last() else {
    return false;
  };
  if last.len() < 2 || !last.bytes().all(|b| b.is_ascii_alphabetic()) {
    return false;
  }
  parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn is_bad_identity_email(email: &str) -> bool {
  let lower = email.to_ascii_lowercase();
  let prefix_bad = [
    "support@",
    "privacy@",
    "help@",
    "legal@",
    "press@",
    "noreply@",
    "no-reply@",
    "info@",
    "security@",
    "contact@",
    "abuse@",
    "feedback@",
    "sales@",
    "terms@",
    "hello@",
    "team@",
    "admin@",
    "postmaster@",
    "notifications@",
  ];
  if prefix_bad.iter().any(|p| lower.starts_with(p)) {
    return true;
  }
  lower.ends_with("@example.com")
    || lower.ends_with("@sentry.io")
    || lower.ends_with("@wixpress.com")
}

fn is_provider_identity_email(email: &str) -> bool {
  let lower = email.to_ascii_lowercase();
  lower.ends_with("@muse.ai")
    || lower.ends_with("@mail.muse.ai")
    || lower.ends_with("@hark.com")
    || lower.ends_with("@cue.im")
    || lower.ends_with("@manus.im")
    || lower.ends_with("@doubao.com")
    || lower.ends_with("@meta.com")
    || lower.ends_with("@facebook.com")
}

fn push_email_candidates_from_text(text: &str, out: &mut Vec<String>) {
  let bytes = text.as_bytes();
  for (idx, &b) in bytes.iter().enumerate() {
    if b != b'@' {
      continue;
    }
    let mut start = idx;
    while start > 0 {
      let c = bytes[start - 1];
      if c.is_ascii_alphanumeric() || b"._%+-".contains(&c) {
        start -= 1;
      } else {
        break;
      }
    }
    let mut end = idx + 1;
    while end < bytes.len() {
      let c = bytes[end];
      if c.is_ascii_alphanumeric() || b".-".contains(&c) {
        end += 1;
      } else {
        break;
      }
    }
    let candidate = text[start..end].trim_matches('.').to_ascii_lowercase();
    if is_valid_identity_email_str(&candidate) && !is_bad_identity_email(&candidate) {
      out.push(candidate);
    }
  }
}

fn percent_decode_lossy(input: &str) -> String {
  let bytes = input.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%' && i + 2 < bytes.len() {
      let h1 = (bytes[i + 1] as char).to_digit(16);
      let h2 = (bytes[i + 2] as char).to_digit(16);
      if let (Some(a), Some(b)) = (h1, h2) {
        out.push(((a << 4) | b) as u8);
        i += 3;
        continue;
      }
    }
    out.push(bytes[i]);
    i += 1;
  }
  String::from_utf8_lossy(&out).into_owned()
}

fn decode_base64_url_loose(input: &str) -> Option<Vec<u8>> {
  let clean = input.trim().trim_end_matches('=');
  if clean.len() < 4 {
    return None;
  }
  let mut out = Vec::with_capacity((clean.len() * 3) / 4);
  let mut buf: u32 = 0;
  let mut bits: u8 = 0;
  for b in clean.bytes() {
    let val = match b {
      b'A'..=b'Z' => b - b'A',
      b'a'..=b'z' => b - b'a' + 26,
      b'0'..=b'9' => b - b'0' + 52,
      b'-' | b'+' => 62,
      b'_' | b'/' => 63,
      _ => return None,
    };
    buf = (buf << 6) | (val as u32);
    bits += 6;
    if bits >= 8 {
      bits -= 8;
      out.push(((buf >> bits) & 0xff) as u8);
    }
  }
  Some(out)
}

fn extract_emails_from_json_value(val: &serde_json::Value, depth: u8, out: &mut Vec<String>) {
  if depth > 6 {
    return;
  }
  const EMAIL_KEYS: &[&str] = &[
    "email",
    "user_email",
    "userEmail",
    "contact_email",
    "contactEmail",
    "primary_email",
    "primaryEmail",
    "email_address",
    "emailAddress",
    "billing_email",
    "billingEmail",
    "customer_email",
    "customerEmail",
    "login_email",
    "loginEmail",
    "account_email",
    "accountEmail",
    "verified_email",
    "verifiedEmail",
    "display_label",
    "displayLabel",
    "contact_point",
    "contactPoint",
    "sub",
    "preferred_username",
    "upn",
  ];
  match val {
    serde_json::Value::Object(map) => {
      for k in EMAIL_KEYS {
        if let Some(s) = map.get(*k).and_then(|v| v.as_str()) {
          push_email_candidates_from_text(s, out);
        }
      }
      for v in map.values() {
        if v.is_object() || v.is_array() {
          extract_emails_from_json_value(v, depth + 1, out);
        }
      }
    }
    serde_json::Value::Array(arr) => {
      for item in arr.iter().take(20) {
        extract_emails_from_json_value(item, depth + 1, out);
      }
    }
    _ => {}
  }
}

pub fn extract_identity_hint_from_cookies(specs: &[ImportedCookieSpec]) -> Option<String> {
  let mut candidates = Vec::new();
  for spec in specs {
    let decoded = percent_decode_lossy(&spec.value);
    push_email_candidates_from_text(&spec.value, &mut candidates);
    if decoded != spec.value {
      push_email_candidates_from_text(&decoded, &mut candidates);
    }

    let mut b64_segments: Vec<&str> = Vec::new();
    let trimmed = decoded.trim();
    if trimmed.matches('.').count() >= 2 {
      for seg in trimmed.split('.').skip(1).take(2) {
        b64_segments.push(seg);
      }
    } else if !trimmed.contains('.') {
      b64_segments.push(trimmed);
    }

    for seg in b64_segments {
      if let Some(bytes) = decode_base64_url_loose(seg) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
          if let Ok(json) = serde_json::from_str::<serde_json::Value>(text) {
            extract_emails_from_json_value(&json, 0, &mut candidates);
          } else if text.contains('@') {
            push_email_candidates_from_text(text, &mut candidates);
          }
        }
      }
    }
  }

  candidates
    .iter()
    .find(|e| !is_provider_identity_email(e))
    .cloned()
    .or_else(|| candidates.into_iter().next())
}

#[cfg(all(desktop, any(test, not(any(windows, target_os = "macos")))))]
pub fn imported_cookie_to_tauri(
  spec: &ImportedCookieSpec,
) -> Result<tauri::webview::Cookie<'static>, String> {
  let max_age = spec
    .max_age_secs
    .unwrap_or(SESSION_COOKIE_FALLBACK_MAX_AGE_SECS)
    .clamp(60, 365 * 86_400);
  let mut template = format!("k=v; Domain={}; Path={}; Max-Age={max_age}", spec.domain, spec.path);
  if spec.secure {
    template.push_str("; Secure");
  }
  if spec.http_only {
    template.push_str("; HttpOnly");
  }
  if let Some(ss) = spec.same_site.as_deref() {
    match ss {
      "lax" => template.push_str("; SameSite=Lax"),
      "strict" => template.push_str("; SameSite=Strict"),
      "none" => template.push_str("; SameSite=None"),
      _ => {}
    }
  }
  let mut cookie =
    tauri::webview::Cookie::parse(template).map_err(|_| "Cookie 属性无效".to_string())?;
  cookie.set_name(spec.name.clone());
  cookie.set_value(spec.value.clone());
  Ok(cookie)
}

#[cfg(windows)]
pub async fn write_windows_cookie_specs(
  webview: &tauri::Webview,
  specs: &[ImportedCookieSpec],
) -> Result<(), String> {
  use std::collections::HashSet;
  use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_2, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
  };
  use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
  use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};

  let replace_conflicts: HashSet<(String, String, String)> = specs
    .iter()
    .filter_map(|spec| {
      let domain = spec.domain.to_ascii_lowercase();
      let opposite = domain
        .strip_prefix('.')
        .map(ToString::to_string)
        .unwrap_or_else(|| format!(".{domain}"));
      let has_opposite = specs.iter().any(|other| {
        other.name == spec.name
          && other.domain.eq_ignore_ascii_case(&opposite)
          && other.path == spec.path
      });
      (!has_opposite).then(|| (spec.name.clone(), opposite, spec.path.clone()))
    })
    .collect();

  let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
  let pending_specs = specs.to_vec();
  webview
    .with_webview(move |view| unsafe {
      let result = (|| {
        let core = view.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?;
        let manager = core.CookieManager()?;
        let apply_all = move |mgr: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2CookieManager,
                              items: Vec<ImportedCookieSpec>|
              -> Result<(), windows::core::Error> {
          let now = (crate::storage::now_ms() / 1000) as i64;
          let mut cookies = Vec::with_capacity(items.len());
          for spec in items {
            let cookie = mgr.CreateCookie(
              &HSTRING::from(&spec.name),
              &HSTRING::from(&spec.value),
              &HSTRING::from(&spec.domain),
              &HSTRING::from(&spec.path),
            )?;
            let max_age = spec
              .max_age_secs
              .unwrap_or(SESSION_COOKIE_FALLBACK_MAX_AGE_SECS)
              .clamp(60, 365 * 86_400);
            cookie.SetExpires((now + max_age) as f64)?;
            cookie.SetIsSecure(spec.secure)?;
            cookie.SetIsHttpOnly(spec.http_only)?;
            let same_site = match spec.same_site.as_deref() {
              Some("lax") => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX),
              Some("strict") => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT),
              Some("none") => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE),
              _ => None,
            };
            if let Some(same_site) = same_site {
              cookie.SetSameSite(same_site)?;
            }
            cookies.push(cookie);
          }
          for cookie in cookies {
            mgr.AddOrUpdateCookie(&cookie)?;
          }
          Ok(())
        };

        if replace_conflicts.is_empty() {
          apply_all(&manager, pending_specs)?;
          let _ = sender.send(Ok(()));
          return Ok::<(), windows::core::Error>(());
        }

        let mgr_cb = manager.clone();
        let completed = sender.clone();
        manager.GetCookies(
          PCWSTR::null(),
          &GetCookiesCompletedHandler::create(Box::new(move |status, existing_list| {
            let step = (|| {
              status?;
              if let Some(list) = existing_list {
                let mut count = 0;
                list.Count(&mut count)?;
                for index in 0..count {
                  let old = list.GetValueAtIndex(index)?;
                  let mut raw = PWSTR::null();
                  old.Name(&mut raw)?;
                  let name = take_pwstr(raw);
                  old.Domain(&mut raw)?;
                  let domain = take_pwstr(raw).to_ascii_lowercase();
                  old.Path(&mut raw)?;
                  let path = take_pwstr(raw);
                  if replace_conflicts.contains(&(name, domain, path)) {
                    let _ = mgr_cb.DeleteCookie(&old);
                  }
                }
              }
              apply_all(&mgr_cb, pending_specs.clone())
            })();
            let _ = completed.send(step.map_err(|error| format!("写入 Cookie 失败: {error}")));
            Ok(())
          })),
        )
      })();
      if let Err(error) = result {
        let _ = sender.send(Err(format!("写入 Cookie 失败: {error}")));
      }
    })
    .map_err(|error| format!("访问 Windows WebView2 失败: {error}"))?;
  tokio::time::timeout(std::time::Duration::from_secs(6), receiver.recv())
    .await
    .map_err(|_| "写入账号 Cookie 超时".to_string())?
    .ok_or_else(|| "写入账号 Cookie 中断".to_string())??;

  let written = read_windows_cookie_specs(webview, Vec::new()).await?;
  let written_by_scope: std::collections::HashMap<_, _> = written
    .iter()
    .map(|cookie| {
      let path = if cookie.path.is_empty() { "/" } else { cookie.path.as_str() };
      ((cookie.name.as_str(), cookie.domain.as_str(), path), cookie)
    })
    .collect();
  let mut expected_by_scope = std::collections::HashMap::new();
  for spec in specs {
    let path = if spec.path.is_empty() { "/" } else { spec.path.as_str() };
    expected_by_scope.insert(
      (spec.name.as_str(), spec.domain.to_ascii_lowercase(), path),
      spec,
    );
  }
  if expected_by_scope.iter().any(|((name, domain, path), spec)| {
    written_by_scope
      .get(&(*name, domain.as_str(), *path))
      .is_none_or(|cookie| {
        cookie.value != spec.value
          || cookie.secure != spec.secure
          || cookie.http_only != spec.http_only
          || spec
            .same_site
            .as_ref()
            .is_some_and(|same_site| cookie.same_site.as_ref() != Some(same_site))
      })
  }) {
    return Err("部分 Cookie 未写入 Windows 隔离资料".to_string());
  }
  Ok(())
}

#[cfg(windows)]
pub async fn read_windows_cookie_specs(
  webview: &tauri::Webview,
  allowed_hosts: Vec<String>,
) -> Result<Vec<ImportedCookieSpec>, String> {
  use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_2, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
  };
  use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
  use windows::core::{Interface, BOOL, PCWSTR, PWSTR};

  let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
  webview
    .with_webview(move |view| unsafe {
      let result = (|| {
        let manager = view.controller().CoreWebView2()?.cast::<ICoreWebView2_2>()?.CookieManager()?;
        let completed = sender.clone();
        manager.GetCookies(
          PCWSTR::null(),
          &GetCookiesCompletedHandler::create(Box::new(move |status, cookies| {
            let result = (|| {
              status?;
              let mut specs = Vec::new();
              let Some(cookies) = cookies else { return Ok(specs) };
              let mut count = 0;
              cookies.Count(&mut count)?;
              let now = crate::storage::now_ms();
              for index in 0..count {
                let cookie = cookies.GetValueAtIndex(index)?;
                let mut raw_domain = PWSTR::null();
                cookie.Domain(&mut raw_domain)?;
                let domain = take_pwstr(raw_domain).to_ascii_lowercase();
                let host = domain.trim_start_matches('.');
                if host.is_empty()
                  || !crate::providers::cookie_host_matches(host, &allowed_hosts)
                {
                  continue;
                }
                let mut expires = 0.0;
                let mut session = BOOL::default();
                cookie.Expires(&mut expires)?;
                cookie.IsSession(&mut session)?;
                let max_age_secs = if session.as_bool() {
                  None
                } else {
                  let Some(expiry) = unix_secs_f64_to_ms(expires).filter(|expiry| *expiry > now) else {
                    continue;
                  };
                  Some(((expiry - now) / 1000).clamp(1, 365 * 86_400) as i64)
                };
                let mut raw = PWSTR::null();
                cookie.Name(&mut raw)?;
                let name = take_pwstr(raw);
                cookie.Value(&mut raw)?;
                let value = take_pwstr(raw);
                cookie.Path(&mut raw)?;
                let path = take_pwstr(raw);
                let mut secure = BOOL::default();
                let mut http_only = BOOL::default();
                let mut same_site = COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX;
                cookie.IsSecure(&mut secure)?;
                cookie.IsHttpOnly(&mut http_only)?;
                cookie.SameSite(&mut same_site)?;
                specs.push(ImportedCookieSpec {
                  name,
                  value,
                  domain,
                  path,
                  secure: secure.as_bool(),
                  http_only: http_only.as_bool(),
                  same_site: match same_site {
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX => Some("lax".to_string()),
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT => Some("strict".to_string()),
                    COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE => Some("none".to_string()),
                    _ => None,
                  },
                  max_age_secs,
                });
              }
              Ok::<_, windows::core::Error>(specs)
            })();
            let _ = completed.send(result.map_err(|error| format!("读取账号 Cookie 失败: {error}")));
            Ok(())
          })),
        )
      })();
      if let Err(error) = result {
        let _ = sender.send(Err(format!("读取账号 Cookie 失败: {error}")));
      }
    })
    .map_err(|error| format!("访问 Windows WebView2 失败: {error}"))?;
  tokio::time::timeout(std::time::Duration::from_secs(6), receiver.recv())
    .await
    .map_err(|_| "读取账号 Cookie 超时".to_string())?
    .ok_or_else(|| "读取账号 Cookie 中断".to_string())?
}

#[cfg_attr(not(mobile), allow(dead_code))]
pub fn imported_cookie_to_set_cookie_header(spec: &ImportedCookieSpec) -> String {
  let max_age = spec
    .max_age_secs
    .unwrap_or(SESSION_COOKIE_FALLBACK_MAX_AGE_SECS)
    .clamp(60, 365 * 86_400);
  let mut header = format!("{}={}", spec.name, spec.value);
  if !spec.name.starts_with("__Host-") && spec.domain.starts_with('.') {
    header.push_str(&format!("; Domain={}", spec.domain));
  }
  header.push_str(&format!("; Path={}; Max-Age={max_age}", spec.path));
  if spec.secure {
    header.push_str("; Secure");
  }
  if spec.http_only {
    header.push_str("; HttpOnly");
  }
  if let Some(ss) = spec.same_site.as_deref() {
    match ss {
      "lax" => header.push_str("; SameSite=Lax"),
      "strict" => header.push_str("; SameSite=Strict"),
      "none" => header.push_str("; SameSite=None"),
      _ => {}
    }
  }
  header
}

#[cfg(desktop)]
pub async fn delete_desktop_profile(
  app: &tauri::AppHandle,
  app_data_dir: &Path,
  uuid_str: &str,
) -> Result<(), String> {
  let parsed = Uuid::parse_str(uuid_str).map_err(|e| format!("非法 UUID: {e}"))?;

  #[cfg(target_os = "macos")]
  {
    let _ = app_data_dir;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let uuid_formatted = parsed.hyphenated().to_string();
    let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));

    app
      .run_on_main_thread(move || {
        use objc2::AnyThread;
        use objc2_foundation::{NSError, NSString, NSUUID};
        use objc2_web_kit::WKWebsiteDataStore;

        let ns_str = NSString::from_str(&uuid_formatted);
        let Some(ns_uuid) = NSUUID::initWithUUIDString(NSUUID::alloc(), &ns_str) else {
          if let Some(sender) = tx_cell.lock().unwrap().take() {
            let _ = sender.send(Err("构造 NSUUID 失败".to_string()));
          }
          return;
        };

        let Some(mtm) = objc2::MainThreadMarker::new() else {
          if let Some(sender) = tx_cell.lock().unwrap().take() {
            let _ = sender.send(Err("当前不在 macOS 主线程".to_string()));
          }
          return;
        };

        let tx_inner = tx_cell.clone();
        let block = block2::RcBlock::new(move |err: *mut NSError| {
          let outcome = if err.is_null() {
            Ok(())
          } else {
            let msg = unsafe { (&*err).localizedDescription().to_string() };
            if msg.to_ascii_lowercase().contains("not exist")
              || msg.to_ascii_lowercase().contains("not found")
            {
              Ok(())
            } else {
              Err(format!("移除 WKWebsiteDataStore 失败: {msg}"))
            }
          };
          if let Some(sender) = tx_inner.lock().unwrap().take() {
            let _ = sender.send(outcome);
          }
        });

        unsafe {
          WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&ns_uuid, &block, mtm);
        }
      })
      .map_err(|e| format!("调度主线程清理 WKWebsiteDataStore 失败: {e}"))?;

    rx
      .await
      .map_err(|_| "等待 WKWebsiteDataStore 清理完成中断".to_string())?
  }

  #[cfg(not(target_os = "macos"))]
  {
    let _ = (app, parsed);
    let profile_dir = app_data_dir.join("profiles").join(uuid_str);
    if profile_dir.exists() {
      std::fs::remove_dir_all(&profile_dir)
        .map_err(|e| format!("清理资料目录被占用或失败: {e}"))?;
    }
    Ok(())
  }
}

#[cfg(desktop)]
static CUE_CALLBACK_SERVER_ONCE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

#[cfg(any(desktop, target_os = "android"))]
static HARK_CALLBACK_SERVER_ONCE: tokio::sync::OnceCell<u16> = tokio::sync::OnceCell::const_new();

#[cfg(desktop)]
fn cue_callback_port_file(app_data_dir: &Path) -> std::path::PathBuf {
  app_data_dir.join("cue-callback-port")
}

#[cfg(desktop)]
fn cue_callback_pid_file(app_data_dir: &Path) -> std::path::PathBuf {
  app_data_dir.join("cue-callback-pid")
}

#[cfg(all(desktop, target_os = "macos"))]
fn cue_callback_app_file(app_data_dir: &Path) -> std::path::PathBuf {
  app_data_dir.join("cue-callback-app")
}

#[cfg(target_os = "macos")]
fn find_macos_app_bundle_for_current_exe() -> Option<std::path::PathBuf> {
  let exe = std::env::current_exe().ok()?;
  for ancestor in exe.ancestors() {
    if ancestor
      .extension()
      .and_then(|e| e.to_str())
      .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    {
      return Some(ancestor.to_path_buf());
    }
  }
  None
}

#[cfg(desktop)]
pub fn focus_main_window(app: &tauri::AppHandle) {
  use tauri::Manager;
  #[cfg(target_os = "macos")]
  {
    let app_handle = app.clone();
    std::thread::spawn(move || {
      let activate_once = |app_ref: &tauri::AppHandle| {
        if let Some(bundle) = find_macos_app_bundle_for_current_exe() {
          let _ = std::process::Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&bundle)
            .output();
        }
        let pid = std::process::id();
        let script = format!(
          "tell application \"System Events\" to set frontmost of first application process whose unix id is {pid} to true"
        );
        let _ = std::process::Command::new("/usr/bin/osascript")
          .args(["-e", &script])
          .output();
        let app_ui = app_ref.clone();
        let _ = app_ref.run_on_main_thread(move || {
          unsafe {
            use objc2::msg_send;
            use objc2::runtime::{AnyClass, AnyObject, Bool};
            if let Some(cls) = AnyClass::get(c"NSRunningApplication") {
              let current: *mut AnyObject = msg_send![cls, currentApplication];
              if !current.is_null() {
                let _: Bool = msg_send![current, activateWithOptions: 3usize];
              }
            }
            if let Some(ns_app_cls) = AnyClass::get(c"NSApplication") {
              let shared: *mut AnyObject = msg_send![ns_app_cls, sharedApplication];
              if !shared.is_null() {
                let _: () = msg_send![shared, activateIgnoringOtherApps: Bool::YES];
              }
            }
          }
          if let Some(win) = app_ui.get_window("main") {
            let _ = win.unminimize();
            let _ = win.show();
            let _ = win.set_focus();
          }
        });
      };
      activate_once(&app_handle);
      std::thread::sleep(std::time::Duration::from_millis(220));
      activate_once(&app_handle);
    });
  }
  #[cfg(not(target_os = "macos"))]
  {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
      if let Some(win) = app_handle.get_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
      }
    });
  }
}

#[cfg(target_os = "macos")]
const CUE_RELAY_LSREGISTER: &str =
  "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

#[cfg(target_os = "macos")]
const CUE_RELAY_DIR_NAME: &str = "cue-relay";

#[cfg(target_os = "macos")]
const CUE_RELAY_APP_NAME: &str = "user.app";

#[cfg(target_os = "macos")]
const CUE_RELAY_PLIST_REL_PATH: &str = "Contents/Info.plist";

#[cfg(target_os = "macos")]
const CUE_RELAY_MARKER_REL_PATH: &str = "Contents/Resources/relay-version";

/// marker 版本号。改名 `叠号 → user` 后从 v4 升到 v5：
/// 已有安装的 marker 不再命中，会强制重建一次并重新 `lsregister -R -f`。
#[cfg(target_os = "macos")]
const CUE_RELAY_MARKER: &str = "v5";

#[cfg(target_os = "macos")]
const CUE_RELAY_URL_SCHEME: &str = "cuedev";

/// 改名 / 早期方案遗留的 relay app。启动时逐个「先注销再删除」。
#[cfg(target_os = "macos")]
const LEGACY_RELAY_APP_NAMES: &[&str] = &["DiehaoRelay.app", "CueLoginRelay.app", "叠号.app"];

#[cfg(target_os = "macos")]
fn cue_relay_dir(app_data_dir: &Path) -> std::path::PathBuf {
  app_data_dir.join(CUE_RELAY_DIR_NAME)
}

#[cfg(target_os = "macos")]
fn cue_relay_app_path(app_data_dir: &Path) -> std::path::PathBuf {
  cue_relay_dir(app_data_dir).join(CUE_RELAY_APP_NAME)
}

#[cfg(target_os = "macos")]
fn cue_relay_plist_path(relay_app: &Path) -> std::path::PathBuf {
  relay_app.join(CUE_RELAY_PLIST_REL_PATH)
}

#[cfg(target_os = "macos")]
fn cue_relay_marker_path(relay_app: &Path) -> std::path::PathBuf {
  relay_app.join(CUE_RELAY_MARKER_REL_PATH)
}

/// 需要清理的遗留 relay app 绝对路径（可能不存在，调用方自行判存在）。
#[cfg(target_os = "macos")]
fn legacy_relay_app_paths(app_data_dir: &Path) -> Vec<std::path::PathBuf> {
  // 两代遗留位置都要覆盖：
  // - 早期方案（DiehaoRelay / CueLoginRelay）直接放在 app_data_dir 根下；
  // - 改名前的 relay（如 叠号.app）放在 cue-relay/ 子目录里。
  // 只拼根目录会漏掉后者，导致改名残留永远清不掉、`cuedev://` 长期有两个注册者。
  let relay_dir = cue_relay_dir(app_data_dir);
  let mut paths = Vec::with_capacity(LEGACY_RELAY_APP_NAMES.len() * 2);
  for name in LEGACY_RELAY_APP_NAMES {
    paths.push(app_data_dir.join(name));
    paths.push(relay_dir.join(name));
  }
  paths
}

/// marker 内容是否已是当前版本。只有完全一致才算命中，
/// 老版本（如 v4）或缺失都会触发一次强制重建，从而在改名 / 换路径后自愈。
#[cfg(target_os = "macos")]
fn relay_marker_is_current(marker: Option<&str>) -> bool {
  marker.map(str::trim) == Some(CUE_RELAY_MARKER)
}

/// 判断 `plutil -extract CFBundleURLTypes xml1 -o -` 的输出现有是否仍声明指定 scheme。
#[cfg(target_os = "macos")]
fn plist_url_types_declare_scheme(plist_xml: &str, scheme: &str) -> bool {
  plist_xml.contains(&format!("<string>{scheme}</string>"))
}

/// 轻量校验：relay app 还在，且 Info.plist 仍把 `cuedev` 声明成 URL scheme。
///
/// 这里刻意**不**去 `lsregister -dump` 里查路径是否已注册：本机实测 `-dump`
/// 输出约 19MB、耗时约 10s，放在启动路径上不可接受。注册有效性改由
/// 「每次启动无条件 `lsregister -R -f` 重注册」保证（对单个小 app 实测约 65ms），
/// 既覆盖 LaunchServices 数据库重建，也覆盖 app 换路径，且比查询更强（幂等修复）。
#[cfg(target_os = "macos")]
fn cue_relay_installation_is_usable(relay_app: &Path) -> bool {
  let plist_path = cue_relay_plist_path(relay_app);
  if !relay_app.is_dir() || !plist_path.exists() {
    return false;
  }
  let Ok(out) = std::process::Command::new("/usr/bin/plutil")
    .args(["-extract", "CFBundleURLTypes", "xml1", "-o", "-"])
    .arg(&plist_path)
    .output()
  else {
    return false;
  };
  if !out.status.success() {
    return false;
  }
  plist_url_types_declare_scheme(&String::from_utf8_lossy(&out.stdout), CUE_RELAY_URL_SCHEME)
}

#[cfg(target_os = "macos")]
fn register_cue_relay_app(relay_app: &Path) -> Result<(), String> {
  let reg = std::process::Command::new(CUE_RELAY_LSREGISTER)
    .args(["-R", "-f"])
    .arg(relay_app)
    .output()
    .map_err(|e| format!("注册 Cue 回调协议失败: {e}"))?;
  if !reg.status.success() {
    let err = String::from_utf8_lossy(&reg.stderr);
    return Err(format!("注册 cuedev:// 协议失败: {}", err.trim()));
  }
  Ok(())
}

/// 清理遗留 relay：**先 `lsregister -u` 注销，再删目录**。
///
/// 直接 `remove_dir_all` 会在 LaunchServices 里留下指向不存在路径的注册项；
/// 反过来先删后注销则根本无从注销。全程忽略失败，绝不打断启动。
#[cfg(target_os = "macos")]
fn unregister_and_remove_legacy_relay(legacy: &Path) {
  if !legacy.exists() {
    return;
  }
  let unregistered = std::process::Command::new(CUE_RELAY_LSREGISTER)
    .arg("-u")
    .arg(legacy)
    .output()
    .map(|out| out.status.success())
    .unwrap_or(false);
  if !unregistered {
    eprintln!(
      "[cue-relay] 遗留 relay 注销失败，仍继续删除: {}",
      legacy.display()
    );
  }
  if let Err(err) = std::fs::remove_dir_all(legacy) {
    eprintln!(
      "[cue-relay] 清理遗留 relay 失败 {}: {err}",
      legacy.display()
    );
  }
}

#[cfg(target_os = "macos")]
fn ensure_cue_callback_scheme_registered(app_data_dir: &Path) -> Result<(), String> {
  let _ = std::fs::create_dir_all(app_data_dir);

  // 1) 清掉改名残留（DiehaoRelay / CueLoginRelay / 叠号）。
  for legacy in legacy_relay_app_paths(app_data_dir) {
    unregister_and_remove_legacy_relay(&legacy);
  }

  let relay_dir = cue_relay_dir(app_data_dir);
  let _ = std::fs::create_dir_all(&relay_dir);
  let relay_app = cue_relay_app_path(app_data_dir);
  let plist_path = cue_relay_plist_path(&relay_app);
  let marker_path = cue_relay_marker_path(&relay_app);

  // 2) marker 命中不再直接返回，还要校验安装仍可用，否则重建。
  let marker_current =
    relay_marker_is_current(std::fs::read_to_string(&marker_path).ok().as_deref());
  let needs_rebuild = if relay_app.exists() && plist_path.exists() && marker_current {
    !cue_relay_installation_is_usable(&relay_app)
  } else {
    true
  };

  if !needs_rebuild {
    // 安装可用：仍然无条件重注册一次，用来修「LaunchServices 数据库被重建 /
    // app 路径变化」导致的注册缺失。只对一个小 app 做，实测 ~65ms。
    return register_cue_relay_app(&relay_app);
  }

  // 重建前先注销旧 bundle，避免删掉后残留指向不存在路径的注册项。
  let _ = std::process::Command::new(CUE_RELAY_LSREGISTER)
    .arg("-u")
    .arg(&relay_app)
    .output();
  let _ = std::fs::remove_dir_all(&relay_app);
  let script = concat!(
    "on open location this_URL\n",
    "  set dataDir to POSIX path of (path to me) & \"../../\"\n",
    "  set portFile to dataDir & \"cue-callback-port\"\n",
    "  set pidFile to dataDir & \"cue-callback-pid\"\n",
    "  set appFile to dataDir & \"cue-callback-app\"\n",
    "  do shell script \"PORT=$(/bin/cat \" & quoted form of portFile & \" 2>/dev/null); ",
    "if [ -n \\\"$PORT\\\" ]; then /usr/bin/curl --noproxy '*' -sS --max-time 3 -G --data-urlencode \" & ",
    "quoted form of (\"url=\" & this_URL) & ",
    "\" \\\"http://127.0.0.1:$PORT/cue-callback\\\" >/dev/null 2>&1; fi; ",
    "APP_PATH=$(/bin/cat \" & quoted form of appFile & \" 2>/dev/null); ",
    "if [ -n \\\"$APP_PATH\\\" ] && [ -d \\\"$APP_PATH\\\" ]; then /usr/bin/open -a \\\"$APP_PATH\\\" >/dev/null 2>&1; ",
    "else TPID=$(/bin/cat \" & quoted form of pidFile & \" 2>/dev/null); ",
    "if [ -n \\\"$TPID\\\" ]; then /usr/bin/osascript -e \\\"tell application \\\\\\\"System Events\\\\\\\" to set frontmost of first application process whose unix id is $TPID to true\\\" >/dev/null 2>&1; fi; fi\"\n",
    "end open location\n",
  );

  let out = std::process::Command::new("/usr/bin/osacompile")
    .arg("-o")
    .arg(&relay_app)
    .arg("-e")
    .arg(script)
    .output()
    .map_err(|e| format!("初始化 Cue 回调组件失败: {e}"))?;
  if !out.status.success() {
    let err = String::from_utf8_lossy(&out.stderr);
    return Err(format!("编译 Cue 回调组件失败: {}", err.trim()));
  }

  let url_types_json =
    r#"[{"CFBundleURLName":"Cue Auth Callback","CFBundleURLSchemes":["cuedev"]}]"#;
  let plutil_args: [&[&str]; 5] = [
    &["-replace", "CFBundleIdentifier", "-string", "com.ldjx.accountmanager.cue-relay"],
    &["-replace", "CFBundleName", "-string", "user"],
    &["-replace", "CFBundleDisplayName", "-string", "user"],
    &["-replace", "LSUIElement", "-bool", "true"],
    &["-replace", "CFBundleURLTypes", "-json", url_types_json],
  ];
  for args in plutil_args {
    let res = std::process::Command::new("/usr/bin/plutil")
      .args(args)
      .arg(&plist_path)
      .output()
      .map_err(|e| format!("配置 Cue 回调 Info.plist 失败: {e}"))?;
    if !res.status.success() {
      let err = String::from_utf8_lossy(&res.stderr);
      return Err(format!("更新 Cue 回调 Info.plist 失败: {}", err.trim()));
    }
  }

  let sign = std::process::Command::new("/usr/bin/codesign")
    .args(["--force", "--deep", "--sign", "-"])
    .arg(&relay_app)
    .output()
    .map_err(|e| format!("签名 Cue 回调组件失败: {e}"))?;
  if !sign.status.success() {
    let err = String::from_utf8_lossy(&sign.stderr);
    return Err(format!("签名 Cue 回调组件失败: {}", err.trim()));
  }

  register_cue_relay_app(&relay_app)?;

  let _ = std::fs::create_dir_all(relay_app.join("Contents/Resources"));
  let _ = std::fs::write(&marker_path, CUE_RELAY_MARKER);
  Ok(())
}

#[cfg(windows)]
fn ensure_cue_callback_scheme_registered(_app_data_dir: &Path) -> Result<(), String> {
  use std::os::windows::process::CommandExt;

  const CREATE_NO_WINDOW: u32 = 0x0800_0000;
  let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
  let cmd_val = format!("\"{}\" --cue-callback \"%1\"", exe.display());

  let cmds: [&[&str]; 3] = [
    &["add", r"HKCU\Software\Classes\cuedev", "/ve", "/d", "URL:Cue Auth Callback", "/f"],
    &["add", r"HKCU\Software\Classes\cuedev", "/v", "URL Protocol", "/t", "REG_SZ", "/d", "", "/f"],
    &["add", r"HKCU\Software\Classes\cuedev\shell\open\command", "/ve", "/d", &cmd_val, "/f"],
  ];
  for args in cmds {
    let out = std::process::Command::new("reg.exe")
      .creation_flags(CREATE_NO_WINDOW)
      .args(args)
      .output()
      .map_err(|e| format!("注册 Windows 协议处理器失败: {e}"))?;
    if !out.status.success() {
      let err = String::from_utf8_lossy(&out.stderr);
      return Err(format!("写入 cuedev:// 注册表失败: {}", err.trim()));
    }
  }
  Ok(())
}

#[cfg(all(desktop, not(any(target_os = "macos", windows))))]
fn ensure_cue_callback_scheme_registered(_app_data_dir: &Path) -> Result<(), String> {
  Err("当前桌面环境暂不支持自动回调，请点击「仅打开系统浏览器」后粘贴凭据".to_string())
}

#[cfg(desktop)]
fn parse_cue_callback_request_url(req_head: &str) -> Option<String> {
  let first_line = req_head.lines().next()?.trim();
  let mut parts = first_line.split_whitespace();
  let method = parts.next()?;
  let target = parts.next()?;
  if !method.eq_ignore_ascii_case("GET") {
    return None;
  }
  let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
  if parsed.path() != "/cue-callback" {
    return None;
  }
  parsed
    .query_pairs()
    .find(|(k, _)| k == "url")
    .map(|(_, v)| v.into_owned())
}

#[cfg(desktop)]
pub async fn ensure_cue_callback_listener<F, Fut>(
  app_data_dir: &Path,
  on_callback: F,
) -> Result<(), String>
where
  F: Fn(String) -> Fut + Send + Sync + 'static,
  Fut: std::future::Future<Output = ()> + Send + 'static,
{
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  let data_dir = app_data_dir.to_path_buf();
  let callback_handler = std::sync::Arc::new(on_callback);
  CUE_CALLBACK_SERVER_ONCE
    .get_or_try_init(|| async move {
      ensure_cue_callback_scheme_registered(&data_dir)?;
      let _ = std::fs::create_dir_all(&data_dir);
      let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("启动 Cue 本地回调服务失败: {e}"))?;
      let port = listener
        .local_addr()
        .map_err(|e| format!("读取本地回调端口失败: {e}"))?
        .port();
      let port_file = cue_callback_port_file(&data_dir);
      std::fs::write(&port_file, port.to_string())
        .map_err(|e| format!("写入回调端口失败: {e}"))?;
      let _ = std::fs::write(cue_callback_pid_file(&data_dir), std::process::id().to_string());
      #[cfg(target_os = "macos")]
      {
        let app_file = cue_callback_app_file(&data_dir);
        if let Some(bundle) = find_macos_app_bundle_for_current_exe() {
          let _ = std::fs::write(&app_file, bundle.to_string_lossy().as_bytes());
        } else {
          let _ = std::fs::remove_file(&app_file);
        }
      }

      tauri::async_runtime::spawn(async move {
        loop {
          let Ok((mut socket, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
          };
          let handler = callback_handler.clone();
          tauri::async_runtime::spawn(async move {
            let mut buf = [0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
              return;
            }
            let req_head = String::from_utf8_lossy(&buf[..n]);
            let Some(callback_url) = parse_cue_callback_request_url(&req_head) else {
              let _ = socket
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
              return;
            };
            if crate::protocol_cue::extract_cue_callback_token(&callback_url, None).is_err() {
              let _ = socket
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
              return;
            }
            let _ = socket
              .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
              .await;
            handler(callback_url).await;
          });
        }
      });
      Ok(())
    })
    .await
    .map(|_| ())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarkOAuthCallbackPayload {
  pub nonce: Option<String>,
  pub code: Option<String>,
  pub region: Option<String>,
  pub cookie: Option<String>,
  pub error: Option<String>,
}

pub fn parse_hark_callback_request(raw_http: &str) -> Option<(bool, HarkOAuthCallbackPayload)> {
  let (head, body) = raw_http
    .split_once("\r\n\r\n")
    .or_else(|| raw_http.split_once("\n\n"))
    .unwrap_or((raw_http, ""));
  let first_line = head.lines().next()?.trim();
  let mut parts = first_line.split_whitespace();
  let method = parts.next()?;
  let target = parts.next()?;
  if method.eq_ignore_ascii_case("OPTIONS") {
    return Some((true, HarkOAuthCallbackPayload::default()));
  }
  if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("POST") {
    return None;
  }

  let mut payload = HarkOAuthCallbackPayload::default();
  if let Ok(parsed) = url::Url::parse(&format!("http://127.0.0.1{target}")) {
    for (k, v) in parsed.query_pairs() {
      let val = v.trim();
      if val.is_empty() {
        continue;
      }
      match k.as_ref() {
        "nonce" => payload.nonce = Some(val.to_string()),
        "code" => payload.code = Some(val.to_string()),
        "region" | "hark_region" => payload.region = Some(val.to_string()),
        "cookie" => payload.cookie = Some(val.to_string()),
        "error" | "error_description" if payload.error.is_none() => {
          payload.error = Some(val.to_string())
        }
        _ => {}
      }
    }
  }

  let trimmed_body = body.trim();
  if method.eq_ignore_ascii_case("POST") && !trimmed_body.is_empty() {
    if trimmed_body.starts_with('{') {
      if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed_body) {
        if payload.nonce.is_none() {
          payload.nonce = val.get("nonce").and_then(|v| v.as_str()).map(ToString::to_string);
        }
        if payload.code.is_none() {
          payload.code = val.get("code").and_then(|v| v.as_str()).map(ToString::to_string);
        }
        if payload.region.is_none() {
          payload.region = val
            .get("region")
            .or_else(|| val.get("hark_region"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        }
        if payload.cookie.is_none() {
          payload.cookie = val.get("cookie").and_then(|v| v.as_str()).map(ToString::to_string);
        }
        if payload.error.is_none() {
          payload.error = val
            .get("error")
            .or_else(|| val.get("error_description"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        }
      }
    } else {
      for (k, v) in url::form_urlencoded::parse(trimmed_body.as_bytes()) {
        let val = v.trim();
        if val.is_empty() {
          continue;
        }
        match k.as_ref() {
          "nonce" if payload.nonce.is_none() => payload.nonce = Some(val.to_string()),
          "code" if payload.code.is_none() => payload.code = Some(val.to_string()),
          "region" | "hark_region" if payload.region.is_none() => {
            payload.region = Some(val.to_string())
          }
          "cookie" if payload.cookie.is_none() => payload.cookie = Some(val.to_string()),
          "error" | "error_description" if payload.error.is_none() => {
            payload.error = Some(val.to_string())
          }
          _ => {}
        }
      }
    }
  }

  if payload.code.is_none() && payload.cookie.is_none() && payload.error.is_none() {
    return None;
  }
  Some((false, payload))
}

#[cfg(any(desktop, target_os = "android"))]
pub async fn ensure_hark_callback_listener<F, Fut>(on_callback: F) -> Result<u16, String>
where
  F: Fn(HarkOAuthCallbackPayload) -> Fut + Send + Sync + 'static,
  Fut: std::future::Future<Output = ()> + Send + 'static,
{
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  let callback_handler = std::sync::Arc::new(on_callback);
  HARK_CALLBACK_SERVER_ONCE
    .get_or_try_init(|| async move {
      let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("启动 Hark 本地回调服务失败: {e}"))?;
      let port = listener
        .local_addr()
        .map_err(|e| format!("读取 Hark 本地回调端口失败: {e}"))?
        .port();
      tauri::async_runtime::spawn(async move {
        loop {
          let Ok((mut socket, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
          };
          let handler = callback_handler.clone();
          tauri::async_runtime::spawn(async move {
            let mut buf = [0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
              return;
            }
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let Some((is_preflight, payload)) = parse_hark_callback_request(&req_text) else {
              let _ = socket
                .write_all(
                  b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
              return;
            };
            if is_preflight {
              let _ = socket
                .write_all(
                  b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nConnection: close\r\n\r\n",
                )
                .await;
              return;
            }
            #[cfg(target_os = "android")]
            let body_html = "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>user</title></head><body style=\"font-family:-apple-system,BlinkMacSystemFont,sans-serif;text-align:center;padding:64px 20px;color:#111\"><h3>Hark 授权已完成</h3><p style=\"color:#666;margin-bottom:20px\">正在自动返回「user」…</p><a href=\"hark-desktop://oauth-done\" style=\"display:inline-block;padding:10px 22px;background:#07c160;color:#fff;border-radius:8px;text-decoration:none;font-weight:600\">点击返回「user」</a><script>try{window.location.replace('hark-desktop://oauth-done');}catch(e){}setTimeout(function(){window.close()},500);</script></body></html>";
            #[cfg(not(target_os = "android"))]
            let body_html = "<!doctype html><html><head><meta charset=\"utf-8\"><title>user</title></head><body style=\"font-family:-apple-system,BlinkMacSystemFont,sans-serif;text-align:center;padding:64px 20px;color:#111\"><h3>Hark 授权已完成</h3><p style=\"color:#666\">正在返回「user」，您可以关闭此页面。</p><script>setTimeout(function(){window.close()},500)</script></body></html>";
            let resp = format!(
              "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
              body_html.len(),
              body_html
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            handler(payload).await;
          });
        }
      });
      Ok(port)
    })
    .await
    .copied()
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub async fn authenticate_macos_web_session(
  app: &tauri::AppHandle,
  auth_url: String,
  callback_scheme: String,
  ephemeral: bool,
) -> Result<String, String> {
  use objc2::rc::Retained;
  use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject, NSObjectProtocol};
  use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
  use objc2_foundation::{NSError, NSString};
  use tauri::Manager;

  #[link(name = "AuthenticationServices", kind = "framework")]
  unsafe extern "C" {}

  struct AuthAnchorIvars {
    window_ptr: usize,
  }

  define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = AuthAnchorIvars]
    struct MaamWebAuthAnchorProvider;

    unsafe impl NSObjectProtocol for MaamWebAuthAnchorProvider {}

    impl MaamWebAuthAnchorProvider {
      #[unsafe(method(presentationAnchorForWebAuthenticationSession:))]
      fn presentation_anchor(&self, _session: *mut AnyObject) -> *mut AnyObject {
        self.ivars().window_ptr as *mut AnyObject
      }
    }
  );

  let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
  let tx_cell = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
  let app_for_main = app.clone();

  app
    .run_on_main_thread(move || {
      let Some(mtm) = MainThreadMarker::new() else {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("当前不在 macOS 主线程".to_string()));
        }
        return;
      };
      let Some(nsurl_cls) = AnyClass::get(c"NSURL") else {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("无法加载 NSURL".to_string()));
        }
        return;
      };
      let Some(auth_cls) = AnyClass::get(c"ASWebAuthenticationSession") else {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("系统不支持 ASWebAuthenticationSession".to_string()));
        }
        return;
      };
      let ns_url_str = NSString::from_str(&auth_url);
      let ns_url: Option<Retained<AnyObject>> =
        unsafe { msg_send![nsurl_cls, URLWithString: &*ns_url_str] };
      let Some(ns_url) = ns_url else {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("Cue 登录地址无效".to_string()));
        }
        return;
      };
      let ns_scheme = NSString::from_str(&callback_scheme);

      let win_ptr: usize = app_for_main
        .get_window("main")
        .and_then(|w| w.ns_window().ok())
        .map(|p| p as usize)
        .unwrap_or(0);
      if win_ptr == 0 {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("无法定位主窗口以展示系统授权弹窗".to_string()));
        }
        return;
      }

      let anchor = mtm.alloc::<MaamWebAuthAnchorProvider>();
      let anchor = anchor.set_ivars(AuthAnchorIvars { window_ptr: win_ptr });
      let anchor: Retained<MaamWebAuthAnchorProvider> = unsafe { msg_send![super(anchor), init] };

      let session_ptr_cell = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize)));
      let session_ptr_cleanup = session_ptr_cell.clone();
      let app_cleanup = app_for_main.clone();
      let tx_inner = tx_cell.clone();

      let completion = block2::RcBlock::new(move |callback_url: *mut AnyObject, error: *mut NSError| {
        let outcome = if !callback_url.is_null() {
          let abs_str: Retained<NSString> = unsafe { msg_send![callback_url, absoluteString] };
          Ok(abs_str.to_string())
        } else if !error.is_null() {
          let code: isize = unsafe { (&*error).code() };
          if code == 1 {
            Err("已取消 Cue 系统浏览器登录".to_string())
          } else {
            let desc = unsafe { (&*error).localizedDescription().to_string() };
            Err(format!("系统浏览器登录失败: {desc}"))
          }
        } else {
          Err("未收到 Cue 登录回调".to_string())
        };

        if let Some(s) = tx_inner.lock().unwrap().take() {
          let _ = s.send(outcome);
        }

        let (raw_sess, raw_anchor) = {
          let mut guard = session_ptr_cleanup.lock().unwrap();
          let pair = *guard;
          *guard = (0, 0);
          pair
        };
        if raw_sess != 0 || raw_anchor != 0 {
          let _ = app_cleanup.run_on_main_thread(move || unsafe {
            if raw_sess != 0 {
              let _ = Retained::from_raw(raw_sess as *mut AnyObject);
            }
            if raw_anchor != 0 {
              let _ = Retained::from_raw(raw_anchor as *mut MaamWebAuthAnchorProvider);
            }
          });
        }
      });

      let alloc_sess: *mut AnyObject = unsafe { msg_send![auth_cls, alloc] };
      let raw_sess_init: *mut AnyObject = unsafe {
        msg_send![
          alloc_sess,
          initWithURL: &*ns_url,
          callbackURLScheme: &*ns_scheme,
          completionHandler: &*completion
        ]
      };
      let Some(session) = (unsafe { Retained::from_raw(raw_sess_init) }) else {
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("初始化系统认证会话失败".to_string()));
        }
        return;
      };

      unsafe {
        let _: () = msg_send![&*session, setPresentationContextProvider: &*anchor];
        let _: () = msg_send![&*session, setPrefersEphemeralWebBrowserSession: if ephemeral { Bool::YES } else { Bool::NO }];
      }

      let raw_sess = Retained::into_raw(session.clone()) as usize;
      let raw_anchor = Retained::into_raw(anchor) as usize;
      *session_ptr_cell.lock().unwrap() = (raw_sess, raw_anchor);

      let started: Bool = unsafe { msg_send![&*session, start] };
      if !started.as_bool() {
        let (s_ptr, a_ptr) = {
          let mut g = session_ptr_cell.lock().unwrap();
          let pair = *g;
          *g = (0, 0);
          pair
        };
        unsafe {
          if s_ptr != 0 {
            let _ = Retained::from_raw(s_ptr as *mut AnyObject);
          }
          if a_ptr != 0 {
            let _ = Retained::from_raw(a_ptr as *mut MaamWebAuthAnchorProvider);
          }
        }
        if let Some(s) = tx_cell.lock().unwrap().take() {
          let _ = s.send(Err("无法拉起 macOS 系统登录窗".to_string()));
        }
      }
    })
    .map_err(|e| format!("调度系统浏览器登录失败: {e}"))?;

  rx.await.map_err(|_| "系统浏览器登录被中断".to_string())?
}

#[cfg(windows)]
pub fn lock_windows_manager_webview_zoom(webview: &tauri::Webview, initial_zoom: f64) {
  let clamped_zoom = initial_zoom.clamp(0.7, 1.5);
  let _ = webview.with_webview(move |pwv| unsafe {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings5;
    use windows::core::Interface;

    let controller = pwv.controller();
    let _ = controller.SetZoomFactor(clamped_zoom);
    if let Ok(core) = controller.CoreWebView2() {
      if let Ok(settings) = core.Settings() {
        let _ = settings.SetIsZoomControlEnabled(false);
        if let Ok(settings5) = settings.cast::<ICoreWebView2Settings5>() {
          let _ = settings5.SetIsPinchZoomEnabled(false);
        }
      }
    }
  });
}

#[cfg(desktop)]
pub fn reveal_path_in_file_manager(path: &Path) -> Result<(), String> {
  #[cfg(target_os = "macos")]
  {
    if path.exists() {
      std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开访达失败: {e}"))
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
      open::that_detached(parent).map_err(|e| format!("打开文件夹失败: {e}"))
    } else {
      Err("文件已被移动或删除".to_string())
    }
  }
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;

    if path.exists() {
      let raw = path.to_string_lossy();
      let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
      std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{clean}\""))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开资源管理器失败: {e}"))
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
      open::that_detached(parent).map_err(|e| format!("打开文件夹失败: {e}"))
    } else {
      Err("文件已被移动或删除".to_string())
    }
  }
  #[cfg(all(not(target_os = "macos"), not(windows)))]
  {
    if let Some(target) = path.parent().filter(|p| p.exists()) {
      open::that_detached(target).map_err(|e| format!("打开文件夹失败: {e}"))
    } else if path.exists() {
      open::that_detached(path).map_err(|e| format!("打开文件失败: {e}"))
    } else {
      Err("文件已被移动或删除".to_string())
    }
  }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyTestResult {
  pub ok: bool,
  pub latency_ms: u64,
  pub status_code: Option<u16>,
  pub target_host: String,
  pub used_proxy: bool,
  pub message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub exit_ip: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub exit_location: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub route_label: Option<String>,
}

pub fn new_reqwest_client_builder() -> reqwest::ClientBuilder {
  #[cfg(target_os = "android")]
  {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
      rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("valid default TLS versions")
    .with_root_certificates(root_store)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    return reqwest::Client::builder().tls_backend_preconfigured(tls);
  }
  #[cfg(not(target_os = "android"))]
  {
    reqwest::Client::builder()
  }
}

/// 带 ALPN 控制的客户端构造器（移植自上游 v0.9.2）。
///
/// 桌面端使用系统 native-tls，无法直接指定 ALPN 协议列表，
/// 这里通过 `http1_only` 开关控制是否强制 HTTP/1.1；
/// Android 端复用现有 rustls 配置并按需收敛 ALPN 为 http/1.1。
pub fn new_reqwest_client_builder_with_alpn(alpn_http1_only: bool) -> reqwest::ClientBuilder {
  #[cfg(target_os = "android")]
  {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
      rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("valid default TLS versions")
    .with_root_certificates(root_store)
    .with_no_client_auth();
    tls.alpn_protocols = if alpn_http1_only {
      vec![b"http/1.1".to_vec()]
    } else {
      vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    };
    return reqwest::Client::builder().tls_backend_preconfigured(tls);
  }
  #[cfg(not(target_os = "android"))]
  {
    let builder = reqwest::Client::builder();
    if alpn_http1_only {
      builder.http1_only()
    } else {
      builder
    }
  }
}

fn classify_proxy_probe_status(code: u16) -> Result<(), String> {
  match code {
    407 => Err("代理鉴权失败 (HTTP 407)".to_string()),
    451 => Err("地区受限不可用 (HTTP 451)".to_string()),
    403 => Err("被目标站拦截或地区封锁 (HTTP 403)".to_string()),
    429 => Err("出口 IP 被限流 (HTTP 429)".to_string()),
    500..=599 => Err(format!("上游或目标站异常 (HTTP {code})")),
    _ => Ok(()),
  }
}

pub async fn test_account_proxy(target_url: &str, raw_proxy: &str) -> Result<ProxyTestResult, String> {
  let proxy_opt = parse_account_proxy(raw_proxy)?;
  let parsed_target = url::Url::parse(target_url.trim())
    .map_err(|_| "目标服务入口地址无效".to_string())?;
  let target_host = parsed_target
    .host_str()
    .filter(|h| !h.is_empty())
    .ok_or_else(|| "目标服务缺少主机名".to_string())?
    .to_string();
  let used_proxy = proxy_opt.is_some();

  let mut builder = new_reqwest_client_builder()
    .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15")
    .connect_timeout(std::time::Duration::from_secs(4))
    .timeout(std::time::Duration::from_secs(6))
    .pool_max_idle_per_host(1)
    .redirect(reqwest::redirect::Policy::none());

  if let Some(ref proxy_url) = proxy_opt {
    let effective = crate::proxy_bridge::resolve_local_http_proxy(proxy_url)?;
    let proxy = reqwest::Proxy::all(effective.as_str())
      .map_err(|e| format!("构造代理客户端失败: {e}"))?;
    builder = builder.proxy(proxy);
  }

  let client = builder
    .build()
    .map_err(|e| format!("初始化测速客户端失败: {e}"))?;

  let send_probe = |use_get: bool| {
    if use_get {
      client
        .get(parsed_target.clone())
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
    } else {
      client.head(parsed_target.clone()).send()
    }
  };

  let mut use_get = false;
  let start = std::time::Instant::now();
  let mut res = send_probe(false).await;
  if let Ok(ref resp) = res {
    let st = resp.status();
    if st == reqwest::StatusCode::METHOD_NOT_ALLOWED || st == reqwest::StatusCode::NOT_IMPLEMENTED {
      use_get = true;
      let retry_start = std::time::Instant::now();
      let retry_res = send_probe(true).await;
      let cold_ms = retry_start.elapsed().as_millis() as u64;
      res = retry_res;
      return finish_two_phase_probe(
        res,
        cold_ms,
        use_get,
        &send_probe,
        target_host,
        used_proxy,
      )
      .await;
    }
  }
  let cold_ms = start.elapsed().as_millis() as u64;
  finish_two_phase_probe(
    res,
    cold_ms,
    use_get,
    &send_probe,
    target_host,
    used_proxy,
  )
  .await
}

async fn finish_two_phase_probe<F, Fut>(
  cold_res: Result<reqwest::Response, reqwest::Error>,
  cold_ms: u64,
  use_get: bool,
  send_probe: &F,
  target_host: String,
  used_proxy: bool,
) -> Result<ProxyTestResult, String>
where
  F: Fn(bool) -> Fut,
  Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
  let prefix = if used_proxy { "代理连通" } else { "系统网络连通" };
  let err_prefix = if used_proxy { "代理不可用" } else { "连接失败" };

  let resp = match cold_res {
    Ok(r) => r,
    Err(err) => {
      let reason = if err.is_timeout() {
        "连接超时".to_string()
      } else if err.is_connect() {
        if used_proxy {
          "无法连接到代理或代理握手失败".to_string()
        } else {
          "无法连接到目标服务器".to_string()
        }
      } else {
        format!("请求失败: {err}")
      };
      return Ok(ProxyTestResult {
        ok: false,
        latency_ms: cold_ms,
        status_code: None,
        target_host,
        used_proxy,
        message: format!("{err_prefix}（{reason}，耗时 {cold_ms} ms）"),
        exit_ip: None,
        exit_location: None,
        route_label: None,
      });
    }
  };

  let code = resp.status().as_u16();
  let mut resp = resp;
  if !use_get {
    let _ = resp.bytes().await;
  } else {
    let mut drained = 0usize;
    while drained < 65_536 {
      match resp.chunk().await {
        Ok(Some(chunk)) => drained += chunk.len(),
        _ => break,
      }
    }
  }

  if let Err(reason) = classify_proxy_probe_status(code) {
    return Ok(ProxyTestResult {
      ok: false,
      latency_ms: cold_ms,
      status_code: Some(code),
      target_host,
      used_proxy,
      message: format!("{err_prefix} · {reason}（耗时 {cold_ms} ms）"),
      exit_ip: None,
      exit_location: None,
      route_label: None,
    });
  }

  let warm_start = std::time::Instant::now();
  let warm_res = send_probe(use_get).await;
  let warm_ms = warm_start.elapsed().as_millis() as u64;

  if let Ok(warm_resp) = warm_res {
    let warm_code = warm_resp.status().as_u16();
    if !use_get {
      let _ = warm_resp.bytes().await;
    } else {
      drop(warm_resp);
    }
    if classify_proxy_probe_status(warm_code).is_ok() {
      let latency_ms = warm_ms.max(1);
      return Ok(ProxyTestResult {
        ok: true,
        latency_ms,
        status_code: Some(warm_code),
        target_host: target_host.clone(),
        used_proxy,
        message: format!(
          "{prefix} · {target_host} · 延迟 {latency_ms}ms（首连 {cold_ms}ms · HTTP {warm_code}）"
        ),
        exit_ip: None,
        exit_location: None,
        route_label: None,
      });
    }
  }

  let latency_ms = cold_ms.max(1);
  Ok(ProxyTestResult {
    ok: true,
    latency_ms,
    status_code: Some(code),
    target_host: target_host.clone(),
    used_proxy,
    message: format!("{prefix} · {target_host} · 首连 {latency_ms}ms (HTTP {code})"),
    exit_ip: None,
    exit_location: None,
    route_label: None,
  })
}

const PROXY_LATENCY_PROBE_PRIMARY: &str = "http://www.gstatic.com/generate_204";
const PROXY_LATENCY_PROBE_FALLBACK: &str = "http://cp.cloudflare.com/generate_204";

async fn probe_generate_204(
  client: &reqwest::Client,
  url: &str,
  used_proxy: bool,
) -> (ProxyTestResult, bool) {
  let prefix = if used_proxy { "代理连通" } else { "系统网络连通" };
  let err_prefix = if used_proxy { "代理不可用" } else { "连接失败" };
  let target_host = url::Url::parse(url)
    .ok()
    .and_then(|u| u.host_str().map(str::to_string))
    .unwrap_or_else(|| "generate_204".to_string());

  let start = std::time::Instant::now();
  let cold_res = client.get(url).send().await;
  let cold_ms = start.elapsed().as_millis() as u64;

  let resp = match cold_res {
    Ok(r) => r,
    Err(err) => {
      let should_fallback = err.is_timeout() || (err.is_connect() && cold_ms >= 300);
      let reason = if err.is_timeout() {
        "连接超时".to_string()
      } else if err.is_connect() {
        if used_proxy {
          "无法连接到代理或代理握手失败".to_string()
        } else {
          "无法连接到测速服务器".to_string()
        }
      } else {
        format!("请求失败: {err}")
      };
      return (
        ProxyTestResult {
          ok: false,
          latency_ms: cold_ms,
          status_code: None,
          target_host,
          used_proxy,
          message: format!("{err_prefix}（{reason}，耗时 {cold_ms} ms）"),
          exit_ip: None,
          exit_location: None,
          route_label: None,
        },
        should_fallback,
      );
    }
  };

  let code = resp.status().as_u16();
  let _ = resp.bytes().await;
  if let Err(reason) = classify_proxy_probe_status(code) {
    let should_fallback = code != 407;
    return (
      ProxyTestResult {
        ok: false,
        latency_ms: cold_ms,
        status_code: Some(code),
        target_host,
        used_proxy,
        message: format!("{err_prefix} · {reason}（耗时 {cold_ms} ms）"),
        exit_ip: None,
        exit_location: None,
        route_label: None,
      },
      should_fallback,
    );
  }

  let warm_start = std::time::Instant::now();
  let warm_res = client.get(url).send().await;
  let warm_ms = warm_start.elapsed().as_millis() as u64;

  if let Ok(warm_resp) = warm_res {
    let warm_code = warm_resp.status().as_u16();
    let _ = warm_resp.bytes().await;
    if classify_proxy_probe_status(warm_code).is_ok() {
      let latency_ms = warm_ms.max(1);
      return (
        ProxyTestResult {
          ok: true,
          latency_ms,
          status_code: Some(warm_code),
          target_host,
          used_proxy,
          message: format!("{prefix} · 延迟 {latency_ms}ms（首连 {cold_ms}ms）"),
          exit_ip: None,
          exit_location: None,
          route_label: None,
        },
        false,
      );
    }
  }

  let latency_ms = cold_ms.max(1);
  (
    ProxyTestResult {
      ok: true,
      latency_ms,
      status_code: Some(code),
      target_host,
      used_proxy,
      message: format!("{prefix} · 首连 {latency_ms}ms (HTTP {code})"),
      exit_ip: None,
      exit_location: None,
      route_label: None,
    },
    false,
  )
}

pub async fn test_proxy_node_latency(raw_proxy: &str) -> Result<ProxyTestResult, String> {
  let proxy_opt = parse_account_proxy(raw_proxy)?;
  let used_proxy = proxy_opt.is_some();

  let mut builder = new_reqwest_client_builder()
    .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15")
    .connect_timeout(std::time::Duration::from_secs(3))
    .timeout(std::time::Duration::from_secs(5))
    .pool_max_idle_per_host(1)
    .redirect(reqwest::redirect::Policy::none());

  if let Some(ref proxy_url) = proxy_opt {
    let effective = crate::proxy_bridge::resolve_local_http_proxy(proxy_url)?;
    let proxy = reqwest::Proxy::all(effective.as_str())
      .map_err(|e| format!("构造代理客户端失败: {e}"))?;
    builder = builder.proxy(proxy);
  }

  let client = builder
    .build()
    .map_err(|e| format!("初始化测速客户端失败: {e}"))?;

  let (primary_res, should_fallback) =
    probe_generate_204(&client, PROXY_LATENCY_PROBE_PRIMARY, used_proxy).await;
  if primary_res.ok || !should_fallback {
    return Ok(primary_res);
  }

  let (fallback_res, _) =
    probe_generate_204(&client, PROXY_LATENCY_PROBE_FALLBACK, used_proxy).await;
  Ok(fallback_res)
}

pub async fn probe_proxy_exit_ip(raw_proxy: &str) -> Option<(String, Option<String>)> {
  let proxy_opt = parse_account_proxy(raw_proxy).ok()?;
  let mut builder = new_reqwest_client_builder()
    .user_agent("curl/8.7.1")
    .connect_timeout(std::time::Duration::from_secs(3))
    .timeout(std::time::Duration::from_millis(3500))
    .redirect(reqwest::redirect::Policy::none());
  if let Some(ref proxy_url) = proxy_opt {
    let effective = crate::proxy_bridge::resolve_local_http_proxy(proxy_url).ok()?;
    let proxy = reqwest::Proxy::all(effective.as_str()).ok()?;
    builder = builder.proxy(proxy);
  }
  let client = builder.build().ok()?;

  if let Ok(resp) = client.get("https://ipinfo.io/json").send().await {
    if resp.status().is_success() {
      if let Ok(val) = resp.json::<serde_json::Value>().await {
        if let Some(ip) = val.get("ip").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
          let country = val.get("country").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
          let city = val.get("city").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
          let loc = match (country.is_empty(), city.is_empty()) {
            (false, false) => Some(format!("{country} · {city}")),
            (false, true) => Some(country.to_string()),
            (true, false) => Some(city.to_string()),
            (true, true) => None,
          };
          return Some((ip.to_string(), loc));
        }
      }
    }
  }

  let mut fallback_builder = new_reqwest_client_builder()
    .user_agent("curl/8.7.1")
    .connect_timeout(std::time::Duration::from_secs(3))
    .timeout(std::time::Duration::from_secs(3))
    .redirect(reqwest::redirect::Policy::none());
  if let Some(ref proxy_url) = proxy_opt {
    let effective = crate::proxy_bridge::resolve_local_http_proxy(proxy_url).ok()?;
    let proxy = reqwest::Proxy::all(effective.as_str()).ok()?;
    fallback_builder = fallback_builder.proxy(proxy);
  }
  let fallback_client = fallback_builder.build().ok()?;
  if let Ok(resp) = fallback_client.get("https://api.ipify.org?format=json").send().await {
    if resp.status().is_success() {
      if let Ok(val) = resp.json::<serde_json::Value>().await {
        if let Some(ip) = val.get("ip").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
          return Some((ip.to_string(), None));
        }
      }
    }
  }
  None
}

#[cfg(mobile)]
pub use tauri_plugin_account_session as mobile;

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(target_os = "macos")]
  #[test]
  fn chromium_executable_is_derived_from_bundle() {
    let bundle = std::path::Path::new("/Applications/Google Chrome.app");
    assert_eq!(
      chromium_executable_in(bundle, "Google Chrome"),
      std::path::PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    );
    // 每个受支持的 Chromium 系 App，用 App 名就能推出可执行文件名。
    for (path, name) in CUE_CHROMIUM_APPS {
      let exe = chromium_executable_in(std::path::Path::new(path), name);
      assert_eq!(
        exe.file_name().unwrap().to_string_lossy(),
        *name,
        "{name} 的可执行文件名应与 App 名一致"
      );
      assert!(exe.starts_with(path), "{name} 的可执行文件必须在 bundle 内");
    }
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn isolated_browser_rejects_non_chromium_apps() {
    // Safari 不认 --user-data-dir，必须在开进程之前就拒绝，不能静默退回默认浏览器。
    let err = open_isolated_browser("https://cue.im/login", "uuid-x", Some("Safari"))
      .expect_err("Safari 必须被拒绝");
    assert!(err.contains("Safari"), "错误信息要指明是哪个 App: {err}");
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn isolated_browser_survives_unknown_browser_name() {
    let err = open_isolated_browser("https://cue.im/login", "uuid-x", Some("不存在的浏览器"))
      .expect_err("未知浏览器必须报错");
    assert!(err.contains("不支持独立实例"), "实际: {err}");
  }

  #[test]
  fn parse_and_format_account_proxy_rules() {
    assert_eq!(parse_account_proxy("   "), Ok(None));

    if !SUPPORTS_ACCOUNT_PROXY {
      assert!(parse_account_proxy("http://127.0.0.1:7890").is_err());
      return;
    }

    let ipv4 = parse_account_proxy("  HTTP://127.0.0.1:7890/ ").unwrap().unwrap();
    assert_eq!(format_account_proxy(&ipv4), "http://127.0.0.1:7890");

    let ipv6 = parse_account_proxy("http://[::1]:10808").unwrap().unwrap();
    assert_eq!(format_account_proxy(&ipv6), "http://[::1]:10808");

    let domain = parse_account_proxy("http://proxy_1.example-host.local:80").unwrap().unwrap();
    assert_eq!(format_account_proxy(&domain), "http://proxy_1.example-host.local:80");

    let socks = parse_account_proxy("socks5://127.0.0.1:1080").unwrap().unwrap();
    assert_eq!(format_account_proxy(&socks), "socks5://127.0.0.1:1080");

    let socks_auth = parse_account_proxy("socks5h://alice:p%40ss@127.0.0.1:1080").unwrap().unwrap();
    assert_eq!(format_account_proxy(&socks_auth), "socks5://alice:p%40ss@127.0.0.1:1080");

    let http_auth = parse_account_proxy("http://user:pass@127.0.0.1:7890").unwrap().unwrap();
    assert_eq!(format_account_proxy(&http_auth), "http://user:pass@127.0.0.1:7890");
    let https_local = parse_account_proxy("HTTPS://127.0.0.1:7890/").unwrap().unwrap();
    assert_eq!(format_account_proxy(&https_local), "https://127.0.0.1:7890");
    let https_auth = parse_account_proxy("https://user:pass@proxy.example.com:8443").unwrap().unwrap();
    assert_eq!(format_account_proxy(&https_auth), "https://user:pass@proxy.example.com:8443");
    let bare_auth = parse_account_proxy("zezzxzdwzr:ipimrwmowemqy@202.68.187.94:8022")
      .unwrap()
      .unwrap();
    assert_eq!(
      format_account_proxy(&bare_auth),
      "http://zezzxzdwzr:ipimrwmowemqy@202.68.187.94:8022"
    );
    let bare_host_port = parse_account_proxy("202.68.187.94:8022").unwrap().unwrap();
    assert_eq!(format_account_proxy(&bare_host_port), "http://202.68.187.94:8022");
    let bare_ipv6 = parse_account_proxy("[::1]:7890").unwrap().unwrap();
    assert_eq!(format_account_proxy(&bare_ipv6), "http://[::1]:7890");
    let bare_colon4 = parse_account_proxy("202.68.187.94:8022:zezzxzdwzr:ipimrwmowemqy")
      .unwrap()
      .unwrap();
    assert_eq!(
      format_account_proxy(&bare_colon4),
      "http://zezzxzdwzr:ipimrwmowemqy@202.68.187.94:8022"
    );
    let socket5_typo = parse_account_proxy("socket5://zezzxzdwzr:ipimrwmowemqy@202.68.187.94:8022")
      .unwrap()
      .unwrap();
    assert_eq!(
      format_account_proxy(&socket5_typo),
      "socks5://zezzxzdwzr:ipimrwmowemqy@202.68.187.94:8022"
    );
    let socks_short = parse_account_proxy("socks://127.0.0.1:1080").unwrap().unwrap();
    assert_eq!(format_account_proxy(&socks_short), "socks5://127.0.0.1:1080");

    let resin_tpl = parse_account_proxy("http://{account}:tok@127.0.0.1:2260").unwrap().unwrap();
    let formatted_tpl = format_account_proxy(&resin_tpl);
    assert_eq!(formatted_tpl, "http://{account}:tok@127.0.0.1:2260");
    assert_eq!(
      resolve_proxy_url_template(&formatted_tpl, "muse", "550e8400-e29b-41d4-a716-446655440000", Some("主力号 A")),
      "http://muse.550e8400:tok@127.0.0.1:2260"
    );
    assert_eq!(
      resolve_proxy_url_template(
        "socks5://{provider}.{short_uuid}:tok@127.0.0.1:2260",
        "hark",
        "1234abcd-0000-0000-0000-000000000000",
        Some("test_01"),
      ),
      "socks5://hark.1234abcd:tok@127.0.0.1:2260"
    );
    assert!(proxy_url_has_account_template(
      "socks5://user-session-%7Bsession%7D:pass@us.novproxy.io:1000"
    ));
    assert!(proxy_url_has_rand_template(
      "socks5://user-session-%7Brand%7D:pass@us.novproxy.io:1000"
    ));
    assert_eq!(
      resolve_proxy_url_template_with_session(
        "socks5://qwkx-session-{session}:pass@us.novproxy.io:1000",
        "muse",
        "550e8400-e29b-41d4-a716-446655440000",
        None,
        None,
        false,
      ),
      "socks5://qwkx-session-550e8400:pass@us.novproxy.io:1000"
    );
    assert_eq!(
      resolve_proxy_url_template_with_session(
        "socks5://qwkx-session-{session}:pass@us.novproxy.io:1000",
        "muse",
        "550e8400-e29b-41d4-a716-446655440000",
        None,
        Some("AbCd-9988"),
        false,
      ),
      "socks5://qwkx-session-abcd9988:pass@us.novproxy.io:1000"
    );
    let rand_kept = resolve_proxy_url_template_with_session(
      "socks5://qwkx-session-{rand}:pass@us.novproxy.io:1000",
      "muse",
      "550e8400-e29b-41d4-a716-446655440000",
      None,
      None,
      false,
    );
    assert_eq!(rand_kept, "socks5://qwkx-session-{rand}:pass@us.novproxy.io:1000");
    let rand_expanded = resolve_proxy_url_template_with_session(
      "socks5://qwkx-session-{rand}:pass@us.novproxy.io:1000",
      "muse",
      "550e8400-e29b-41d4-a716-446655440000",
      None,
      None,
      true,
    );
    assert!(!rand_expanded.contains("{rand}"));

    for invalid in [
      "http://127.0.0.1",
      "http://127.0.0.1/",
      "http://127.0.0.1:",
      "http://[::1]",
      "http://[::1]/",
      "http://127.0.0.1:0",
      "ftp://127.0.0.1:7890",
      "http://127.0.0.1:7890/path",
      "http://127.0.0.1:7890?a=1",
      "http://127.0.0.1:7890#frag",
      "http://127.0.0.1: 7890",
      "http://proxy!bad.local:7890",
    ] {
      assert!(parse_account_proxy(invalid).is_err(), "expected error for {invalid}");
    }
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn macos_http_connect_proxy_and_nav_error_filter() {
    for raw in [
      "http://127.0.0.1:7890",
      "http://[::1]:10808",
      "http://proxy.internal:80",
    ] {
      let url = parse_account_proxy(raw).unwrap().unwrap();
      assert!(create_http_connect_proxy(&url).is_ok(), "failed for {raw}");
    }

    assert!(!should_fail_macos_navigation("NSURLErrorDomain", -999));
    assert!(!should_fail_macos_navigation("WebKitErrorDomain", 102));
    assert!(should_fail_macos_navigation("NSURLErrorDomain", -1004));
    assert!(should_fail_macos_navigation("NSURLErrorDomain", -1012));
    assert!(should_fail_macos_navigation("NSPOSIXErrorDomain", 61));
    assert!(should_fail_macos_navigation("WebKitErrorDomain", 101));
  }

  #[cfg(windows)]
  #[test]
  fn windows_proxy_args_and_error_matching() {
    let url80 = parse_account_proxy("http://proxy.local:80").unwrap().unwrap();
    let args80 = windows_proxy_browser_args(&url80);
    assert!(args80.contains("--proxy-server=http://proxy.local:80"));
    assert!(args80.contains("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
    assert!(args80.contains("--autoplay-policy=no-user-gesture-required"));

    let ipv6 = parse_account_proxy("http://[::1]:7890").unwrap().unwrap();
    assert!(windows_proxy_browser_args(&ipv6).contains("--proxy-server=http://[::1]:7890"));

    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_STATE};
    let in_use_err = tauri::Error::Runtime(tauri_runtime::Error::CreateWebview(Box::new(
      wry::Error::WebView2Error(webview2_com::Error::from(ERROR_INVALID_STATE.to_hresult())),
    )));
    assert!(windows_webview_options_in_use(&in_use_err));

    let other_err = tauri::Error::Runtime(tauri_runtime::Error::CreateWebview(Box::new(
      wry::Error::WebView2Error(webview2_com::Error::from(ERROR_ACCESS_DENIED.to_hresult())),
    )));
    assert!(!windows_webview_options_in_use(&other_err));
  }

  #[test]
  fn summarize_cookie_expiry_prioritizes_auth_cookies_and_ignores_noise() {
    let now = 1_700_000_000_000;

    // 1. Filters expired and noise cookies; picks max among httpOnly+auth tier.
    let cookies = vec![
      CookieMeta {
        name: "_ga".to_string(),
        http_only: false,
        session_only: false,
        expires_at_ms: Some(now + 100_000_000),
      },
      CookieMeta {
        name: "cf_clearance".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now + 90_000_000),
      },
      CookieMeta {
        name: "expired_session".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now - 1_000),
      },
      CookieMeta {
        name: "access_token".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now + 3_600_000),
      },
      CookieMeta {
        name: "refresh_token".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now + 30 * 86_400_000),
      },
      CookieMeta {
        name: "ui_state".to_string(),
        http_only: false,
        session_only: false,
        expires_at_ms: Some(now + 365 * 86_400_000),
      },
    ];
    assert_eq!(
      summarize_cookie_expiry(&cookies, now),
      CookieExpirySummary {
        expires_at_ms: Some(now + 30 * 86_400_000),
        session_only: false,
      }
    );

    // 2. Falls back to auth without httpOnly before non-auth httpOnly.
    let auth_non_httponly = vec![
      CookieMeta {
        name: "opaque_pref".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now + 10 * 86_400_000),
      },
      CookieMeta {
        name: "c_user".to_string(),
        http_only: false,
        session_only: false,
        expires_at_ms: Some(now + 90 * 86_400_000),
      },
    ];
    assert_eq!(
      summarize_cookie_expiry(&auth_non_httponly, now),
      CookieExpirySummary {
        expires_at_ms: Some(now + 90 * 86_400_000),
        session_only: false,
      }
    );

    // 3. Session-only auth cookies report session_only = true.
    let session_only = vec![
      CookieMeta {
        name: "__Host-next-auth.csrf-token".to_string(),
        http_only: true,
        session_only: false,
        expires_at_ms: Some(now + 86_400_000),
      },
      CookieMeta {
        name: "JSESSIONID".to_string(),
        http_only: true,
        session_only: true,
        expires_at_ms: None,
      },
    ];
    assert_eq!(
      summarize_cookie_expiry(&session_only, now),
      CookieExpirySummary {
        expires_at_ms: None,
        session_only: true,
      }
    );

    // 4. Noise-only returns empty summary.
    let noise_only = vec![CookieMeta {
      name: "__cf_bm".to_string(),
      http_only: true,
      session_only: false,
      expires_at_ms: Some(now + 1_800_000),
    }];
    assert_eq!(
      summarize_cookie_expiry(&noise_only, now),
      CookieExpirySummary::default()
    );
  }

  #[test]
  fn parse_imported_cookies_supports_json_header_netscape_and_filters_domains() {
    let allowed = vec!["muse.ai".to_string(), "meta.com".to_string()];
    let now = 1_700_000_000i64;

    assert!(parse_imported_cookies("   ", "muse.ai", &allowed, now).is_err());

    // 1. JSON array with __Host- normalization, expired skip, and unrelated domain skip
    let json_raw = r#"[
      {"name":"__Host-sess","value":"tok1","domain":".muse.ai","path":"/app","secure":false,"httpOnly":true,"sameSite":"lax","expirationDate":1700086400},
      {"name":"expired_ck","value":"dead","domain":"muse.ai","expirationDate":1699999999},
      {"name":"other_site","value":"bad","domain":"google.com","expirationDate":1700086400}
    ]"#;
    let parsed_json = parse_imported_cookies(json_raw, "muse.ai", &allowed, now).unwrap();
    assert_eq!(parsed_json.len(), 1);
    assert_eq!(parsed_json[0].name, "__Host-sess");
    assert_eq!(parsed_json[0].domain, "muse.ai");
    assert_eq!(parsed_json[0].path, "/");
    assert!(parsed_json[0].secure);
    assert!(parsed_json[0].http_only);
    assert_eq!(parsed_json[0].same_site.as_deref(), Some("lax"));
    assert_eq!(parsed_json[0].max_age_secs, Some(86_400));
    let header_line = imported_cookie_to_set_cookie_header(&parsed_json[0]);
    assert!(header_line.starts_with("__Host-sess=tok1; Path=/"));
    assert!(!header_line.contains("Domain="));

    // 2. HTTP Cookie header string
    let hdr = "Cookie: hatch_sess=abc==; pref=dark";
    let parsed_hdr = parse_imported_cookies(hdr, "muse.ai", &allowed, now).unwrap();
    assert_eq!(parsed_hdr.len(), 2);
    assert_eq!(parsed_hdr[0].name, "hatch_sess");
    assert_eq!(parsed_hdr[0].value, "abc==");
    assert_eq!(parsed_hdr[1].name, "pref");
    assert_eq!(parsed_hdr[1].value, "dark");

    // 3. Netscape cookies.txt (including #HttpOnly_ prefix)
    let netscape = format!(
      "# Netscape HTTP Cookie File\n#HttpOnly_.muse.ai\tTRUE\t/\tTRUE\t{}\thatch_sess\tval123\n.google.com\tTRUE\t/\tTRUE\t{}\tNID\tignored\n",
      now + 3600,
      now + 3600
    );
    let parsed_net = parse_imported_cookies(&netscape, "muse.ai", &allowed, now).unwrap();
    assert_eq!(parsed_net.len(), 1);
    assert_eq!(parsed_net[0].name, "hatch_sess");
    assert_eq!(parsed_net[0].value, "val123");
    assert!(parsed_net[0].http_only);

    // 4. All filtered out -> explicit error
    assert!(parse_imported_cookies(
      r#"[{"name":"SID","value":"x","domain":"google.com"}]"#,
      "muse.ai",
      &allowed,
      now
    )
    .is_err());

    #[cfg(desktop)]
    {
      let tauri_ck = imported_cookie_to_tauri(&parsed_json[0]).unwrap();
      assert_eq!(tauri_ck.name(), "__Host-sess");
      assert_eq!(tauri_ck.value(), "tok1");
    }
  }

  #[test]
  fn extract_identity_hint_from_cookies_handles_urlencoded_jwt_and_filters_noise() {
    let mk = |name: &str, value: &str| ImportedCookieSpec {
      name: name.to_string(),
      value: value.to_string(),
      domain: "muse.ai".to_string(),
      path: "/".to_string(),
      secure: true,
      http_only: true,
      same_site: Some("lax".to_string()),
      max_age_secs: Some(3600),
    };

    assert_eq!(
      extract_identity_hint_from_cookies(&[
        mk("sys", "noreply%40muse.ai"),
        mk("login_hint", "User.Name%40Gmail.com"),
      ]),
      Some("user.name@gmail.com".to_string())
    );

    // Base64URL JWT payload {"email":"alice@example.org","sub":"123"} -> eyJlbWFpbCI6ImFsaWNlQGV4YW1wbGUub3JnIiwic3ViIjoiMTIzIn0
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJlbWFpbCI6ImFsaWNlQGV4YW1wbGUub3JnIiwic3ViIjoiMTIzIn0.sig";
    assert_eq!(
      extract_identity_hint_from_cookies(&[mk("id_token", jwt)]),
      Some("alice@example.org".to_string())
    );

    // System / placeholder emails only -> None
    assert_eq!(
      extract_identity_hint_from_cookies(&[
        mk("a", "support@muse.ai"),
        mk("b", "test@example.com"),
      ]),
      None
    );
  }

  #[cfg(desktop)]
  #[test]
  fn parse_hark_callback_request_supports_get_post_and_options() {
    let (pre, _) = parse_hark_callback_request("OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    assert!(pre);

    let (pre2, p_get) = parse_hark_callback_request(
      "GET /callback?code=c_123&nonce=pkce.abc&region=us HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .unwrap();
    assert!(!pre2);
    assert_eq!(p_get.code.as_deref(), Some("c_123"));
    assert_eq!(p_get.nonce.as_deref(), Some("pkce.abc"));
    assert_eq!(p_get.region.as_deref(), Some("us"));

    let (pre3, p_post) = parse_hark_callback_request(
      "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\r\n{\"code\":\"c_456\",\"nonce\":\"pkce.def\",\"hark_region\":\"eu\"}",
    )
    .unwrap();
    assert!(!pre3);
    assert_eq!(p_post.code.as_deref(), Some("c_456"));
    assert_eq!(p_post.nonce.as_deref(), Some("pkce.def"));
    assert_eq!(p_post.region.as_deref(), Some("eu"));
  }

  #[test]
  fn classify_proxy_probe_status_rejects_blocked_and_gateway_errors() {
    for ok_code in [200, 204, 206, 301, 302, 401, 404] {
      assert!(classify_proxy_probe_status(ok_code).is_ok(), "expected {ok_code} ok");
    }
    for bad_code in [403, 407, 429, 451, 500, 502, 503, 504] {
      assert!(classify_proxy_probe_status(bad_code).is_err(), "expected {bad_code} err");
    }
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn cue_relay_paths_are_built_under_app_data_dir() {
    let dir = std::path::Path::new("/tmp/cue-app-data");
    let app = cue_relay_app_path(dir);
    assert_eq!(app, dir.join("cue-relay").join("user.app"));
    assert_eq!(cue_relay_dir(dir), dir.join("cue-relay"));
    assert_eq!(cue_relay_plist_path(&app), app.join("Contents/Info.plist"));
    assert_eq!(
      cue_relay_marker_path(&app),
      app.join("Contents/Resources/relay-version")
    );
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn legacy_relay_paths_cover_both_old_locations() {
    let dir = std::path::Path::new("/tmp/cue-app-data");
    let relay_dir = dir.join("cue-relay");
    let paths = legacy_relay_app_paths(dir);

    // 每个遗留名字都要同时覆盖「根目录」与「cue-relay/ 子目录」两个历史位置。
    // 改名前的 relay（叠号.app）在子目录里，只查根目录会漏掉。
    for name in LEGACY_RELAY_APP_NAMES {
      assert!(
        paths.contains(&dir.join(name)),
        "{name} 必须覆盖根目录这一代残留位置"
      );
      assert!(
        paths.contains(&relay_dir.join(name)),
        "{name} 必须覆盖 cue-relay/ 子目录这一代残留位置"
      );
    }
    assert_eq!(paths.len(), LEGACY_RELAY_APP_NAMES.len() * 2);

    // 当前正在使用的 relay 不能被当成遗留项清理掉。
    let names: Vec<String> = paths
      .iter()
      .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
      .collect();
    assert!(!names.iter().any(|n| n == CUE_RELAY_APP_NAME));
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn relay_marker_requires_exact_current_version() {
    assert!(relay_marker_is_current(Some(CUE_RELAY_MARKER)));
    assert!(relay_marker_is_current(Some(" v5\n")));
    assert!(!relay_marker_is_current(Some("v4")), "老 marker 必须触发重建");
    assert!(!relay_marker_is_current(Some("")));
    assert!(!relay_marker_is_current(Some("v5-extra")));
    assert!(!relay_marker_is_current(None), "缺 marker 必须触发重建");
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn plist_url_types_scheme_detection() {
    let with_cuedev = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array><dict>
<key>CFBundleURLName</key><string>Cue Auth Callback</string>
<key>CFBundleURLSchemes</key><array><string>cuedev</string></array>
</dict></array></plist>"#;
    assert!(plist_url_types_declare_scheme(with_cuedev, CUE_RELAY_URL_SCHEME));
    assert!(!plist_url_types_declare_scheme(with_cuedev, "cue"));

    let without_cuedev = r#"<plist version="1.0"><array><dict>
<key>CFBundleURLSchemes</key><array><string>https</string></array>
</dict></array></plist>"#;
    assert!(!plist_url_types_declare_scheme(without_cuedev, CUE_RELAY_URL_SCHEME));
    assert!(!plist_url_types_declare_scheme("", CUE_RELAY_URL_SCHEME));
  }

  fn installed_none(_path: &str) -> bool {
    false
  }

  fn installed_chrome_only(path: &str) -> bool {
    path == "/Applications/Google Chrome.app"
  }

  fn installed_edge_only(path: &str) -> bool {
    path == "/Applications/Microsoft Edge.app"
  }

  #[test]
  fn cue_login_mode_normalizes_known_and_junk_values() {
    assert_eq!(normalize_cue_login_mode(""), DEFAULT_CUE_LOGIN_MODE);
    assert_eq!(normalize_cue_login_mode("   "), DEFAULT_CUE_LOGIN_MODE);
    assert_eq!(normalize_cue_login_mode("  isolated:Microsoft Edge  "), "isolated:Microsoft Edge");
    assert_eq!(normalize_cue_login_mode("browser:Safari"), "browser:Safari");
    assert_eq!(normalize_cue_login_mode("system_default"), "system_default");
    assert_eq!(normalize_cue_login_mode("in_app"), CUE_LOGIN_MODE_IN_APP);
    // 非法值有确定行为：回退到默认，不 panic。
    assert_eq!(normalize_cue_login_mode("chromium"), DEFAULT_CUE_LOGIN_MODE);
    assert_eq!(normalize_cue_login_mode("isolated:"), DEFAULT_CUE_LOGIN_MODE);
    assert_eq!(normalize_cue_login_mode("browser:  "), DEFAULT_CUE_LOGIN_MODE);
  }

  #[test]
  fn cue_login_mode_parses_every_supported_shape() {
    assert_eq!(
      parse_cue_login_mode_with("isolated:Brave Browser", installed_none),
      CueOpenStep::Isolated("Brave Browser".to_string())
    );
    assert_eq!(
      parse_cue_login_mode_with("browser:Microsoft Edge", installed_none),
      CueOpenStep::Named("Microsoft Edge".to_string())
    );
    assert_eq!(
      parse_cue_login_mode_with("system_default", installed_none),
      CueOpenStep::SystemDefault
    );
    // 预留值 in_app：按 isolated:<第一个可用 Chromium 系> 处理。
    assert_eq!(
      parse_cue_login_mode_with("in_app", installed_edge_only),
      CueOpenStep::Isolated("Microsoft Edge".to_string())
    );
    // 一个 Chromium 系都没装时退回默认 App 名，不 panic、不报错。
    assert_eq!(
      parse_cue_login_mode_with("in_app", installed_none),
      CueOpenStep::Isolated(DEFAULT_CUE_CHROMIUM_APP.to_string())
    );
    // 未知值同样有确定行为。
    assert_eq!(
      parse_cue_login_mode_with("whatever", installed_none),
      CueOpenStep::Isolated(DEFAULT_CUE_CHROMIUM_APP.to_string())
    );
    // 空值等于默认值。
    assert_eq!(
      parse_cue_login_mode_with("", installed_chrome_only),
      CueOpenStep::Isolated(DEFAULT_CUE_CHROMIUM_APP.to_string())
    );
  }

  #[test]
  fn cue_login_options_keep_missing_browsers_and_always_offer_system_default() {
    let options = cue_browser_options_with(installed_chrome_only);
    assert_eq!(options.len(), CUE_CHROMIUM_APPS.len() * 2 + CUE_BROWSER_ONLY_APPS.len() + 1);
    let chrome_isolated = options
      .iter()
      .find(|o| o.id == "isolated:Google Chrome")
      .expect("必须列出 Chrome 隔离实例");
    assert!(chrome_isolated.available);
    let edge = options
      .iter()
      .find(|o| o.id == "isolated:Microsoft Edge")
      .expect("未安装的浏览器也要返回");
    assert!(!edge.available, "未安装时 available 必须为 false");
    let safari = options
      .iter()
      .find(|o| o.id == "browser:Safari")
      .expect("Safari 只出 browser: 选项");
    assert!(!safari.available);
    assert!(
      !options.iter().any(|o| o.id == "isolated:Safari"),
      "Safari 不支持 --user-data-dir，不能出 isolated 选项"
    );
    let system_default = options.last().expect("末尾必须有兜底项");
    assert_eq!(system_default.id, CUE_LOGIN_MODE_SYSTEM_DEFAULT);
    assert!(system_default.available);
    assert_eq!(
      options
        .iter()
        .filter(|o| o.id == CUE_LOGIN_MODE_SYSTEM_DEFAULT)
        .count(),
      1
    );
  }

  /// 造一个临时 `Application Support` 根目录（每个用例独立，避免相互干扰）。
  fn cue_temp_user_data_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
      "maam-cue-local-state-{tag}-{}",
      uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
  }

  /// 在临时根目录下写入某个浏览器的 `Local State`。
  fn write_cue_local_state(root: &std::path::Path, relative: &str, body: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent).expect("创建 Local State 目录");
    }
    std::fs::write(&path, body).expect("写入 Local State");
  }

  const CHROME_LOCAL_STATE_RELATIVE: &str = "Google/Chrome/Local State";

  #[test]
  fn cue_logged_in_reads_user_name_from_local_state() {
    let root = cue_temp_user_data_root("user-name");
    write_cue_local_state(
      &root,
      CHROME_LOCAL_STATE_RELATIVE,
      r#"{
        "profile": {
          "info_cache": {
            "Default": {
              "user_name": "m1876xxxx@gmail.com",
              "gaia_name": "Mister M"
            }
          }
        }
      }"#,
    );
    assert_eq!(
      cue_logged_in_for_app_in(&root, "Google Chrome").as_deref(),
      Some("m1876xxxx@gmail.com")
    );
    // system_default 退化成「已安装的 Chromium 系里第一个读到的账号」。
    assert_eq!(
      cue_logged_in_for_mode_in(Some(&root), &installed_chrome_only, CUE_LOGIN_MODE_SYSTEM_DEFAULT)
        .as_deref(),
      Some("m1876xxxx@gmail.com")
    );
    let _ = std::fs::remove_dir_all(&root);
  }

  #[test]
  fn cue_logged_in_falls_back_to_gaia_name() {
    let root = cue_temp_user_data_root("gaia-name");
    write_cue_local_state(
      &root,
      CHROME_LOCAL_STATE_RELATIVE,
      r#"{
        "profile": {
          "info_cache": {
            "Profile 1": { "user_name": "   " },
            "Profile 2": { "gaia_name": "Second Person" }
          }
        }
      }"#,
    );
    assert_eq!(
      cue_logged_in_for_app_in(&root, "Google Chrome").as_deref(),
      Some("Second Person")
    );
    let _ = std::fs::remove_dir_all(&root);
  }

  #[test]
  fn cue_logged_in_returns_none_for_missing_or_broken_local_state() {
    let root = cue_temp_user_data_root("broken");
    // 文件不存在：None，不 panic。
    assert_eq!(cue_logged_in_for_app_in(&root, "Google Chrome"), None);
    // JSON 非法：None，不 panic。
    write_cue_local_state(&root, CHROME_LOCAL_STATE_RELATIVE, "{ not json");
    assert_eq!(cue_logged_in_for_app_in(&root, "Google Chrome"), None);
    // 结构对但没有 info_cache：None。
    write_cue_local_state(&root, CHROME_LOCAL_STATE_RELATIVE, r#"{"profile":{}}"#);
    assert_eq!(cue_logged_in_for_app_in(&root, "Google Chrome"), None);
    // 表里没有的 App（Safari / Arc 之外的未知名）一律 None。
    assert_eq!(cue_logged_in_for_app_in(&root, "Safari"), None);
    // 根目录为 None 时不做任何 IO，直接 None。
    assert_eq!(
      cue_logged_in_for_mode_in(None, &installed_chrome_only, "browser:Google Chrome"),
      None
    );
    let _ = std::fs::remove_dir_all(&root);
  }

  #[test]
  fn cue_isolated_options_never_report_logged_in_state() {
    let root = cue_temp_user_data_root("isolated");
    write_cue_local_state(
      &root,
      CHROME_LOCAL_STATE_RELATIVE,
      r#"{"profile":{"info_cache":{"Default":{"user_name":"someone@gmail.com"}}}}"#,
    );
    let options = cue_browser_options_with_root(installed_chrome_only, Some(&root));
    let isolated: Vec<_> = options
      .iter()
      .filter(|o| o.id.starts_with("isolated:"))
      .collect();
    assert!(!isolated.is_empty());
    for option in isolated {
      assert_eq!(
        option.logged_in_as, None,
        "{} 是全新配置，logged_in_as 必须恒为 None",
        option.id
      );
    }
    let chrome_browser = options
      .iter()
      .find(|o| o.id == "browser:Google Chrome")
      .expect("必须列出 browser:Google Chrome");
    assert_eq!(
      chrome_browser.logged_in_as.as_deref(),
      Some("someone@gmail.com")
    );
    // 未安装的浏览器读不到也不报错。
    let edge_browser = options
      .iter()
      .find(|o| o.id == "browser:Microsoft Edge")
      .expect("未安装的浏览器也要返回");
    assert_eq!(edge_browser.logged_in_as, None);
    let _ = std::fs::remove_dir_all(&root);
  }

  #[test]
  fn cue_open_steps_follow_fallback_chain() {
    // 首选可用：只降级到系统默认浏览器。
    assert_eq!(
      cue_open_steps_with("isolated:Google Chrome", installed_chrome_only),
      vec![
        CueOpenStep::Isolated("Google Chrome".to_string()),
        CueOpenStep::SystemDefault
      ]
    );
    // 首选不可用：用户选择 → 第一个可用 Chromium 系 → 系统默认。
    assert_eq!(
      cue_open_steps_with("isolated:Google Chrome", installed_edge_only),
      vec![
        CueOpenStep::Isolated("Google Chrome".to_string()),
        CueOpenStep::Isolated("Microsoft Edge".to_string()),
        CueOpenStep::SystemDefault
      ]
    );
    // browser: 选择同样走兜底链，且 Safari 不会进 Chromium 隔离候选。
    assert_eq!(
      cue_open_steps_with("browser:Safari", installed_edge_only),
      vec![
        CueOpenStep::Named("Safari".to_string()),
        CueOpenStep::Isolated("Microsoft Edge".to_string()),
        CueOpenStep::SystemDefault
      ]
    );
    // system_default 不再叠加任何兜底。
    assert_eq!(
      cue_open_steps_with("system_default", installed_edge_only),
      vec![CueOpenStep::SystemDefault]
    );
    // 一个 Chromium 系都没装：只剩用户选择 + 系统默认。
    assert_eq!(
      cue_open_steps_with("browser:Safari", installed_none),
      vec![
        CueOpenStep::Named("Safari".to_string()),
        CueOpenStep::SystemDefault
      ]
    );
  }

  #[test]
  fn cue_open_report_notice_only_mentions_fallback() {
    let primary = CueOpenReport {
      mode: "isolated:Google Chrome".to_string(),
      label: CueOpenStep::Isolated("Google Chrome".to_string()).label(),
      fell_back: false,
    };
    assert_eq!(primary.fallback_notice(), None);
    let degraded = CueOpenReport {
      mode: "system_default".to_string(),
      label: CueOpenStep::SystemDefault.label(),
      fell_back: true,
    };
    assert_eq!(
      degraded.fallback_notice().as_deref(),
      Some("已用 系统默认浏览器 打开登录页（你选的方式不可用）")
    );
  }

  fn build_binarycookies_fixture(pages: &[Vec<(&str, &str, &str, &str, u32, f64)>]) -> Vec<u8> {
    let mut encoded_pages = Vec::with_capacity(pages.len());
    for page_cookies in pages {
      let mut page = Vec::new();
      page.extend_from_slice(&[0x00, 0x00, 0x01, 0x00]);
      page.extend_from_slice(&(page_cookies.len() as u32).to_le_bytes());
      let header_len = 8 + page_cookies.len() * 4;
      let mut records = Vec::new();
      let mut offsets = Vec::with_capacity(page_cookies.len());
      for &(domain, name, path, value, flags, exp_cf) in page_cookies {
        let off = header_len + records.len();
        offsets.push(off as u32);
        let mut rec = vec![0u8; 56];
        let uo = rec.len() as u32;
        rec.extend_from_slice(domain.as_bytes());
        rec.push(0);
        let no = rec.len() as u32;
        rec.extend_from_slice(name.as_bytes());
        rec.push(0);
        let po = rec.len() as u32;
        rec.extend_from_slice(path.as_bytes());
        rec.push(0);
        let vo = rec.len() as u32;
        rec.extend_from_slice(value.as_bytes());
        rec.push(0);
        let size = rec.len() as u32;
        rec[0..4].copy_from_slice(&size.to_le_bytes());
        rec[8..12].copy_from_slice(&flags.to_le_bytes());
        rec[16..20].copy_from_slice(&uo.to_le_bytes());
        rec[20..24].copy_from_slice(&no.to_le_bytes());
        rec[24..28].copy_from_slice(&po.to_le_bytes());
        rec[28..32].copy_from_slice(&vo.to_le_bytes());
        rec[40..48].copy_from_slice(&exp_cf.to_le_bytes());
        records.extend_from_slice(&rec);
      }
      for off in offsets {
        page.extend_from_slice(&off.to_le_bytes());
      }
      page.extend_from_slice(&records);
      encoded_pages.push(page);
    }
    let mut out = Vec::from(&b"cook"[..]);
    out.extend_from_slice(&(encoded_pages.len() as u32).to_be_bytes());
    for p in &encoded_pages {
      out.extend_from_slice(&(p.len() as u32).to_be_bytes());
    }
    for p in encoded_pages {
      out.extend_from_slice(&p);
    }
    out.extend_from_slice(&[0u8; 8]);
    out
  }

  #[test]
  fn parse_and_filter_macos_binarycookies_covers_muse_and_expiry() {
    // 2030-01-01T00:00:00Z in CFAbsoluteTime (~29 years after 2001-01-01)
    let future_cf = 915_148_800.0_f64;
    let expired_cf = 100_000_000.0_f64;
    let now_ms = 1_800_000_000_000_u64;
    let raw = build_binarycookies_fixture(&[
      vec![
        (".muse.ai", "hatch_sess", "/", "sess_val", 0x420d, future_cf),
        ("muse.ai", "__Host-hatch_one_tap", "/", "tap_val", 0x423d, future_cf + 60.0),
        (".muse.ai", "old_tok", "/", "stale", 0x420d, expired_cf),
      ],
      vec![
        ("muse.ai", "chat_scoped", "/chat", "scoped_v", 0x4209, 0.0),
        (".facebook.com", "datr", "/", "fb_val", 0x4215, future_cf),
      ],
    ]);

    let records = parse_macos_binarycookies(&raw).expect("valid binarycookies");
    assert_eq!(records.len(), 5);
    assert!(records[0].secure && records[0].http_only);
    assert!(records[3].session_only && records[3].expires_at_ms.is_none());

    let muse_url = url::Url::parse("https://muse.ai/").unwrap();
    let (hdr_root, summary_root) = filter_macos_cookies_for_url(&records, &muse_url, now_ms).unwrap();
    assert!(hdr_root.contains("hatch_sess=sess_val"));
    assert!(hdr_root.contains("__Host-hatch_one_tap=tap_val"));
    assert!(!hdr_root.contains("old_tok"));
    assert!(!hdr_root.contains("chat_scoped"));
    assert!(!hdr_root.contains("fb_val"));
    assert!(!summary_root.session_only);
    assert!(summary_root.expires_at_ms.unwrap() > now_ms);

    let muse_chat_url = url::Url::parse("https://muse.ai/chat/123").unwrap();
    let (hdr_chat, _) = filter_macos_cookies_for_url(&records, &muse_chat_url, now_ms).unwrap();
    assert!(hdr_chat.starts_with("chat_scoped=scoped_v; "));

    let specs = filter_macos_cookie_specs_for_hosts(
      &records,
      &["muse.ai".to_string()],
      now_ms,
    );
    assert_eq!(specs.len(), 3);
    assert!(specs.iter().all(|s| s.domain.contains("muse.ai")));

    // 畸形与截断数据必须安全报错，不能 panic
    assert!(parse_macos_binarycookies(b"nope").is_err());
    assert!(parse_macos_binarycookies(&raw[..16]).is_err());
  }
}
