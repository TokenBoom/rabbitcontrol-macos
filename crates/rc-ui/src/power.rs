//! macOS 空闲保持唤醒（`caffeinate`）与用户态开机自启动（`~/Library/LaunchAgents`）管理。
//!
//! 全模块 `#![deny(unsafe_code)]` 与 `#![deny(missing_docs)]`：
//! - 保持唤醒通过标准库 `std::process::Command` 托管 `/usr/bin/caffeinate -i -t <secs> -w <pid>`
//!   子进程实现（底层由 macOS 维护 `IOPMAssertion`），零 `unsafe`、定时到期自动退出、父进程退出
//!   自动释放，并在切换模式或 `Drop` 时同步 `kill + wait` 防止残留。
//! - 开机自启动写入用户目录 `~/Library/LaunchAgents/com.rabbitcontrol.autostart.plist` 并通过
//!   `plutil`/`launchctl` 校验与启用，无需管理员提权密码。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use rc_client_core::app_prefs;

use crate::service_manager::{escape_xml, APP_BUNDLE_ID};

/// 用户态开机自启动 LaunchAgent 标签。
pub const AUTOSTART_LABEL: &str = "com.rabbitcontrol.autostart";

/// 用户态开机自启动 LaunchAgent plist 文件名。
pub const AUTOSTART_PLIST_FILE: &str = "com.rabbitcontrol.autostart.plist";

/// 解析保持唤醒模式为持续秒数（`"never"` 返回 `Ok(None)`）。
pub fn parse_keep_awake_duration_secs(mode: &str) -> Result<Option<u64>, String> {
    match mode.trim() {
        "never" => Ok(None),
        "10m" => Ok(Some(600)),
        "30m" => Ok(Some(1_800)),
        "1h" => Ok(Some(3_600)),
        other => Err(format!(
            "无效保持唤醒模式：{other:?}（允许 never / 10m / 30m / 1h）"
        )),
    }
}

/// 空闲保持唤醒子进程生命周期管理器（随 `AppState` / `AgentInner` 析构自动释放）。
#[derive(Debug)]
pub struct KeepAwakeManager {
    state: Mutex<(String, Option<Child>)>,
}

impl Default for KeepAwakeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl KeepAwakeManager {
    /// 构造默认管理器（初始处于 `"never"` 未激活态）。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(("never".to_string(), None)),
        }
    }

    /// 返回当前记录的保持唤醒模式标识。
    pub fn active_mode(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }

    /// 应用目标保持唤醒模式（`"never"` | `"10m"` | `"30m"` | `"1h"`），并回收旧断言子进程。
    pub fn apply_mode(&self, mode: &str) -> Result<(), String> {
        let secs_opt = parse_keep_awake_duration_secs(mode)?;
        let norm_mode = mode.trim().to_string();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old_child) = guard.1.take() {
            let _ = old_child.kill();
            let _ = old_child.wait();
        }
        if let Some(secs) = secs_opt {
            #[cfg(target_os = "macos")]
            {
                let child = Command::new("/usr/bin/caffeinate")
                    .args([
                        "-i",
                        "-t",
                        &secs.to_string(),
                        "-w",
                        &std::process::id().to_string(),
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("启动 macOS 防休眠断言（caffeinate）失败：{e}"))?;
                guard.1 = Some(child);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = secs;
            }
        }
        guard.0 = norm_mode;
        Ok(())
    }

    /// 立即停止当前保持唤醒断言并复位为 `"never"`。
    pub fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old_child) = guard.1.take() {
            let _ = old_child.kill();
            let _ = old_child.wait();
        }
        guard.0 = "never".to_string();
    }
}

impl Drop for KeepAwakeManager {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 获取当前用户级 `~/Library/LaunchAgents/com.rabbitcontrol.autostart.plist` 路径。
pub fn default_autostart_plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(AUTOSTART_PLIST_FILE),
    )
}

