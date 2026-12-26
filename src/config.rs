use std::path::{Component, Path, PathBuf};

use philia_plugin::CommandConfig;
use philia_project::{
  ConfigSchemaProvider, LoggerConfig, ManagerConfig, PhiliaOptionItem, PhiliaRpcConfig,
  PhiliaRpcPath, PhiliaRpcRole, PhiliaRpcType, PhiliaSchemaExt, PhiliaWidgetKind, ProjectKind,
  SchemaBuilder, command_config_schema, field_readonly_name, field_ulid_id, logger_config_schema,
  philia_rpc_schema, with_x_philia,
};
use philia_util::{PhiliaError, Result, new_ulid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_GSCORE_HOST: &str = "127.0.0.1";
pub const DEFAULT_GSCORE_PORT: u16 = 8765;
pub const DEFAULT_GSCORE_WS_BOT_ID: &str = "philia";
pub const DEFAULT_GSCORE_BOT_ID: &str = "onebot";
pub const DEFAULT_GSCORE_DIR: &str = "gsuid_core";
pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 90;
pub const DEFAULT_UV_BIN: &str = "uv";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum GscoreMode {
  #[default]
  External,
  Managed,
}

impl GscoreMode {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::External => "external",
      Self::Managed => "managed",
    }
  }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RenderMode {
  #[default]
  TextFallback,
  Native,
}

impl RenderMode {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::TextFallback => "text_fallback",
      Self::Native => "native",
    }
  }
}

/// GsCore integration settings stored under `gscore:` in `config.yml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GscoreConfig {
  #[serde(default)]
  pub mode: GscoreMode,
  /// Full WebSocket URL override for `external` mode (e.g. `ws://127.0.0.1:8765/ws/philia`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ws_url: Option<String>,
  /// Bind/connect host for GsCore (default `127.0.0.1`).
  #[serde(default = "default_host")]
  pub host: String,
  /// Bind/connect port for GsCore (default `8765`).
  #[serde(default = "default_port")]
  pub port: u16,
  /// Path segment used in `/ws/{ws_bot_id}` (default `philia`).
  #[serde(default = "default_ws_bot_id")]
  pub ws_bot_id: String,
  /// Optional WebSocket authentication token appended as `?token=...`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ws_token: Option<String>,
  /// Logical `bot_id` field sent inside `MessageReceive` (e.g. `onebot`, `qqgroup`, `philia`).
  #[serde(default = "default_bot_id")]
  pub bot_id: String,
  /// Master user IDs mapped to GsCore `user_pm = 0`.
  #[serde(default)]
  pub masters: Vec<String>,
  /// Superuser IDs mapped to GsCore `user_pm = 1`.
  #[serde(default)]
  pub superusers: Vec<String>,
  /// How GsCore `markdown` segments are forwarded to Philia.
  #[serde(default)]
  pub markdown_mode: RenderMode,
  /// How GsCore `buttons` segments are forwarded to Philia.
  #[serde(default)]
  pub button_mode: RenderMode,
  /// Managed GsCore directory relative to the project instance directory (or absolute).
  #[serde(default = "default_gscore_dir")]
  pub gscore_dir: String,
  /// Git repository source preset (`github`, `cnb`, `gitcode`, `gitee`) or full `https://...` URL.
  #[serde(default = "default_git_source")]
  pub git_source: String,
  /// PyPI mirror preset (`official`, `aliyun`, `tuna`, `tencent`, `ustc`) or custom URL.
  #[serde(default = "default_pypi_index")]
  pub pypi_index: String,
  /// `uv` executable name or path.
  #[serde(default = "default_uv_bin")]
  pub uv_bin: String,
  /// Optional custom command override (e.g. Python script/venv) for managed supervision.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub python_cmd: Option<String>,
  /// Automatically clone & run `uv sync --no-dev` if `gscore_dir` is missing in `managed` mode.
  #[serde(default = "default_true")]
  pub auto_install: bool,
  /// Allow GsCore automatic Playwright browser download (`GSUID_PLAYWRIGHT_AUTOINSTALL`).
  #[serde(default)]
  pub playwright_autoinstall: bool,
  /// Health check polling timeout in seconds during managed startup.
  #[serde(default = "default_startup_timeout")]
  pub startup_timeout_secs: u64,
  /// Optional list of GsCore plugin names or Git URLs to preload before starting.
  #[serde(default)]
  pub preload_plugins: Vec<String>,
}

