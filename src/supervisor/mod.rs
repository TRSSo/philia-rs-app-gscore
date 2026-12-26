use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use philia_util::{PhiliaError, Result};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::config::GscoreConfig;

pub const EXIT_CODE_RESTART: i32 = 51;
pub const CRASH_WINDOW: Duration = Duration::from_secs(120);
pub const MAX_CRASHES_IN_WINDOW: usize = 5;

/// Built-in GsCore plugin presets mapped across Git hosting sources.
pub const PRESET_PLUGINS: &[&str] = &[
  "GenshinUID",
  "StarRailUID",
  "ZZZUID",
  "WutheringWavesUID",
  "BlueArchiveUID",
  "WzryUID",
  "ArknightsUID",
  "MajsoulUID",
];

/// Resolves the `gsuid_core` Git repository URL strictly from the selected `git_source`.
/// Never silently falls back to a different hosting source.
pub fn resolve_gscore_repo_url(git_source: &str) -> Result<String> {
  let src = git_source.trim();
  if src.starts_with("https://") || src.starts_with("http://") || src.starts_with("git@") {
    return Ok(src.to_string());
  }
  match src.to_ascii_lowercase().as_str() {
    "github" => Ok("https://github.com/Genshin-bots/gsuid_core.git".to_string()),
    "cnb" => Ok("https://cnb.cool/gscore-mirror/gsuid_core.git".to_string()),
    "gitcode" => Ok("https://gitcode.com/Genshin-bots/gsuid_core.git".to_string()),
    "gitee" => Ok("https://gitee.com/Genshin-bots/gsuid_core.git".to_string()),
    other => Err(PhiliaError::new(
      "TypeError",
      format!("unsupported gscore.git_source '{other}' (use github/cnb/gitcode/gitee or full URL)"),
    )),
  }
}

/// Resolves a GsCore plugin repository URL strictly from the selected `git_source`.
/// Never silently falls back to a different hosting source.
pub fn resolve_plugin_repo_url(name_or_url: &str, git_source: &str) -> Result<(String, String)> {
  let trimmed = name_or_url.trim();
  if trimmed.is_empty() {
    return Err(PhiliaError::new(
      "TypeError",
      "plugin name or URL must not be empty",
    ));
  }
  if trimmed.starts_with("https://")
    || trimmed.starts_with("http://")
    || trimmed.starts_with("git@")
  {
    let dir_name = trimmed
      .rsplit('/')
      .next()
      .unwrap_or("")
      .trim_end_matches(".git")
      .to_string();
    validate_plugin_name(&dir_name)?;
    return Ok((dir_name, trimmed.to_string()));
  }

  validate_plugin_name(trimmed)?;
  let canonical = PRESET_PLUGINS
    .iter()
    .copied()
    .find(|p| p.eq_ignore_ascii_case(trimmed))
    .unwrap_or(trimmed);

  let (org, repo) = match canonical {
    "GenshinUID" => ("KimigaiiWuyi", "GenshinUID"),
    "StarRailUID" => ("baiqwerdvd", "StarRailUID"),
    "ZZZUID" => ("ZZZure", "ZZZUID"),
    "WutheringWavesUID" => ("Loping151", "WutheringWavesUID"),
    "BlueArchiveUID" => ("KimigaiiWuyi", "BlueArchiveUID"),
    "WzryUID" => ("KimigaiiWuyi", "WzryUID"),
    "ArknightsUID" => ("KimigaiiWuyi", "ArknightsUID"),
    "MajsoulUID" => ("KimigaiiWuyi", "MajsoulUID"),
    other => ("Genshin-bots", other),
  };

  let src = git_source.trim();
  let url = if src.starts_with("https://") || src.starts_with("http://") {
    format!("{}/{repo}.git", src.trim_end_matches('/'))
  } else {
    match src.to_ascii_lowercase().as_str() {
      "github" => format!("https://github.com/{org}/{repo}.git"),
      "cnb" => format!("https://cnb.cool/gscore-mirror/{repo}.git"),
      "gitcode" => format!("https://gitcode.com/{org}/{repo}.git"),
      "gitee" => format!("https://gitee.com/{org}/{repo}.git"),
      other => {
        return Err(PhiliaError::new(
          "TypeError",
          format!("unsupported gscore.git_source '{other}'"),
        ));
      }
    }
  };
  Ok((canonical.to_string(), url))
}

