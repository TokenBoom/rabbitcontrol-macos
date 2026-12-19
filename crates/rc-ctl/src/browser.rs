//! macOS 本机图形会话探测与安全浏览器拉起（仅放行 `http://127.0.0.1:<port>/launch/...`）。

use std::process::{Command, Stdio};

/// 判断当前进程是否位于本机交互式 Aqua 桌面会话（排除 SSH 与无头/LoginWindow 会话）。
#[must_use]
pub fn has_local_gui() -> bool {
    rc_capture_macos::is_aqua_gui_session()
}

/// 校验待打开 URL 严格指向本机 `127.0.0.1:<port>/launch/<hex>` 实时监看服务，防止命令/URL 注入。
pub fn validate_viewer_url(url: &str) -> Result<(), String> {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return Err("仅允许打开本机 http://127.0.0.1:<port>/launch/<hex> 监看链接".to_string());
    };
    let Some((port_str, path)) = rest.split_once('/') else {
        return Err("监看链接缺少路径".to_string());
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("监看链接端口无效".to_string());
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| "监看链接端口无效".to_string())?;
    if port == 0 {
        return Err("监看链接端口不能为 0".to_string());
    }
    let Some(nonce) = path.strip_prefix("launch/") else {
        return Err("监看链接路径不合法".to_string());
    };
    if nonce.is_empty() || nonce.len() > 128 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("监看启动令牌格式无效".to_string());
    }
    Ok(())
}

/// 使用 macOS `/usr/bin/open` 拉起本机默认浏览器打开一次性监看启动链接（不继承 stdio）。
pub fn open_viewer_url(url: &str) -> Result<(), String> {
    validate_viewer_url(url)?;
    if !has_local_gui() {
        return Err("当前环境无本机图形桌面会话".to_string());
    }
    let status = Command::new("/usr/bin/open")
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("拉起 /usr/bin/open 失败: {e}"))?;
    if !status.success() {
        return Err(format!("/usr/bin/open 退出状态异常: {status}"));
    }
    Ok(())
}
