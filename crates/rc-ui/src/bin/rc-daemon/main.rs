//! RabbitControl 系统后台守护进程（`com.rabbitcontrol.daemon`）。
//!
//! 职责：
//! 1. 开机自检（对比 `kern.boottime` / `boot_id` 与 `run/boot-marker`），若系统重启则清除
//!    上一会话留下的 `manual-stop` 退出标记，恢复无人值守保活；若同一次开机内用户刚
//!    主动执行过「整体退出」且 `manual-stop` 存在，则主动退出避免被拉起。
//! 2. 维护高熵 IPC 共享密钥（`run/ipc.secret`）与 `daemon.sock` 本地控制接口。
//! 3. 作为认证与证书单点后台维护者，周期刷新 Access Token 并在 `< 48h` 时静默续签设备
//!    mTLS 证书，续签或配置变更后通知 `rc-host-agent` 热加载。

#![deny(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_ui::app_prefs;
use rc_ui::auth_client::{AuthClientError, AuthMaintainerHandle, AuthSessionManager};
use rc_ui::cert_manager::CertManager;
use rc_ui::config_paths;
use rc_ui::metal_attach;
use rc_ui::proxy;
use rc_ui::server_config;
use rc_ui::service_ipc::{
    current_exe_sha256, is_unix_socket_listening, read_or_create_ipc_secret,
    DaemonUpdateInstallStatus, IpcClient, IpcServer, ServiceRequest, ServiceResponse,
    ServiceSessionType,
};
use rc_ui::service_manager::daemon_guard::{
    check_daemon_launch_guard_for_current_process, handle_helper_cli_args_from_env,
};
use rc_ui::service_manager::permissions::{
    harden_config_tree_at, resolve_service_owner_uid, rotate_daemon_launchd_logs_in,
    tighten_dir_tree_shallow, tighten_path_mode_and_owner, MACOS_SYSTEM_LOG_DIR,
    MAX_DAEMON_LAUNCHD_LOG_BYTES,
};

/// 以 fail-closed + `O_NOFOLLOW` 方式读取共享 `prefs.json` 的 `allow_remote_power` 开关。
///
/// 任何符号链接、非常规文件、缺失/不可读或 JSON 损坏一律返回 `Err`，防止提权执行在配置异常时 fail-open。
fn read_allow_remote_power_fail_closed(prefs_path: &Path) -> Result<bool, String> {
    use std::fs::OpenOptions;
    use std::io::Read;

    if let Ok(meta) = std::fs::symlink_metadata(prefs_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("拒绝读取符号链接或非常规文件偏好配置，已中止远程电源操作".to_string());
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rc_ui::service_manager::permissions::MACOS_O_NOFOLLOW_NONBLOCK);
    }
    let file = opts
        .open(prefs_path)
        .map_err(|e| format!("无法安全读取偏好配置（fail-closed）：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法读取偏好配置属性（fail-closed）：{e}"))?;
    if !meta.file_type().is_file() {
        return Err("偏好配置路径不是普通文件，已中止远程电源操作".to_string());
    }
    let mut raw = String::new();
    file.take(256 * 1024)
        .read_to_string(&mut raw)
        .map_err(|e| format!("读取偏好配置内容失败（fail-closed）：{e}"))?;
    let parsed: app_prefs::AppPrefs = serde_json::from_str(&raw)
        .map_err(|e| format!("偏好配置 JSON 损坏（fail-closed）：{e}"))?;
    Ok(parsed.allow_remote_power)
}

/// 启动期在 `prefs.json` 尚不存在时以原子 `create_new + O_NOFOLLOW` 落盘默认偏好，
/// 使全新安装无需先改设置即可通过 `read_allow_remote_power_fail_closed` 的严格 `ENOENT` 门禁。
fn materialize_default_prefs_if_missing(prefs_path: &Path) {
    use std::fs::OpenOptions;
    use std::io::Write;

    if let Some(parent) = prefs_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = rc_ui::service_manager::permissions::ensure_private_dir(parent);
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(rc_ui::service_manager::permissions::PRIVATE_FILE_MODE);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rc_ui::service_manager::permissions::MACOS_O_NOFOLLOW_NONBLOCK);
    }
    match opts.open(prefs_path) {
        Ok(mut file) => {
            let write_ok = serde_json::to_string_pretty(&app_prefs::AppPrefs::default())
                .ok()
                .is_some_and(|json| {
                    file.write_all(json.as_bytes()).is_ok()
                        && file.write_all(b"\n").is_ok()
                        && file.sync_all().is_ok()
                });
            drop(file);
            if write_ok {
                tighten_path_mode_and_owner(prefs_path);
            } else {
                let _ = std::fs::remove_file(prefs_path);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            eprintln!(
                "[rc-daemon] 启动期初始化默认偏好文件失败 {}: {e}",
                prefs_path.display()
            );
        }
    }
}