/// Resolves the `UV_DEFAULT_INDEX` URL for a configured PyPI preset or custom URL.
pub fn resolve_pypi_index_url(pypi_index: &str) -> String {
  let trimmed = pypi_index.trim();
  if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
    return trimmed.to_string();
  }
  match trimmed.to_ascii_lowercase().as_str() {
    "aliyun" => "https://mirrors.aliyun.com/pypi/simple/".to_string(),
    "tuna" => "https://pypi.tuna.tsinghua.edu.cn/simple/".to_string(),
    "tencent" => "https://mirrors.cloud.tencent.com/pypi/simple/".to_string(),
    "ustc" => "https://mirrors.ustc.edu.cn/pypi/simple/".to_string(),
    _ => "https://pypi.org/simple/".to_string(),
  }
}

/// Validates a GsCore plugin directory name against path traversal and illegal separators.
pub fn validate_plugin_name(name: &str) -> Result<()> {
  if name.is_empty()
    || name == "."
    || name == ".."
    || name.contains('/')
    || name.contains('\\')
    || name.contains('\0')
  {
    return Err(PhiliaError::new(
      "TypeError",
      format!("invalid GsCore plugin name '{name}'"),
    ));
  }
  if !name
    .bytes()
    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
  {
    return Err(PhiliaError::new(
      "TypeError",
      format!("GsCore plugin name '{name}' contains unsupported characters"),
    ));
  }
  Ok(())
}

/// Atomically pre-seeds `<gscore_dir>/data/config.json`, preserving all existing keys.
/// Note: upstream GsCore stores `PORT` as a JSON string (e.g. `"8765"`).
pub fn preseed_gscore_config(gscore_dir: &Path, cfg: &GscoreConfig) -> Result<PathBuf> {
  let data_dir = gscore_dir.join("data");
  std::fs::create_dir_all(&data_dir)
    .map_err(|e| PhiliaError::msg(format!("failed to create {}: {e}", data_dir.display())))?;
  let config_path = data_dir.join("config.json");

  let mut obj: Map<String, Value> = if config_path.is_file() {
    let raw = std::fs::read_to_string(&config_path)
      .map_err(|e| PhiliaError::msg(format!("failed to read {}: {e}", config_path.display())))?;
    match serde_json::from_str::<Value>(&raw) {
      Ok(Value::Object(m)) => m,
      _ => Map::new(),
    }
  } else {
    Map::new()
  };

  obj.insert("HOST".to_string(), json!(cfg.host));
  obj.insert("PORT".to_string(), json!(cfg.port.to_string()));
  obj.insert(
    "WS_TOKEN".to_string(),
    json!(cfg.ws_token.as_deref().unwrap_or("")),
  );

  // Merge TRUSTED_IPS preserving existing entries
  let mut trusted: Vec<String> = obj
    .get("TRUSTED_IPS")
    .and_then(Value::as_array)
    .map(|arr| {
      arr
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect()
    })
    .unwrap_or_default();
  for required_ip in ["127.0.0.1", "::1", "localhost"] {
    if !trusted.iter().any(|ip| ip == required_ip) {
      trusted.push(required_ip.to_string());
    }
  }
  obj.insert("TRUSTED_IPS".to_string(), json!(trusted));
  obj.insert("masters".to_string(), json!(cfg.masters));
  obj.insert("superusers".to_string(), json!(cfg.superusers));

  let serialized = serde_json::to_string_pretty(&Value::Object(obj))
    .map_err(|e| PhiliaError::msg(format!("failed to serialize config.json: {e}")))?;

  let tmp_path = data_dir.join(format!("config.json.tmp.{}", std::process::id()));
  std::fs::write(&tmp_path, format!("{serialized}\n"))
    .map_err(|e| PhiliaError::msg(format!("failed to write {}: {e}", tmp_path.display())))?;
  std::fs::rename(&tmp_path, &config_path).map_err(|e| {
    let _ = std::fs::remove_file(&tmp_path);
    PhiliaError::msg(format!(
      "failed to atomically replace {}: {e}",
      config_path.display()
    ))
  })?;
  Ok(config_path)
}

