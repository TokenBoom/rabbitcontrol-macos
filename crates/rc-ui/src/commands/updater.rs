//! 应用版本解析、软件更新检查、自更新与远端触发更新 IPC 命令。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rc_ui::app_prefs::{self};
use rc_ui::config_paths;
use rc_ui::service_manager::{self, ServiceStatusReport};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::AppState;
use crate::window::labels::resolve_command_session_id;

use super::host::sync_prefs_from_disk_if_proxy;
use super::service_lifecycle::notify_background_services_reload;

/// 解析后的应用版本与构建元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppVersionInfo {
    /// 展示用语义版本号（优先取自 `.app/Contents/Info.plist` 的 `CFBundleShortVersionString`）。
    pub version: String,
    /// 包内构建号（优先取自 `CFBundleVersion`，未配置时回退至 `version`）。
    pub bundle_version: String,
    /// 构建标识（优先取自编译期 `RC_GIT_SHA`，空时在 `bundle_version != version` 场景回退至 `bundle_version`）。
    pub build: String,
}

/// Core 统一构建与协议版本元数据 DTO（面向前端 IPC，owned 字段便于序列化与反序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreBuildInfoDto {
    /// Core 语义化版本号（来自 `rc_client_core::version::core_version()`）。
    pub core_version: String,
    /// Core 构建时 Git 短提交哈希。
    pub git_commit: String,
    /// Core 构建时间戳。
    pub build_timestamp: String,
    /// 会话层控制协议版本号。
    pub session_protocol_version: u8,
    /// UDP P2P 打洞协议版本号。
    pub punch_version: u8,
    /// 局域网发现信标协议版本号。
    pub beacon_version: u8,
    /// Core 对外 ABI 版本号。
    pub abi_version: u32,
}

impl From<rc_client_core::version::CoreBuildInfo> for CoreBuildInfoDto {
    fn from(info: rc_client_core::version::CoreBuildInfo) -> Self {
        Self {
            core_version: info.core_version.to_string(),
            git_commit: info.git_commit.to_string(),
            build_timestamp: info.build_timestamp.to_string(),
            session_protocol_version: info.session_protocol_version,
            punch_version: info.punch_version,
            beacon_version: info.beacon_version,
            abi_version: info.abi_version,
        }
    }
}

/// 返回给前端「关于」弹窗的应用元信息（IPC `camelCase`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    /// 应用名称（如 `"RabbitControl"`）。
    pub name: String,
    /// 应用版本号（如 `"0.1.7"`）。
    pub version: String,
    /// 构建号或 Git 短 SHA（如 `"dbc3df3"`）。
    pub build: String,
    /// 应用 Bundle Identifier（如 `"com.rabbitcontrol.dev"`）。
    pub bundle_id: String,
    /// 操作系统名称（macOS 上展示 `"macOS"`）。
    pub os: String,
    /// CPU 架构（如 `"aarch64"` / `"x86_64"`）。
    pub arch: String,
    /// 开源许可证（如 `"AGPL-3.0-only"`）。
    pub license: String,
    /// 应用简介。
    pub description: String,
    /// Core 语义化版本号（来自 `rc_client_core::version::core_version()`）。
    #[serde(default)]
    pub core_version: String,
    /// Core 完整构建与协议版本元数据（来自 `rc_client_core::version::core_build_info()`）。
    #[serde(default)]
    pub core_build_info: Option<CoreBuildInfoDto>,
    /// 系统级后台服务（LaunchDaemon / LaunchAgent）是否已安装。
    #[serde(default)]
    pub service_installed: bool,
    /// `rc-daemon` 后台守护进程是否正在运行。
    #[serde(default)]
    pub daemon_running: bool,
    /// `rc-daemon` 实际运行的应用版本号（来自 IPC `Pong.app_version`，旧版本进程缺省为 `None`）。
    #[serde(default)]
    pub daemon_version: Option<String>,
    /// `rc-daemon` 运行中二进制与磁盘应用包是否不一致。
    #[serde(default)]
    pub daemon_outdated: bool,
    /// `rc-host-agent` 后台代理进程是否正在运行。
    #[serde(default)]
    pub agent_running: bool,
    /// `rc-host-agent` 实际运行的应用版本号（来自 IPC `Pong.app_version`，旧版本进程缺省为 `None`）。
    #[serde(default)]
    pub agent_version: Option<String>,
    /// `rc-host-agent` 运行中二进制与磁盘应用包是否不一致。
    #[serde(default)]
    pub agent_outdated: bool,
}

