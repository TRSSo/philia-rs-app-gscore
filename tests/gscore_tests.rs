use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use philia_plugin::testing::TestHost;
use philia_plugin::{CommandConfig, PluginAppConfig, PluginAppHost};
use philia_project::ConfigSchemaProvider;
use philia_protocol::{
  FileDataKind, FileSegment, ForwardNode, GroupInfo, GroupMemberInfo, MemberRole, MessageSegment,
  PhiliaApi, PhiliaEvent, SelfInfo, SendMsgResponse, UserInfo,
};
use philia_rs_app_gscore::convert::{
  OutboundAction, compute_user_pm, gs_send_to_actions, philia_message_to_gs, philia_poke_to_gs,
};
use philia_rs_app_gscore::plugins::admin::{AdminState, admin_plugin};
use philia_rs_app_gscore::protocol::{
  GsButton, GsMessage, GsMessageReceive, GsMessageSend, build_ws_url, redact_url_token,
};
use philia_rs_app_gscore::supervisor::{
  GsCoreSupervisor, preseed_gscore_config, resolve_gscore_repo_url, resolve_plugin_repo_url,
  resolve_pypi_index_url, split_command_line, validate_plugin_name, wait_for_health,
};
use philia_rs_app_gscore::{AppProjectConfig, GsCoreBridge, GscoreConfig, GscoreMode, RenderMode};
use philia_util::Result;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

fn sample_self_info() -> SelfInfo {
  SelfInfo {
    id: "10001".to_string(),
    name: "TestBot".to_string(),
    avatar: None,
    extra: Default::default(),
  }
}

fn sample_user(id: &str, name: &str) -> UserInfo {
  UserInfo {
    id: id.to_string(),
    name: name.to_string(),
    ..Default::default()
  }
}

fn sample_group(id: &str, name: &str) -> GroupInfo {
  GroupInfo {
    id: id.to_string(),
    name: name.to_string(),
    ..Default::default()
  }
}

fn sample_event(
  scene: &str,
  user_id: &str,
  role: Option<MemberRole>,
  message: Vec<MessageSegment>,
) -> PhiliaEvent {
  PhiliaEvent {
    id: "msg-42".to_string(),
    event_type: "message".to_string(),
    scene: scene.to_string(),
    time: 1_766_000_000,
    user: sample_user(user_id, "Alice"),
    member: (scene == "group").then(|| GroupMemberInfo {
      id: user_id.to_string(),
      name: "Alice".to_string(),
      card: "AliceCard".to_string(),
      title: Some("Traveler".to_string()),
      role,
      ..Default::default()
    }),
    group: (scene == "group").then(|| sample_group("999001", "TestGroup")),
    message: Some(message),
    summary: None,
    is_self: None,
    is_self_target: None,
    message_id: None,
    reason: None,
    state: None,
    target: None,
    operator: None,
    invitor: None,
    file: None,
    reaction: None,
    change: None,
    raw: None,
    seq: None,
  }
}

#[derive(Default)]
struct RecordingApi {
  sent: Mutex<Vec<(String, String, Vec<MessageSegment>)>>,
  multi: Mutex<Vec<(String, String, Vec<ForwardNode>)>>,
  deleted: Mutex<Vec<String>>,
  muted: Mutex<Vec<(String, String, Value)>>,
}

#[async_trait]
impl PhiliaApi for RecordingApi {
  async fn get_self_info(&self, _refresh: bool) -> Result<SelfInfo> {
    Ok(sample_self_info())
  }

  async fn send_msg(
    &self,
    scene: &str,
    id: &str,
    data: Vec<MessageSegment>,
  ) -> Result<SendMsgResponse> {
    self
      .sent
      .lock()
      .unwrap()
      .push((scene.to_string(), id.to_string(), data));
    Ok(SendMsgResponse {
      id: "receipt-101".to_string(),
      time: 1_766_000_001,
      file_id: None,
      raw: None,
    })
  }

  async fn send_multi_msg(
    &self,
    scene: &str,
    id: &str,
    data: Vec<ForwardNode>,
  ) -> Result<Vec<SendMsgResponse>> {
    self
      .multi
      .lock()
      .unwrap()
      .push((scene.to_string(), id.to_string(), data));
    Ok(vec![SendMsgResponse {
      id: "fwd-receipt-202".to_string(),
      time: 1_766_000_002,
      file_id: None,
      raw: None,
    }])
  }

