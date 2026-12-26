use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use philia_connect::{
  ConnectOptions, HandleMap, HttpRpcClient, RpcEndpoint, RpcSession, SessionEndpoint, SocketClient,
  SocketServer, WsClient, WsServer,
};
use philia_plugin::{PluginAppHost, PluginManager, SubPluginInfo};
use philia_project::{
  DataPlaneMetrics, ManagedProject, PhiliaRpcConfig, PhiliaRpcPath, PhiliaRpcRole, PhiliaRpcType,
  ProjectManager,
};
use philia_protocol::{EventSubscription, PhiliaApi, PhiliaEvent, RpcApiClient};
use philia_util::{PhiliaError, Result};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::{AppProjectConfig, GscoreMode};
use crate::plugins::admin::AdminState;
use crate::plugins::{admin_plugin, bridge_plugin};
use crate::supervisor::{GsCoreSupervisor, wait_for_health};
use crate::ws_session::GsCoreBridge;

const EVENT_TYPES: [&str; 2] = ["message", "notice"];
const EVENT_HANDLE_METHOD: &str = "handle";
const DEFAULT_RECONNECT_DELAY_MS: u64 = 250;

pub fn register_plugins(
  manager: &mut PluginManager,
  bridge: Arc<GsCoreBridge>,
  admin_state: AdminState,
) {
  manager.register(bridge_plugin(bridge));
  manager.register(admin_plugin(admin_state));
}

pub fn resolve_rpc_path(base_dir: &Path, raw: &str) -> String {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return base_dir.to_string_lossy().to_string();
  }
  for scheme in [
    "tcp://", "ws://", "wss://", "http://", "https://", "unix://",
  ] {
    if trimmed.len() >= scheme.len() && trimmed[..scheme.len()].eq_ignore_ascii_case(scheme) {
      return trimmed.to_string();
    }
  }
  if trimmed.starts_with('\0') {
    return trimmed.to_string();
  }
  let p = Path::new(trimmed);
  if p.is_absolute() {
    trimmed.to_string()
  } else {
    base_dir.join(p).to_string_lossy().to_string()
  }
}

enum ServerTransport {
  Socket { server: Arc<SocketServer> },
  Ws(Arc<WsServer>),
}

impl ServerTransport {
  fn clients(&self) -> Vec<Arc<RpcSession>> {
    match self {
      Self::Socket { server } => server.clients(),
      Self::Ws(s) => s.clients(),
    }
  }

  fn local_addr(&self) -> Option<SocketAddr> {
    match self {
      Self::Socket { server } => server.local_addr(),
      Self::Ws(s) => s.local_addr(),
    }
  }

  async fn stop(&self) {
    match self {
      Self::Socket { server } => server.close().await,
      Self::Ws(s) => s.close().await,
    }
  }
}

enum ClientTransport {
  Socket {
    target: String,
    client: Arc<SocketClient>,
  },
  Ws {
    target: String,
    client: Arc<WsClient>,
  },
  Http(Arc<HttpRpcClient>),
}

impl ClientTransport {
  fn as_endpoint(&self) -> Arc<dyn RpcEndpoint> {
    match self {
      Self::Socket { client, .. } => Arc::clone(client) as Arc<dyn RpcEndpoint>,
      Self::Ws { client, .. } => Arc::clone(client) as Arc<dyn RpcEndpoint>,
      Self::Http(c) => Arc::clone(c) as Arc<dyn RpcEndpoint>,
    }
  }

  fn supports_bidirectional_events(&self) -> bool {
    !matches!(self, Self::Http(_))
  }

  fn is_open(&self) -> bool {
    match self {
      Self::Socket { client, .. } => client.is_open(),
      Self::Ws { client, .. } => client.is_open(),
      Self::Http(_) => true,
    }
  }

  async fn reconnect(&mut self, handle: &HandleMap, cfg: &PhiliaRpcConfig) -> Result<()> {
    match self {
      Self::Socket { target, client } => {
        client.close().await;
        let mut opts = ConnectOptions::default().with_compress(false);
        opts.meta.name = cfg.name.clone();
        let fresh = SocketClient::new(handle.clone(), opts);
        fresh.connect(target).await?;
        *client = fresh;
        Ok(())
      }
      Self::Ws { target, client } => {
        client.close().await;
        let mut opts = ConnectOptions::default().with_compress(true);
        opts.meta.name = cfg.name.clone();
        let fresh = WsClient::new(handle.clone(), opts);
        fresh.connect(target).await?;
        *client = fresh;
        Ok(())
      }
      Self::Http(_) => Ok(()),
    }
  }