fn default_host() -> String {
  DEFAULT_GSCORE_HOST.to_string()
}

fn default_port() -> u16 {
  DEFAULT_GSCORE_PORT
}

fn default_ws_bot_id() -> String {
  DEFAULT_GSCORE_WS_BOT_ID.to_string()
}

fn default_bot_id() -> String {
  DEFAULT_GSCORE_BOT_ID.to_string()
}

fn default_gscore_dir() -> String {
  DEFAULT_GSCORE_DIR.to_string()
}

fn default_git_source() -> String {
  "github".to_string()
}

fn default_pypi_index() -> String {
  "official".to_string()
}

fn default_uv_bin() -> String {
  DEFAULT_UV_BIN.to_string()
}

fn default_true() -> bool {
  true
}

fn default_startup_timeout() -> u64 {
  DEFAULT_STARTUP_TIMEOUT_SECS
}

impl Default for GscoreConfig {
  fn default() -> Self {
    Self {
      mode: GscoreMode::External,
      ws_url: None,
      host: default_host(),
      port: default_port(),
      ws_bot_id: default_ws_bot_id(),
      ws_token: None,
      bot_id: default_bot_id(),
      masters: Vec::new(),
      superusers: Vec::new(),
      markdown_mode: RenderMode::TextFallback,
      button_mode: RenderMode::TextFallback,
      gscore_dir: default_gscore_dir(),
      git_source: default_git_source(),
      pypi_index: default_pypi_index(),
      uv_bin: default_uv_bin(),
      python_cmd: None,
      auto_install: true,
      playwright_autoinstall: false,
      startup_timeout_secs: DEFAULT_STARTUP_TIMEOUT_SECS,
      preload_plugins: Vec::new(),
    }
  }
}

impl GscoreConfig {
  /// Returns the loopback-safe host for local client connections/health polling.
  pub fn connect_host(&self) -> &str {
    let h = self.host.trim();
    if h.is_empty() || h == "0.0.0.0" || h.eq_ignore_ascii_case("all") {
      "127.0.0.1"
    } else {
      h
    }
  }

  /// Resolves `gscore_dir` relative to `base_dir` unless absolute, rejecting `..` traversal.
  pub fn resolve_gscore_dir(&self, base_dir: &Path) -> Result<PathBuf> {
    let raw = self.gscore_dir.trim();
    if raw.is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.gscore_dir must not be empty",
      ));
    }
    let path = Path::new(raw);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.gscore_dir must not contain '..' path traversal",
      ));
    }
    if path.is_absolute() {
      Ok(path.to_path_buf())
    } else {
      Ok(base_dir.join(path))
    }
  }

  pub fn verify(&self) -> Result<()> {
    if self.port == 0 {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.port must be between 1 and 65535",
      ));
    }
    if self.ws_bot_id.trim().is_empty()
      || self.ws_bot_id.contains('/')
      || self.ws_bot_id.contains('?')
    {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.ws_bot_id must be a non-empty URL path segment",
      ));
    }
    if self.bot_id.trim().is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.bot_id must not be empty",
      ));
    }
    if let Some(ref url) = self.ws_url {
      let trimmed = url.trim();
      if !trimmed.is_empty() && !trimmed.starts_with("ws://") && !trimmed.starts_with("wss://") {
        return Err(PhiliaError::new(
          "TypeError",
          "gscore.ws_url must start with ws:// or wss://",
        ));
      }
    }
    if self.gscore_dir.trim().is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.gscore_dir must not be empty",
      ));
    }
    let gpath = Path::new(self.gscore_dir.trim());
    if gpath
      .components()
      .any(|c| matches!(c, Component::ParentDir))
    {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.gscore_dir must not contain '..' path traversal",
      ));
    }
    if self.startup_timeout_secs == 0 {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.startup_timeout_secs must be >= 1",
      ));
    }
    if self.uv_bin.trim().is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "gscore.uv_bin must not be empty",
      ));
    }
    Ok(())
  }
}

