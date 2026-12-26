use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use philia_plugin::PluginAppHost;
use philia_protocol::{MessageSegment, PhiliaEvent, SelfInfo};
use philia_util::{PhiliaError, Result};
use serde_json::json;
use tokio::sync::{Notify, RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};

use crate::config::GscoreConfig;
use crate::convert::{OutboundAction, gs_send_to_actions, philia_message_to_gs, philia_poke_to_gs};
use crate::protocol::{
  GSCORE_MAX_WS_SIZE, GsMessage, GsMessageReceive, GsMessageSend, build_ws_url, redact_url_token,
};

#[derive(Debug, Default)]
pub struct BridgeMetrics {
  pub connected: AtomicBool,
  pub inbound_frames: AtomicU64,
  pub outbound_frames: AtomicU64,
  pub reconnect_count: AtomicU64,
  pub dropped_events: AtomicU64,
  pub echo_receipts: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct BridgeSnapshot {
  pub connected: bool,
  pub inbound_frames: u64,
  pub outbound_frames: u64,
  pub reconnect_count: u64,
  pub dropped_events: u64,
  pub echo_receipts: u64,
  pub ws_url_redacted: String,
}

/// Manages the persistent binary-JSON WebSocket session to GsCore.
pub struct GsCoreBridge {
  pub cfg: GscoreConfig,
  host: std::sync::OnceLock<Arc<PluginAppHost>>,
  pub metrics: Arc<BridgeMetrics>,
  outbound_tx: mpsc::Sender<GsMessageReceive>,
  outbound_rx: tokio::sync::Mutex<Option<mpsc::Receiver<GsMessageReceive>>>,
  active_client: RwLock<Option<String>>,
  shutdown: Arc<AtomicBool>,
  reconnect_notify: Arc<Notify>,
  task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl GsCoreBridge {
  pub fn new(cfg: GscoreConfig, host: Arc<PluginAppHost>) -> Arc<Self> {
    let lock = std::sync::OnceLock::new();
    let _ = lock.set(host);
    let (outbound_tx, outbound_rx) = mpsc::channel(256);
    Arc::new(Self {
      cfg,
      host: lock,
      metrics: Arc::new(BridgeMetrics::default()),
      outbound_tx,
      outbound_rx: tokio::sync::Mutex::new(Some(outbound_rx)),
      active_client: RwLock::new(None),
      shutdown: Arc::new(AtomicBool::new(false)),
      reconnect_notify: Arc::new(Notify::new()),
      task: tokio::sync::Mutex::new(None),
    })
  }

  /// Creates a bridge whose `PluginAppHost` will be attached after plugin registration.
  pub fn new_unbound(cfg: GscoreConfig) -> Arc<Self> {
    let (outbound_tx, outbound_rx) = mpsc::channel(256);
    Arc::new(Self {
      cfg,
      host: std::sync::OnceLock::new(),
      metrics: Arc::new(BridgeMetrics::default()),
      outbound_tx,
      outbound_rx: tokio::sync::Mutex::new(Some(outbound_rx)),
      active_client: RwLock::new(None),
      shutdown: Arc::new(AtomicBool::new(false)),
      reconnect_notify: Arc::new(Notify::new()),
      task: tokio::sync::Mutex::new(None),
    })
  }

  pub fn bind_host(&self, host: Arc<PluginAppHost>) {
    let _ = self.host.set(host);
  }

  pub fn snapshot(&self) -> BridgeSnapshot {
    BridgeSnapshot {
      connected: self.metrics.connected.load(Ordering::Relaxed),
      inbound_frames: self.metrics.inbound_frames.load(Ordering::Relaxed),
      outbound_frames: self.metrics.outbound_frames.load(Ordering::Relaxed),
      reconnect_count: self.metrics.reconnect_count.load(Ordering::Relaxed),
      dropped_events: self.metrics.dropped_events.load(Ordering::Relaxed),
      echo_receipts: self.metrics.echo_receipts.load(Ordering::Relaxed),
      ws_url_redacted: redact_url_token(&build_ws_url(&self.cfg)),
    }
  }

  pub async fn set_active_client(&self, client_id: String) {
    *self.active_client.write().await = Some(client_id);
  }

  pub async fn clear_active_client(&self, client_id: &str) {
    let mut guard = self.active_client.write().await;
    if guard.as_deref() == Some(client_id) {
      *guard = None;
    }
  }

  pub fn request_reconnect(&self) {
    self.reconnect_notify.notify_one();
  }

  pub fn enqueue_message(&self, event: &PhiliaEvent, self_info: &SelfInfo) {
    let Some(frame) = philia_message_to_gs(event, self_info, &self.cfg) else {
      return;
    };
    if self.outbound_tx.try_send(frame).is_err() {
      self.metrics.dropped_events.fetch_add(1, Ordering::Relaxed);
      warn!("GsCore outbound event queue full or closed; dropping message");
    }
  }

  pub fn enqueue_poke(&self, event: &PhiliaEvent, self_info: &SelfInfo) {
    let frame = philia_poke_to_gs(event, self_info, &self.cfg);
    if self.outbound_tx.try_send(frame).is_err() {
      self.metrics.dropped_events.fetch_add(1, Ordering::Relaxed);
      warn!("GsCore outbound event queue full or closed; dropping poke notice");
    }
  }

  pub async fn start(self: &Arc<Self>) -> Result<()> {
    let rx = self
      .outbound_rx
      .lock()
      .await
      .take()
      .ok_or_else(|| PhiliaError::msg("GsCoreBridge is already started"))?;
    self.shutdown.store(false, Ordering::SeqCst);

    let bridge = Arc::clone(self);
    let handle = tokio::spawn(async move {
      bridge.run_loop(rx).await;
    });
    *self.task.lock().await = Some(handle);
    Ok(())
  }

  pub async fn stop(&self) {
    self.shutdown.store(true, Ordering::SeqCst);
    self.reconnect_notify.notify_waiters();
    if let Some(handle) = self.task.lock().await.take() {
      handle.abort();
      let _ = handle.await;
    }
    self.metrics.connected.store(false, Ordering::Relaxed);
  }

  async fn run_loop(self: Arc<Self>, mut outbound_rx: mpsc::Receiver<GsMessageReceive>) {
    let ws_url = build_ws_url(&self.cfg);
    let safe_url = redact_url_token(&ws_url);
    let mut backoff_secs: u64 = 1;

    while !self.shutdown.load(Ordering::SeqCst) {
      let mut ws_cfg = WebSocketConfig::default();
      ws_cfg.max_message_size = Some(GSCORE_MAX_WS_SIZE);
      ws_cfg.max_frame_size = Some(GSCORE_MAX_WS_SIZE);

      info!(url = %safe_url, "connecting to GsCore WebSocket");
      let connect_res = connect_async_with_config(&ws_url, Some(ws_cfg), false).await;

      let ws_stream = match connect_res {
        Ok((stream, _resp)) => {
          info!(url = %safe_url, "connected to GsCore WebSocket");
          self.metrics.connected.store(true, Ordering::Relaxed);
          backoff_secs = 1;
          stream
        }
        Err(err) => {
          self.metrics.connected.store(false, Ordering::Relaxed);
          let safe_err = redact_url_token(&err.to_string());
          warn!(
            url = %safe_url,
            error = %safe_err,
            retry_in_secs = backoff_secs,
            "failed to connect to GsCore WebSocket"
          );
          self.wait_backoff(backoff_secs).await;
          backoff_secs = (backoff_secs.saturating_mul(2)).min(30);
          self.metrics.reconnect_count.fetch_add(1, Ordering::Relaxed);
          continue;
        }
      };

      let (mut sink, mut stream) = ws_stream.split();
      let (receipt_tx, mut receipt_rx) = mpsc::channel::<GsMessageReceive>(64);

      loop {
        tokio::select! {
          _ = self.reconnect_notify.notified() => {
            info!("manual reconnect requested for GsCore WebSocket");
            let _ = sink.close().await;
            break;
          }
          Some(frame) = receipt_rx.recv() => {
            if let Err(err) = send_binary_json(&mut sink, &frame).await {
              warn!(error = %redact_url_token(&err.to_string()), "failed to send echo receipt to GsCore");
              break;
            }
            self.metrics.echo_receipts.fetch_add(1, Ordering::Relaxed);
          }
          maybe_out = outbound_rx.recv() => {
            let Some(frame) = maybe_out else {
              let _ = sink.close().await;
              self.metrics.connected.store(false, Ordering::Relaxed);
              return;
            };
            if let Err(err) = send_binary_json(&mut sink, &frame).await {
              warn!(error = %redact_url_token(&err.to_string()), "failed to send event frame to GsCore");
              break;
            }
            self.metrics.outbound_frames.fetch_add(1, Ordering::Relaxed);
          }
          maybe_in = stream.next() => {
            match maybe_in {
              Some(Ok(Message::Binary(bytes))) => {
                self.metrics.inbound_frames.fetch_add(1, Ordering::Relaxed);
                self.handle_inbound_bytes(&bytes, &receipt_tx).await;
              }
              Some(Ok(Message::Text(text))) => {
                self.metrics.inbound_frames.fetch_add(1, Ordering::Relaxed);
                self.handle_inbound_bytes(text.as_bytes(), &receipt_tx).await;
              }
              Some(Ok(Message::Ping(payload))) => {
                let _ = sink.send(Message::Pong(payload)).await;
              }
              Some(Ok(Message::Close(_))) | None => {
                info!(url = %safe_url, "GsCore WebSocket closed");
                break;
              }
              Some(Ok(_)) => {}
              Some(Err(err)) => {
                warn!(error = %redact_url_token(&err.to_string()), "GsCore WebSocket read error");
                break;
              }
            }
          }
        }
      }

      self.metrics.connected.store(false, Ordering::Relaxed);
      if !self.shutdown.load(Ordering::SeqCst) {
        self.wait_backoff(backoff_secs).await;
        backoff_secs = (backoff_secs.saturating_mul(2)).min(30);
        self.metrics.reconnect_count.fetch_add(1, Ordering::Relaxed);
      }
    }
  }

  async fn wait_backoff(&self, base_secs: u64) {
    let jitter_ms = (std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|d| d.subsec_millis() as u64)
      .unwrap_or(0))
      % 250;
    let delay = Duration::from_secs(base_secs) + Duration::from_millis(jitter_ms);
    tokio::select! {
      () = tokio::time::sleep(delay) => {}
      () = self.reconnect_notify.notified() => {}
    }
  }