  async fn stop(&self) {
    match self {
      Self::Socket { client, .. } => client.close().await,
      Self::Ws { client, .. } => client.close().await,
      Self::Http(_) => {}
    }
  }
}

#[derive(Clone)]
struct DynEndpoint(Arc<dyn RpcEndpoint>);

#[async_trait]
impl RpcEndpoint for DynEndpoint {
  fn id(&self) -> &str {
    self.0.id()
  }

  fn is_open(&self) -> bool {
    self.0.is_open()
  }

  async fn request_raw(&self, method: &str, params: Value) -> Result<Value> {
    self.0.request_raw(method, params).await
  }
}

fn default_subscriptions() -> Vec<EventSubscription> {
  EVENT_TYPES
    .iter()
    .map(|kind| EventSubscription {
      event_type: (*kind).to_string(),
      handle: EVENT_HANDLE_METHOD.to_string(),
      scene: None,
      uid: None,
      gid: None,
    })
    .collect()
}

async fn attach_impl_endpoint(
  host: &PluginAppHost,
  connected_ids: &Mutex<HashSet<String>>,
  endpoint: Arc<dyn RpcEndpoint>,
  subscribe_events: bool,
) -> Result<String> {
  let client_id = endpoint.id().to_string();
  if connected_ids.lock().await.contains(&client_id) {
    return Ok(client_id);
  }

  let api: Arc<dyn PhiliaApi> = Arc::new(RpcApiClient::new(Arc::new(DynEndpoint(Arc::clone(
    &endpoint,
  )))));
  let self_info = api.get_self_info(false).await?;
  if connected_ids.lock().await.insert(client_id.clone()) {
    info!(
      client_id = %client_id,
      bot_id = %self_info.id,
      bot_name = %self_info.name,
      "connected to Philia implementation"
    );
    host
      .connect_client(client_id.clone(), Arc::clone(&api), self_info)
      .await;
  }

  if subscribe_events {
    let subs = default_subscriptions();
    if let Err(err) = endpoint
      .request_raw("receiveEvent", json!({ "event": subs }))
      .await
    {
      connected_ids.lock().await.remove(&client_id);
      host.disconnect_client(&client_id).await;
      return Err(err);
    }
  }

  Ok(client_id)
}

/// GsCore Philia application project managing RPC transports, `GsCoreBridge`, and optional supervisor.
pub struct Project {
  pub config: AppProjectConfig,
  pub base_dir: PathBuf,
  pub gscore_dir: PathBuf,
  pub host: Arc<PluginAppHost>,
  pub bridge: Arc<GsCoreBridge>,
  pub supervisor: Option<Arc<GsCoreSupervisor>>,
  pub metrics: Arc<DataPlaneMetrics>,
  clients: Arc<Mutex<Vec<(String, ClientTransport)>>>,
  server: Mutex<Option<Arc<ServerTransport>>>,
  watcher_task: Mutex<Option<JoinHandle<()>>>,
  connected_ids: Arc<Mutex<HashSet<String>>>,
}

impl Project {
  pub fn new(config: AppProjectConfig, base_dir: impl Into<PathBuf>) -> Result<Self> {
    config.verify()?;
    let base_dir = base_dir.into();
    let gscore_dir = config.gscore.resolve_gscore_dir(&base_dir)?;
    let mut host = PluginAppHost::new(config.to_plugin_app_config())?;
    let bridge = GsCoreBridge::new_unbound(config.gscore.clone());
    let supervisor = (config.gscore.mode == GscoreMode::Managed)
      .then(|| GsCoreSupervisor::new(config.gscore.clone(), gscore_dir.clone()));

    let admin_state = AdminState {
      cfg: config.gscore.clone(),
      gscore_dir: gscore_dir.clone(),
      bridge: Arc::clone(&bridge),
      supervisor: supervisor.clone(),
    };
    register_plugins(&mut host.manager, Arc::clone(&bridge), admin_state);

    let host = Arc::new(host);
    bridge.bind_host(Arc::clone(&host));

    Ok(Self {
      config,
      base_dir,
      gscore_dir,
      host,
      bridge,
      supervisor,
      metrics: DataPlaneMetrics::new(),
      clients: Arc::new(Mutex::new(Vec::new())),
      server: Mutex::new(None),
      watcher_task: Mutex::new(None),
      connected_ids: Arc::new(Mutex::new(HashSet::new())),
    })
  }

