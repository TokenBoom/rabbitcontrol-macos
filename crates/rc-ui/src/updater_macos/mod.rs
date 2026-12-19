//! macOS 原生自动更新与远程更新执行器。
//!
//! 职责：
//! 1. 通过 macOS 系统 `/usr/bin/curl`（`-q --globoff --proto =https --proto-redir =https --tlsv1.2`，
//!    复用系统代理与根证书链，流式限额读取防止 OOM）拉取 GitHub Releases 最新版本元数据与
//!    `SHA256SUMS.txt` / `.dmg.sha256` 校验摘要；
//! 2. 流式下载安装包至临时文件（支持取消与进度回调，硬性限制最大 200 MiB），完成后做流式
//!    SHA-256 常量时间校验；
//! 3. 使用 `DirBuilder::mode(0o700)` 原子创建私有隔离暂存目录，以 `O_NOFOLLOW | O_NONBLOCK`
//!    与 `fstat` 防 TOCTOU/FIFO 阻塞复制并重算 SHA-256（daemon 侧额外限制输入路径白名单且不回显实际摘要
//!    以消除 root 文件哈希预言机），只读挂载（RAII 自动 `hdiutil detach`），校验内部 `RabbitControl.app`
//!    的版本号严格防降级，并通过 macOS Security.framework 原生 `codesign --verify --deep --strict -R`
//!    对主包、`rc-daemon` 与 `rc-host-agent` 执行密码学证书叶钉扎校验；
//! 4. 原子替换目标 `.app`（同目录 staging + 失败自动回滚 `.bak`）：
//!    - 已安装系统级后台服务且 `daemon.sock` 在线时，经认证 IPC 交由 root `rc-daemon` 独立复核并
//!      免密替换，随后先重启 `rc-daemon` 再重启 `rc-host-agent`（触发 `ByeReason::SessionSwitching`
//!      供控制端无缝重连）；
//!    - 独立运行时若目标目录可写则直接原子替换并调用平滑退出钩子（发送 `ByeReason::SessionSwitching`）
//!      后重启；若无写权限且为前台本机自更新则经单次 `osascript` 管理员授权，在 root 脚本内拷贝至
//!      root-owned `0700` 目录并二次执行 `codesign -R` 校验后再原子替换；若为远控无头模式则快速失败
//!      并引导安装系统级后台服务。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::platform::{register_update_hooks, ClientUpdateHooks};
use crate::service_manager;
use crate::updater::{
    apply_mirror_prefix, attach_sha256sums, constant_time_eq_hex, find_sha256sums_asset,
    find_sidecar_sha256_asset, is_valid_sha256_hex, parse_github_release_json,
    register_update_package_verifier, sanitize_update_mirror_url, validate_update_https_url,
    ReleaseInfo, SemVer, UpdatePackageVerifier, MAX_UPDATE_PACKAGE_BYTES,
};

mod dmg_and_mount;
mod install_and_verify;
mod platform_target;

pub use dmg_and_mount::{
    validate_daemon_dmg_path, validate_daemon_target_app_path, validate_target_app_path,
};
pub use install_and_verify::{
    build_codesign_requirement, check_daemon_update_readiness, check_version_monotonicity,
    compiled_app_version, format_daemon_update_ipc_error, install_verified_dmg_direct,
    install_verified_dmg_from_daemon, install_verified_update, notify_gui_restart_if_outdated,
    resolve_gui_binary_in_bundle, resolve_installed_version_floor, spawn_detached_relaunch,
};
pub use platform_target::{
    select_asset_for_platform, UpdateTargetPlatform, WINDOWS_GITHUB_LATEST_RELEASE_URL,
};

/// GitHub 最新 Release API 地址。
pub const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/TokenBoom/rabbitcontrol-macos/releases/latest";

/// CI 官方 10 年发布证书叶 SHA-1（`RabbitControl Release`，见 `AGENTS.md §8`）。
pub const RELEASE_CERT_LEAF_SHA1: &str = "51f7f9b383251796473ae3d9cc3b1fd37e0be3fa";

/// 本机开发固定签名证书叶 SHA-1（`RabbitControl Dev`，仅限当前进程自身同样以此开发签运行时自测）。
pub const DEV_CERT_LEAF_SHA1: &str = "51f7737f3037ef8858974ff226ac37531b66eea3";

