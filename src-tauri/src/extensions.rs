//! 扩展系统桩实现（移植自上游 v0.9.2 的 extensions.rs）。
//!
//! 上游通过 `has_local_extensions` 编译开关接入闭源 Pro 扩展模块；
//! 开源版本走 stub 分支，仅保留协议层需要的最小接口，
//! 保证上游协议代码（Muse studio 手动审批判定等）可以直接复用。

/// 判断某个审批请求是否属于 Studio 手动审批（需要用户在界面确认）。
/// 开源版本没有本地扩展，一律返回 false（即走自动审批流程）。
#[cfg_attr(not(has_local_extensions), allow(dead_code))]
pub fn is_studio_manual_approval(approval_id: &str, session_id: Option<&str>) -> bool {
  #[cfg(has_local_extensions)]
  {
    local::studio::is_manual_approval(approval_id, session_id)
  }
  #[cfg(not(has_local_extensions))]
  {
    let _ = (approval_id, session_id);
    false
  }
}

/// 自建同步服务是否允许远程指令控制电脑。
#[cfg_attr(not(has_local_extensions), allow(dead_code))]
pub fn is_remote_control_sync_allowed(sync_url: &str) -> bool {
  #[cfg(has_local_extensions)]
  {
    local::remote_control::is_official_sync_server(sync_url)
  }
  #[cfg(not(has_local_extensions))]
  {
    let _ = sync_url;
    false
  }
}

/// 校验远程指令控制电脑的访问权限。
#[cfg_attr(not(has_local_extensions), allow(dead_code))]
pub async fn verify_remote_control_sync_access(
  app: &tauri::AppHandle,
  sync_url: &str,
) -> Result<(), String> {
  #[cfg(has_local_extensions)]
  {
    local::remote_control::verify_access(app, sync_url).await
  }
  #[cfg(not(has_local_extensions))]
  {
    let _ = (app, sync_url);
    Err("开源版与自建同步服务不支持远程指令控制电脑，仅支持同步账号、Cookie、代理池与聊天记录".to_string())
  }
}