  pub async fn local_server_addr(&self) -> Option<SocketAddr> {
    self
      .server
      .lock()
      .await
      .as_ref()
      .and_then(|s| s.local_addr())
  }

  fn build_handle_map(&self) -> HandleMap {
    let host = Arc::clone(&self.host);
    let connected_ids = Arc::clone(&self.connected_ids);
    let handle = HandleMap::new();

    handle.set(
      EVENT_HANDLE_METHOD,
      move |params: Value, endpoint: Arc<dyn RpcEndpoint>| {
        let host = Arc::clone(&host);
        let connected_ids = Arc::clone(&connected_ids);
        async move {
          let client_id = endpoint.id().to_string();
          if !connected_ids.lock().await.contains(&client_id) {
            let _ =
              attach_impl_endpoint(&host, &connected_ids, Arc::clone(&endpoint), false).await?;
          }
          let event: PhiliaEvent = serde_json::from_value(params)
            .map_err(|e| PhiliaError::msg(format!("invalid PhiliaEvent payload: {e}")))?;
          host.dispatch_event(&client_id, event).await;
          Ok(Value::Null)
        }
      },
    );

    handle
  }

  fn client_targets(&self) -> Result<Vec<String>> {
    match &self.config.philia.path {
      Some(PhiliaRpcPath::List(list)) if !list.is_empty() => Ok(
        list
          .iter()
          .map(|raw| resolve_rpc_path(&self.base_dir, raw))
          .collect(),
      ),
      Some(PhiliaRpcPath::Single(raw)) if !raw.trim().is_empty() => {
        Ok(vec![resolve_rpc_path(&self.base_dir, raw)])
      }
      _ => Err(PhiliaError::new(
        "TypeError",
        "Philia Client path must contain at least one target address",
      )),
    }
  }

  async fn start_client_role(&self, handle: HandleMap) -> Result<()> {
    let targets = self.client_targets()?;
    let mut started = Vec::new();
    let mut attached = Vec::new();

    for target in targets {
      let mut opts = ConnectOptions::default()
        .with_compress(self.config.philia.rpc_type == PhiliaRpcType::WebSocket)
        .with_frame_observer(self.metrics.make_frame_observer());
      opts.meta.name = self.config.philia.name.clone();

      let transport = match self.config.philia.rpc_type {
        PhiliaRpcType::Socket => {
          let cli = SocketClient::new(handle.clone(), opts);
          cli.connect(&target).await?;
          ClientTransport::Socket {
            target: target.clone(),
            client: cli,
          }
        }
        PhiliaRpcType::WebSocket => {
          let cli = WsClient::new(handle.clone(), opts);
          cli.connect(&target).await?;
          ClientTransport::Ws {
            target: target.clone(),
            client: cli,
          }
        }
        PhiliaRpcType::Http => ClientTransport::Http(Arc::new(HttpRpcClient::new(target.clone()))),
      };

      let ep = transport.as_endpoint();
      let subscribe = transport.supports_bidirectional_events();
      started.push(transport);

      match attach_impl_endpoint(&self.host, &self.connected_ids, ep, subscribe).await {
        Ok(cid) => attached.push(cid),
        Err(err) => {
          for cid in attached {
            self.connected_ids.lock().await.remove(&cid);
            self.host.disconnect_client(&cid).await;
          }
          for c in started {
            c.stop().await;
          }
          return Err(err);
        }
      }
    }

    *self.clients.lock().await = attached.into_iter().zip(started).collect();

    let clients_ref = Arc::clone(&self.clients);
    let host_ref = Arc::clone(&self.host);
    let ids_ref = Arc::clone(&self.connected_ids);
    let rpc_cfg = self.config.philia.clone();
    let watcher = tokio::spawn(async move {
      let mut ticker = tokio::time::interval(Duration::from_millis(DEFAULT_RECONNECT_DELAY_MS));
      ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
      loop {
        ticker.tick().await;
        let mut guard = clients_ref.lock().await;
        for (current_id, transport) in guard.iter_mut() {
          if !transport.supports_bidirectional_events() || transport.is_open() {
            continue;
          }
          if !current_id.is_empty() {
            let prev = std::mem::take(current_id);
            if ids_ref.lock().await.remove(&prev) {
              host_ref.disconnect_client(&prev).await;
            }
          }
          if transport.reconnect(&handle, &rpc_cfg).await.is_ok() {
            let ep = transport.as_endpoint();
            if let Ok(new_id) = attach_impl_endpoint(&host_ref, &ids_ref, ep, true).await {
              *current_id = new_id;
            }
          }
        }
      }
    });
    *self.watcher_task.lock().await = Some(watcher);
    Ok(())
  }

