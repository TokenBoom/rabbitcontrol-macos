use std::thread;
use std::time::Duration;

use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse};

/// 启动单实例守卫在探测现有 `gui.sock` 后的动作决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuiStartupProbeDecision {
    /// 运行中实例指纹一致（或旧版拒绝升级重启）：发 `OpenMainGui` 唤起后退出。
    WakeExistingAndExit,
    /// 旧实例已接受升级退出（`Ok` 或 EOF 断连）：短轮询等待 `gui.sock` 释放后继续启动。
    WaitSocketReleaseThenStartup,
}

/// 纯逻辑决策：根据 `Pong.binary_sha256` 与本进程启动指纹判断是否需要请求旧前台升级重启。
pub(crate) fn decide_gui_ping_needs_upgrade(
    running_sha: Option<&str>,
    current_sha: Option<&str>,
) -> bool {
    match (running_sha, current_sha) {
        (Some(r), Some(c)) => r != c,
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

/// 纯逻辑决策：在向指纹不一致的旧前台发送 `ExitForUpgradeTakeover` 后决定接管或退让。
pub(crate) fn decide_gui_upgrade_takeover_action(
    restart_resp: Result<&ServiceResponse, &str>,
) -> GuiStartupProbeDecision {
    match restart_resp {
        Ok(ServiceResponse::Ok) | Err(_) => GuiStartupProbeDecision::WaitSocketReleaseThenStartup,
        Ok(ServiceResponse::Error { message }) if message == "active_session_busy" => {
            GuiStartupProbeDecision::WakeExistingAndExit
        }
        Ok(_) => GuiStartupProbeDecision::WakeExistingAndExit,
    }
}

fn wait_for_gui_socket_release(
    gui_sock: &std::path::Path,
    secret_path: &std::path::Path,
    max_wait: Duration,
) {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if !gui_sock.exists() {
            return;
        }
        if IpcClient::call(
            gui_sock,
            secret_path,
            ServiceRequest::Ping,
            Duration::from_millis(120),
        )
        .is_err()
            && !gui_sock.exists()
        {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// 启动前探测 `gui.sock`：
/// - 若存在一致指纹实例或忙碌旧实例（或旧版不识别 `ExitForUpgradeTakeover`），唤起旧实例并返回 `true`（本进程退出）；
/// - 若旧实例指纹不一致且空闲退出，发送 `ExitForUpgradeTakeover` 令其静默退场（不再次 `open -n`），
///   等待 `gui.sock` 释放（最多约 1.5s）并返回 `false`（由本新版进程接管）。
pub(crate) fn handle_existing_gui_instance(
    gui_sock: &std::path::Path,
    secret_path: &std::path::Path,
    my_sha: Option<&str>,
) -> bool {
    if !gui_sock.exists() {
        return false;
    }

    let ping_res = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::Ping,
        Duration::from_millis(300),
    );
    let Ok(ping_resp) = ping_res else {
        return false;
    };

    let needs_upgrade = match ping_resp {
        ServiceResponse::Pong { binary_sha256, .. } => {
            decide_gui_ping_needs_upgrade(binary_sha256.as_deref(), my_sha)
        }
        _ => false,
    };

    if !needs_upgrade {
        return matches!(
            IpcClient::call(
                gui_sock,
                secret_path,
                ServiceRequest::OpenMainGui,
                Duration::from_millis(300),
            ),
            Ok(ServiceResponse::Ok)
        );
    }

    let restart_res = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::ExitForUpgradeTakeover,
        Duration::from_secs(2),
    );
    match decide_gui_upgrade_takeover_action(restart_res.as_ref().map_err(|e| e.as_str())) {
        GuiStartupProbeDecision::WaitSocketReleaseThenStartup => {
            wait_for_gui_socket_release(gui_sock, secret_path, Duration::from_millis(1500));
            false
        }
        GuiStartupProbeDecision::WakeExistingAndExit => matches!(
            IpcClient::call(
                gui_sock,
                secret_path,
                ServiceRequest::OpenMainGui,
                Duration::from_millis(300),
            ),
            Ok(ServiceResponse::Ok)
        ),
    }
}