fn current_os_boot_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

struct BootCheckOutcome {
    should_run: bool,
    cold_boot: bool,
}

fn ensure_boot_state_and_should_run() -> BootCheckOutcome {
    let stop_path = config_paths::manual_stop_path();
    let boot_path = config_paths::boot_marker_path();

    if let Some(cur_boot) = current_os_boot_id() {
        let prev_boot = fs::read_to_string(&boot_path)
            .ok()
            .map(|s| s.trim().to_string());
        if prev_boot.as_deref() != Some(cur_boot.as_str()) {
            // 检测到系统已重启：清除上次关机前「整体退出」遗留标记，恢复无人值守。
            if stop_path.exists() {
                let _ = fs::remove_file(&stop_path);
            }
            if let Some(parent) = boot_path.parent() {
                let _ = rc_ui::service_manager::permissions::ensure_private_dir(parent);
            }
            let _ =
                config_paths::write_private_file(&boot_path, format!("{cur_boot}\n").as_bytes());
            tighten_path_mode_and_owner(&boot_path);
            return BootCheckOutcome {
                should_run: true,
                cold_boot: true,
            };
        }
    }

    BootCheckOutcome {
        should_run: !stop_path.exists(),
        cold_boot: false,
    }
}

fn tighten_daemon_auth_and_certs() {
    tighten_path_mode_and_owner(&rc_ui::auth_client::default_auth_path());
    tighten_dir_tree_shallow(&rc_ui::cert_manager::default_certs_dir());
}

/// 证书续签后向 `rc-host-agent` 推送 `RefreshAuthAndCerts` 的最大尝试次数。
const AGENT_NOTIFY_MAX_ATTEMPTS: usize = 3;
/// 证书续签通知重试退避间隔（每次等待均可被 `stop_flag` 或代际取消标志立即打断）。
const AGENT_NOTIFY_RETRY_BACKOFFS: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_millis(600)];

fn sleep_interruptible(duration: Duration, cancel_flags: &[&AtomicBool]) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel_flags.iter().any(|f| f.load(Ordering::Acquire)) {
            return false;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(20)));
    }
    !cancel_flags.iter().any(|f| f.load(Ordering::Acquire))
}

fn notify_agent_refresh_with_retry_using<F>(
    max_attempts: usize,
    backoffs: &[Duration],
    cancel_flags: &[&AtomicBool],
    mut call_once: F,
) -> Result<(), String>
where
    F: FnMut() -> Result<(), String>,
{
    let attempts = max_attempts.max(1);
    let mut last_err = String::new();
    for attempt in 0..attempts {
        if cancel_flags.iter().any(|f| f.load(Ordering::Acquire)) {
            return Err("cancelled".to_string());
        }
        match call_once() {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = err;
                if attempt + 1 < attempts {
                    let delay = backoffs
                        .get(attempt)
                        .copied()
                        .unwrap_or_else(|| Duration::from_millis(200));
                    if !sleep_interruptible(delay, cancel_flags) {
                        return Err("cancelled".to_string());
                    }
                }
            }
        }
    }
    Err(last_err)
}