  async fn start_server_role(&self, handle: HandleMap) -> Result<()> {
    let mut opts = ConnectOptions::default()
      .with_compress(self.config.philia.rpc_type == PhiliaRpcType::WebSocket)
      .with_frame_observer(self.metrics.make_frame_observer());
    opts.meta.name = self.config.philia.name.clone();

    let server = match self.config.philia.rpc_type {
      PhiliaRpcType::Socket => {
        let listen_target = match &self.config.philia.path {
          Some(PhiliaRpcPath::Single(s)) => resolve_rpc_path(&self.base_dir, s),
          Some(PhiliaRpcPath::Port(port)) => format!("tcp://127.0.0.1:{port}"),
          None => resolve_rpc_path(&self.base_dir, &self.config.philia.name),
          _ => {
            return Err(PhiliaError::new(
              "TypeError",
              "invalid Philia Socket server path",
            ));
          }
        };
        let srv = SocketServer::new(handle, opts, None);
        srv.listen(&listen_target).await?;
        Arc::new(ServerTransport::Socket {
          server: Arc::new(srv),
        })
      }
      PhiliaRpcType::WebSocket => {
        let bind_addr = match &self.config.philia.path {
          Some(PhiliaRpcPath::Port(port)) => format!("127.0.0.1:{port}"),
          Some(PhiliaRpcPath::Single(s)) => {
            let trimmed = s.trim();
            if let Ok(port) = trimmed.parse::<u16>() {
              format!("127.0.0.1:{port}")
            } else {
              trimmed.to_string()
            }
          }
          _ => {
            return Err(PhiliaError::new(
              "TypeError",
              "invalid Philia WebSocket server port",
            ));
          }
        };
        let srv = WsServer::new(handle, opts, None);
        srv.listen(&bind_addr).await?;
        Arc::new(ServerTransport::Ws(Arc::new(srv)))
      }
      PhiliaRpcType::Http => {
        return Err(PhiliaError::new(
          "TypeError",
          "HTTP transport cannot receive bidirectional events as an App Server",
        ));
      }
    };

    let srv_ref = Arc::clone(&server);
    let host_ref = Arc::clone(&self.host);
    let ids_ref = Arc::clone(&self.connected_ids);
    let watcher = tokio::spawn(async move {
      let mut ticker = tokio::time::interval(Duration::from_millis(25));
      ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
      loop {
        ticker.tick().await;
        let sessions = srv_ref.clients();
        let mut active = HashSet::with_capacity(sessions.len());
        for session in sessions {
          if !session.is_open() {
            continue;
          }
          let id = session.id().to_string();
          active.insert(id.clone());
          if !ids_ref.lock().await.contains(&id) {
            let ep: Arc<dyn RpcEndpoint> = Arc::new(SessionEndpoint(session));
            if let Err(err) = attach_impl_endpoint(&host_ref, &ids_ref, ep, true).await {
              warn!(client_id = %id, error = %err, "failed to initialize inbound Impl session");
            }
          }
        }
        let stale: Vec<String> = {
          let mut ids = ids_ref.lock().await;
          let removed: Vec<String> = ids
            .iter()
            .filter(|id| !active.contains(*id))
            .cloned()
            .collect();
          for id in &removed {
            ids.remove(id);
          }
          removed
        };
        for id in stale {
          host_ref.disconnect_client(&id).await;
        }
      }
    });

    *self.server.lock().await = Some(server);
    *self.watcher_task.lock().await = Some(watcher);
    Ok(())
  }
}

#[async_trait]
impl ManagedProject for Project {
  fn name(&self) -> &str {
    &self.config.name
  }

  fn verify_config(&self) -> Result<()> {
    self.config.verify()
  }

  fn data_plane_metrics(&self) -> Option<Arc<DataPlaneMetrics>> {
    Some(Arc::clone(&self.metrics))
  }