/// Release JSON 最大允许拉取体积（2 MiB）。
const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;

/// `SHA256SUMS.txt` / `.sha256` 最大允许拉取体积（256 KiB）。
const MAX_SHA256_TEXT_BYTES: usize = 256 * 1024;

/// curl 请求元数据超时（秒）。
const CURL_META_TIMEOUT_SECS: u64 = 25;

/// curl 下载安装包总超时（秒）。
const CURL_DOWNLOAD_TIMEOUT_SECS: u64 = 600;

/// macOS `open(2)` `O_NONBLOCK` 标志位常量（防止 FIFO 永久阻塞）。
#[cfg(target_os = "macos")]
const MACOS_O_NONBLOCK: i32 = 0x0004;

/// macOS `open(2)` `O_NOFOLLOW` 标志位常量（拒绝末端符号链接 TOCTOU）。
#[cfg(target_os = "macos")]
const MACOS_O_NOFOLLOW: i32 = 0x0100;

/// 独立模式升级重启前的平滑停机回调（由 `rc-ui` 注册，用于向对端发送 `ByeReason::SessionSwitching`）。
pub(super) static STANDALONE_PRE_RESTART_HOOK: OnceLock<Arc<dyn Fn() + Send + Sync>> =
    OnceLock::new();

/// 注册独立模式升级重启前的平滑停机回调（仅首次调用生效）。
pub fn register_standalone_pre_restart_hook(hook: Arc<dyn Fn() + Send + Sync>) -> bool {
    STANDALONE_PRE_RESTART_HOOK.set(hook).is_ok()
}

/// 生成 16 位随机十六进制后缀，用于临时目录与 staging 命名。
pub(super) fn random_hex8() -> String {
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    crate::service_ipc::encode_hex_lower(&b)
}

/// 在 Unix 上以原子 `0700` 权限创建全新私有临时目录（绝不先以 `0755` 创建再 `chmod`）。
#[cfg(any(target_os = "macos", test))]
pub(super) fn create_private_dir_0700(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|e| format!("创建私有临时目录失败 {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path).map_err(|e| format!("创建临时目录失败 {}: {e}", path.display()))
    }
}

/// 安全打开普通文件（在 macOS 上附加 `O_NOFOLLOW | O_NONBLOCK`，并在打开后以 `fstat` 复核常规文件类型）。
pub(super) fn open_regular_file_no_follow(path: &Path) -> Result<(File, u64), String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(MACOS_O_NOFOLLOW | MACOS_O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("打开安装包失败 {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("读取安装包文件属性失败 {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err("安装包路径必须为普通文件（拒绝符号链接、管道或设备文件）".to_string());
    }
    Ok((file, meta.len()))
}

/// 从 `Info.plist` XML 文本中提取指定 `<key>` 对应的 `<string>` 值。
pub fn parse_plist_string_value(plist_xml: &str, key: &str) -> Option<String> {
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

/// 从指定 `.app` Bundle 内的 `Contents/Info.plist` 读取语义版本号（`CFBundleShortVersionString`）。
pub fn read_app_bundle_version(app_path: &Path) -> Option<String> {
    let plist_path = app_path.join("Contents/Info.plist");
    let xml = fs::read_to_string(plist_path).ok()?;
    parse_plist_string_value(&xml, "CFBundleShortVersionString")
        .map(|s| s.trim().trim_start_matches(['v', 'V']).trim().to_string())
        .filter(|s| !s.is_empty())
}

static CURRENT_APP_VERSION: OnceLock<String> = OnceLock::new();

/// 从指定可执行文件路径旁的 `../Info.plist` 读取并回退解析版本号（无缓存，供启动期采样及单测使用）。
pub fn resolve_app_version_for_exe(exe_path: Option<&Path>) -> String {
    let plist_ver = exe_path
        .and_then(|exe| {
            exe.parent()?
                .parent()
                .map(|contents| contents.join("Info.plist"))
        })
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|xml| parse_plist_string_value(&xml, "CFBundleShortVersionString"))
        .map(|s| s.trim().trim_start_matches(['v', 'V']).trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(v) = plist_ver {
        return v;
    }
    compiled_app_version()
}

fn resolve_cached_app_version_in<F>(slot: &OnceLock<String>, resolve_exe: F) -> String
where
    F: FnOnce() -> Option<PathBuf>,
{
    slot.get_or_init(|| resolve_app_version_for_exe(resolve_exe().as_deref()))
        .clone()
}

/// 返回当前运行进程在启动期首次解析并固定缓存的真实语义版本号（`Info.plist` → `RC_APP_VERSION` → `CARGO_PKG_VERSION`）。
///
/// 进程生命周期内仅采样一次，避免 `.app` 热替换后旧进程错读磁盘新版 `Info.plist`。
pub fn resolve_current_app_version() -> String {
    resolve_cached_app_version_in(&CURRENT_APP_VERSION, || std::env::current_exe().ok())
}

/// 返回规范化 CPU 架构（`"arm64"` / `"x86_64"`）。
pub fn current_macos_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        std::env::consts::ARCH
    }
}