  async fn del_msg(&self, id: &str) -> Result<()> {
    self.deleted.lock().unwrap().push(id.to_string());
    Ok(())
  }

  async fn set_group_member_info(&self, gid: &str, uid: &str, data: Value) -> Result<()> {
    self
      .muted
      .lock()
      .unwrap()
      .push((gid.to_string(), uid.to_string(), data));
    Ok(())
  }
}

#[test]
fn config_validation_and_schema_shape() {
  let schema = AppProjectConfig::config_schema("GsCore");
  assert_eq!(schema["type"], "object");
  let gscore_props = &schema["properties"]["gscore"]["properties"];
  assert_eq!(gscore_props["mode"]["enum"], json!(["external", "managed"]));
  assert!(gscore_props["ws_url"]["x-philia"]["variants"].is_array());

  let bad = GscoreConfig {
    gscore_dir: "../escape".to_string(),
    ..Default::default()
  };
  assert!(bad.verify().is_err());

  let bad_url = GscoreConfig {
    ws_url: Some("http://127.0.0.1:8765".to_string()),
    ..Default::default()
  };
  assert!(bad_url.verify().is_err());

  let managed = GscoreConfig {
    mode: GscoreMode::Managed,
    host: "0.0.0.0".to_string(),
    port: 9999,
    ws_token: Some("secret-tok".to_string()),
    ..Default::default()
  };
  assert_eq!(
    build_ws_url(&managed),
    "ws://127.0.0.1:9999/ws/philia?token=secret-tok"
  );
  assert_eq!(
    redact_url_token("ws://127.0.0.1:9999/ws/philia?token=secret-tok&a=1"),
    "ws://127.0.0.1:9999/ws/philia?token=***&a=1"
  );
}