/// Lists installed plugin directory names inside `<gscore_dir>/gsuid_core/plugins`.
pub fn list_installed_plugins(gscore_dir: &Path) -> Vec<String> {
  let plugins_dir = gscore_dir.join("gsuid_core").join("plugins");
  let Ok(entries) = std::fs::read_dir(plugins_dir) else {
    return Vec::new();
  };
  let mut out = Vec::new();
  for entry in entries.flatten() {
    let path = entry.path();
    if path.is_dir()
      && let Some(name) = path.file_name().and_then(|n| n.to_str())
      && !name.starts_with('.')
      && !name.starts_with('_')
    {
      out.push(name.to_string());
    }
  }
  out.sort();
  out
}

/// Clones `gsuid_core` into `gscore_dir` (if missing) and runs `uv sync --no-dev`.
pub async fn install_gscore(gscore_dir: &Path, cfg: &GscoreConfig) -> Result<()> {
  if !gscore_dir.join(".git").exists() && !gscore_dir.join("pyproject.toml").exists() {
    let repo_url = resolve_gscore_repo_url(&cfg.git_source)?;
    if let Some(parent) = gscore_dir.parent()
      && !parent.as_os_str().is_empty()
    {
      std::fs::create_dir_all(parent)
        .map_err(|e| PhiliaError::msg(format!("failed to create {}: {e}", parent.display())))?;
    }
    info!(url = %repo_url, dir = %gscore_dir.display(), "cloning gsuid_core");
    run_checked_command(
      "git",
      &[
        "clone",
        "--depth",
        "1",
        &repo_url,
        &gscore_dir.to_string_lossy(),
      ],
      None,
      cfg,
    )
    .await?;
  }

  run_uv_sync(gscore_dir, cfg, &["sync", "--no-dev"]).await?;
  preseed_gscore_config(gscore_dir, cfg)?;
  Ok(())
}

/// Pulls latest `gsuid_core` changes and runs `uv sync --no-dev`.
pub async fn update_gscore(gscore_dir: &Path, cfg: &GscoreConfig) -> Result<()> {
  if !gscore_dir.exists() {
    return Err(PhiliaError::msg(format!(
      "gsuid_core directory does not exist: {}",
      gscore_dir.display()
    )));
  }
  run_checked_command("git", &["pull", "--ff-only"], Some(gscore_dir), cfg).await?;
  run_uv_sync(gscore_dir, cfg, &["sync", "--no-dev"]).await?;
  Ok(())
}

/// Installs a GsCore plugin into `<gscore_dir>/gsuid_core/plugins/<name>`.
pub async fn install_gscore_plugin(
  gscore_dir: &Path,
  name_or_url: &str,
  cfg: &GscoreConfig,
) -> Result<String> {
  let (name, repo_url) = resolve_plugin_repo_url(name_or_url, &cfg.git_source)?;
  let plugins_dir = gscore_dir.join("gsuid_core").join("plugins");
  std::fs::create_dir_all(&plugins_dir)
    .map_err(|e| PhiliaError::msg(format!("failed to create {}: {e}", plugins_dir.display())))?;
  let target = plugins_dir.join(&name);
  if target.exists() {
    return Err(PhiliaError::msg(format!(
      "plugin '{name}' is already installed at {}",
      target.display()
    )));
  }
  info!(plugin = %name, url = %repo_url, "cloning GsCore plugin");
  run_checked_command(
    "git",
    &[
      "clone",
      "--depth",
      "1",
      &repo_url,
      &target.to_string_lossy(),
    ],
    None,
    cfg,
  )
  .await?;
  Ok(name)
}