fn spawn_notify_agent_refresh_with_retry(
    thread_name: &'static str,
    agent_sock: std::path::PathBuf,
    secret: String,
    stop_flag: Arc<AtomicBool>,
    gen_cancel: Option<Arc<AtomicBool>>,
) {
    let _ = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let cancel_refs: Vec<&AtomicBool> = match gen_cancel.as_deref() {
                Some(g) => vec![stop_flag.as_ref(), g],
                None => vec![stop_flag.as_ref()],
            };
            let res = notify_agent_refresh_with_retry_using(
                AGENT_NOTIFY_MAX_ATTEMPTS,
                &AGENT_NOTIFY_RETRY_BACKOFFS,
                &cancel_refs,
                || {
                    IpcClient::call_with_secret(
                        &agent_sock,
                        &secret,
                        ServiceRequest::RefreshAuthAndCerts,
                        Duration::from_secs(2),
                    )
                    .map(|_| ())
                },
            );
            if let Err(err) = res {
                if !cancel_refs.iter().any(|f| f.load(Ordering::Acquire)) {
                    eprintln!(
                        "[rc-daemon] 通知 rc-host-agent 刷新认证/证书失败（已重试 {} 次）：{err}",
                        AGENT_NOTIFY_MAX_ATTEMPTS
                    );
                }
            }
        });
}

struct DaemonRuntime {
    auth: Arc<AuthSessionManager>,
    maintainer: Mutex<Option<AuthMaintainerHandle>>,
    maintainer_cancel: Mutex<Option<Arc<AtomicBool>>>,
    auth_sync_lock: Mutex<()>,
    install_lock: Mutex<()>,
    install_status: Mutex<DaemonUpdateInstallStatus>,
    power_exec_inflight: Arc<AtomicBool>,
    ipc_secret: String,
    stop_flag: Arc<AtomicBool>,
}

impl DaemonRuntime {
    fn reload_auth_from_disk(
        &self,
        ensure_cert: bool,
    ) -> Result<Option<rc_ui::auth_client::StoredAuthSession>, rc_ui::auth_client::AuthClientError>
    {
        let cfg = server_config::load_from_path(&server_config::default_config_path());
        self.auth.update_server_config(cfg);
        let res = if ensure_cert {
            self.auth.reload_from_disk()
        } else {
            self.auth.reload_session_from_disk_without_cert_check()
        };
        tighten_daemon_auth_and_certs();
        res
    }

    fn notify_agent_refresh_async(&self) {
        spawn_notify_agent_refresh_with_retry(
            "rc-daemon-kick-notify",
            config_paths::agent_socket_path(),
            self.ipc_secret.clone(),
            Arc::clone(&self.stop_flag),
            None,
        );
    }

    fn restart_maintainer(&self) {
        let auth = Arc::clone(&self.auth);
        let agent_sock = config_paths::agent_socket_path();
        let secret = self.ipc_secret.clone();
        let agent_sock_kick = agent_sock.clone();
        let secret_kick = secret.clone();
        let stop_for_cert = Arc::clone(&self.stop_flag);
        let stop_for_kick = Arc::clone(&self.stop_flag);
        let gen_cancel = Arc::new(AtomicBool::new(false));
        let gen_cancel_cert = Arc::clone(&gen_cancel);
        let gen_cancel_kick = Arc::clone(&gen_cancel);

        if let Some(prev_cancel) = self
            .maintainer_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(gen_cancel)
        {
            prev_cancel.store(true, Ordering::Release);
        }

        let new_handle = auth.spawn_background_maintainer_with_callbacks(
            Duration::from_secs(30),
            || {
                let cfg = server_config::load_from_path(&server_config::default_config_path());
                cfg.cached_device_id
            },
            move || {
                tighten_daemon_auth_and_certs();
                spawn_notify_agent_refresh_with_retry(
                    "rc-daemon-cert-notify",
                    agent_sock.clone(),
                    secret.clone(),
                    Arc::clone(&stop_for_cert),
                    Some(Arc::clone(&gen_cancel_cert)),
                );
            },
            move |reason| {
                eprintln!("[rc-daemon] 认证需要重新登录: {reason}");
                spawn_notify_agent_refresh_with_retry(
                    "rc-daemon-kick-notify",
                    agent_sock_kick.clone(),
                    secret_kick.clone(),
                    Arc::clone(&stop_for_kick),
                    Some(Arc::clone(&gen_cancel_kick)),
                );
            },
        );

        let old = self
            .maintainer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(new_handle);
        if let Some(mut handle) = old {
            handle.stop();
        }
    }

    fn stop_maintainer(&self) {
        if let Some(prev_cancel) = self
            .maintainer_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev_cancel.store(true, Ordering::Release);
        }
        if let Some(mut handle) = self
            .maintainer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.stop();
        }
    }
}

