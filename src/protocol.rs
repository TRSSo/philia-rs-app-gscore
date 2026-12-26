use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{GscoreConfig, GscoreMode};

/// Maximum WebSocket frame/message size matching GsCore's `max_size = 2**25` (32 MiB).
pub const GSCORE_MAX_WS_SIZE: usize = 32 * 1024 * 1024;

/// Single message segment in the GsCore WebSocket wire protocol.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GsMessage {
  #[serde(rename = "type")]
  pub kind: Option<String>,
  pub data: Option<Value>,
}

impl GsMessage {
  pub fn new(kind: impl Into<String>, data: Value) -> Self {
    Self {
      kind: Some(kind.into()),
      data: Some(data),
    }
  }
}

/// Inbound event frame sent from Philia adapter to GsCore.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GsMessageReceive {
  pub bot_id: String,
  pub bot_self_id: String,
  pub msg_id: String,
  pub user_type: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub group_id: Option<String>,
  pub user_id: String,
  #[serde(default)]
  pub sender: BTreeMap<String, Value>,
  pub user_pm: u8,
  #[serde(default)]
  pub content: Vec<GsMessage>,
}

/// Outbound frame sent from GsCore to Philia adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GsMessageSend {
  pub bot_id: String,
  pub bot_self_id: String,
  pub msg_id: String,
  #[serde(default)]
  pub target_type: Option<String>,
  #[serde(default)]
  pub target_id: Option<String>,
  #[serde(default)]
  pub content: Option<Vec<GsMessage>>,
  #[serde(default)]
  pub echo: Option<String>,
}

/// Upstream GsCore button definition (preserves upstream typo `permisson` with alias).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GsButton {
  #[serde(default)]
  pub text: String,
  #[serde(default)]
  pub data: String,
  #[serde(default)]
  pub pressed_text: Option<String>,
  #[serde(default)]
  pub style: i32,
  #[serde(default = "default_button_action")]
  pub action: i32,
  #[serde(default, alias = "permission")]
  pub permisson: i32,
  #[serde(default)]
  pub specify_role_ids: Vec<String>,
  #[serde(default)]
  pub specify_user_ids: Vec<String>,
  #[serde(default)]
  pub unsupport_tips: String,
}

fn default_button_action() -> i32 {
  2
}

/// Builds the GsCore WebSocket endpoint URL according to `mode`.
pub fn build_ws_url(cfg: &GscoreConfig) -> String {
  let token = cfg
    .ws_token
    .as_deref()
    .map(str::trim)
    .filter(|t| !t.is_empty());

  if cfg.mode == GscoreMode::External
    && let Some(raw_url) = cfg
      .ws_url
      .as_deref()
      .map(str::trim)
      .filter(|u| !u.is_empty())
  {
    return append_token_query(raw_url, token);
  }

  let host = cfg.connect_host();
  let formatted_host = if host.contains(':') && !host.starts_with('[') {
    format!("[{host}]")
  } else {
    host.to_string()
  };
  let base = format!(
    "ws://{formatted_host}:{}/ws/{}",
    cfg.port,
    cfg.ws_bot_id.trim()
  );
  append_token_query(&base, token)
}

fn append_token_query(url: &str, token: Option<&str>) -> String {
  let Some(tok) = token else {
    return url.to_string();
  };
  if url.contains("token=") {
    return url.to_string();
  }
  let sep = if url.contains('?') { '&' } else { '?' };
  format!("{url}{sep}token={tok}")
}

/// Redacts `token=...` query parameter values for safe logging and error reporting.
pub fn redact_url_token(input: &str) -> String {
  let Some(idx) = input.find("token=") else {
    return input.to_string();
  };
  let value_start = idx + "token=".len();
  let rest = &input[value_start..];
  let end_offset = rest
    .find(['&', '#', ' ', '\n', '\r', '"', '\''])
    .unwrap_or(rest.len());
  let mut out = String::with_capacity(input.len());
  out.push_str(&input[..value_start]);
  out.push_str("***");
  out.push_str(&redact_url_token(&rest[end_offset..]));
  out
}