/// Updates one GsCore plugin or all installed plugins (`"all"` or `None`).
pub async fn update_gscore_plugin(
  gscore_dir: &Path,
  target_name: Option<&str>,
  cfg: &GscoreConfig,
) -> Result<Vec<String>> {
  let plugins_dir = gscore_dir.join("gsuid_core").join("plugins");
  let names = match target_name.map(str::trim).filter(|s| !s.is_empty()) {
    None | Some("all") => list_installed_plugins(gscore_dir),
    Some(name) => {
      validate_plugin_name(name)?;
      vec![name.to_string()]
    }
  };
  let mut updated = Vec::new();
  for name in names {
    let dir = plugins_dir.join(&name);
    if !dir.join(".git").exists() {
      continue;
    }
    run_checked_command("git", &["pull", "--ff-only"], Some(&dir), cfg).await?;
    updated.push(name);
  }
  Ok(updated)
}

/// Removes an installed GsCore plugin directory safely after validating its name.
pub fn remove_gscore_plugin(gscore_dir: &Path, name: &str) -> Result<()> {
  let trimmed = name.trim();
  validate_plugin_name(trimmed)?;
  let target = gscore_dir.join("gsuid_core").join("plugins").join(trimmed);
  if !target.exists() {
    return Err(PhiliaError::msg(format!(
      "plugin '{trimmed}' is not installed"
    )));
  }
  std::fs::remove_dir_all(&target)
    .map_err(|e| PhiliaError::msg(format!("failed to remove {}: {e}", target.display())))?;
  Ok(())
}

async fn run_uv_sync(gscore_dir: &Path, cfg: &GscoreConfig, args: &[&str]) -> Result<()> {
  run_checked_command(&cfg.uv_bin, args, Some(gscore_dir), cfg).await
}

async fn run_checked_command(
  program: &str,
  args: &[&str],
  cwd: Option<&Path>,
  cfg: &GscoreConfig,
) -> Result<()> {
  let mut cmd = Command::new(program);
  cmd.args(args);
  if let Some(dir) = cwd {
    cmd.current_dir(dir);
  }
  cmd
    .env("UV_DEFAULT_INDEX", resolve_pypi_index_url(&cfg.pypi_index))
    .env_remove("UV_RUN_RECURSION_DEPTH")
    .env_remove("UV_INTERNAL__RECURSION_DEPTH")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

  let output = cmd
    .output()
    .await
    .map_err(|e| PhiliaError::msg(format!("failed to execute '{program}': {e}")))?;
  if !output.status.success() {
    let stderr = String::from_utf8_lossy(&output.stderr);
    return Err(PhiliaError::msg(format!(
      "command '{program} {}' exited with {}: {}",
      args.join(" "),
      output.status,
      stderr.trim()
    )));
  }
  Ok(())
}

fn strip_ansi(input: &str) -> String {
  static ANSI_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
  let re = ANSI_RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid ansi regex"));
  re.replace_all(input, "").into_owned()
}