fn bind_daemon_ipc_server(
    rt: Arc<DaemonRuntime>,
    binary_sha256: Option<String>,
    app_version: Option<String>,
    ipc_secret: String,
) -> Result<IpcServer, String> {
    let rt_ipc = rt;
    let binary_sha_ipc = binary_sha256;
    let app_ver_ipc = app_version;
    IpcServer::bind_exclusive(
        config_paths::daemon_socket_path(),
        ipc_secret,
        move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: std::process::id(),
                session_type: ServiceSessionType::Standalone,
                binary_sha256: binary_sha_ipc.clone(),
                app_version: app_ver_ipc.clone(),
            },
            ServiceRequest::RefreshAuthAndCerts => {
                let latest_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
                proxy::set_global_proxy_config(latest_prefs.proxy);
                let _sync = rt_ipc
                    .auth_sync_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let _ = rt_ipc.reload_auth_from_disk(true);
                rt_ipc.restart_maintainer();
                ServiceResponse::Ok
            }
            ServiceRequest::ReloadPrefs => {
                let latest_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
                proxy::set_global_proxy_config(latest_prefs.proxy);
                ServiceResponse::Ok
            }
            ServiceRequest::ReloadHardwareCaps => ServiceResponse::Ok,
            ServiceRequest::EnsureAccessToken { failed_token } => {
                let _sync = rt_ipc
                    .auth_sync_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let disk_sess = rc_ui::auth_client::load_auth_session(&rt_ipc.auth.auth_path());
                let mem_sess = rt_ipc.auth.current_session();
                let need_reload = match (mem_sess, disk_sess) {
                    (None, Some(_)) | (Some(_), None) => true,
                    (Some(m), Some(d)) => {
                        !m.user_id.eq_ignore_ascii_case(d.user_id.trim())
                            || m.access_token != d.access_token
                            || m.refresh_token != d.refresh_token
                            || m.server_host != d.server_host
                            || m.api_port != d.api_port
                            || m.must_change_password != d.must_change_password
                    }
                    (None, None) => false,
                };
                if need_reload {
                    if let Err(err) = rt_ipc.reload_auth_from_disk(false) {
                        return match err {
                            AuthClientError::ReloginRequired(msg) => {
                                rt_ipc.notify_agent_refresh_async();
                                ServiceResponse::ReloginRequired { message: msg }
                            }
                            other => ServiceResponse::Error {
                                message: other.to_string(),
                            },
                        };
                    }
                }
                let res = match failed_token.as_deref() {
                    Some(tok) if !tok.is_empty() => rt_ipc.auth.refresh_after_unauthorized(tok),
                    _ => rt_ipc.auth.ensure_valid_access_token(),
                };
                tighten_daemon_auth_and_certs();
                match res {
                    Ok(_) => match rt_ipc.auth.current_session() {
                        Some(sess) => ServiceResponse::AuthSession(Box::new(sess)),
                        None => ServiceResponse::ReloginRequired {
                            message: "当前未登录".to_string(),
                        },
                    },
                    Err(AuthClientError::ReloginRequired(msg)) => {
                        rt_ipc.notify_agent_refresh_async();
                        ServiceResponse::ReloginRequired { message: msg }
                    }
                    Err(err) => ServiceResponse::Error {
                        message: err.to_string(),
                    },
                }
            }
            ServiceRequest::QuitAll => {
                let stop_path = config_paths::manual_stop_path();
                if !stop_path.exists() {
                    if let Err(err) = config_paths::write_private_file(&stop_path, b"manual-stop\n")
                    {
                        eprintln!("[rc-daemon] 写入 manual-stop 失败: {err}");
                    } else {
                        tighten_path_mode_and_owner(&stop_path);
                    }
                }
                rt_ipc.stop_flag.store(true, Ordering::Release);
                ServiceResponse::Ok
            }
            ServiceRequest::RestartForUpgrade => {
                // 绝不写入 manual-stop：保持 KeepAlive.PathState 满足条件，由 launchd 自动拉起新版二进制。
                rt_ipc.stop_flag.store(true, Ordering::Release);
                ServiceResponse::Ok
            }
            ServiceRequest::GetInstallUpdateStatus => {
                let st = rt_ipc
                    .install_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                ServiceResponse::InstallUpdateStatus(st)
            }
            ServiceRequest::ExecutePowerAction { action, force: _ } => {
                let Some(norm_action) = rc_ui::service_ipc::validate_power_action_wire(&action)
                else {
                    return ServiceResponse::Error {
                        message: "不支持的电源操作类型（仅允许 reboot / shutdown）".to_string(),
                    };
                };
                if rt_ipc.stop_flag.load(Ordering::Acquire) {
                    return ServiceResponse::Error {
                        message: "后台守护服务正在关闭，无法执行电源操作".to_string(),
                    };
                }
                let prefs_path = app_prefs::default_prefs_path();
                match read_allow_remote_power_fail_closed(&prefs_path) {
                    Ok(true) => {}
                    Ok(false) => {
                        return ServiceResponse::Error {
                            message: "本机已关闭允许远程重启或关机".to_string(),
                        };
                    }
                    Err(err) => {
                        return ServiceResponse::Error { message: err };
                    }
                }
                if rt_ipc
                    .power_exec_inflight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return ServiceResponse::Error {
                        message: "已有系统重启或关机指令正在执行中".to_string(),
                    };
                }
                let flag = if norm_action == "reboot" { "-r" } else { "-h" };
                let inflight_bg = Arc::clone(&rt_ipc.power_exec_inflight);
                // 先返回 ServiceResponse::Ok，再经短延迟触发 /sbin/shutdown，避免 UDS 提前 EOF 误报失败。
                let spawn_res = std::thread::Builder::new()
                    .name("rc-daemon-power-exec".to_string())
                    .spawn(move || {
                        std::thread::sleep(Duration::from_millis(150));
                        eprintln!("[rc-daemon] 正在执行系统电源指令: /sbin/shutdown {flag} now");
                        match std::process::Command::new("/sbin/shutdown")
                            .args([flag, "now"])
                            .status()
                        {
                            Ok(st) if st.success() => {}
                            Ok(st) => {
                                eprintln!("[rc-daemon] /sbin/shutdown {flag} now 退出异常: {st}");
                                inflight_bg.store(false, Ordering::Release);
                            }
                            Err(err) => {
                                eprintln!("[rc-daemon] 启动 /sbin/shutdown {flag} now 失败: {err}");
                                inflight_bg.store(false, Ordering::Release);
                            }
                        }
                    });
                if let Err(err) = spawn_res {
                    rt_ipc.power_exec_inflight.store(false, Ordering::Release);
                    return ServiceResponse::Error {
                        message: format!("创建系统电源执行线程失败：{err}"),
                    };
                }
                ServiceResponse::Ok
            }
            ServiceRequest::InstallVerifiedUpdate {
                dmg_path,
                expected_sha256,
                target_app_path,
            } => {
                let Ok(_guard) = rt_ipc.install_lock.try_lock() else {
                    return ServiceResponse::Error {
                        message: "已有更新安装任务正在执行，请稍候".to_string(),
                    };
                };
                if rt_ipc.stop_flag.load(Ordering::Acquire) {
                    return ServiceResponse::Error {
                        message: "后台守护服务正在关闭，请稍后重试".to_string(),
                    };
                }
                let norm_sha = expected_sha256.to_ascii_lowercase();
                let started_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                *rt_ipc
                    .install_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = DaemonUpdateInstallStatus::Running {
                    expected_sha256: norm_sha.clone(),
                    started_at_unix_sec: started_at,
                };
                struct InstallStatusDropGuard<'a> {
                    slot: &'a Mutex<DaemonUpdateInstallStatus>,
                    sha: String,
                    finalized: bool,
                }
                impl Drop for InstallStatusDropGuard<'_> {
                    fn drop(&mut self) {
                        if !self.finalized {
                            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                DaemonUpdateInstallStatus::Failed {
                                    expected_sha256: self.sha.clone(),
                                    message: "后台更新安装任务异常中断".to_string(),
                                };
                        }
                    }
                }
                let mut status_guard = InstallStatusDropGuard {
                    slot: &rt_ipc.install_status,
                    sha: norm_sha.clone(),
                    finalized: false,
                };
                match rc_ui::updater_macos::install_verified_dmg_from_daemon(
                    std::path::Path::new(&dmg_path),
                    &norm_sha,
                    std::path::Path::new(&target_app_path),
                ) {
                    Ok(()) => {
                        *rt_ipc
                            .install_status
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) =
                            DaemonUpdateInstallStatus::Succeeded {
                                expected_sha256: norm_sha,
                            };
                        status_guard.finalized = true;
                        ServiceResponse::Ok
                    }
                    Err(message) => {
                        *rt_ipc
                            .install_status
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) =
                            DaemonUpdateInstallStatus::Failed {
                                expected_sha256: norm_sha,
                                message: message.clone(),
                            };
                        status_guard.finalized = true;
                        ServiceResponse::Error { message }
                    }
                }
            }
            _ => ServiceResponse::Ok,
        },
    )
}