  async fn handle_inbound_bytes(&self, bytes: &[u8], receipt_tx: &mpsc::Sender<GsMessageReceive>) {
    let send: GsMessageSend = match serde_json::from_slice(bytes) {
      Ok(s) => s,
      Err(err) => {
        warn!(error = %err, "failed to decode GsCore MessageSend payload");
        return;
      }
    };

    let Some((api, self_info)) = self.resolve_client().await else {
      warn!("received GsCore frame but no Philia client is connected");
      return;
    };

    let actions = gs_send_to_actions(&send, &self_info, &self.cfg);
    let mut receipt_id: Option<String> = None;

    for action in actions {
      match action {
        OutboundAction::BanUser {
          group_id,
          user_id,
          duration,
        } => {
          if let Err(err) = api
            .set_group_member_info(&group_id, &user_id, json!({ "mute_time": duration }))
            .await
          {
            warn!(group_id = %group_id, user_id = %user_id, error = %err, "excute_ban_user failed");
          }
        }
        OutboundAction::DeleteMessage { message_id } => {
          if let Err(err) = api.del_msg(&message_id).await {
            warn!(message_id = %message_id, error = %err, "excute_delete_message failed");
          }
        }
        OutboundAction::SendMessage {
          scene,
          target_id,
          segments,
        } => match api.send_msg(&scene, &target_id, segments).await {
          Ok(resp) => {
            if !resp.id.is_empty() {
              receipt_id = Some(resp.id);
            }
          }
          Err(err) => {
            warn!(scene = %scene, target_id = %target_id, error = %err, "send_msg failed");
          }
        },
        OutboundAction::SendForward {
          scene,
          target_id,
          nodes,
          fallback_segments,
        } => match api.send_multi_msg(&scene, &target_id, nodes.clone()).await {
          Ok(resps) => {
            if let Some(first) = resps.first()
              && !first.id.is_empty()
            {
              receipt_id = Some(first.id.clone());
            }
          }
          Err(err) => {
            debug!(error = %err, "send_multi_msg unsupported or failed; falling back to send_msg");
            let fwd = vec![MessageSegment::forward_nodes(nodes)];
            let fallback_res = match api.send_msg(&scene, &target_id, fwd).await {
              Ok(r) => Ok(r),
              Err(_) => api.send_msg(&scene, &target_id, fallback_segments).await,
            };
            match fallback_res {
              Ok(resp) => {
                if !resp.id.is_empty() {
                  receipt_id = Some(resp.id);
                }
              }
              Err(e2) => {
                warn!(scene = %scene, target_id = %target_id, error = %e2, "forward fallback send_msg failed");
              }
            }
          }
        },
      }
    }

    if let Some(echo) = send
      .echo
      .as_deref()
      .map(str::trim)
      .filter(|s| !s.is_empty())
      && let Some(id) = receipt_id
    {
      let receipt = GsMessageReceive {
        bot_id: self.cfg.bot_id.clone(),
        bot_self_id: self_info.id.clone(),
        msg_id: String::new(),
        user_type: send
          .target_type
          .clone()
          .unwrap_or_else(|| "group".to_string()),
        group_id: send.target_id.clone(),
        user_id: String::new(),
        sender: Default::default(),
        user_pm: 6,
        content: vec![GsMessage::new(
          "recall_message_id",
          json!({ "echo": echo, "id": id }),
        )],
      };
      let _ = receipt_tx.try_send(receipt);
    }
  }

  async fn resolve_client(&self) -> Option<(Arc<dyn philia_protocol::PhiliaApi>, SelfInfo)> {
    let host = self.host.get()?;
    let preferred = self.active_client.read().await.clone();
    let clients = host.global_ctx.clients.lock().await;
    if let Some(ref cid) = preferred
      && let Some(base) = clients.get(cid)
    {
      return Some((Arc::clone(&base.api), base.self_info.clone()));
    }
    clients
      .values()
      .next()
      .map(|base| (Arc::clone(&base.api), base.self_info.clone()))
  }
}

async fn send_binary_json<S>(sink: &mut S, payload: &GsMessageReceive) -> Result<()>
where
  S: SinkExt<Message> + Unpin,
  S::Error: std::fmt::Display,
{
  let bytes = serde_json::to_vec(payload)
    .map_err(|e| PhiliaError::msg(format!("failed to encode GsMessageReceive: {e}")))?;
  sink
    .send(Message::Binary(bytes.into()))
    .await
    .map_err(|e| PhiliaError::msg(format!("WebSocket send error: {e}")))
}