/// Polls `GET http://{connect_host}:{port}/api/system/health` until ready or timeout.
async fn probe_http_health_once(host: &str, port: u16) -> bool {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  let addr = format!("{host}:{port}");
  let Ok(Ok(mut stream)) = tokio::time::timeout(
    Duration::from_secs(2),
    tokio::net::TcpStream::connect(&addr),
  )
  .await
  else {
    return false;
  };
  let req =
    format!("GET /api/system/health HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
  if tokio::time::timeout(Duration::from_secs(2), stream.write_all(req.as_bytes()))
    .await
    .is_err()
  {
    return false;
  }
  let mut buf = [0u8; 256];
  let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await else {
    return false;
  };
  if n == 0 {
    return false;
  }
  let head = String::from_utf8_lossy(&buf[..n]);
  head
    .lines()
    .next()
    .is_some_and(|line| line.starts_with("HTTP/1.1 2") || line.starts_with("HTTP/1.0 2"))
}

/// Polls `GET http://{connect_host}:{port}/api/system/health` until ready or timeout.
pub async fn wait_for_health(cfg: &GscoreConfig, timeout: Duration) -> Result<()> {
  let host = cfg.connect_host();
  let port = cfg.port;
  let url = format!("http://{host}:{port}/api/system/health");
  let deadline = Instant::now() + timeout;
  loop {
    if probe_http_health_once(host, port).await {
      info!(url = %url, "GsCore health check succeeded");
      return Ok(());
    }
    if Instant::now() >= deadline {
      return Err(PhiliaError::msg(format!(
        "GsCore health check timed out after {}s at {url}",
        timeout.as_secs()
      )));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

#[derive(Debug, Clone)]
pub struct SupervisorSnapshot {
  pub running: bool,
  pub pid: Option<u32>,
  pub gscore_dir: PathBuf,
  pub crash_loop_tripped: bool,
  pub last_exit_code: Option<i32>,
}

/// Supervises the managed GsCore child process lifecycle.
pub struct GsCoreSupervisor {
  pub cfg: GscoreConfig,
  pub gscore_dir: PathBuf,
  running: Arc<AtomicBool>,
  current_pid: Arc<AtomicU32>,
  crash_loop_tripped: Arc<AtomicBool>,
  last_exit_code: Arc<Mutex<Option<i32>>>,
  shutdown: Arc<AtomicBool>,
  restart_notify: Arc<Notify>,
  active_child: Arc<Mutex<Option<Child>>>,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl GsCoreSupervisor {
  pub fn new(cfg: GscoreConfig, gscore_dir: PathBuf) -> Arc<Self> {
    Arc::new(Self {
      cfg,
      gscore_dir,
      running: Arc::new(AtomicBool::new(false)),
      current_pid: Arc::new(AtomicU32::new(0)),
      crash_loop_tripped: Arc::new(AtomicBool::new(false)),
      last_exit_code: Arc::new(Mutex::new(None)),
      shutdown: Arc::new(AtomicBool::new(false)),
      restart_notify: Arc::new(Notify::new()),
      active_child: Arc::new(Mutex::new(None)),
      task: Mutex::new(None),
    })
  }

  pub async fn snapshot(&self) -> SupervisorSnapshot {
    let pid = self.current_pid.load(Ordering::Relaxed);
    SupervisorSnapshot {
      running: self.running.load(Ordering::Relaxed),
      pid: (pid != 0).then_some(pid),
      gscore_dir: self.gscore_dir.clone(),
      crash_loop_tripped: self.crash_loop_tripped.load(Ordering::Relaxed),
      last_exit_code: *self.last_exit_code.lock().await,
    }
  }

  pub fn request_restart(&self) {
    self.restart_notify.notify_one();
  }

  /// Prepares `gsuid_core` (auto-install + preload plugins + config pre-seed) and starts supervision.
  pub async fn start(self: &Arc<Self>) -> Result<()> {
    if self.cfg.python_cmd.is_none()
      && !self.gscore_dir.join("pyproject.toml").exists()
      && self.cfg.auto_install
    {
      install_gscore(&self.gscore_dir, &self.cfg).await?;
    }

    for plugin in &self.cfg.preload_plugins {
      if let Err(err) = install_gscore_plugin(&self.gscore_dir, plugin, &self.cfg).await {
        warn!(plugin = %plugin, error = %err, "preload GsCore plugin skipped");
      }
    }

    preseed_gscore_config(&self.gscore_dir, &self.cfg)?;

    self.shutdown.store(false, Ordering::SeqCst);
    self.crash_loop_tripped.store(false, Ordering::SeqCst);

    let sup = Arc::clone(self);
    let handle = tokio::spawn(async move {
      sup.run_loop().await;
    });
    *self.task.lock().await = Some(handle);
    Ok(())
  }

  pub async fn stop(&self) {
    self.shutdown.store(true, Ordering::SeqCst);
    self.restart_notify.notify_waiters();
    if let Some(mut child) = self.active_child.lock().await.take() {
      terminate_child(&mut child).await;
    }
    if let Some(handle) = self.task.lock().await.take() {
      let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    self.running.store(false, Ordering::Relaxed);
    self.current_pid.store(0, Ordering::Relaxed);
  }

  fn build_spawn_command(&self) -> Command {
    let mut cmd = if let Some(ref custom) = self.cfg.python_cmd {
      let parts = split_command_line(custom);
      let program = parts.first().cloned().unwrap_or_else(|| {
        if cfg!(windows) {
          "python".to_string()
        } else {
          "python3".to_string()
        }
      });
      let mut c = Command::new(program);
      if parts.len() > 1 {
        c.args(&parts[1..]);
      }
      c
    } else {
      let mut c = Command::new(&self.cfg.uv_bin);
      c.args(["run", "core"]);
      c
    };

    cmd
      .current_dir(&self.gscore_dir)
      .env("GSUID_CORE_SUPERVISED", "1")
      .env("PYTHONUNBUFFERED", "1")
      .env(
        "GSUID_PLAYWRIGHT_AUTOINSTALL",
        if self.cfg.playwright_autoinstall {
          "1"
        } else {
          "0"
        },
      )
      .env(
        "UV_DEFAULT_INDEX",
        resolve_pypi_index_url(&self.cfg.pypi_index),
      )
      .env_remove("UV_RUN_RECURSION_DEPTH")
      .env_remove("UV_INTERNAL__RECURSION_DEPTH")
      .stdout(Stdio::piped())
      .stderr(Stdio::piped());
    cmd
  }

  async fn run_loop(self: Arc<Self>) {
    let mut crash_times: VecDeque<Instant> = VecDeque::new();
    let mut backoff_secs: u64 = 1;

    while !self.shutdown.load(Ordering::SeqCst) {
      let mut cmd = self.build_spawn_command();
      let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
          error!(error = %err, "failed to spawn managed GsCore process");
          self.running.store(false, Ordering::Relaxed);
          self.current_pid.store(0, Ordering::Relaxed);
          tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
          backoff_secs = (backoff_secs * 2).min(30);
          continue;
        }
      };

      let pid = child.id().unwrap_or(0);
      self.current_pid.store(pid, Ordering::Relaxed);
      self.running.store(true, Ordering::Relaxed);
      info!(pid, dir = %self.gscore_dir.display(), "spawned managed GsCore process");

      if let Some(stdout) = child.stdout.take() {
        tokio::spawn(async move {
          let mut lines = BufReader::new(stdout).lines();
          while let Ok(Some(line)) = lines.next_line().await {
            let clean = strip_ansi(&line);
            if !clean.trim().is_empty() {
              info!(target: "gscore_proc", "{clean}");
            }
          }
        });
      }
      if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
          let mut lines = BufReader::new(stderr).lines();
          while let Ok(Some(line)) = lines.next_line().await {
            let clean = strip_ansi(&line);
            if !clean.trim().is_empty() {
              warn!(target: "gscore_proc", "{clean}");
            }
          }
        });
      }

      *self.active_child.lock().await = Some(child);

      let mut manual_restart = false;
      let status = loop {
        tokio::select! {
          _ = self.restart_notify.notified() => {
            manual_restart = true;
            if let Some(mut c) = self.active_child.lock().await.take() {
              terminate_child(&mut c).await;
            }
            break None;
          }
          () = tokio::time::sleep(Duration::from_millis(100)) => {
            let mut guard = self.active_child.lock().await;
            if let Some(ref mut c) = *guard {
              match c.try_wait() {
                Ok(Some(st)) => {
                  let _ = guard.take();
                  break Some(st);
                }
                Ok(None) => {}
                Err(err) => {
                  warn!(error = %err, "try_wait on managed GsCore process failed");
                  let _ = guard.take();
                  break None;
                }
              }
            } else {
              break None;
            }
          }
        }
      };

      self.running.store(false, Ordering::Relaxed);
      self.current_pid.store(0, Ordering::Relaxed);

      if self.shutdown.load(Ordering::SeqCst) {
        info!("managed GsCore supervisor shutting down cleanly");
        return;
      }

      if manual_restart {
        info!("restarting managed GsCore process by request");
        tokio::time::sleep(Duration::from_millis(300)).await;
        continue;
      }

      let code = status.and_then(|s| s.code());
      *self.last_exit_code.lock().await = code;

      match code {
        Some(0) => {
          info!("managed GsCore exited with code 0; not respawning");
          return;
        }
        Some(EXIT_CODE_RESTART) => {
          info!("managed GsCore requested restart (exit code 51)");
          let pending = self.gscore_dir.join("data").join("pending_dep_sync.json");
          if pending.is_file() {
            info!("pending_dep_sync.json detected; running uv sync --inexact --no-install-project");
            if let Err(err) = run_uv_sync(
              &self.gscore_dir,
              &self.cfg,
              &["sync", "--inexact", "--no-install-project"],
            )
            .await
            {
              warn!(error = %err, "pending dependency sync failed");
            } else {
              let _ = std::fs::remove_file(&pending);
            }
          }
          backoff_secs = 1;
          tokio::time::sleep(Duration::from_secs(1)).await;
        }
        other => {
          let now = Instant::now();
          crash_times.push_back(now);
          while let Some(&front) = crash_times.front() {
            if now.duration_since(front) > CRASH_WINDOW {
              crash_times.pop_front();
            } else {
              break;
            }
          }
          if crash_times.len() >= MAX_CRASHES_IN_WINDOW {
            self.crash_loop_tripped.store(true, Ordering::SeqCst);
            warn!(
              exit_code = ?other,
              "managed GsCore crash-loop circuit breaker tripped ({MAX_CRASHES_IN_WINDOW} crashes in {}s); stopping respawn",
              CRASH_WINDOW.as_secs()
            );
            return;
          }
          warn!(
            exit_code = ?other,
            retry_in_secs = backoff_secs,
            "managed GsCore exited unexpectedly; scheduling respawn"
          );
          tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
          backoff_secs = (backoff_secs * 2).min(30);
        }
      }
    }
  }
}

pub fn split_command_line(input: &str) -> Vec<String> {
  let mut parts = Vec::new();
  let mut current = String::new();
  let mut quote: Option<char> = None;
  for ch in input.chars() {
    match (quote, ch) {
      (Some(q), c) if c == q => quote = None,
      (None, '\'' | '"') => quote = Some(ch),
      (None, c) if c.is_whitespace() => {
        if !current.is_empty() {
          parts.push(std::mem::take(&mut current));
        }
      }
      (_, c) => current.push(c),
    }
  }
  if !current.is_empty() {
    parts.push(current);
  }
  parts
}

async fn terminate_child(child: &mut Child) {
  let Some(pid) = child.id() else {
    let _ = child.kill().await;
    return;
  };

  #[cfg(unix)]
  {
    // SAFETY: sending SIGTERM to a valid child PID we spawned.
    unsafe {
      libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
      .await
      .is_ok()
    {
      return;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
  }

  #[cfg(windows)]
  {
    let _ = Command::new("taskkill")
      .args(["/T", "/F", "/PID", &pid.to_string()])
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .status()
      .await;
    let _ = child.kill().await;
    let _ = child.wait().await;
  }

  #[cfg(not(any(unix, windows)))]
  {
    let _ = child.kill().await;
    let _ = child.wait().await;
  }
}