/// 根据当前可执行文件路径推断其所属 `.app` Bundle 根目录（不强制要求包含全部子二进制）。
pub fn current_exe_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let is_app = bundle_dir
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"));
    is_app.then(|| bundle_dir.to_path_buf())
}

/// 判断当前运行的可执行文件是否为 `rc-host-agent`。
pub(super) fn is_running_as_host_agent() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .is_some_and(|name| name == "rc-host-agent")
}

/// 定位当前应被升级替换的目标 `RabbitControl.app` 路径。
pub fn resolve_target_app_bundle() -> PathBuf {
    if let Some(bundle) = current_exe_app_bundle() {
        return bundle;
    }
    if let Some(bundle) = service_manager::locate_app_bundle() {
        return bundle;
    }
    PathBuf::from("/Applications/RabbitControl.app")
}

/// 从 `curl -D` 响应头文件中解析最后一次（重定向后的）`Content-Length`。
///
/// 每次遇到新的 `HTTP/` 状态行时归零，避免最终响应采用 chunked 传输时误继承重定向响应体的小长度。
pub fn parse_last_content_length(headers_text: &str) -> u64 {
    let mut last = 0u64;
    for line in headers_text.lines() {
        let trimmed = line.trim();
        if trimmed
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"HTTP/"))
        {
            last = 0;
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(val) = v.trim().parse::<u64>() {
                    if val > 0 {
                        last = val;
                    }
                }
            }
        }
    }
    last
}

/// 解析 `.sha256` sidecar 单行校验文件中的 64 位 SHA-256 十六进制串。
pub fn parse_single_sha256_sidecar(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let first = line.split_whitespace().next()?;
        let lower = first.to_ascii_lowercase();
        if is_valid_sha256_hex(&lower) {
            return Some(lower);
        }
    }
    None
}

/// 将字符串安全转义为 curl `--config` 双引号值（转义 `\` 与 `"`，并剔除控制字符防注入）。
fn escape_curl_config_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() || ch == '\0' {
            continue;
        }
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

/// 将字符串中可能意外回显的代理密码替换为 `"<redacted>"`，防止凭据进入日志或前端提示。
fn redact_proxy_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(s) if !s.is_empty() => text.replace(s, "<redacted>"),
        _ => text.to_string(),
    }
}

/// 构造经 `stdin`（`--config -`）传给 `/usr/bin/curl` 的代理配置指令，确保凭据绝不出现在进程命令行或日志中。
///
/// - 有生效代理时输出 `proxy = "..."`（SOCKS5 使用 `socks5h://` 保持远端 DNS 解析）及可选 `proxy-user = "..."`；
/// - 若代理用户名包含冒号 `:`（与 curl `proxy-user` 分隔符冲突），fail-closed 返回错误且绝不回显凭据；
/// - 无代理或命中 Bypass 时输出 `noproxy = "*"`，避免 curl 意外继承宿主终端残留的环境变量代理。
pub fn build_curl_proxy_config(
    proxy: Option<&rc_client_core::proxy::ResolvedProxy>,
) -> Result<String, String> {
    let Some(p) = proxy else {
        return Ok("noproxy = \"*\"\n".to_string());
    };
    let scheme = match p.protocol {
        rc_client_core::proxy::ProxyProtocol::Socks5 => "socks5h",
        rc_client_core::proxy::ProxyProtocol::Http => "http",
    };
    let authority = if p.host.contains(':') && !p.host.starts_with('[') {
        format!("[{}]:{}", p.host, p.port)
    } else {
        format!("{}:{}", p.host, p.port)
    };
    let proxy_url = format!("{scheme}://{authority}");
    let mut cfg = format!("proxy = \"{}\"\n", escape_curl_config_value(&proxy_url));
    if p.username.is_some() || p.password.is_some() {
        let user = p.username.as_deref().unwrap_or("");
        if user.contains(':') {
            return Err(
                "更新器暂不支持包含冒号 ':' 的代理用户名，请修改代理凭据后重试".to_string(),
            );
        }
        let pass = p.password.as_deref().unwrap_or("");
        let cred = format!("{user}:{pass}");
        cfg.push_str(&format!(
            "proxy-user = \"{}\"\n",
            escape_curl_config_value(&cred)
        ));
    }
    Ok(cfg)
}

