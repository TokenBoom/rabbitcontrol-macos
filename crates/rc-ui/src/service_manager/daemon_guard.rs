//! `rc-daemon` / `rc-host-agent` 启动参数拦截与系统共享目录身份护栏。
//!
//! 防止人工调试、打包验签脚本误启动辅助二进制（例如传递 `--version`/`--help` 或以普通用户
//! 直接运行 `rc-daemon`）时误写生产 `/Library/Application Support/RabbitControl/run/daemon.sock`。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::ffi::OsStr;
use std::path::Path;

use crate::config_paths;

/// 辅助后台进程（`rc-daemon` / `rc-host-agent`）命令行参数解析动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperCliAction {
    /// 无参数：按正常后台服务模式启动。
    Run,
    /// 打印版本号后退出（退出码 0）。
    PrintVersion,
    /// 打印用法说明后退出（退出码 0）。
    PrintHelp,
    /// 拒绝未知参数（退出码 2）。
    RejectUnknownArg(String),
}

/// 解析辅助后台进程的命令行参数（调用方传入 `std::env::args_os().skip(1)`）。
pub fn parse_helper_cli_args<I, S>(args: I) -> HelperCliAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return HelperCliAction::Run;
    };
    let first_str = first.as_ref().to_string_lossy();
    if iter.next().is_none() {
        match first_str.as_ref() {
            "--version" | "-V" => return HelperCliAction::PrintVersion,
            "--help" | "-h" => return HelperCliAction::PrintHelp,
            _ => {}
        }
    }
    HelperCliAction::RejectUnknownArg(first_str.into_owned())
}

/// 在辅助二进制 `main()` 最开头执行 CLI 参数检查；若需提前退出则打印信息并返回建议退出码。
pub fn handle_helper_cli_args_from_env(bin_name: &str, version: &str) -> Option<i32> {
    match parse_helper_cli_args(std::env::args_os().skip(1)) {
        HelperCliAction::Run => None,
        HelperCliAction::PrintVersion => {
            println!("{bin_name} {version}");
            Some(0)
        }
        HelperCliAction::PrintHelp => {
            println!(
                "{bin_name} {version} — RabbitControl launchd 托管后台组件（不支持手动传入业务参数；本地调试请通过 RC_CONFIG_DIR 指定隔离目录）"
            );
            Some(0)
        }
        HelperCliAction::RejectUnknownArg(arg) => {
            eprintln!("[{bin_name}] 不支持的命令行参数: {arg}（仅支持 --version / --help）");
            Some(2)
        }
    }
}

/// 校验 `rc-daemon` 启动身份与环境是否允许接管目标 `daemon.sock`（纯逻辑，便于单测）。
///
/// - 当目标 socket 不在系统托管目录（例如通过 `RC_CONFIG_DIR` 指定独立测试目录）时放行；
/// - 当目标落在系统托管目录 `/Library/Application Support/RabbitControl` 时，必须具备
///   `RC_DAEMON_MODE` 环境变量，且在 macOS 上必须以 root（`euid == 0`）运行。
pub fn validate_daemon_launch_guard(
    is_shared_system_socket: bool,
    has_daemon_mode_env: bool,
    effective_uid: Option<u32>,
    require_root_uid: bool,
) -> Result<(), String> {
    if !is_shared_system_socket {
        return Ok(());
    }
    if !has_daemon_mode_env {
        return Err(
            "拒绝在未设置 RC_DAEMON_MODE=1 的情况下接管系统后台目录（本地调试请设置 RC_CONFIG_DIR 指向独立临时目录）"
                .to_string(),
        );
    }
    if require_root_uid && effective_uid != Some(0) {
        return Err(format!(
            "拒绝以非 root 身份（uid={effective_uid:?}）接管系统后台目录（rc-daemon 仅允许由 launchd LaunchDaemon 以 root 启动）"
        ));
    }
    Ok(())
}

/// 校验当前 `rc-daemon` 进程是否满足系统共享目录启动护栏。
pub fn check_daemon_launch_guard_for_current_process(
    daemon_socket_path: &Path,
) -> Result<(), String> {
    let is_shared_system = config_paths::is_shared_system_path(daemon_socket_path);
    let has_daemon_mode_env = std::env::var_os(config_paths::ENV_DAEMON_MODE)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let effective_uid = rc_platform_macos::current_effective_uid();
    validate_daemon_launch_guard(
        is_shared_system,
        has_daemon_mode_env,
        effective_uid,
        cfg!(target_os = "macos"),
    )
}

/// 校验 `rc-host-agent` 启动环境是否允许接管目标 `agent.sock`（纯逻辑，便于单测）。
///
/// - 当目标 socket 不在系统托管目录（例如通过 `RC_CONFIG_DIR` 指定独立测试目录）时放行；
/// - 当目标落在系统托管目录 `/Library/Application Support/RabbitControl` 时，必须具备
///   `RC_DAEMON_MODE` 环境变量，防止人工在终端误启 `rc-host-agent` 触碰或争抢生产目录。
pub fn validate_agent_launch_guard(
    is_shared_system_socket: bool,
    has_daemon_mode_env: bool,
) -> Result<(), String> {
    if !is_shared_system_socket {
        return Ok(());
    }
    if !has_daemon_mode_env {
        return Err(
            "拒绝在未设置 RC_DAEMON_MODE=1 的情况下接管系统后台目录（本地调试请设置 RC_CONFIG_DIR 指向独立临时目录）"
                .to_string(),
        );
    }
    Ok(())
}

/// 校验当前 `rc-host-agent` 进程是否满足系统共享目录启动护栏。
pub fn check_agent_launch_guard_for_current_process(
    agent_socket_path: &Path,
) -> Result<(), String> {
    let is_shared_system = config_paths::is_shared_system_path(agent_socket_path);
    let has_daemon_mode_env = std::env::var_os(config_paths::ENV_DAEMON_MODE)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    validate_agent_launch_guard(is_shared_system, has_daemon_mode_env)
}