  async fn list_sub_plugins(&self) -> Vec<SubPluginInfo> {
    self.host.manager.list_sub_plugins()
  }

  async fn set_sub_plugin_enabled(
    &self,
    target: &str,
    enabled: bool,
  ) -> Result<Vec<SubPluginInfo>> {
    self
      .host
      .manager
      .set_sub_plugin_enabled(target, enabled)
      .await
  }

  async fn start(&self) -> Result<()> {
    self.config.verify()?;

    // Register bridge & admin plugins right before start? Already safe via PluginManager RwLock if available,
    // wait: PluginManager is behind PluginAppHost which is Arc. Let's handle that cleanly below in start().
    if let Some(ref sup) = self.supervisor {
      sup.start().await?;
      let timeout = Duration::from_secs(self.config.gscore.startup_timeout_secs);
      if let Err(err) = wait_for_health(&self.config.gscore, timeout).await {
        warn!(error = %err, "GsCore health check did not complete within timeout; proceeding to WS connect loop");
      }
    }

    self.host.start().await;
    self.bridge.start().await?;

    let handle = self.build_handle_map();
    let res = match self.config.philia.role {
      PhiliaRpcRole::Client => self.start_client_role(handle).await,
      PhiliaRpcRole::Server => self.start_server_role(handle).await,
    };

    if let Err(err) = res {
      self.bridge.stop().await;
      if let Some(ref sup) = self.supervisor {
        sup.stop().await;
      }
      self.host.stop().await;
      return Err(err);
    }
    Ok(())
  }

  async fn stop(&self) -> Result<()> {
    if let Some(task) = self.watcher_task.lock().await.take() {
      task.abort();
      let _ = task.await;
    }

    let ids: Vec<String> = self.connected_ids.lock().await.drain().collect();
    for id in ids {
      self.host.disconnect_client(&id).await;
    }

    if let Some(srv) = self.server.lock().await.take() {
      srv.stop().await;
    }

    let clients: Vec<(String, ClientTransport)> = self.clients.lock().await.drain(..).collect();
    for (_, c) in clients {
      c.stop().await;
    }

    self.bridge.stop().await;
    if let Some(ref sup) = self.supervisor {
      sup.stop().await;
    }
    self.host.stop().await;
    Ok(())
  }
}

pub fn resolve_manager_listen_target(manager: &ProjectManager, base_dir: &Path) -> String {
  match &manager.config.philia.path {
    Some(PhiliaRpcPath::Single(s)) => resolve_rpc_path(base_dir, s),
    Some(PhiliaRpcPath::Port(port)) => format!("tcp://127.0.0.1:{port}"),
    _ => resolve_rpc_path(base_dir, "Manager"),
  }
}

pub async fn start_standalone_manager_rpc(
  manager: &Arc<ProjectManager>,
  base_dir: &Path,
) -> Result<(SocketServer, Arc<Notify>)> {
  let stop_notify = Arc::new(Notify::new());
  let stop_signal = Arc::clone(&stop_notify);
  let dispatcher = manager.dispatcher();

  let handle = HandleMap::new();
  handle.set("closeConsole", |_params, _ep| async move {
    philia_util::close_stdout();
    Ok(Value::Null)
  });

  let disp_stop = dispatcher.clone();
  handle.set("stop", move |params, ep| {
    let disp = disp_stop.clone();
    let notify = Arc::clone(&stop_signal);
    async move {
      let res = disp.dispatch("stop", params, Some(ep)).await;
      notify.notify_one();
      res
    }
  });

  handle.set_default(move |method, params, ep| {
    let disp = dispatcher.clone();
    async move { disp.dispatch(&method, params, Some(ep)).await }
  });

  let target = resolve_manager_listen_target(manager, base_dir);
  let srv = SocketServer::new(handle, ConnectOptions::default(), None);
  srv.listen(&target).await?;
  Ok((srv, stop_notify))
}

pub fn cleanup_standalone_manager_socket(manager: &ProjectManager, base_dir: &Path) {
  #[cfg(unix)]
  {
    let target = resolve_manager_listen_target(manager, base_dir);
    let path_str = target.strip_prefix("unix://").unwrap_or(&target);
    if !path_str.starts_with("tcp://") && !path_str.starts_with('\0') {
      let _ = std::fs::remove_file(path_str);
    }
  }
  #[cfg(not(unix))]
  {
    let _ = (manager, base_dir);
  }
}