fn normalize_version_candidate(raw: &str) -> String {
    raw.trim().trim_start_matches('v').trim().to_string()
}

/// 从 `Info.plist` XML 文本中提取指定 `<key>` 对应的 `<string>` 值。
pub(super) fn parse_plist_string_value(plist_xml: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let key_idx = plist_xml.find(&key_tag)?;
    let after_key = &plist_xml[key_idx + key_tag.len()..];
    let trimmed = after_key.trim_start();
    let after_open = trimmed.strip_prefix("<string>")?;
    let end_idx = after_open.find("</string>")?;
    let val = after_open[..end_idx].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

/// 按 `Info.plist` → 编译期 `RC_APP_VERSION` → `CARGO_PKG_VERSION` 优先级解析版本信息。
pub(super) fn resolve_app_version_from_sources(
    plist_xml: Option<&str>,
    compile_version: &str,
    pkg_version: &str,
    git_sha: &str,
) -> AppVersionInfo {
    let plist_short = plist_xml
        .and_then(|xml| parse_plist_string_value(xml, "CFBundleShortVersionString"))
        .map(|s| normalize_version_candidate(&s))
        .filter(|s| !s.is_empty());
    let plist_bundle = plist_xml
        .and_then(|xml| parse_plist_string_value(xml, "CFBundleVersion"))
        .map(|s| normalize_version_candidate(&s))
        .filter(|s| !s.is_empty());
    let compile_ver = {
        let v = normalize_version_candidate(compile_version);
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    };
    let pkg_ver = normalize_version_candidate(pkg_version);

    let version = plist_short
        .or(compile_ver)
        .unwrap_or_else(|| pkg_ver.clone());
    let bundle_version = plist_bundle.unwrap_or_else(|| version.clone());
    let clean_sha = git_sha.trim().to_string();
    let build = if !clean_sha.is_empty() {
        clean_sha
    } else if bundle_version != version {
        bundle_version.clone()
    } else {
        String::new()
    };

    AppVersionInfo {
        version,
        bundle_version,
        build,
    }
}

static CURRENT_APP_VERSION_INFO: std::sync::OnceLock<AppVersionInfo> = std::sync::OnceLock::new();

/// 从指定可执行文件路径旁的 `../Info.plist` 读取并回退解析版本信息（无缓存，供启动期采样及单测使用）。
pub(crate) fn resolve_app_version_info_for_exe(exe_path: Option<&Path>) -> AppVersionInfo {
    let plist_xml = exe_path
        .and_then(|exe| {
            exe.parent()?
                .parent()
                .map(|contents| contents.join("Info.plist"))
        })
        .and_then(|plist_path| std::fs::read_to_string(plist_path).ok());

    resolve_app_version_from_sources(
        plist_xml.as_deref(),
        env!("RC_APP_VERSION"),
        env!("CARGO_PKG_VERSION"),
        env!("RC_GIT_SHA"),
    )
}

pub(super) fn resolve_cached_app_version_info_in(
    slot: &std::sync::OnceLock<AppVersionInfo>,
    resolve_exe: impl FnOnce() -> Option<PathBuf>,
) -> AppVersionInfo {
    slot.get_or_init(|| resolve_app_version_info_for_exe(resolve_exe().as_deref()))
        .clone()
}

/// 返回当前运行进程在启动期首次解析并固定缓存的应用包版本与构建号快照。
///
/// 进程生命周期内仅读取一次磁盘 `Info.plist`，避免热替换 `.app` 后旧进程错读新版号。
pub fn resolve_app_version_info() -> AppVersionInfo {
    resolve_cached_app_version_info_in(&CURRENT_APP_VERSION_INFO, || std::env::current_exe().ok())
}

/// 将 `ServiceStatusReport` 中的系统服务安装状态与后台进程实际运行版本注入 `AppInfo`。
pub(crate) fn apply_service_status_to_app_info(info: &mut AppInfo, svc: &ServiceStatusReport) {
    info.service_installed = svc.installed;
    info.daemon_running = svc.daemon_running;
    info.daemon_version = svc.daemon_version.clone();
    info.daemon_outdated = svc.daemon_outdated;
    info.agent_running = svc.agent_running;
    info.agent_version = svc.agent_version.clone();
    info.agent_outdated = svc.agent_outdated;
}

/// IPC 命令：获取当前应用名称、真实版本号、构建信息、运行环境与前后台服务版本元数据。
#[tauri::command]
pub async fn get_app_info(app: AppHandle) -> AppInfo {
    let ver = resolve_app_version_info();
    let pkg_info = app.package_info().clone();
    let config = app.config();
    let bundle_id = config.identifier.clone();
    let os = if cfg!(target_os = "macos") {
        "macOS".to_string()
    } else {
        std::env::consts::OS.to_string()
    };
    let description = config
        .bundle
        .short_description
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "低延迟远程桌面控制软件".to_string());

    let core_info = rc_client_core::version::core_build_info();
    let svc_status = tauri::async_runtime::spawn_blocking(service_manager::query_service_status)
        .await
        .unwrap_or_else(|_| service_manager::query_service_status());

    let mut info = AppInfo {
        name: pkg_info.name,
        version: ver.version,
        build: ver.build,
        bundle_id,
        os,
        arch: std::env::consts::ARCH.to_string(),
        license: env!("CARGO_PKG_LICENSE").to_string(),
        description,
        core_version: core_info.core_version.to_string(),
        core_build_info: Some(CoreBuildInfoDto::from(core_info)),
        service_installed: false,
        daemon_running: false,
        daemon_version: None,
        daemon_outdated: false,
        agent_running: false,
        agent_version: None,
        agent_outdated: false,
    };
    apply_service_status_to_app_info(&mut info, &svc_status);
    info
}