fn main() {
    let cli_version = rc_ui::updater_macos::resolve_current_app_version();
    if let Some(code) = handle_helper_cli_args_from_env("rc-daemon", &cli_version) {
        std::process::exit(code);
    }

    let daemon_sock = config_paths::daemon_socket_path();
    if let Err(err) = check_daemon_launch_guard_for_current_process(&daemon_sock) {
        eprintln!("[rc-daemon] {err}");
        std::process::exit(1);
    }

    rc_platform_macos::register_all();

    let daemon_log_dir = Path::new(MACOS_SYSTEM_LOG_DIR);
    rotate_daemon_launchd_logs_in(daemon_log_dir, MAX_DAEMON_LAUNCHD_LOG_BYTES);

    let boot = ensure_boot_state_and_should_run();
    if !boot.should_run {
        return;
    }

    // 启动期无符号链接递归自愈系统配置目录（收敛至 U:wheel 0700/0600）；
    // 仅在刚开机冷启动且检测到旧版宽松权限位时一并轮换 ipc.secret，避免桌面热升级撕裂在途 Agent。
    let mut rotated_previous_secret: Option<String> = None;
    if config_paths::is_service_managed() {
        let cfg_root = config_paths::config_dir();
        let owner_uid = resolve_service_owner_uid();
        let report = harden_config_tree_at(&cfg_root, owner_uid, boot.cold_boot);
        if report.hardened_dirs > 0
            || report.hardened_files > 0
            || report.removed_symlinks > 0
            || report.rotated_ipc_secret
        {
            eprintln!(
                "[rc-daemon] 启动期权限自愈完成: dirs={}, files={}, removed_symlinks={}, rotated_secret={}",
                report.hardened_dirs,
                report.hardened_files,
                report.removed_symlinks,
                report.rotated_ipc_secret
            );
        }
        rotated_previous_secret = report.rotated_previous_secret;
    }

    let prefs_path = app_prefs::default_prefs_path();
    materialize_default_prefs_if_missing(&prefs_path);
    let initial_prefs = app_prefs::load_from_path(&prefs_path);
    proxy::set_global_proxy_config(initial_prefs.proxy);

    let binary_sha256 = current_exe_sha256();
    let app_version = Some(rc_ui::updater_macos::resolve_current_app_version());
    let secret_path = config_paths::ipc_secret_path();
    let ipc_secret = match read_or_create_ipc_secret(&secret_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[rc-daemon] 初始化 IPC 密钥失败: {e}");
            std::process::exit(1);
        }
    };
    // 若冷启动期间刚轮换了暴露过的旧 ipc.secret，且 LoginWindow Agent 恰好抢跑读入了旧密钥，
    // 立即以旧密钥通知其优雅重启以重新加载新密钥（若 Agent 尚未绑定 socket 则毫秒级 ECONNREFUSED 返回）。
    if let Some(prev_secret) = rotated_previous_secret {
        let agent_sock = config_paths::agent_socket_path();
        if agent_sock.exists() {
            let _ = IpcClient::call_with_secret(
                &agent_sock,
                &prev_secret,
                ServiceRequest::RestartForUpgrade,
                Duration::from_millis(500),
            );
        }
    }

    let cfg_path = server_config::default_config_path();
    let cfg = server_config::load_from_path(&cfg_path);
    let certs_dir = rc_ui::cert_manager::default_certs_dir();
    let cert_mgr = match CertManager::load_or_init(certs_dir) {
        Ok(mgr) => Arc::new(mgr),
        Err(e) => {
            eprintln!("[rc-daemon] 初始化设备证书管理器失败: {e}");
            std::process::exit(1);
        }
    };
    let auth_path = rc_ui::auth_client::default_auth_path();
    let auth = Arc::new(AuthSessionManager::new(cfg, auth_path, cert_mgr));
    let _ = auth.restore_on_startup();
    tighten_daemon_auth_and_certs();

    let stop_flag = Arc::new(AtomicBool::new(false));
    let _ = metal_attach::register_sigterm_flag(Arc::clone(&stop_flag));

    let rt = Arc::new(DaemonRuntime {
        auth,
        maintainer: Mutex::new(None),
        maintainer_cancel: Mutex::new(None),
        auth_sync_lock: Mutex::new(()),
        install_lock: Mutex::new(()),
        install_status: Mutex::new(DaemonUpdateInstallStatus::Idle),
        power_exec_inflight: Arc::new(AtomicBool::new(false)),
        ipc_secret: ipc_secret.clone(),
        stop_flag: Arc::clone(&stop_flag),
    });
    rt.restart_maintainer();

    let mut ipc_server = match bind_daemon_ipc_server(
        Arc::clone(&rt),
        binary_sha256.clone(),
        app_version.clone(),
        ipc_secret.clone(),
    ) {
        Ok(srv) => Some(srv),
        Err(e) => {
            eprintln!("[rc-daemon] 绑定 daemon.sock 失败: {e}");
            rt.stop_maintainer();
            std::process::exit(1);
        }
    };

    const SOCKET_WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);
    let mut last_log_rotate = Instant::now();
    let mut last_sock_check = Instant::now();
    while !stop_flag.load(Ordering::Acquire) {
        if config_paths::manual_stop_path().exists() {
            stop_flag.store(true, Ordering::Release);
            break;
        }
        if last_log_rotate.elapsed() >= Duration::from_secs(600) {
            rotate_daemon_launchd_logs_in(daemon_log_dir, MAX_DAEMON_LAUNCHD_LOG_BYTES);
            last_log_rotate = Instant::now();
        }
        if last_sock_check.elapsed() >= SOCKET_WATCHDOG_INTERVAL {
            last_sock_check = Instant::now();
            let intact = ipc_server
                .as_ref()
                .is_some_and(IpcServer::is_socket_inode_intact);
            if !intact {
                let sock_path = config_paths::daemon_socket_path();
                if is_unix_socket_listening(&sock_path) {
                    eprintln!(
                        "[rc-daemon] 检测到 {} 已被其他活跃实例接管，当前旧实例优雅退出",
                        sock_path.display()
                    );
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                eprintln!(
                    "[rc-daemon] 检测到 {} 缺失或变为无监听孤儿 socket，尝试原地重绑自愈",
                    sock_path.display()
                );
                if let Some(mut old_srv) = ipc_server.take() {
                    old_srv.stop();
                }
                if stop_flag.load(Ordering::Acquire) || config_paths::manual_stop_path().exists() {
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                match bind_daemon_ipc_server(
                    Arc::clone(&rt),
                    binary_sha256.clone(),
                    app_version.clone(),
                    ipc_secret.clone(),
                ) {
                    Ok(new_srv) => {
                        ipc_server = Some(new_srv);
                        eprintln!(
                            "[rc-daemon] 已成功重绑 {} 并恢复本地 IPC 服务",
                            sock_path.display()
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "[rc-daemon] 重绑 {} 失败（{err}），优雅退出交由 launchd 拉起新实例",
                            sock_path.display()
                        );
                        stop_flag.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    if let Some(mut srv) = ipc_server.take() {
        srv.stop();
    }
    // 持有 install_lock 直到进程退出：先排空任何已进入执行中的 InstallVerifiedUpdate，
    // 同时阻止在 stop_maintainer() 等待期间由迟到 IPC worker 启动新的安装。
    let _install_drain = rt.install_lock.lock().unwrap_or_else(|e| e.into_inner());
    rt.stop_maintainer();
}

#[cfg(test)]
mod tests;
