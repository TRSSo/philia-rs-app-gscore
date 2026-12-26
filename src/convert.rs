use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use philia_protocol::{
  ButtonItem, FileDataKind, FileSegment, ForwardNode, MemberRole, MessageSegment, PhiliaEvent,
  SelfInfo, UserInfo,
};
use philia_util::StringOrList;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::config::{GscoreConfig, RenderMode};
use crate::protocol::{GsButton, GsMessage, GsMessageReceive};

/// Maximum local file size to inline as `base64://` when forwarding to GsCore (16 MiB).
pub const MAX_INLINE_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum nested forward node recursion depth.
pub const MAX_FORWARD_DEPTH: usize = 3;

/// Computes GsCore `user_pm`:
/// `0` = master, `1` = superuser, `2` = group owner, `3` = group admin, `6` = normal user.
pub fn compute_user_pm(event: &PhiliaEvent, cfg: &GscoreConfig) -> u8 {
  let uid = event.user.id.as_str();
  if cfg.masters.iter().any(|m| m.trim() == uid) {
    return 0;
  }
  if cfg.superusers.iter().any(|s| s.trim() == uid) {
    return 1;
  }
  if let Some(ref member) = event.member {
    match member.role {
      Some(MemberRole::Owner) => return 2,
      Some(MemberRole::Admin) => return 3,
      _ => {}
    }
  }
  6
}

fn build_sender_map(event: &PhiliaEvent) -> BTreeMap<String, Value> {
  let mut sender = BTreeMap::new();
  sender.insert("nickname".to_string(), json!(event.user.name));
  let card = event.member.as_ref().map(|m| m.card.as_str()).unwrap_or("");
  sender.insert("card".to_string(), json!(card));

  let mut avatar = event.user.avatar.clone().unwrap_or_default();
  if avatar.trim().is_empty()
    && !event.user.id.is_empty()
    && event.user.id.bytes().all(|b| b.is_ascii_digit())
  {
    avatar = format!("https://q1.qlogo.cn/g?b=qq&nk={}&s=640", event.user.id);
  }
  sender.insert("avatar".to_string(), json!(avatar));

  let role = event
    .member
    .as_ref()
    .and_then(|m| m.role.as_ref())
    .map(|r| match r {
      MemberRole::Owner => "owner",
      MemberRole::Admin => "admin",
      MemberRole::Member => "member",
    })
    .unwrap_or("member");
  sender.insert("role".to_string(), json!(role));

  let title = event
    .member
    .as_ref()
    .and_then(|m| m.title.as_deref())
    .unwrap_or("");
  sender.insert("title".to_string(), json!(title));

  if let Some(ref group) = event.group {
    sender.insert("group_name".to_string(), json!(group.name));
    if let Some(ref icon) = group.avatar
      && !icon.is_empty()
    {
      sender.insert("group_icon".to_string(), json!(icon));
    }
  }
  sender
}

fn file_segment_to_gs_uri(seg: &FileSegment) -> Option<String> {
  match seg.data {
    FileDataKind::Url => seg.url.as_ref().map(|u| {
      let trimmed = u.trim();
      if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        format!("link://{trimmed}")
      } else {
        trimmed.to_string()
      }
    }),
    FileDataKind::Binary => seg.binary.as_ref().map(|b| {
      let trimmed = b.trim();
      if trimmed.starts_with("base64://") {
        trimmed.to_string()
      } else {
        format!("base64://{trimmed}")
      }
    }),
    FileDataKind::Path => seg.path.as_ref().and_then(|p| {
      let trimmed = p.trim();
      let clean = trimmed.strip_prefix("file://").unwrap_or(trimmed);
      let path = Path::new(clean);
      let meta = std::fs::metadata(path).ok()?;
      if meta.len() > MAX_INLINE_FILE_BYTES {
        warn!(path = %clean, size = meta.len(), "local file exceeds 16 MiB inline limit for GsCore");
        return None;
      }
      let bytes = std::fs::read(path).ok()?;
      Some(format!("base64://{}", BASE64.encode(bytes)))
    }),
    FileDataKind::Id => seg.url.as_ref().map(|u| format!("link://{u}")),
  }
}

