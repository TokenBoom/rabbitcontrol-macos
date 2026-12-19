//! RabbitControl macOS 原生 Agent CLI（`rcctl`）平台桥接层。
//!
//! 全部能力通过 `rc_ctl_core::CtlPlatformHooks` 与 `rc_ctl_core::LocalIpcTransport` 注入核心无头引擎：
//! - 硬件帧读回：`CVPixelBuffer`（`32BGRA` / `'420v'` / `'420f'`）只读映射并转换为 `BgraImage`；
//! - 系统凭据库：macOS 登录钥匙串（`com.rabbitcontrol.rcctl`、`WhenUnlockedThisDeviceOnly`）；
//! - 本地 IPC：Unix Domain Socket（`0700`/`0600`、`getpeereid` 同 UID 校验、排他文件锁防双开）；
//! - 桌面服务协同：复用 `rc-daemon`（`daemon.sock`）与 `rc-host-agent`（`agent.sock`），零令牌重放、零自踢信令；
//! - 浏览器监看：检测本机 Aqua 图形会话并经 `/usr/bin/open` 拉起一次性 `http://127.0.0.1:<port>/launch/<nonce>`。

#![deny(unsafe_code)]
#![deny(missing_docs)]

pub mod browser;
pub mod desktop_ipc;
pub mod keychain;
pub mod readback;
pub mod uds_ipc;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rc_ctl_core::error::CtlError;
use rc_ctl_core::hooks::{
    ConnectGrantRequest, CredentialSlot, CtlPlatformHooks, DeviceSummary, ResolvedConnectTarget,
    RetainedFrame,
};
use rc_decode::DecodedFrame;

pub use uds_ipc::MacosUdsIpc;

/// macOS 平台控制反转钩子实现（控制面/IPC 零 `unsafe`，仅 `readback` 同步调用 `CFRetain` 保留视频帧）。
#[derive(Debug, Default)]
pub struct MacosCtlHooks;

impl CtlPlatformHooks for MacosCtlHooks {
    fn retain_decoded_frame(&self, frame: &DecodedFrame) -> Result<Arc<dyn RetainedFrame>, String> {
        readback::retain_macos_decoded_frame(frame)
    }

    fn credential_get(
        &self,
        device_key: &str,
        slot: CredentialSlot,
    ) -> Result<Option<String>, CtlError> {
        keychain::get_secret(device_key, slot)
    }

    fn credential_set(
        &self,
        device_key: &str,
        slot: CredentialSlot,
        secret: &str,
    ) -> Result<(), CtlError> {
        keychain::set_secret(device_key, slot, secret)
    }

    fn credential_delete(&self, device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
        keychain::delete_secret(device_key, slot)
    }

    fn has_local_gui(&self) -> bool {
        browser::has_local_gui()
    }

    fn open_browser(&self, url: &str) -> Result<(), String> {
        browser::open_viewer_url(url)
    }

    fn list_account_devices(&self) -> Result<Vec<DeviceSummary>, CtlError> {
        desktop_ipc::list_account_devices()
    }

    fn request_connect_grant(
        &self,
        req: &ConnectGrantRequest,
    ) -> Result<Option<ResolvedConnectTarget>, CtlError> {
        desktop_ipc::request_connect_grant(req)
    }

    fn release_p2p_udp_port_lease(&self, lease_id: u64) {
        desktop_ipc::release_p2p_udp_port_lease(lease_id);
    }

    fn default_config_dir(&self) -> PathBuf {
        rc_client_core::config_paths::user_config_dir().join("cli")
    }

    fn spawn_detached_daemon(&self, config_dir: &Path) -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("无法定位当前 rcctl 可执行文件路径: {e}"))?;
        let dir_str = config_dir.to_string_lossy().to_string();
        #[cfg(unix)]
        {
            rc_platform_macos::spawn_detached_command(
                &exe,
                &["--config-dir", &dir_str, "daemon", "run"],
                &[],
            )
            .map_err(|e| format!("脱离拉起 rcctl daemon 失败: {e}"))
        }
        #[cfg(not(unix))]
        {
            let _ = (exe, dir_str);
            Err("当前目标平台不支持 Unix setsid 后台拉起".to_string())
        }
    }

    fn desktop_service_status(&self) -> serde_json::Value {
        desktop_ipc::desktop_service_status()
    }
}

/// 运行 macOS `rcctl` 主命令行并返回语义化退出码。
pub fn run_macos_cli() -> std::process::ExitCode {
    rc_platform_macos::register_all();
    desktop_ipc::register_external_udp_port_hold_hook();
    let hooks: Arc<dyn CtlPlatformHooks> = Arc::new(MacosCtlHooks);
    let transport: Arc<dyn rc_ctl_core::LocalIpcTransport> = Arc::new(MacosUdsIpc);
    rc_ctl_core::run_cli(hooks, transport)
}
