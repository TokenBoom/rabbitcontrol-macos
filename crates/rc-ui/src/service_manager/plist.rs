//! launchd plist XML 生成、转义解析与 launchctl 脚本片段辅助。

use std::path::{Path, PathBuf};

use crate::config_paths::{ENV_CONFIG_DIR, ENV_DAEMON_MODE};

use super::permissions::ENV_SERVICE_OWNER_UID;
use super::{AGENT_LABEL, APP_BUNDLE_ID, DAEMON_LABEL};

/// 对 XML 文本内容做安全转义。
pub fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// 还原 XML 文本中的常见实体转义（单遍扫描，避免多重反转义与裸 `&` 误吞后续实体）。
pub fn unescape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx..];
        let matched = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&apos;", '\''),
        ]
        .into_iter()
        .find_map(|(pat, ch)| after_amp.strip_prefix(pat).map(|tail| (ch, tail)));
        if let Some((ch, tail)) = matched {
            out.push(ch);
            rest = tail;
        } else {
            out.push('&');
            rest = &after_amp[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 从 launchd plist XML 中提取 `<key>ProgramArguments</key>` 首个 `<string>` 可执行文件路径。
pub fn parse_plist_program_path(plist_xml: &str) -> Option<PathBuf> {
    let key_pos = plist_xml.find("<key>ProgramArguments</key>")?;
    let after_key = &plist_xml[key_pos + "<key>ProgramArguments</key>".len()..];
    let array_start = after_key.find("<array>")?;
    let after_array = &after_key[array_start + "<array>".len()..];
    let array_end = after_array.find("</array>")?;
    let array_body = &after_array[..array_end];
    let str_start = array_body.find("<string>")?;
    let after_str = &array_body[str_start + "<string>".len()..];
    let str_end = after_str.find("</string>")?;
    let unescaped = unescape_xml(&after_str[..str_end]);
    let trimmed = unescaped.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// 判断已安装 plist 指向的二进制是否落在了当前 `.app` Bundle 之外的其它应用包路径。
pub fn is_plist_pointing_to_other_bundle(plist_bin: &Path, current_bundle: Option<&Path>) -> bool {
    let Some(bundle) = current_bundle else {
        return false;
    };
    let bin_resolved = std::fs::canonicalize(plist_bin).unwrap_or_else(|_| plist_bin.to_path_buf());
    let bundle_resolved = std::fs::canonicalize(bundle).unwrap_or_else(|_| bundle.to_path_buf());
    !bin_resolved.starts_with(&bundle_resolved)
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn render_launchctl_wait_unloaded(service_target_expr: &str) -> String {
    // macOS `launchctl bootout` 异步卸载旧进程，须轮询 `launchctl print` 确认服务彻底移出域（最多 3s）
    // 再继续 `bootstrap` 或配置回写，避免撞 `Bootstrap failed: 5: Input/output error`。
    format!(
        "i=0; while [ \"$i\" -lt 30 ] && launchctl print {target} >/dev/null 2>&1; do sleep 0.1; i=$((i + 1)); done",
        target = service_target_expr,
    )
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn render_launchctl_bootstrap_with_retry(
    domain_expr: &str,
    service_target_expr: &str,
    plist_quoted: &str,
) -> String {
    // 先解除可能存在的 disable 状态，再对 `launchctl bootstrap` 做最多 10 次短退避重试；
    // 若全部失败则不重定向 stderr 再执行一次，把真实错误透传给调用方。
    format!(
        concat!(
            "launchctl enable {target} >/dev/null 2>&1 || true; ",
            "boot_ok=0; ",
            "for attempt in 1 2 3 4 5 6 7 8 9 10; do ",
            "if launchctl bootstrap {domain} {plist} >/dev/null 2>&1; then boot_ok=1; break; fi; ",
            "sleep 0.2; ",
            "done; ",
            "if [ \"$boot_ok\" -ne 1 ]; then launchctl bootstrap {domain} {plist}; fi"
        ),
        target = service_target_expr,
        domain = domain_expr,
        plist = plist_quoted,
    )
}

fn render_owner_uid_env_entry(owner_uid: Option<u32>) -> String {
    match owner_uid.filter(|&uid| uid > 0) {
        Some(uid) => {
            format!("\n        <key>{ENV_SERVICE_OWNER_UID}</key>\n        <string>{uid}</string>")
        }
        None => String::new(),
    }
}

/// 判断已安装的 launchd plist 是否仍使用旧版不安全权限/日志配置（缺少绑定用户 UID 或日志落在共享配置目录内）。
pub fn is_plist_security_outdated(
    daemon_plist_xml: &str,
    agent_plist_xml: &str,
    sys_cfg_dir: &Path,
) -> bool {
    let owner_key = format!("<key>{ENV_SERVICE_OWNER_UID}</key>");
    if !daemon_plist_xml.contains(&owner_key) || !agent_plist_xml.contains(&owner_key) {
        return true;
    }
    let legacy_logs_prefix = escape_xml(&sys_cfg_dir.join("logs").to_string_lossy());
    if daemon_plist_xml.contains(&legacy_logs_prefix) {
        return true;
    }
    if agent_plist_xml.contains("<key>StandardOutPath</key>")
        || agent_plist_xml.contains("<key>StandardErrorPath</key>")
    {
        return true;
    }
    false
}

/// 生成 `com.rabbitcontrol.daemon` 的 LaunchDaemon plist XML 文本。
///
/// - `daemon_log_dir` 应指向 `root:wheel 0700` 的独立守护日志目录（如 `/Library/Logs/RabbitControl`），
///   彻底与用户可写配置目录隔离；
/// - `owner_uid` 写入 `RC_SERVICE_OWNER_UID` 供 root 进程安全收敛共享文件属主与校验 IPC 对端身份。
pub fn render_daemon_plist(
    daemon_bin: &Path,
    manual_stop_path: &Path,
    daemon_log_dir: &Path,
    config_dir: &Path,
    owner_uid: Option<u32>,
) -> String {
    let bin = escape_xml(&daemon_bin.to_string_lossy());
    let stop_path = escape_xml(&manual_stop_path.to_string_lossy());
    let out_log = escape_xml(&daemon_log_dir.join("daemon.stdout.log").to_string_lossy());
    let err_log = escape_xml(&daemon_log_dir.join("daemon.stderr.log").to_string_lossy());
    let cfg = escape_xml(&config_dir.to_string_lossy());
    let owner_env = render_owner_uid_env_entry(owner_uid);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{DAEMON_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>{ENV_DAEMON_MODE}</key>
        <string>1</string>
        <key>{ENV_CONFIG_DIR}</key>
        <string>{cfg}</string>{owner_env}
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>KeepAlive</key>
    <dict>
        <key>PathState</key>
        <dict>
            <key>{stop_path}</key>
            <false/>
        </dict>
    </dict>
    <key>ProcessType</key>
    <string>Adaptive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>4096</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{APP_BUNDLE_ID}</string>
    </array>
    <key>StandardOutPath</key>
    <string>{out_log}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
</dict>
</plist>
"#
    )
}

/// 生成 `com.rabbitcontrol.agent` 的双会话 LaunchAgent plist XML 文本。
///
/// 关键属性：`LimitLoadToSessionType = [LoginWindow, Aqua]` 与 `ProcessType = Interactive`，
/// 使 macOS 在登录密码输入界面即可拉起被控端 Agent，并在桌面登录后无缝迁移至 Aqua 会话。
///
/// 安全约束：不再将双会话（root LoginWindow + 用户 Aqua）的 `StandardOutPath`/`StandardErrorPath`
/// 指向任何共享可写文件路径，彻底消除 launchd symlink 风险、跨会话属主冲突与无轮转日志膨胀。
pub fn render_agent_plist(
    agent_bin: &Path,
    manual_stop_path: &Path,
    config_dir: &Path,
    owner_uid: Option<u32>,
) -> String {
    let bin = escape_xml(&agent_bin.to_string_lossy());
    let stop_path = escape_xml(&manual_stop_path.to_string_lossy());
    let cfg = escape_xml(&config_dir.to_string_lossy());
    let owner_env = render_owner_uid_env_entry(owner_uid);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>{ENV_DAEMON_MODE}</key>
        <string>1</string>
        <key>{ENV_CONFIG_DIR}</key>
        <string>{cfg}</string>{owner_env}
    </dict>
    <key>LimitLoadToSessionType</key>
    <array>
        <string>LoginWindow</string>
        <string>Aqua</string>
    </array>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>4096</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>KeepAlive</key>
    <dict>
        <key>PathState</key>
        <dict>
            <key>{stop_path}</key>
            <false/>
        </dict>
    </dict>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{APP_BUNDLE_ID}</string>
    </array>
</dict>
</plist>
"#
    )
}