fn file_segment_to_gs_file_payload(seg: &FileSegment) -> Option<String> {
  let uri = file_segment_to_gs_uri(seg)?;
  let name = if seg.name.trim().is_empty() {
    "file.bin"
  } else {
    seg.name.trim()
  };
  let payload = uri
    .strip_prefix("base64://")
    .or_else(|| uri.strip_prefix("link://"))
    .unwrap_or(&uri);
  Some(format!("{name}|{payload}"))
}

fn philia_segments_to_gs(segments: &[MessageSegment], depth: usize) -> Vec<GsMessage> {
  let mut out = Vec::new();
  for seg in segments {
    match seg {
      MessageSegment::Text { data, .. } => {
        if !data.is_empty() {
          out.push(GsMessage::new("text", json!(data)));
        }
      }
      MessageSegment::Mention { data, id, .. } => {
        let target = if data == "all" {
          "all".to_string()
        } else {
          id.clone().unwrap_or_else(|| data.clone())
        };
        out.push(GsMessage::new("at", json!(target)));
      }
      MessageSegment::Reply { data, .. } => {
        out.push(GsMessage::new("reply", json!(data)));
        out.push(GsMessage::new("reply_id", json!(data)));
      }
      MessageSegment::Image(file) => {
        if let Some(uri) = file_segment_to_gs_uri(file) {
          out.push(GsMessage::new("image", json!(uri)));
        }
      }
      MessageSegment::Voice(file) | MessageSegment::Audio(file) => {
        if let Some(uri) = file_segment_to_gs_uri(file) {
          out.push(GsMessage::new("record", json!(uri)));
        }
      }
      MessageSegment::Video(file) => {
        if let Some(uri) = file_segment_to_gs_uri(file) {
          out.push(GsMessage::new("video", json!(uri)));
        }
      }
      MessageSegment::File(file) => {
        if let Some(payload) = file_segment_to_gs_file_payload(file) {
          out.push(GsMessage::new("file", json!(payload)));
        }
      }
      MessageSegment::Forward { nodes, .. } => {
        if depth >= MAX_FORWARD_DEPTH {
          warn!("skipping forward segment beyond max depth {MAX_FORWARD_DEPTH}");
          continue;
        }
        if let Some(node_list) = nodes {
          let mut gs_nodes = Vec::new();
          for node in node_list {
            let inner = philia_segments_to_gs(&node.message, depth + 1);
            gs_nodes.extend(inner);
          }
          if !gs_nodes.is_empty() {
            out.push(GsMessage::new("node", json!(gs_nodes)));
          }
        }
      }
      MessageSegment::Button { .. }
      | MessageSegment::Extend { .. }
      | MessageSegment::Platform { .. } => {}
    }
  }
  out
}

/// Converts a Philia `message` event into a GsCore `MessageReceive` frame.
pub fn philia_message_to_gs(
  event: &PhiliaEvent,
  self_info: &SelfInfo,
  cfg: &GscoreConfig,
) -> Option<GsMessageReceive> {
  let segments = event.message.as_deref()?;
  let content = philia_segments_to_gs(segments, 0);
  if content.is_empty() {
    return None;
  }

  let (user_type, group_id) = match event.scene.as_str() {
    "group" => (
      "group".to_string(),
      event.group.as_ref().map(|g| g.id.clone()),
    ),
    "channel" => (
      "channel".to_string(),
      event.group.as_ref().map(|g| g.id.clone()),
    ),
    "sub_channel" => (
      "sub_channel".to_string(),
      event.group.as_ref().map(|g| g.id.clone()),
    ),
    _ => ("direct".to_string(), None),
  };

  Some(GsMessageReceive {
    bot_id: cfg.bot_id.clone(),
    bot_self_id: self_info.id.clone(),
    msg_id: event.id.clone(),
    user_type,
    group_id,
    user_id: event.user.id.clone(),
    sender: build_sender_map(event),
    user_pm: compute_user_pm(event, cfg),
    content,
  })
}