#[test]
fn repo_and_pypi_resolvers_strict() {
  assert_eq!(
    resolve_gscore_repo_url("github").unwrap(),
    "https://github.com/Genshin-bots/gsuid_core.git"
  );
  assert_eq!(
    resolve_gscore_repo_url("cnb").unwrap(),
    "https://cnb.cool/gscore-mirror/gsuid_core.git"
  );
  assert!(resolve_gscore_repo_url("unknown-source").is_err());

  let (name, url) = resolve_plugin_repo_url("GenshinUID", "gitee").unwrap();
  assert_eq!(name, "GenshinUID");
  assert_eq!(url, "https://gitee.com/KimigaiiWuyi/GenshinUID.git");

  assert!(validate_plugin_name("../evil").is_err());
  assert!(validate_plugin_name("a/b").is_err());
  assert_eq!(
    resolve_pypi_index_url("tuna"),
    "https://pypi.tuna.tsinghua.edu.cn/simple/"
  );

  assert_eq!(
    split_command_line(r#""C:\Users\runner admin\Temp\gscore_tests.exe" --exact test_fn"#),
    vec![
      r"C:\Users\runner admin\Temp\gscore_tests.exe".to_string(),
      "--exact".to_string(),
      "test_fn".to_string(),
    ]
  );
}

#[test]
fn atomic_preseed_preserves_existing_keys_and_string_port() {
  let tmp = std::env::temp_dir().join(format!(
    "gscore-preseed-{}-{}",
    std::process::id(),
    philia_util::new_ulid()
  ));
  let data_dir = tmp.join("data");
  std::fs::create_dir_all(&data_dir).unwrap();
  std::fs::write(
    data_dir.join("config.json"),
    r#"{"REGISTER_CODE":"KEEP-ME","TRUSTED_IPS":["10.0.0.5"]}"#,
  )
  .unwrap();

  let cfg = GscoreConfig {
    host: "0.0.0.0".to_string(),
    port: 8766,
    ws_token: Some("t123".to_string()),
    masters: vec!["111".to_string()],
    superusers: vec!["222".to_string()],
    ..Default::default()
  };

  let out_path = preseed_gscore_config(&tmp, &cfg).unwrap();
  let parsed: Value = serde_json::from_str(&std::fs::read_to_string(out_path).unwrap()).unwrap();
  assert_eq!(parsed["REGISTER_CODE"], "KEEP-ME");
  assert_eq!(parsed["PORT"], "8766");
  assert_eq!(parsed["WS_TOKEN"], "t123");
  assert!(
    parsed["TRUSTED_IPS"]
      .as_array()
      .unwrap()
      .iter()
      .any(|v| v == "10.0.0.5")
  );
  assert!(
    parsed["TRUSTED_IPS"]
      .as_array()
      .unwrap()
      .iter()
      .any(|v| v == "127.0.0.1")
  );
  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bidirectional_segment_and_control_conversion() {
  let mut cfg = GscoreConfig {
    masters: vec!["100".to_string()],
    superusers: vec!["200".to_string()],
    ..Default::default()
  };

  assert_eq!(
    compute_user_pm(
      &sample_event("group", "100", Some(MemberRole::Member), vec![]),
      &cfg
    ),
    0
  );
  assert_eq!(
    compute_user_pm(
      &sample_event("group", "200", Some(MemberRole::Member), vec![]),
      &cfg
    ),
    1
  );
  assert_eq!(
    compute_user_pm(
      &sample_event("group", "300", Some(MemberRole::Owner), vec![]),
      &cfg
    ),
    2
  );
  assert_eq!(
    compute_user_pm(
      &sample_event("group", "400", Some(MemberRole::Admin), vec![]),
      &cfg
    ),
    3
  );
  assert_eq!(
    compute_user_pm(
      &sample_event("group", "500", Some(MemberRole::Member), vec![]),
      &cfg
    ),
    6
  );

  // Inbound message -> MessageReceive
  let ev = sample_event(
    "group",
    "123456",
    Some(MemberRole::Admin),
    vec![
      MessageSegment::reply("prev-9", None),
      MessageSegment::text("gs help"),
      MessageSegment::Image(FileSegment::from_url("a.png", "https://example.com/a.png")),
    ],
  );
  let recv = philia_message_to_gs(&ev, &sample_self_info(), &cfg).unwrap();
  assert_eq!(recv.user_pm, 3);
  assert_eq!(
    recv.sender["avatar"],
    json!("https://q1.qlogo.cn/g?b=qq&nk=123456&s=640")
  );
  assert!(
    recv
      .content
      .iter()
      .any(|m| m.kind.as_deref() == Some("reply"))
  );
  assert!(
    recv
      .content
      .iter()
      .any(|m| m.kind.as_deref() == Some("reply_id"))
  );
  assert!(recv.content.iter().any(|m| {
    m.kind.as_deref() == Some("image")
      && m.data.as_ref().and_then(Value::as_str) == Some("link://https://example.com/a.png")
  }));

  // Poke notice -> meta-poke
  let mut poke_ev = sample_event("group", "123456", None, vec![]);
  poke_ev.event_type = "notice".to_string();
  poke_ev.scene = "group_poke".to_string();
  poke_ev.target = Some(sample_user("10001", "TestBot"));
  let poke_gs = philia_poke_to_gs(&poke_ev, &sample_self_info(), &cfg);
  assert_eq!(poke_gs.content[0].kind.as_deref(), Some("meta-poke"));

  // GsButton typo `permisson` and alias `permission`
  let btn_typo: GsButton =
    serde_json::from_value(json!({"text":"Go","data":"/go","permisson":1})).unwrap();
  let btn_alias: GsButton =
    serde_json::from_value(json!({"text":"Go","data":"/go","permission":0})).unwrap();
  assert_eq!(btn_typo.permisson, 1);
  assert_eq!(btn_alias.permisson, 0);

  // Outbound MessageSend with text_fallback buttons, markdown, file, controls
  let b64 = BASE64.encode(b"hello-file");
  let send = GsMessageSend {
    bot_id: "onebot".to_string(),
    bot_self_id: "10001".to_string(),
    msg_id: "m1".to_string(),
    target_type: Some("group".to_string()),
    target_id: Some("999001".to_string()),
    echo: Some("echo-1".to_string()),
    content: Some(vec![
      GsMessage::new("log_INFO", json!("plugin info")),
      GsMessage::new(
        "excute_ban_user",
        json!({"group_id":"999001","user_id":"777","duration":60}),
      ),
      GsMessage::new("excute_delete_message", json!({"message_id":"del-9"})),
      GsMessage::new("markdown", json!("**bold**")),
      GsMessage::new("buttons", json!([{"text":"Help","data":"/help"}])),
      GsMessage::new("file", json!(format!("report.txt|{b64}"))),
      GsMessage::new("image", json!(format!("base64://{b64}"))),
      GsMessage::new("image_size", json!([100, 100])),
    ]),
  };
  let actions = gs_send_to_actions(&send, &sample_self_info(), &cfg);
  assert!(
    actions
      .iter()
      .any(|a| matches!(a, OutboundAction::BanUser { duration: 60, .. }))
  );
  assert!(
    actions
      .iter()
      .any(|a| matches!(a, OutboundAction::DeleteMessage { message_id } if message_id == "del-9"))
  );
  assert!(actions.iter().any(|a| matches!(a, OutboundAction::SendMessage { segments, .. } if segments.iter().any(|s| matches!(s, MessageSegment::File(f) if f.name == "report.txt" && f.data == FileDataKind::Binary)))));

  // Native markdown & button mode
  cfg.markdown_mode = RenderMode::Native;
  cfg.button_mode = RenderMode::Native;
  let native_actions = gs_send_to_actions(&send, &sample_self_info(), &cfg);
  let has_native_btn = native_actions.iter().any(|a| match a {
    OutboundAction::SendMessage { segments, .. } => segments
      .iter()
      .any(|s| matches!(s, MessageSegment::Button { .. })),
    _ => false,
  });
  assert!(has_native_btn);
}

#[tokio::test]
async fn end_to_end_binary_ws_and_echo_receipt() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();

  let server_task = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.unwrap();
    let mut ws = accept_async(stream).await.unwrap();

    // 1. Expect outbound event from Philia as Binary JSON frame
    let first = ws.next().await.unwrap().unwrap();
    let bytes = match first {
      Message::Binary(b) => b,
      other => panic!("expected Binary frame, got {other:?}"),
    };
    let received: GsMessageReceive = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(received.user_id, "123456");

    // 2. Reply with text + echo + controls + node forward
    let reply = GsMessageSend {
      bot_id: "onebot".to_string(),
      bot_self_id: "10001".to_string(),
      msg_id: "s1".to_string(),
      target_type: Some("group".to_string()),
      target_id: Some("999001".to_string()),
      echo: Some("echo-xyz".to_string()),
      content: Some(vec![
        GsMessage::new("log_INFO", json!("mock log")),
        GsMessage::new("text", json!("hello from mock gscore")),
        GsMessage::new("node", json!([{"type":"text","data":"nested node text"}])),
        GsMessage::new("excute_delete_message", json!({"message_id":"msg-del"})),
      ]),
    };
    let payload = serde_json::to_vec(&reply).unwrap();
    ws.send(Message::Binary(payload.into())).await.unwrap();

    // 3. Expect recall_message_id receipt back as Binary JSON
    let receipt_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
      .await
      .expect("timed out waiting for echo receipt")
      .unwrap()
      .unwrap();
    let receipt_bytes = match receipt_msg {
      Message::Binary(b) => b,
      other => panic!("expected Binary receipt frame, got {other:?}"),
    };
    let receipt: GsMessageReceive = serde_json::from_slice(&receipt_bytes).unwrap();
    assert_eq!(
      receipt.content[0].kind.as_deref(),
      Some("recall_message_id")
    );
    assert_eq!(
      receipt.content[0].data.as_ref().unwrap()["echo"],
      "echo-xyz"
    );
    assert_eq!(
      receipt.content[0].data.as_ref().unwrap()["id"],
      "fwd-receipt-202"
    );
  });

  let api = Arc::new(RecordingApi::default());
  let host = Arc::new(
    PluginAppHost::new(PluginAppConfig::new(
      "gscore-test",
      "GsCoreTest",
      CommandConfig::default(),
    ))
    .unwrap(),
  );
  host
    .connect_client("c1".to_string(), api.clone(), sample_self_info())
    .await;

  let cfg = GscoreConfig {
    host: "127.0.0.1".to_string(),
    port,
    ..Default::default()
  };
  let bridge = GsCoreBridge::new(cfg, Arc::clone(&host));
  bridge.set_active_client("c1".to_string()).await;
  bridge.start().await.unwrap();

  let ev = sample_event("group", "123456", None, vec![MessageSegment::text("ping")]);
  bridge.enqueue_message(&ev, &sample_self_info());

  server_task.await.unwrap();
  bridge.stop().await;

  assert_eq!(api.multi.lock().unwrap().len(), 1);
  assert_eq!(api.deleted.lock().unwrap().as_slice(), &["msg-del"]);
}