/// 构造 `UpdateCheckResult`（macOS 计算本机 `has_update` 与当前架构安装包；Windows 等远端平台仅返回目标 Release 与匹配安装包，不混入本机版本号）。
fn build_update_check_result_for_platform(
    platform: rc_ui::updater_macos::UpdateTargetPlatform,
    release: rc_ui::updater::ReleaseInfo,
) -> rc_ui::updater::UpdateCheckResult {
    match platform {
        rc_ui::updater_macos::UpdateTargetPlatform::Macos => {
            let current_version = rc_ui::updater_macos::resolve_current_app_version();
            let arch = rc_ui::updater_macos::current_macos_arch().to_string();
            let latest_version = release.version.clone();
            let has_update = rc_ui::updater::is_newer_version(&latest_version, &current_version);
            let selected_asset =
                rc_ui::updater_macos::select_asset_for_platform(&release, platform, &arch);
            rc_ui::updater::UpdateCheckResult {
                current_version,
                latest_version,
                has_update,
                arch,
                release,
                selected_asset,
            }
        }
        rc_ui::updater_macos::UpdateTargetPlatform::Windows => {
            let arch = "x86_64".to_string();
            let latest_version = release.version.clone();
            let selected_asset =
                rc_ui::updater_macos::select_asset_for_platform(&release, platform, &arch);
            rc_ui::updater::UpdateCheckResult {
                current_version: String::new(),
                latest_version,
                has_update: false,
                arch,
                release,
                selected_asset,
            }
        }
    }
}