/// 通过 `/usr/bin/curl` 流式限额拉取受限体积的 HTTPS 文本响应（禁用 `.curlrc` 与 glob 展开，超出 `max_bytes` 立即终止防 OOM）。
fn curl_get_text(
    url: &str,
    accept: Option<&str>,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<String, String> {
    validate_update_https_url(url)?;
    let resolved_proxy = crate::updater::resolve_updater_proxy(url)
        .map_err(|e| format!("更新请求代理配置无效: {e}"))?;
    let curl_proxy_cfg = build_curl_proxy_config(resolved_proxy.as_ref())?;

    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-q",
        "--config",
        "-",
        "--globoff",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--fail",
        "--location",
        "--max-redirs",
        "5",
        "--silent",
        "--show-error",
        "--connect-timeout",
        "15",
        "--max-time",
        &timeout_secs.to_string(),
        "--max-filesize",
        &max_bytes.to_string(),
        "--user-agent",
        "RabbitControl-Updater",
    ]);
    if let Some(a) = accept {
        cmd.args(["-H", a]);
    }
    cmd.arg("--")
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("调用 curl 请求更新信息失败: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(curl_proxy_cfg.as_bytes()) {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("向 curl 写入代理配置失败: {e}"));
        }
    }

    let mut stdout_buf = Vec::new();
    let mut exceeded = false;
    if let Some(mut stdout) = child.stdout.take() {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let n = stdout
                .read(&mut chunk)
                .map_err(|e| format!("读取更新元数据失败: {e}"))?;
            if n == 0 {
                break;
            }
            if stdout_buf.len().saturating_add(n) > max_bytes {
                exceeded = true;
                let _ = child.kill();
                break;
            }
            stdout_buf.extend_from_slice(&chunk[..n]);
        }
    }

    let mut stderr_buf = String::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(16 * 1024).read_to_string(&mut stderr_buf);
    }

    let status = child
        .wait()
        .map_err(|e| format!("等待 curl 进程退出失败: {e}"))?;
    if exceeded {
        return Err("更新元数据响应体积超限".to_string());
    }
    if !status.success() {
        let stderr_redacted = redact_proxy_secret(
            stderr_buf.trim(),
            resolved_proxy.as_ref().and_then(|p| p.password.as_deref()),
        );
        return Err(if stderr_redacted.is_empty() {
            format!("请求更新服务器失败（退出码 {:?}）", status.code())
        } else {
            format!("请求更新服务器失败: {stderr_redacted}")
        });
    }
    String::from_utf8(stdout_buf).map_err(|e| format!("更新元数据不是合法 UTF-8: {e}"))
}

/// 可注入的拉取并解析指定目标 API URL 的最新 Release 元数据辅助函数：配置了非空镜像时优先镜像，
/// 无论网络错误还是镜像返回 HTTP 200 非法 HTML/JSON 均自动回退直连 GitHub。
pub(crate) fn fetch_latest_release_for_url_with<T, F>(
    api_url: &str,
    clean_mirror: &str,
    mut fetch_and_parse: F,
) -> Result<T, String>
where
    F: FnMut(&str) -> Result<T, String>,
{
    if clean_mirror.is_empty() {
        return fetch_and_parse(api_url);
    }
    let mirrored = apply_mirror_prefix(clean_mirror, api_url)?;
    match fetch_and_parse(&mirrored) {
        Ok(res) => Ok(res),
        Err(mirror_err) => fetch_and_parse(api_url).map_err(|direct_err| {
            format!("镜像与直连均无法获取最新版本信息（镜像: {mirror_err}；直连: {direct_err}）")
        }),
    }
}