#[test]
fn mock_supervisor_child_helper() {
  // Synchronous child entry point (avoids spinning up a multi-thread Tokio runtime before exit(51/0)).
  if std::env::var_os("GSUID_CORE_SUPERVISED").is_some()
    && std::path::Path::new("mock_supervisor_marker").is_file()
  {
    let p = std::path::Path::new("count.txt");
    let n: u32 = std::fs::read_to_string(p)
      .ok()
      .and_then(|s| s.trim().parse().ok())
      .unwrap_or(0)
      + 1;
    std::fs::write(p, n.to_string()).unwrap();
    std::process::exit(if n == 1 { 51 } else { 0 });
  }
}

#[tokio::test]
async fn managed_supervisor_exit_51_restart_and_exit_0_stop() {
  let tmp = std::env::temp_dir().join(format!(
    "gscore-sup-{}-{}",
    std::process::id(),
    philia_util::new_ulid()
  ));
  std::fs::create_dir_all(&tmp).unwrap();
  let marker_file = tmp.join("mock_supervisor_marker");
  std::fs::write(&marker_file, b"1").unwrap();
  let counter_file = tmp.join("count.txt");

  let exe = std::env::current_exe().unwrap();
  let cfg = GscoreConfig {
    mode: GscoreMode::Managed,
    python_cmd: Some(format!(
      "\"{}\" --exact mock_supervisor_child_helper --nocapture --test-threads=1",
      exe.display()
    )),
    auto_install: false,
    ..Default::default()
  };

  let sup = GsCoreSupervisor::new(cfg, tmp.clone());
  sup.start().await.unwrap();

  // Wait for both exit 51 restart and exit 0 clean stop (poll supervisor snapshot rather than
  // sleeping a fixed 250ms, since Windows multi-thread process exit + try_wait polling can take >250ms).
  let deadline = std::time::Instant::now() + Duration::from_secs(20);
  let snap = loop {
    let content = std::fs::read_to_string(&counter_file).unwrap_or_default();
    let current = sup.snapshot().await;
    if content.trim() == "2" && !current.running && current.last_exit_code == Some(0) {
      break current;
    }
    assert!(
      std::time::Instant::now() < deadline,
      "timed out waiting for mock exit 51 -> 0 cycle (count={:?}, snap={current:?})",
      content.trim()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
  };
  assert!(!snap.running);
  assert_eq!(snap.last_exit_code, Some(0));
  sup.stop().await;

  let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn health_check_succeeds_against_mock_http() {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let task = tokio::spawn(async move {
    let (mut sock, _) = listener.accept().await.unwrap();
    // Drain the incoming HTTP GET request before closing; otherwise Windows Winsock sends
    // an abortive TCP RST (WSAECONNRESET 10054) when unread bytes remain in SO_RCVBUF.
    let mut req_buf = [0u8; 512];
    let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut req_buf)).await;
    let _ = sock
      .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
      .await;
    let _ = sock.shutdown().await;
  });
  let cfg = GscoreConfig {
    port,
    ..Default::default()
  };
  wait_for_health(&cfg, Duration::from_secs(5)).await.unwrap();
  task.await.unwrap();
}