/// Converts a Philia `group_poke` or `user_poke` notice event into a GsCore `MessageReceive`.
pub fn philia_poke_to_gs(
  event: &PhiliaEvent,
  self_info: &SelfInfo,
  cfg: &GscoreConfig,
) -> GsMessageReceive {
  let group_id = event.group.as_ref().map(|g| g.id.clone());
  let target_id = event
    .target
    .as_ref()
    .map(|t| t.id.clone())
    .unwrap_or_else(|| self_info.id.clone());
  let user_type = if group_id.is_some() {
    "group".to_string()
  } else {
    "direct".to_string()
  };

  let meta = GsMessage::new(
    "meta-poke",
    json!({
      "user_id": event.user.id,
      "target_id": target_id,
      "group_id": group_id,
    }),
  );

  GsMessageReceive {
    bot_id: cfg.bot_id.clone(),
    bot_self_id: self_info.id.clone(),
    msg_id: event.id.clone(),
    user_type,
    group_id,
    user_id: event.user.id.clone(),
    sender: build_sender_map(event),
    user_pm: compute_user_pm(event, cfg),
    content: vec![meta],
  }
}

/// Outbound action parsed from a GsCore `MessageSend` payload.
#[derive(Debug, Clone)]
pub enum OutboundAction {
  SendMessage {
    scene: String,
    target_id: String,
    segments: Vec<MessageSegment>,
  },
  SendForward {
    scene: String,
    target_id: String,
    nodes: Vec<ForwardNode>,
    fallback_segments: Vec<MessageSegment>,
  },
  BanUser {
    group_id: String,
    user_id: String,
    duration: i64,
  },
  DeleteMessage {
    message_id: String,
  },
}

fn self_user_info(self_info: &SelfInfo) -> UserInfo {
  UserInfo {
    id: self_info.id.clone(),
    name: if self_info.name.is_empty() {
      "GsCore".to_string()
    } else {
      self_info.name.clone()
    },
    avatar: self_info.avatar.clone(),
    remark: None,
    block: None,
    extra: Default::default(),
  }
}

fn parse_media_segment(raw: &str, default_name: &str) -> Option<FileSegment> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return None;
  }
  if let Some(b64) = trimmed.strip_prefix("base64://") {
    return Some(FileSegment::from_binary(default_name, b64));
  }
  if let Some(url) = trimmed.strip_prefix("link://") {
    return Some(FileSegment::from_url(default_name, url));
  }
  if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
    return Some(FileSegment::from_url(default_name, trimmed));
  }
  if let Some(path) = trimmed.strip_prefix("file://") {
    return Some(FileSegment::from_path(default_name, path));
  }
  // Treat bare path-like or base64 strings carefully
  if Path::new(trimmed).exists() {
    return Some(FileSegment::from_path(default_name, trimmed));
  }
  Some(FileSegment::from_url(default_name, trimmed))
}

fn parse_file_payload(raw: &str) -> Option<FileSegment> {
  let (name, payload) = raw.split_once('|').unwrap_or(("file.bin", raw));
  let file_name = if name.trim().is_empty() {
    "file.bin"
  } else {
    name.trim()
  };
  let body = payload.trim();
  if let Some(url) = body.strip_prefix("link://") {
    return Some(FileSegment::from_url(file_name, url));
  }
  if body.starts_with("http://") || body.starts_with("https://") {
    return Some(FileSegment::from_url(file_name, body));
  }
  if let Some(b64) = body.strip_prefix("base64://") {
    return Some(FileSegment::from_binary(file_name, b64));
  }
  if let Some(path) = body.strip_prefix("file://") {
    return Some(FileSegment::from_path(file_name, path));
  }
  Some(FileSegment::from_binary(file_name, body))
}

fn parse_button_rows(data: &Value) -> Vec<Vec<GsButton>> {
  if let Ok(rows) = serde_json::from_value::<Vec<Vec<GsButton>>>(data.clone()) {
    return rows;
  }
  if let Ok(flat) = serde_json::from_value::<Vec<GsButton>>(data.clone()) {
    if flat.is_empty() {
      return Vec::new();
    }
    return vec![flat];
  }
  Vec::new()
}