/// IPC 命令：检查指定目标平台（默认 `macos`，支持 `windows`）最新版本并按平台隔离缓存在 `AppState`。
#[tauri::command]
pub async fn check_for_updates(
    target_os: Option<String>,
    app: AppHandle,
) -> Result<rc_ui::updater::UpdateCheckResult, String> {
    let platform =
        rc_ui::updater_macos::UpdateTargetPlatform::from_optional_os(target_os.as_deref())?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        let mirror_url = sync_prefs_from_disk_if_proxy(&state).update_mirror_url;
        let release =
            rc_ui::updater_macos::fetch_latest_release_for_platform(platform, &mirror_url)?;
        state
            .latest_releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(platform, release.clone());
        Ok(build_update_check_result_for_platform(platform, release))
    })
    .await
    .map_err(|e| format!("检查更新任务异常：{e}"))?
}

/// IPC 命令：读取指定目标平台（默认 `macos`，支持 `windows`）最近一次缓存的 Release 元数据。
#[tauri::command]
pub fn get_cached_release(
    target_os: Option<String>,
    state: State<'_, AppState>,
) -> Option<rc_ui::updater::ReleaseInfo> {
    let platform =
        rc_ui::updater_macos::UpdateTargetPlatform::from_optional_os(target_os.as_deref()).ok()?;
    state
        .latest_releases
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&platform)
        .cloned()
}

/// IPC 命令：读取「设置 → 网络」配置的更新镜像加速前缀（在阻塞线程池执行代理同步读盘）。
#[tauri::command]
pub async fn get_update_mirror_url(app: AppHandle) -> Result<String, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        sync_prefs_from_disk_if_proxy(&state).update_mirror_url
    })
    .await
    .map_err(|e| format!("读取更新镜像配置任务异常：{e}"))
}

/// IPC 命令：保存「设置 → 网络」更新镜像加速前缀至 `prefs.json` 并同步通知后台服务（在阻塞线程池执行）。
#[tauri::command]
pub async fn save_update_mirror_url(mirror_url: String, app: AppHandle) -> Result<String, String> {
    app.state::<AppState>().require_unlocked()?;
    let sanitized = rc_ui::updater::sanitize_update_mirror_url(&mirror_url)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs_path = app_prefs::default_prefs_path();
        let next_url = {
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _file_lock =
                rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))?;
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            next.apply_update_mirror_url(&sanitized)?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            let url = next.update_mirror_url.clone();
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
            url
        };
        notify_background_services_reload(&state, false);
        Ok(next_url)
    })
    .await
    .map_err(|e| format!("保存更新镜像配置任务异常：{e}"))?
}

