use std::path::PathBuf;
use std::sync::Arc;

use philia_plugin::{PermissionLevel, PluginBuilder, PluginDef, resolve_permission_level};
use philia_protocol::MessageSegment;
use regex::Regex;

use crate::config::{GscoreConfig, GscoreMode};
use crate::supervisor::{
  GsCoreSupervisor, PRESET_PLUGINS, install_gscore_plugin, list_installed_plugins,
  update_gscore_plugin,
};
use crate::ws_session::GsCoreBridge;

#[derive(Clone)]
pub struct AdminState {
  pub cfg: GscoreConfig,
  pub gscore_dir: PathBuf,
  pub bridge: Arc<GsCoreBridge>,
  pub supervisor: Option<Arc<GsCoreSupervisor>>,
}

fn is_admin_or_owner(event: &philia_protocol::PhiliaEvent, cfg: &GscoreConfig) -> bool {
  if cfg.masters.iter().any(|m| m.trim() == event.user.id)
    || cfg.superusers.iter().any(|s| s.trim() == event.user.id)
  {
    return true;
  }
  matches!(
    resolve_permission_level(event),
    PermissionLevel::Owner | PermissionLevel::Admin
  )
}

/// Built-in `GsCore 管理` plugin restricted to `Admin` / `Owner` (or configured masters/superusers).
pub fn admin_plugin(state: AdminState) -> PluginDef {
  let gscore_re = Regex::new(r"(?i)^gscore(?:\s+(.+))?$").expect("valid gscore regex");

  PluginBuilder::new(
    "GsCore 管理",
    "提供 /gscore status|restart|plugins|install|update 管理命令（仅管理员/群主可用）。",
  )
  .priority(-50)
  .command_regex(gscore_re, None, move |ctx, caps| {
    let st = state.clone();
    async move {
      if !is_admin_or_owner(&ctx.event, &st.cfg) {
        ctx
          .reply(vec![MessageSegment::text(
            "权限不足：仅管理员或群主可执行 /gscore 命令。",
          )])
          .await?;
        return Ok(());
      }

      let raw_args = caps
        .get(1)
        .and_then(|v| v.as_deref())
        .unwrap_or("status")
        .trim();
      let mut parts = raw_args.split_whitespace();
      let sub = parts.next().unwrap_or("status").to_ascii_lowercase();
      let arg = parts.next();

      let text = match sub.as_str() {
        "status" => {
          let snap = st.bridge.snapshot();
          let installed = list_installed_plugins(&st.gscore_dir);
          let mut lines = vec![
            format!("模式: {}", st.cfg.mode.as_str()),
            format!(
              "WS 状态: {}",
              if snap.connected {
                "已连接"
              } else {
                "未连接"
              }
            ),
            format!("WS 地址: {}", snap.ws_url_redacted),
            format!(
              "帧统计: 出站={} 入站={} 重连={} 回执={} 丢弃={}",
              snap.outbound_frames,
              snap.inbound_frames,
              snap.reconnect_count,
              snap.echo_receipts,
              snap.dropped_events
            ),
          ];
          if let Some(ref sup) = st.supervisor {
            let s = sup.snapshot().await;
            lines.push(format!(
              "托管进程: {} (PID: {:?}, 熔断: {}, 上次退出码: {:?})",
              if s.running { "运行中" } else { "未运行" },
              s.pid,
              s.crash_loop_tripped,
              s.last_exit_code
            ));
          }
          lines.push(format!(
            "已安装 GsCore 插件 ({}): {}",
            installed.len(),
            if installed.is_empty() {
              "无".to_string()
            } else {
              installed.join(", ")
            }
          ));
          lines.join("\n")
        }
        "restart" => match st.cfg.mode {
          GscoreMode::Managed => {
            if let Some(ref sup) = st.supervisor {
              sup.request_restart();
              "已触发托管 GsCore 进程重启。".to_string()
            } else {
              st.bridge.request_reconnect();
              "托管监督器未启用，已触发 WS 重连。".to_string()
            }
          }
          GscoreMode::External => {
            st.bridge.request_reconnect();
            "已触发外部 GsCore WebSocket 重连。".to_string()
          }
        },
        "plugins" => {
          let installed = list_installed_plugins(&st.gscore_dir);
          format!(
            "已安装插件 ({}): {}\n内置预设 ({}): {}",
            installed.len(),
            if installed.is_empty() {
              "无".to_string()
            } else {
              installed.join(", ")
            },
            PRESET_PLUGINS.len(),
            PRESET_PLUGINS.join(", ")
          )
        }
        "install" => {
          let Some(target) = arg else {
            ctx
              .reply(vec![MessageSegment::text(
                "用法: /gscore install <插件名或Git URL>",
              )])
              .await?;
            return Ok(());
          };
          match install_gscore_plugin(&st.gscore_dir, target, &st.cfg).await {
            Ok(name) => format!("已安装 GsCore 插件: {name}（请执行 /gscore restart 生效）"),
            Err(err) => format!("安装失败: {err}"),
          }
        }
        "update" => match update_gscore_plugin(&st.gscore_dir, arg, &st.cfg).await {
          Ok(list) => {
            if list.is_empty() {
              "没有需要更新的 GsCore 插件。".to_string()
            } else {
              format!("已更新插件: {}", list.join(", "))
            }
          }
          Err(err) => format!("更新失败: {err}"),
        },
        _ => "用法: /gscore <status|restart|plugins|install <name_or_url>|update [name|all]>"
          .to_string(),
      };

      ctx.reply(vec![MessageSegment::text(text)]).await?;
      Ok(())
    }
  })
  .build()
}