/// 可注入的拉取并解析 macOS 最新 Release 元数据辅助函数（单测入口）。
#[cfg(test)]
pub(crate) fn fetch_latest_release_with<T, F>(
    clean_mirror: &str,
    fetch_and_parse: F,
) -> Result<T, String>
where
    F: FnMut(&str) -> Result<T, String>,
{
    fetch_latest_release_for_url_with(GITHUB_LATEST_RELEASE_URL, clean_mirror, fetch_and_parse)
}

/// 拉取指定目标平台（macOS / Windows）的 GitHub 最新 Release 元数据并附带安装包 SHA-256 校验值。
pub fn fetch_latest_release_for_platform(
    platform: UpdateTargetPlatform,
    mirror_url: &str,
) -> Result<ReleaseInfo, String> {
    let clean_mirror = sanitize_update_mirror_url(mirror_url)?;
    let api_url = platform.latest_release_api_url();
    let mut info = fetch_latest_release_for_url_with(api_url, &clean_mirror, |url| {
        let json = curl_get_text(
            url,
            Some("Accept: application/vnd.github+json"),
            CURL_META_TIMEOUT_SECS,
            MAX_RELEASE_JSON_BYTES,
        )?;
        parse_github_release_json(&json)
    })?;

    // 优先拉取 SHA256SUMS.txt 批量绑定各资产摘要。
    if let Some(sums_asset) = find_sha256sums_asset(&info).cloned() {
        if let Ok(sums_text) =
            fetch_text_with_optional_mirror(&clean_mirror, &sums_asset.download_url)
        {
            attach_sha256sums(&mut info, &sums_text);
        }
    }

    // 对尚未附带 SHA-256 的平台安装包资产，回退拉取同名 `.sha256` sidecar 校验文件。
    let ext = platform.sidecar_asset_extension();
    let missing_pkgs: Vec<String> = info
        .assets
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(ext) && a.sha256.is_none())
        .map(|a| a.name.clone())
        .collect();
    for pkg_name in missing_pkgs {
        if let Some(sidecar) = find_sidecar_sha256_asset(&info, &pkg_name).cloned() {
            if let Ok(text) = fetch_text_with_optional_mirror(&clean_mirror, &sidecar.download_url)
            {
                if let Some(hash) = parse_single_sha256_sidecar(&text) {
                    if let Some(target) = info.assets.iter_mut().find(|a| a.name == pkg_name) {
                        target.sha256 = Some(hash);
                    }
                }
            }
        }
    }

    Ok(info)
}

/// 拉取 macOS GitHub 最新 Release 元数据并附带各架构安装包的 SHA-256 校验值。
pub fn fetch_latest_release(mirror_url: &str) -> Result<ReleaseInfo, String> {
    fetch_latest_release_for_platform(UpdateTargetPlatform::Macos, mirror_url)
}

fn fetch_text_with_optional_mirror(clean_mirror: &str, raw_url: &str) -> Result<String, String> {
    if !clean_mirror.is_empty() {
        if let Ok(mirrored) = apply_mirror_prefix(clean_mirror, raw_url) {
            if let Ok(body) = curl_get_text(
                &mirrored,
                None,
                CURL_META_TIMEOUT_SECS,
                MAX_SHA256_TEXT_BYTES,
            ) {
                return Ok(body);
            }
        }
    }
    curl_get_text(raw_url, None, CURL_META_TIMEOUT_SECS, MAX_SHA256_TEXT_BYTES)
}