fn gs_button_to_item(btn: &GsButton) -> ButtonItem {
  let (link, input, send, callback) = match btn.action {
    0 => (Some(btn.data.clone()), None, None, None),
    1 => (None, None, None, Some(btn.data.clone())),
    _ => (None, Some(btn.data.clone()), Some(true), None),
  };
  let permission = match btn.permisson {
    0 => Some(StringOrList::One("owner".to_string())),
    1 => Some(StringOrList::One("admin".to_string())),
    _ => None,
  };
  ButtonItem {
    text: btn.text.clone(),
    clicked_text: btn.pressed_text.clone(),
    permission,
    link,
    input,
    send,
    callback,
    extra: Default::default(),
  }
}

fn format_buttons_text_fallback(rows: &[Vec<GsButton>]) -> String {
  let mut lines = Vec::new();
  for row in rows {
    let parts: Vec<String> = row
      .iter()
      .filter(|b| !b.text.trim().is_empty())
      .map(|b| {
        if b.data.trim().is_empty() {
          format!("[{}]", b.text.trim())
        } else {
          format!("[{}] {}", b.text.trim(), b.data.trim())
        }
      })
      .collect();
    if !parts.is_empty() {
      lines.push(parts.join(" | "));
    }
  }
  lines.join("\n")
}

fn gs_scene_to_philia(target_type: Option<&str>) -> &'static str {
  match target_type.unwrap_or("group") {
    "direct" | "private" | "user" => "user",
    "channel" => "channel",
    "sub_channel" => "sub_channel",
    _ => "group",
  }
}

fn convert_gs_segment_list(
  items: &[GsMessage],
  scene: &str,
  self_info: &SelfInfo,
  cfg: &GscoreConfig,
  depth: usize,
  out_actions: &mut Vec<OutboundAction>,
) -> (Vec<MessageSegment>, Vec<ForwardNode>) {
  let mut segments = Vec::new();
  let mut nodes = Vec::new();

  for item in items {
    let kind = item.kind.as_deref().unwrap_or("");
    let data = item.data.as_ref();

    // Forward GsCore log frames to Philia tracing logs
    if let Some(level) = kind.strip_prefix("log_") {
      let msg = data
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| data.map(|v| v.to_string()))
        .unwrap_or_default();
      match level {
        "WARNING" | "WARN" => warn!(target: "gscore", "{msg}"),
        "ERROR" | "CRITICAL" => error!(target: "gscore", "{msg}"),
        _ => info!(target: "gscore", "{msg}"),
      }
      continue;
    }

    match kind {
      "group" | "image_size" | "" => {
        // Metadata-only segments
      }
      "excute_ban_user" => {
        if let Some(obj) = data.and_then(Value::as_object) {
          let group_id = value_to_string(obj.get("group_id"));
          let user_id = value_to_string(obj.get("user_id"));
          let duration = obj
            .get("duration")
            .and_then(Value::as_i64)
            .or_else(|| obj.get("duration").and_then(Value::as_str)?.parse().ok())
            .unwrap_or(0);
          if !group_id.is_empty() && !user_id.is_empty() {
            out_actions.push(OutboundAction::BanUser {
              group_id,
              user_id,
              duration,
            });
          }
        }
      }
      "excute_delete_message" => {
        let message_id = data
          .and_then(Value::as_object)
          .and_then(|o| o.get("message_id"))
          .map(|v| value_to_string(Some(v)))
          .or_else(|| data.and_then(Value::as_str).map(ToString::to_string))
          .unwrap_or_default();
        if !message_id.is_empty() {
          out_actions.push(OutboundAction::DeleteMessage { message_id });
        }
      }
      "text" => {
        if let Some(s) = data.and_then(Value::as_str) {
          segments.push(MessageSegment::text(s));
        }
      }
      "markdown" => {
        if let Some(s) = data.and_then(Value::as_str) {
          if cfg.markdown_mode == RenderMode::Native {
            segments.push(MessageSegment::Text {
              data: s.to_string(),
              markdown: Some(s.to_string()),
              url: None,
            });
          } else {
            segments.push(MessageSegment::text(s));
          }
        }
      }
      "buttons" => {
        if let Some(val) = data {
          let rows = parse_button_rows(val);
          if !rows.is_empty() {
            if cfg.button_mode == RenderMode::Native {
              let converted: Vec<Vec<ButtonItem>> = rows
                .iter()
                .map(|r| r.iter().map(gs_button_to_item).collect())
                .collect();
              segments.push(MessageSegment::Button { data: converted });
            } else {
              let hint = format_buttons_text_fallback(&rows);
              if !hint.is_empty() {
                segments.push(MessageSegment::text(hint));
              }
            }
          }
        }
      }
      "at" => {
        if scene == "user" {
          continue;
        }
        let target = value_to_string(data);
        if target == "all" {
          segments.push(MessageSegment::mention_all());
        } else if !target.is_empty() {
          segments.push(MessageSegment::mention_user(target, None));
        }
      }
      "reply" => {
        let id = value_to_string(data);
        if !id.is_empty() {
          segments.push(MessageSegment::reply(id, None));
        }
      }
      "image" => {
        if let Some(raw) = data.and_then(Value::as_str)
          && let Some(file) = parse_media_segment(raw, "image.png")
        {
          segments.push(MessageSegment::Image(file));
        }
      }
      "record" => {
        if let Some(raw) = data.and_then(Value::as_str)
          && let Some(file) = parse_media_segment(raw, "voice.amr")
        {
          segments.push(MessageSegment::Voice(file));
        }
      }
      "video" => {
        if let Some(raw) = data.and_then(Value::as_str)
          && let Some(file) = parse_media_segment(raw, "video.mp4")
        {
          segments.push(MessageSegment::Video(file));
        }
      }
      "file" => {
        if let Some(raw) = data.and_then(Value::as_str)
          && let Some(file) = parse_file_payload(raw)
        {
          segments.push(MessageSegment::File(file));
        }
      }
      "node" => {
        if depth >= MAX_FORWARD_DEPTH {
          warn!("truncating nested node segment at max depth {MAX_FORWARD_DEPTH}");
          continue;
        }
        if let Some(arr) = data.and_then(Value::as_array) {
          let user = self_user_info(self_info);
          for child_val in arr {
            if let Ok(child_msg) = serde_json::from_value::<GsMessage>(child_val.clone()) {
              let (child_segs, child_nodes) = convert_gs_segment_list(
                &[child_msg],
                scene,
                self_info,
                cfg,
                depth + 1,
                out_actions,
              );
              if !child_segs.is_empty() {
                nodes.push(ForwardNode {
                  message: child_segs,
                  summary: None,
                  time: None,
                  user: Some(user.clone()),
                  group: None,
                });
              }
              nodes.extend(child_nodes);
            }
          }
        }
      }
      other => {
        warn!(kind = %other, "ignoring unsupported outbound GsCore segment type");
      }
    }
  }

  (segments, nodes)
}