/// Application project configuration compatible with `Project/App/<name>/config.yml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppProjectConfig {
  #[serde(default = "new_ulid")]
  pub id: String,
  pub name: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub plugin: Option<String>,
  #[serde(default)]
  pub command: CommandConfig,
  #[serde(default)]
  pub gscore: GscoreConfig,
  pub philia: PhiliaRpcConfig,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub logger: Option<LoggerConfig>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub manager: Option<ManagerConfig>,
}

impl AppProjectConfig {
  pub fn default_template(
    name: impl Into<String>,
    rpc_type: PhiliaRpcType,
    role: PhiliaRpcRole,
    target: &str,
  ) -> Result<Self> {
    let name = name.into();
    let trimmed_target = target.trim();
    let path = match (rpc_type, role) {
      (PhiliaRpcType::Socket, PhiliaRpcRole::Server) => {
        Some(PhiliaRpcPath::Single(trimmed_target.to_string()))
      }
      (PhiliaRpcType::WebSocket | PhiliaRpcType::Http, PhiliaRpcRole::Server) => {
        let port: u16 = trimmed_target.parse().map_err(|_| {
          PhiliaError::new(
            "TypeError",
            format!("server port must be a valid u16 integer, got '{trimmed_target}'"),
          )
        })?;
        Some(PhiliaRpcPath::Port(port))
      }
      (_, PhiliaRpcRole::Client) => {
        let list: Vec<String> = trimmed_target
          .split(',')
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .map(ToString::to_string)
          .collect();
        Some(PhiliaRpcPath::List(list))
      }
    };

    let cfg = Self {
      id: new_ulid(),
      name,
      plugin: None,
      command: CommandConfig::default(),
      gscore: GscoreConfig::default(),
      philia: PhiliaRpcConfig {
        name: "Philia".to_string(),
        rpc_type,
        role,
        path,
        opts: None,
        logger: None,
        http: None,
      },
      logger: None,
      manager: None,
    };
    cfg.verify()?;
    Ok(cfg)
  }

  pub fn verify(&self) -> Result<()> {
    if self.id.trim().is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "project id must not be empty",
      ));
    }
    if self.name.trim().is_empty() {
      return Err(PhiliaError::new(
        "TypeError",
        "project name must not be empty",
      ));
    }
    if self.philia.rpc_type == PhiliaRpcType::Http && self.philia.role == PhiliaRpcRole::Server {
      return Err(PhiliaError::new(
        "TypeError",
        "HTTP transport cannot receive bidirectional events as an App Server",
      ));
    }
    self.to_plugin_app_config().verify_config()?;
    self.gscore.verify()?;
    self.philia.verify()?;
    verify_socket_tcp_paths(&self.philia)?;
    if let Some(ref mgr) = self.manager {
      mgr.verify()?;
      verify_socket_tcp_paths(&mgr.philia)?;
    }
    Ok(())
  }

  pub fn from_yaml_str(raw: &str) -> Result<Self> {
    let cfg: Self = serde_yaml_ng::from_str(raw)
      .map_err(|e| PhiliaError::msg(format!("invalid YAML configuration: {e}")))?;
    cfg.verify()?;
    Ok(cfg)
  }

  pub fn load_from_file(path: &Path) -> Result<Self> {
    let raw = std::fs::read_to_string(path)
      .map_err(|e| PhiliaError::msg(format!("failed to read {}: {e}", path.display())))?;
    Self::from_yaml_str(&raw)
  }

  pub fn to_yaml_string(&self) -> Result<String> {
    serde_yaml_ng::to_string(self)
      .map_err(|e| PhiliaError::msg(format!("failed to serialize YAML configuration: {e}")))
  }

  pub fn to_plugin_app_config(&self) -> philia_plugin::PluginAppConfig {
    philia_plugin::PluginAppConfig::new(self.id.clone(), self.name.clone(), self.command.clone())
  }
}