/// 流式校验单个常规文件（使用 `O_NOFOLLOW | O_NONBLOCK` + `fstat` 拒绝软链与 FIFO，限制最大体积）的 SHA-256，返回文件字节大小。
pub fn verify_regular_file_sha256(
    path: &Path,
    expected_sha256: &str,
    max_bytes: u64,
) -> Result<u64, String> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let (file, size) = open_regular_file_no_follow(path)?;
    if size == 0 || size > max_bytes {
        return Err(format!(
            "安装包体积异常（{size} 字节，允许范围 1..={max_bytes}）"
        ));
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut read_total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("读取安装包计算 SHA-256 失败: {e}"))?;
        if n == 0 {
            break;
        }
        read_total = read_total.saturating_add(n as u64);
        if read_total > max_bytes {
            return Err("安装包体积超出安全上限".to_string());
        }
        hasher.update(&buf[..n]);
    }
    let actual = crate::service_ipc::encode_hex_lower(&hasher.finalize());
    if !constant_time_eq_hex(&actual, expected_sha256) {
        return Err("安装包 SHA-256 校验失败（文件摘要与官方发布清单不一致）".to_string());
    }
    Ok(read_total)
}

/// 下载更新安装包至 `dest_path` 并校验 SHA-256，支持取消与实时进度回调。
pub fn download_update_package(
    url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
    validate_update_https_url(url)?;
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    if cancel.load(Ordering::Acquire) {
        return Err("已取消更新下载".to_string());
    }
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建下载目录失败 {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(dest_path);

    let header_path = std::env::temp_dir().join(format!(
        "rc-update-hdr-{}-{}.txt",
        std::process::id(),
        random_hex8()
    ));
    struct CleanupFile(PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _hdr_guard = CleanupFile(header_path.clone());

    let resolved_proxy = crate::updater::resolve_updater_proxy(url)
        .map_err(|e| format!("更新下载代理配置无效: {e}"))?;
    let curl_proxy_cfg = build_curl_proxy_config(resolved_proxy.as_ref())?;

    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-q",
            "--config",
            "-",
            "--globoff",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "15",
            "--max-time",
            &CURL_DOWNLOAD_TIMEOUT_SECS.to_string(),
            "--max-filesize",
            &MAX_UPDATE_PACKAGE_BYTES.to_string(),
            "--user-agent",
            "RabbitControl-Updater",
            "-D",
        ])
        .arg(&header_path)
        .arg("-o")
        .arg(dest_path)
        .arg("--")
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 curl 下载更新包失败: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(curl_proxy_cfg.as_bytes()) {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(dest_path);
            return Err(format!("向 curl 写入下载代理配置失败: {e}"));
        }
    }

    let mut total_bytes = 0u64;
    let mut last_reported = 0u64;
    let mut last_tick = Instant::now();

    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(dest_path);
            return Err("已取消更新下载".to_string());
        }

        if let Ok(hdr) = fs::read_to_string(&header_path) {
            total_bytes = parse_last_content_length(&hdr);
        }

        if let Ok(meta) = fs::symlink_metadata(dest_path) {
            let cur = meta.len();
            if cur > MAX_UPDATE_PACKAGE_BYTES {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(dest_path);
                return Err("下载文件体积超出 200 MiB 安全上限".to_string());
            }
            if cur != last_reported || last_tick.elapsed() >= Duration::from_millis(500) {
                last_reported = cur;
                last_tick = Instant::now();
                on_progress(cur, total_bytes);
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut err_buf = String::new();
                    if let Some(stderr) = child.stderr.take() {
                        let _ = stderr.take(16 * 1024).read_to_string(&mut err_buf);
                    }
                    let _ = fs::remove_file(dest_path);
                    let detail = redact_proxy_secret(
                        err_buf.trim(),
                        resolved_proxy.as_ref().and_then(|p| p.password.as_deref()),
                    );
                    return Err(if detail.is_empty() {
                        format!("下载更新包失败（退出码 {:?}）", status.code())
                    } else {
                        format!("下载更新包失败: {detail}")
                    });
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(120)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(dest_path);
                return Err(format!("等待下载进程失败: {e}"));
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(dest_path);
        return Err("已取消更新下载".to_string());
    }

    let final_size =
        match verify_regular_file_sha256(dest_path, expected_sha256, MAX_UPDATE_PACKAGE_BYTES) {
            Ok(sz) => sz,
            Err(e) => {
                let _ = fs::remove_file(dest_path);
                return Err(e);
            }
        };
    on_progress(final_size, final_size);
    Ok(())
}

/// 注入到 `rc_client_core::platform` 的 macOS 更新钩子实现。
pub struct MacosUpdateHooks;

impl ClientUpdateHooks for MacosUpdateHooks {
    fn current_app_version(&self) -> String {
        resolve_current_app_version()
    }