/// 根据可执行文件路径解析开机自启动 `ProgramArguments`（处于 `.app` 包内时优先通过 `open -a` 启动）。
pub fn resolve_autostart_program_args_from_exe(exe: &Path) -> Vec<String> {
    if let (Some(macos_dir), Some(contents_dir), Some(bundle_dir)) = (
        exe.parent(),
        exe.parent().and_then(Path::parent),
        exe.parent().and_then(Path::parent).and_then(Path::parent),
    ) {
        let is_macos_dir = macos_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "MacOS");
        let is_contents_dir = contents_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "Contents");
        let is_app = bundle_dir
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        if is_macos_dir && is_contents_dir && is_app {
            return vec![
                "/usr/bin/open".to_string(),
                "-a".to_string(),
                bundle_dir.to_string_lossy().into_owned(),
            ];
        }
    }
    vec![exe.to_string_lossy().into_owned()]
}

/// 解析当前进程的开机自启动 `ProgramArguments`。
pub fn resolve_current_autostart_program_args() -> Result<Vec<String>, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("无法获取当前应用可执行文件路径：{e}"))?;
    Ok(resolve_autostart_program_args_from_exe(&exe))
}

/// 生成用户级开机自启动 `LaunchAgent` plist XML 文本。
pub fn render_autostart_plist(program_args: &[String], log_dir: Option<&Path>) -> String {
    let mut args_xml = String::new();
    for arg in program_args {
        args_xml.push_str("        <string>");
        args_xml.push_str(&escape_xml(arg));
        args_xml.push_str("</string>\n");
    }
    let logs_xml = match log_dir {
        Some(dir) => {
            let out_log = escape_xml(&dir.join("autostart.stdout.log").to_string_lossy());
            let err_log = escape_xml(&dir.join("autostart.stderr.log").to_string_lossy());
            format!(
                "    <key>StandardOutPath</key>\n    <string>{out_log}</string>\n    <key>StandardErrorPath</key>\n    <string>{err_log}</string>\n"
            )
        }
        None => String::new(),
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AUTOSTART_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>LimitLoadToSessionType</key>
    <array>
        <string>Aqua</string>
    </array>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{APP_BUNDLE_ID}</string>
    </array>
{logs_xml}</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn current_uid_string() -> Option<String> {
    let out = Command::new("id").arg("-u").output().ok()?;
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!uid.is_empty()).then_some(uid)
}

/// 将用户级开机自启动 plist 写入/删除于指定路径，并按需同步 `launchctl` 启用状态。
pub fn apply_autostart_at_path(
    enabled: bool,
    plist_path: &Path,
    program_args: &[String],
    run_launchctl: bool,
) -> Result<(), String> {
    if !enabled {
        if run_launchctl {
            #[cfg(target_os = "macos")]
            if let Some(uid) = current_uid_string() {
                let target = format!("gui/{uid}/{AUTOSTART_LABEL}");
                let _ = Command::new("launchctl")
                    .args(["bootout", &target])
                    .output();
                let _ = Command::new("launchctl")
                    .args(["disable", &target])
                    .output();
            }
        }
        match std::fs::remove_file(plist_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "移除开机自启动配置失败：{}（{e}）",
                plist_path.display()
            )),
        }
    } else {
        if program_args.is_empty() {
            return Err("开机自启动配置缺少启动程序路径".to_string());
        }
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 LaunchAgents 目录失败：{}（{e}）", parent.display()))?;
        }
        let xml = render_autostart_plist(program_args, None);
        let tmp_path = plist_path.with_extension(format!("plist.tmp.{}", std::process::id()));
        std::fs::write(&tmp_path, xml.as_bytes())
            .map_err(|e| format!("写入开机自启动 plist 失败：{}（{e}）", tmp_path.display()))?;
        std::fs::rename(&tmp_path, plist_path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("保存开机自启动 plist 失败：{}（{e}）", plist_path.display())
        })?;

        if run_launchctl {
            #[cfg(target_os = "macos")]
            {
                let lint = Command::new("/usr/bin/plutil")
                    .args(["-lint"])
                    .arg(plist_path)
                    .output();
                if let Ok(out) = lint {
                    if !out.status.success() {
                        let _ = std::fs::remove_file(plist_path);
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        return Err(format!("开机自启动 plist 校验失败：{stderr}"));
                    }
                }
                if let Some(uid) = current_uid_string() {
                    let target = format!("gui/{uid}/{AUTOSTART_LABEL}");
                    let enable_out = Command::new("launchctl")
                        .args(["enable", &target])
                        .output()
                        .map_err(|e| format!("启用用户开机自启动失败：{e}"))?;
                    if !enable_out.status.success() {
                        let stderr = String::from_utf8_lossy(&enable_out.stderr)
                            .trim()
                            .to_string();
                        return Err(if stderr.is_empty() {
                            format!(
                                "launchctl enable 失败（退出码 {:?}）",
                                enable_out.status.code()
                            )
                        } else {
                            format!("launchctl enable 失败：{stderr}")
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// 在 macOS 上应用当前登录用户的开机自启动配置（无需管理员提权）。
pub fn apply_autostart(enabled: bool) -> Result<(), String> {
    let _ = app_prefs::is_valid_keep_awake_mode;
    #[cfg(target_os = "macos")]
    {
        let plist_path = default_autostart_plist_path()
            .ok_or_else(|| "无法定位当前用户 LaunchAgents 目录（缺少 HOME）".to_string())?;
        let args = if enabled {
            resolve_current_autostart_program_args()?
        } else {
            Vec::new()
        };
        apply_autostart_at_path(enabled, &plist_path, &args, true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
        Err("当前操作系统暂不支持 macOS LaunchAgent 开机自启动".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_duration_parsing_and_manager_lifecycle() {
        assert_eq!(parse_keep_awake_duration_secs("never").unwrap(), None);
        assert_eq!(parse_keep_awake_duration_secs("10m").unwrap(), Some(600));
        assert_eq!(parse_keep_awake_duration_secs("30m").unwrap(), Some(1_800));
        assert_eq!(parse_keep_awake_duration_secs("1h").unwrap(), Some(3_600));
        assert!(parse_keep_awake_duration_secs("2h").is_err());

        let mgr = KeepAwakeManager::new();
        assert_eq!(mgr.active_mode(), "never");
        assert!(mgr.apply_mode("invalid").is_err());
        assert_eq!(mgr.active_mode(), "never");

        mgr.apply_mode("10m").expect("apply 10m keep awake");
        assert_eq!(mgr.active_mode(), "10m");
        mgr.apply_mode("never").expect("disable keep awake");
        assert_eq!(mgr.active_mode(), "never");
    }

    #[test]
    fn autostart_program_args_and_plist_render_and_file_ops() {
        let app_exe = PathBuf::from("/Applications/RabbitControl.app/Contents/MacOS/RabbitControl");
        assert_eq!(
            resolve_autostart_program_args_from_exe(&app_exe),
            vec![
                "/usr/bin/open".to_string(),
                "-a".to_string(),
                "/Applications/RabbitControl.app".to_string()
            ]
        );

        let raw_exe = PathBuf::from("/usr/local/bin/rc-ui");
        assert_eq!(
            resolve_autostart_program_args_from_exe(&raw_exe),
            vec!["/usr/local/bin/rc-ui".to_string()]
        );

        let xml = render_autostart_plist(
            &[
                "/usr/bin/open".to_string(),
                "-a".to_string(),
                "/Applications/Rabbit&Control.app".to_string(),
            ],
            None,
        );
        assert!(xml.contains(AUTOSTART_LABEL));
        assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n    <false/>"));
        assert!(xml.contains("Rabbit&amp;Control.app"));

        let base = std::env::temp_dir().join(format!(
            "rc-ui-autostart-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let plist = base.join("LaunchAgents/com.rabbitcontrol.autostart.plist");
        apply_autostart_at_path(true, &plist, &["/usr/bin/open".to_string()], false)
            .expect("write autostart plist");
        assert!(plist.is_file());
        let saved = std::fs::read_to_string(&plist).unwrap();
        assert!(saved.contains(AUTOSTART_LABEL));

        apply_autostart_at_path(false, &plist, &[], false).expect("remove autostart plist");
        assert!(!plist.exists());
        // Idempotent when already removed.
        apply_autostart_at_path(false, &plist, &[], false).expect("idempotent remove");

        let _ = std::fs::remove_dir_all(&base);
    }
}