#[tokio::test]
async fn admin_command_enforces_permissions() {
  let host = Arc::new(
    PluginAppHost::new(PluginAppConfig::new(
      "gscore-test",
      "GsCoreTest",
      CommandConfig::default(),
    ))
    .unwrap(),
  );
  let cfg = GscoreConfig::default();
  let bridge = GsCoreBridge::new(cfg.clone(), host);
  let state = AdminState {
    cfg,
    gscore_dir: std::env::temp_dir().join("nonexistent-gscore-dir"),
    bridge,
    supervisor: None,
  };

  let test_host = TestHost::new().with_plugin_def(admin_plugin(state));
  let normal_member = GroupMemberInfo {
    id: "u-normal".to_string(),
    name: "Normal".to_string(),
    role: Some(MemberRole::Member),
    ..Default::default()
  };
  test_host
    .send_group_message_with_member("u-normal", "g-1", normal_member, "/gscore status")
    .await;
  let msgs = test_host.sent_messages();
  assert!(!msgs.is_empty());
  assert!(format!("{:?}", msgs[0]).contains("权限不足"));

  let admin_member = GroupMemberInfo {
    id: "u-admin".to_string(),
    name: "Admin".to_string(),
    role: Some(MemberRole::Admin),
    ..Default::default()
  };
  test_host
    .send_group_message_with_member("u-admin", "g-1", admin_member, "/gscore status")
    .await;
  let msgs2 = test_host.sent_messages();
  assert!(msgs2.len() >= 2);
  assert!(format!("{:?}", msgs2[1]).contains("模式: external"));
}