/// IPC 命令：启动本机自更新（下载 → SHA-256 校验 → codesign 证书钉扎 → 原子替换 → 重启）。
#[tauri::command]
pub async fn start_self_update(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    state.require_unlocked()?;
    if !cfg!(target_os = "macos") {
        return Err("当前平台暂不支持自动安装更新".to_string());
    }
    if state
        .self_update_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("正在执行本机更新，请勿重复操作".to_string());
    }
    state.self_update_cancel.store(false, Ordering::Release);

    let running_flag = Arc::clone(&state.self_update_running);
    let cancel_flag = Arc::clone(&state.self_update_cancel);
    let app_bg = app.clone();

    std::thread::Builder::new()
        .name("rc-self-update".to_string())
        .spawn(move || {
            struct RunningGuard(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for RunningGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = RunningGuard(running_flag);

            let emit_progress = |p: rc_ui::updater::UpdateProgress| {
                let _ = app_bg.emit("updater://progress", &p);
            };

            let st = app_bg.state::<AppState>();
            let mirror_url = sync_prefs_from_disk_if_proxy(&st).update_mirror_url;
            let cached = st
                .latest_releases
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&rc_ui::updater_macos::UpdateTargetPlatform::Macos)
                .cloned();
            let release = match cached {
                Some(r) => r,
                None => match rc_ui::updater_macos::fetch_latest_release(&mirror_url) {
                    Ok(r) => {
                        st.latest_releases
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(rc_ui::updater_macos::UpdateTargetPlatform::Macos, r.clone());
                        r
                    }
                    Err(err) => {
                        emit_progress(rc_ui::updater::UpdateProgress {
                            stage: rc_ui::updater::UpdateStage::Failed,
                            progress_pct: 0,
                            downloaded_bytes: 0,
                            total_bytes: 0,
                            target_version: String::new(),
                            message: err.clone(),
                            need_controller_relay: false,
                            error: Some(err),
                        });
                        return;
                    }
                },
            };

            let current_ver = rc_ui::updater_macos::resolve_current_app_version();
            if !rc_ui::updater::is_newer_version(&release.version, &current_ver) {
                let err = format!("当前已是最新版本（v{current_ver}），无需更新");
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: 0,
                    target_version: release.version,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }

            let arch = rc_ui::updater_macos::current_macos_arch();
            let Some(asset) = rc_ui::updater::select_asset_for_target(&release, "macos", arch)
            else {
                let err = format!("未找到适用于当前架构（{arch}）的 macOS 安装包");
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: 0,
                    target_version: release.version,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            };
            let Some(expected_sha) = asset
                .sha256
                .clone()
                .filter(|s| rc_ui::updater::is_valid_sha256_hex(s))
            else {
                let err = "当前 Release 缺少有效的 SHA-256 校验摘要，已中止更新".to_string();
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: 0,
                    target_version: release.version,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            };

            let target_ver = release.version.clone();

            // 下载安装包前先做后台守护服务体检（已安装系统服务时需确认 rc-daemon 在线；短重试 1.5s 仅发轻量 Ping
            // 兼容启动唤醒窗口，避免重复哈希大二进制或白白下载完整 DMG 后在安装阶段才发现 daemon.sock 无响应）。
            let svc_preflight = service_manager::query_service_status();
            let mut daemon_ready = !svc_preflight.installed || svc_preflight.daemon_running;
            if !daemon_ready {
                let daemon_sock = config_paths::daemon_socket_path();
                let secret_path = config_paths::ipc_secret_path();
                let deadline = std::time::Instant::now() + Duration::from_millis(1_500);
                while !cancel_flag.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(250));
                    if daemon_sock.exists()
                        && matches!(
                            rc_ui::service_ipc::IpcClient::call(
                                &daemon_sock,
                                &secret_path,
                                rc_ui::service_ipc::ServiceRequest::Ping,
                                Duration::from_millis(250),
                            ),
                            Ok(rc_ui::service_ipc::ServiceResponse::Pong { .. })
                        )
                    {
                        daemon_ready = true;
                        break;
                    }
                }
            }
            if cancel_flag.load(Ordering::Acquire) {
                let err = "已取消更新下载".to_string();
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: asset.size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }
            if let Err(err) = rc_ui::updater_macos::check_daemon_update_readiness(
                svc_preflight.installed,
                daemon_ready,
                config_paths::daemon_socket_path().exists(),
            ) {
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: asset.size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }

            emit_progress(rc_ui::updater::UpdateProgress {
                stage: rc_ui::updater::UpdateStage::Downloading,
                progress_pct: 0,
                downloaded_bytes: 0,
                total_bytes: asset.size,
                target_version: target_ver.clone(),
                message: format!("正在下载 v{target_ver}..."),
                need_controller_relay: false,
                error: None,
            });

            let mut rand_bytes = [0u8; 8];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut rand_bytes);
            let suffix: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
            let dest_path = std::env::temp_dir().join(format!(
                "rc-self-update-{}-{suffix}.dmg",
                std::process::id()
            ));
            struct CleanupTmp(std::path::PathBuf);
            impl Drop for CleanupTmp {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let _cleanup = CleanupTmp(dest_path.clone());

            let effective_url = if !mirror_url.is_empty() {
                rc_ui::updater::apply_mirror_prefix(&mirror_url, &asset.download_url)
                    .unwrap_or_else(|_| asset.download_url.clone())
            } else {
                asset.download_url.clone()
            };

            let mut progress_cb = |done: u64, total: u64| {
                let effective_total = if total > 0 { total } else { asset.size };
                let pct = if effective_total > 0 {
                    done.saturating_mul(100)
                        .checked_div(effective_total)
                        .unwrap_or(0)
                        .min(100) as u8
                } else {
                    0
                };
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Downloading,
                    progress_pct: pct,
                    downloaded_bytes: done,
                    total_bytes: effective_total,
                    target_version: target_ver.clone(),
                    message: format!("正在下载 v{target_ver}..."),
                    need_controller_relay: false,
                    error: None,
                });
            };

            let dl_res = match rc_ui::updater_macos::download_update_package(
                &effective_url,
                &expected_sha,
                &dest_path,
                &cancel_flag,
                &mut progress_cb,
            ) {
                Ok(()) => Ok(()),
                Err(first_err)
                    if effective_url != asset.download_url
                        && !cancel_flag.load(Ordering::Acquire) =>
                {
                    // 镜像下载失败时自动回退 GitHub 直连重试一次。
                    rc_ui::updater_macos::download_update_package(
                        &asset.download_url,
                        &expected_sha,
                        &dest_path,
                        &cancel_flag,
                        &mut progress_cb,
                    )
                    .map_err(|direct_err| {
                        format!("镜像与直连下载均失败（镜像: {first_err}；直连: {direct_err}）")
                    })
                }
                Err(e) => Err(e),
            };

            if let Err(err) = dl_res {
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: asset.size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }

            if cancel_flag.load(Ordering::Acquire) {
                let err = "已取消更新下载".to_string();
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: asset.size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }

            emit_progress(rc_ui::updater::UpdateProgress {
                stage: rc_ui::updater::UpdateStage::Installing,
                progress_pct: 100,
                downloaded_bytes: asset.size,
                total_bytes: asset.size,
                target_version: target_ver.clone(),
                message: "校验签名通过，正在原子替换应用...".to_string(),
                need_controller_relay: false,
                error: None,
            });

            if let Err(err) = rc_ui::updater_macos::install_verified_update(
                &dest_path,
                &expected_sha,
                true,
                false,
            ) {
                emit_progress(rc_ui::updater::UpdateProgress {
                    stage: rc_ui::updater::UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: asset.size,
                    total_bytes: asset.size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                return;
            }

            emit_progress(rc_ui::updater::UpdateProgress {
                stage: rc_ui::updater::UpdateStage::Restarting,
                progress_pct: 100,
                downloaded_bytes: asset.size,
                total_bytes: asset.size,
                target_version: target_ver.clone(),
                message: format!("v{target_ver} 安装完成，正在重启应用..."),
                need_controller_relay: false,
                error: None,
            });
        })
        .map_err(|e| {
            state.self_update_running.store(false, Ordering::Release);
            format!("启动更新线程失败：{e}")
        })?;

    Ok(())
}