    fn current_app_arch(&self) -> &'static str {
        current_macos_arch()
    }

    fn can_self_update(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn is_system_service_installed(&self) -> bool {
        service_manager::query_service_status().installed
    }

    fn fetch_latest_release(&self, mirror_url: &str) -> Result<ReleaseInfo, String> {
        fetch_latest_release(mirror_url)
    }

    fn download_update_package(
        &self,
        url: &str,
        expected_sha256: &str,
        dest_path: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        download_update_package(url, expected_sha256, dest_path, cancel, on_progress)
    }

    fn install_verified_update(
        &self,
        package_path: &Path,
        expected_sha256: &str,
        restart_after: bool,
        is_remote_headless: bool,
    ) -> Result<(), String> {
        install_verified_update(
            package_path,
            expected_sha256,
            restart_after,
            is_remote_headless,
        )
    }
}

/// 注入到 `rc_client_core::updater` 的 macOS 更新包安装前密码学验签器。
///
/// 在 `host_relay` 触发真实安装之前，强制复核：
/// 1. `target_version` 合法性与严格防降级单调性；
/// 2. 更新包为受控普通文件（`O_NOFOLLOW | O_NONBLOCK`）且 SHA-256 常量时间匹配；
/// 3. macOS 上隔离拷贝至 `0700` 暂存目录并只读挂载 DMG，核验内部 `RabbitControl.app` 及其
///    `rc-daemon` / `rc-host-agent` 均通过 `codesign --verify --deep --strict -R` 证书叶钉扎，
///    且 `Info.plist` 版本与 `target_version` 一致。
pub struct MacosUpdatePackageVerifier;

impl UpdatePackageVerifier for MacosUpdatePackageVerifier {
    fn verify_package(
        &self,
        pkg_path: &Path,
        expected_sha256: &str,
        target_version: &str,
    ) -> Result<(), String> {
        verify_update_package_for_install(pkg_path, expected_sha256, target_version)
    }
}

/// 校验已落盘更新包是否满足 macOS SHA-256、版本单调性与 `codesign -R` 证书钉扎要求。
pub fn verify_update_package_for_install(
    pkg_path: &Path,
    expected_sha256: &str,
    target_version: &str,
) -> Result<(), String> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let expected_ver = SemVer::parse(target_version)
        .ok_or_else(|| format!("更新包目标版本号无效: {target_version}"))?;
    let target_app = resolve_target_app_bundle();
    let current_app = current_exe_app_bundle();
    let floor_ver = resolve_installed_version_floor(&target_app, current_app.as_deref())?;
    check_version_monotonicity(target_version, Some(&floor_ver))?;

    #[cfg(target_os = "macos")]
    {
        let (staging_dir, staged_dmg) =
            dmg_and_mount::copy_dmg_to_private_staging_and_verify(pkg_path, expected_sha256)?;
        let _stage_guard = install_and_verify::StageDirGuard::new(staging_dir.clone());
        let mount_guard = dmg_and_mount::DmgMountGuard::attach_in(&staging_dir, &staged_dmg)?;
        let (_app_path, _leaf, candidate_ver) = dmg_and_mount::locate_and_verify_app_in_mount(
            mount_guard.path(),
            &target_app,
            current_app.as_deref(),
        )?;
        let parsed_candidate = SemVer::parse(&candidate_ver)
            .ok_or_else(|| format!("更新包内应用版本号无效: {candidate_ver}"))?;
        if parsed_candidate != expected_ver {
            return Err(format!(
                "更新包内应用版本 v{candidate_ver} 与声明目标版本 v{target_version} 不一致"
            ));
        }
        drop(mount_guard);
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = expected_ver;
        verify_regular_file_sha256(pkg_path, expected_sha256, MAX_UPDATE_PACKAGE_BYTES)?;
        Ok(())
    }
}

/// 在 `rc-ui` 与 `rc-host-agent` 启动时注册 macOS 自动更新钩子与更新包密码学验签器（幂等）。
pub fn register_macos_update_hooks() -> bool {
    let _ = register_update_package_verifier(Arc::new(MacosUpdatePackageVerifier));
    register_update_hooks(Arc::new(MacosUpdateHooks))
}

#[cfg(test)]
mod tests;