fn verify_socket_tcp_paths(cfg: &PhiliaRpcConfig) -> Result<()> {
  if cfg.rpc_type != PhiliaRpcType::Socket {
    return Ok(());
  }
  match &cfg.path {
    Some(PhiliaRpcPath::Single(s)) => {
      if let Some(rest) = strip_ascii_prefix_ignore_case(s.trim(), "tcp://") {
        philia_util::parse_tcp_address(&format!("tcp://{rest}"))?;
      }
    }
    Some(PhiliaRpcPath::List(list)) => {
      for entry in list {
        if let Some(rest) = strip_ascii_prefix_ignore_case(entry.trim(), "tcp://") {
          philia_util::parse_tcp_address(&format!("tcp://{rest}"))?;
        }
      }
    }
    _ => {}
  }
  Ok(())
}

pub(crate) fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
  if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
    let (head, tail) = s.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
      return Some(tail);
    }
  }
  None
}

fn gscore_config_schema() -> Value {
  let mode_field = with_x_philia(
    json!({
      "type": "string",
      "title": "GsCore 运行模式",
      "enum": ["external", "managed"],
      "default": "external",
    }),
    PhiliaSchemaExt {
      title: Some("GsCore 运行模式".to_string()),
      widget: Some(PhiliaWidgetKind::Select),
      group: Some("GsCore 配置".to_string()),
      order: Some(20),
      prompt: Some("请选择 GsCore 运行模式:".to_string()),
      options: Some(vec![
        PhiliaOptionItem::new("连接外部 GsCore (external)", "external"),
        PhiliaOptionItem::new("托管 GsCore 进程 (managed)", "managed"),
      ]),
      ..Default::default()
    },
  );

  let ws_url_field = json!({
    "title": "GsCore WebSocket 地址",
    "anyOf": [
      { "type": "string" },
      { "type": "null" }
    ],
    "x-philia": {
      "title": "GsCore WebSocket 地址",
      "group": "GsCore 配置",
      "order": 21,
      "variants": [
        {
          "when": [{ "path": "./mode", "equals": "external" }],
          "schema": {
            "type": "string",
            "title": "外部 GsCore WebSocket URL",
            "description": "留空时将根据 host / port / ws_bot_id 自动拼装 ws://host:port/ws/{ws_bot_id}",
            "x-philia": {
              "title": "外部 GsCore WebSocket URL",
              "widget": "text",
              "placeholder": "ws://127.0.0.1:8765/ws/philia",
              "prompt": "请输入 GsCore WebSocket URL (留空按 host/port 自动拼装):",
              "omitIfEmpty": true
            }
          }
        }
      ]
    }
  });

  let host_field = with_x_philia(
    json!({
      "type": "string",
      "title": "GsCore 主机地址",
      "default": DEFAULT_GSCORE_HOST,
    }),
    PhiliaSchemaExt {
      title: Some("GsCore 主机地址".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 配置".to_string()),
      order: Some(22),
      placeholder: Some(DEFAULT_GSCORE_HOST.to_string()),
      prompt: Some("请输入 GsCore 主机地址:".to_string()),
      ..Default::default()
    },
  );

  let port_field = with_x_philia(
    json!({
      "type": "integer",
      "title": "GsCore 端口",
      "minimum": 1,
      "maximum": 65535,
      "default": DEFAULT_GSCORE_PORT,
    }),
    PhiliaSchemaExt {
      title: Some("GsCore 端口".to_string()),
      widget: Some(PhiliaWidgetKind::Port),
      group: Some("GsCore 配置".to_string()),
      order: Some(23),
      prompt: Some("请输入 GsCore 端口:".to_string()),
      ..Default::default()
    },
  );

  let ws_bot_id_field = with_x_philia(
    json!({
      "type": "string",
      "title": "WebSocket Bot 路径标识",
      "default": DEFAULT_GSCORE_WS_BOT_ID,
      "minLength": 1,
    }),
    PhiliaSchemaExt {
      title: Some("WebSocket Bot 路径标识".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 配置".to_string()),
      order: Some(24),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let ws_token_field = with_x_philia(
    json!({
      "type": "string",
      "title": "WebSocket 鉴权 Token",
    }),
    PhiliaSchemaExt {
      title: Some("WebSocket 鉴权 Token".to_string()),
      widget: Some(PhiliaWidgetKind::Password),
      secret: Some(true),
      group: Some("GsCore 配置".to_string()),
      order: Some(25),
      omit_if_empty: Some(true),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let bot_id_field = with_x_philia(
    json!({
      "type": "string",
      "title": "协议端 bot_id",
      "default": DEFAULT_GSCORE_BOT_ID,
      "minLength": 1,
    }),
    PhiliaSchemaExt {
      title: Some("协议端 bot_id".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 配置".to_string()),
      order: Some(26),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let masters_field = with_x_philia(
    json!({
      "type": "array",
      "title": "主人 ID 列表 (user_pm=0)",
      "items": { "type": "string" },
      "default": [],
    }),
    PhiliaSchemaExt {
      title: Some("主人 ID 列表".to_string()),
      widget: Some(PhiliaWidgetKind::Tags),
      group: Some("GsCore 权限与显示".to_string()),
      order: Some(27),
      ..Default::default()
    },
  );

  let superusers_field = with_x_philia(
    json!({
      "type": "array",
      "title": "超级用户 ID 列表 (user_pm=1)",
      "items": { "type": "string" },
      "default": [],
    }),
    PhiliaSchemaExt {
      title: Some("超级用户 ID 列表".to_string()),
      widget: Some(PhiliaWidgetKind::Tags),
      group: Some("GsCore 权限与显示".to_string()),
      order: Some(28),
      ..Default::default()
    },
  );

  let markdown_mode_field = with_x_philia(
    json!({
      "type": "string",
      "title": "Markdown 消息渲染模式",
      "enum": ["text_fallback", "native"],
      "default": "text_fallback",
    }),
    PhiliaSchemaExt {
      title: Some("Markdown 消息渲染模式".to_string()),
      widget: Some(PhiliaWidgetKind::Select),
      group: Some("GsCore 权限与显示".to_string()),
      order: Some(29),
      options: Some(vec![
        PhiliaOptionItem::new("纯文本回退 (text_fallback)", "text_fallback"),
        PhiliaOptionItem::new("原生 Markdown (native)", "native"),
      ]),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let button_mode_field = with_x_philia(
    json!({
      "type": "string",
      "title": "按钮消息渲染模式",
      "enum": ["text_fallback", "native"],
      "default": "text_fallback",
    }),
    PhiliaSchemaExt {
      title: Some("按钮消息渲染模式".to_string()),
      widget: Some(PhiliaWidgetKind::Select),
      group: Some("GsCore 权限与显示".to_string()),
      order: Some(30),
      options: Some(vec![
        PhiliaOptionItem::new("文本提示回退 (text_fallback)", "text_fallback"),
        PhiliaOptionItem::new("原生按钮 (native)", "native"),
      ]),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let gscore_dir_field = with_x_philia(
    json!({
      "type": "string",
      "title": "托管 GsCore 目录",
      "default": DEFAULT_GSCORE_DIR,
    }),
    PhiliaSchemaExt {
      title: Some("托管 GsCore 目录".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(31),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let git_source_field = with_x_philia(
    json!({
      "type": "string",
      "title": "Git 仓库源",
      "default": "github",
    }),
    PhiliaSchemaExt {
      title: Some("Git 仓库源".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(32),
      placeholder: Some("github / cnb / gitcode / gitee 或完整 https:// URL".to_string()),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let pypi_index_field = with_x_philia(
    json!({
      "type": "string",
      "title": "PyPI 镜像源",
      "default": "official",
    }),
    PhiliaSchemaExt {
      title: Some("PyPI 镜像源".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(33),
      placeholder: Some("official / aliyun / tuna / tencent / ustc 或自定义 URL".to_string()),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let uv_bin_field = with_x_philia(
    json!({
      "type": "string",
      "title": "uv 可执行文件路径",
      "default": DEFAULT_UV_BIN,
    }),
    PhiliaSchemaExt {
      title: Some("uv 可执行文件路径".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(34),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let python_cmd_field = with_x_philia(
    json!({
      "type": "string",
      "title": "自定义启动命令 (可选)",
    }),
    PhiliaSchemaExt {
      title: Some("自定义启动命令".to_string()),
      widget: Some(PhiliaWidgetKind::Text),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(35),
      omit_if_empty: Some(true),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let auto_install_field = with_x_philia(
    json!({
      "type": "boolean",
      "title": "启动时自动安装 GsCore",
      "default": true,
    }),
    PhiliaSchemaExt {
      title: Some("启动时自动安装 GsCore".to_string()),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(36),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let playwright_field = with_x_philia(
    json!({
      "type": "boolean",
      "title": "自动安装 Playwright 浏览器",
      "default": false,
    }),
    PhiliaSchemaExt {
      title: Some("自动安装 Playwright 浏览器".to_string()),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(37),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let startup_timeout_field = with_x_philia(
    json!({
      "type": "integer",
      "title": "托管启动健康检查超时 (秒)",
      "minimum": 1,
      "default": DEFAULT_STARTUP_TIMEOUT_SECS,
    }),
    PhiliaSchemaExt {
      title: Some("托管启动健康检查超时 (秒)".to_string()),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(38),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  let preload_plugins_field = with_x_philia(
    json!({
      "type": "array",
      "title": "预加载 GsCore 插件列表",
      "items": { "type": "string" },
      "default": [],
    }),
    PhiliaSchemaExt {
      title: Some("预加载 GsCore 插件列表".to_string()),
      widget: Some(PhiliaWidgetKind::Tags),
      group: Some("GsCore 托管配置".to_string()),
      order: Some(39),
      skip_in_wizard: Some(true),
      ..Default::default()
    },
  );

  SchemaBuilder::nested_object("GsCore 配置")
    .property("mode", true, mode_field)
    .property("ws_url", false, ws_url_field)
    .property("host", false, host_field)
    .property("port", false, port_field)
    .property("ws_bot_id", false, ws_bot_id_field)
    .property("ws_token", false, ws_token_field)
    .property("bot_id", false, bot_id_field)
    .property("masters", false, masters_field)
    .property("superusers", false, superusers_field)
    .property("markdown_mode", false, markdown_mode_field)
    .property("button_mode", false, button_mode_field)
    .property("gscore_dir", false, gscore_dir_field)
    .property("git_source", false, git_source_field)
    .property("pypi_index", false, pypi_index_field)
    .property("uv_bin", false, uv_bin_field)
    .property("python_cmd", false, python_cmd_field)
    .property("auto_install", false, auto_install_field)
    .property("playwright_autoinstall", false, playwright_field)
    .property("startup_timeout_secs", false, startup_timeout_field)
    .property("preload_plugins", false, preload_plugins_field)
    .x_philia(PhiliaSchemaExt {
      title: Some("GsCore 配置".to_string()),
      group: Some("GsCore 配置".to_string()),
      order: Some(20),
      ..Default::default()
    })
    .build()
}

impl ConfigSchemaProvider for AppProjectConfig {
  fn config_schema(default_name: &str) -> Value {
    let title = format!("{default_name} Rust 应用插件配置");
    SchemaBuilder::root_object(title.clone())
      .property("id", true, field_ulid_id())
      .property(
        "name",
        true,
        field_readonly_name(default_name, "应用插件名称"),
      )
      .property(
        "plugin",
        false,
        with_x_philia(
          json!({
            "type": "string",
            "title": "绑定 Rust 插件目录名",
            "default": default_name,
          }),
          PhiliaSchemaExt {
            title: Some("绑定 Rust 插件目录名".to_string()),
            order: Some(3),
            readonly: Some(true),
            skip_in_wizard: Some(true),
            omit_if_empty: Some(true),
            ..Default::default()
          },
        ),
      )
      .property("command", true, command_config_schema())
      .property("gscore", true, gscore_config_schema())
      .property("philia", true, philia_rpc_schema(ProjectKind::Impl, None))
      .property("logger", false, logger_config_schema())
      .x_philia(PhiliaSchemaExt {
        title: Some(title),
        ..Default::default()
      })
      .build()
  }
}