fn value_to_string(v: Option<&Value>) -> String {
  match v {
    Some(Value::String(s)) => s.clone(),
    Some(Value::Number(n)) => n.to_string(),
    Some(Value::Bool(b)) => b.to_string(),
    _ => String::new(),
  }
}

/// Converts a GsCore `MessageSend` frame into executable Philia outbound actions.
pub fn gs_send_to_actions(
  send: &crate::protocol::GsMessageSend,
  self_info: &SelfInfo,
  cfg: &GscoreConfig,
) -> Vec<OutboundAction> {
  let mut actions = Vec::new();
  let Some(ref content) = send.content else {
    return actions;
  };
  let scene = gs_scene_to_philia(send.target_type.as_deref()).to_string();
  let target_id = send.target_id.clone().unwrap_or_default();

  let (segments, nodes) = convert_gs_segment_list(content, &scene, self_info, cfg, 0, &mut actions);

  if !target_id.is_empty() {
    if !nodes.is_empty() {
      let mut fallback = segments.clone();
      for n in &nodes {
        fallback.extend(n.message.clone());
      }
      let mut all_nodes = nodes;
      if !segments.is_empty() {
        all_nodes.insert(
          0,
          ForwardNode {
            message: segments,
            summary: None,
            time: None,
            user: Some(self_user_info(self_info)),
            group: None,
          },
        );
      }
      actions.push(OutboundAction::SendForward {
        scene,
        target_id,
        nodes: all_nodes,
        fallback_segments: fallback,
      });
    } else if !segments.is_empty() {
      actions.push(OutboundAction::SendMessage {
        scene,
        target_id,
        segments,
      });
    }
  }

  actions
}