/// IPC 命令：取消正在进行的本机自更新下载。
#[tauri::command]
pub fn cancel_self_update(state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    state.self_update_cancel.store(true, Ordering::Release);
    Ok(())
}

/// IPC 命令：读取指定 `sid` 活动会话中对端被控端上报的版本与更新能力元数据。
#[tauri::command]
pub fn get_session_host_version(
    session_id: Option<u64>,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Option<rc_ui::updater::RemoteHostVersion> {
    let sid = resolve_command_session_id(&window, session_id).ok()?;
    let entry = state.get_session_entry(sid)?;
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let active = slot.active.as_ref()?;
    if active.disconnecting {
        return None;
    }
    slot.host_version
        .as_ref()
        .filter(|(gen_id, _)| *gen_id == active.handle_gen)
        .map(|(_, info)| info.clone())
}

/// IPC 命令：向指定 `sid` 活动会话的对端被控端发起经用户明确确认的远程更新（校验 `(sid, handle_gen)` 防 ABA，P0-5）。
#[tauri::command]
pub async fn trigger_remote_update(
    target_version: Option<String>,
    session_id: Option<u64>,
    app: AppHandle,
    window: tauri::WebviewWindow,
) -> Result<rc_ui::updater::RemoteHostVersion, String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        state.require_unlocked()?;

        let (handle_gen, host_ver) = {
            let Some(entry) = state.get_session_entry(sid) else {
                return Err("当前没有活动的远控会话".to_string());
            };
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
                return Err("当前没有活动的远控会话".to_string());
            };
            if active.watch_only {
                return Err("观看模式下不可触发或取消远程更新".to_string());
            }
            let Some((_, hv)) = slot
                .host_version
                .as_ref()
                .filter(|(g, _)| *g == active.handle_gen)
            else {
                return Err(
                    "尚未收到被控端版本信息（被控端可能为旧版本，不支持远程自动更新）".to_string(),
                );
            };
            (active.handle_gen, hv.clone())
        };

        if !host_ver.is_owner_session {
            return Err("安全限制：仅同账号本人自控会话允许远程更新被控端".to_string());
        }
        if !host_ver.update_capable {
            return Err("当前被控端运行环境暂不支持自动安装更新".to_string());
        }

        let target_platform = rc_ui::updater_macos::UpdateTargetPlatform::from_os(&host_ver.os)
            .ok_or_else(|| format!("暂不支持远程自动更新 {} 平台的被控端", host_ver.os))?;

        let mirror_url = sync_prefs_from_disk_if_proxy(&state).update_mirror_url;
        let cached = state
            .latest_releases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&target_platform)
            .cloned();
        let wanted = target_version
            .as_deref()
            .map(|s| s.trim().trim_start_matches(['v', 'V']))
            .filter(|s| !s.is_empty());
        let release = match cached {
            Some(r) if wanted.is_none_or(|w| w.eq_ignore_ascii_case(&r.version)) => r,
            _ => {
                let fresh = rc_ui::updater_macos::fetch_latest_release_for_platform(
                    target_platform,
                    &mirror_url,
                )?;
                state
                    .latest_releases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(target_platform, fresh.clone());
                fresh
            }
        };

        if !rc_ui::updater::is_newer_version(&release.version, &host_ver.version) {
            return Err(format!("被控端当前已是最新版本（v{}）", host_ver.version));
        }

        let Some(asset) = rc_ui::updater_macos::select_asset_for_platform(
            &release,
            target_platform,
            &host_ver.arch,
        ) else {
            return Err(format!(
                "未找到适用于被控端平台与架构（{} / {}）的安装包",
                target_platform.display_name(),
                host_ver.arch
            ));
        };
        let Some(expected_sha256) = asset
            .sha256
            .clone()
            .filter(|s| rc_ui::updater::is_valid_sha256_hex(s))
        else {
            return Err("目标 Release 缺少有效 SHA-256 校验摘要，已拒绝远程推送".to_string());
        };

        let req = rc_ui::updater::RemoteUpdateRequest {
            target_version: release.version.clone(),
            download_url: asset.download_url.clone(),
            expected_sha256,
            asset_name: asset.name.clone(),
            mirror_url,
            relay_fallback_allowed: true,
        };

        let Some(entry) = state.get_session_entry(sid) else {
            return Err("远控会话已断开或已切换，请重试".to_string());
        };
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot
            .active
            .as_ref()
            .filter(|a| !a.disconnecting && a.id == sid && a.handle_gen == handle_gen)
        else {
            return Err("远控会话已断开或已切换，请重试".to_string());
        };
        if active.watch_only {
            return Err("观看模式下不可触发或取消远程更新".to_string());
        }
        active.handle.trigger_remote_update(req);
        Ok(host_ver)
    })
    .await
    .map_err(|e| format!("触发远程更新任务异常：{e}"))?
}

/// IPC 命令：取消指定 `sid` 活动会话中正在进行的远程被控端更新。
#[tauri::command]
pub fn cancel_remote_update(
    session_id: Option<u64>,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Ok(());
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
        return Ok(());
    };
    if active.watch_only {
        return Err("观看模式下不可触发或取消远程更新".to_string());
    }
    active.handle.cancel_remote_update();
    Ok(())
}
