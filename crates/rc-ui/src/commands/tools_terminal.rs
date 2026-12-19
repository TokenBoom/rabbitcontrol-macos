//! W3 远程终端会话、终端锁屏解锁与字体缓存 IPC 命令。

use std::path::{Path, PathBuf};

use rc_tools::fonts::TerminalFontInfo;
use rc_ui::app_prefs::{self, AppPrefs, TerminalPrefsPatch};
use rc_ui::config_paths;
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::state::AppState;
use crate::window::labels::resolve_command_session_id;

use super::server_prefs::{sanitize_app_prefs_for_ui, save_terminal_prefs_to_path};
use super::tools_file::session_tools;

/// W3 单次终端输入最大字节数（M10：64 KiB）。
pub(super) const MAX_TERMINAL_INPUT_BYTES: usize = 64 * 1024;

/// `MAX_TERMINAL_INPUT_BYTES` 经标准 Base64 编码后的精确长度上限（防恶意超大字符串在解码前内存放大）。
pub(super) const MAX_TERMINAL_INPUT_B64_LEN: usize = MAX_TERMINAL_INPUT_BYTES.div_ceil(3) * 4;

/// 校验 W3 终端行列尺寸（M10：1–512）。
pub(super) fn validate_terminal_size(cols: u16, rows: u16) -> Result<(), String> {
    if cols == 0 || rows == 0 || cols > 512 || rows > 512 {
        return Err("终端行列数必须在 1–512 之间".to_string());
    }
    Ok(())
}

/// 校验 W3 单次终端输入字节上限（M10：<= 64 KiB）。
pub(super) fn validate_terminal_input_len(len: usize) -> Result<(), String> {
    if len > MAX_TERMINAL_INPUT_BYTES {
        return Err("单次终端输入不能超过 64 KiB".to_string());
    }
    Ok(())
}

/// 解析 W3 终端输入载荷：支持普通 UTF-8 `data` 与原始字节 Base64 `data_b64`（用于 `xterm.onBinary` 保真 0x80–0xFF 字节）。
pub(super) fn decode_terminal_input_payload(
    data: Option<String>,
    data_b64: Option<String>,
) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    match (data, data_b64) {
        (Some(_), Some(_)) => Err("终端输入不能同时提供 data 与 data_b64".to_string()),
        (None, None) => Err("缺少终端输入数据".to_string()),
        (Some(text), None) => {
            validate_terminal_input_len(text.len())?;
            Ok(text.into_bytes())
        }
        (None, Some(b64)) => {
            if b64.len() > MAX_TERMINAL_INPUT_B64_LEN {
                return Err("单次终端输入不能超过 64 KiB".to_string());
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&b64)
                .map_err(|_| "终端二进制输入 Base64 格式无效".to_string())?;
            validate_terminal_input_len(bytes.len())?;
            Ok(bytes)
        }
    }
}

/// IPC 命令：在远端开启新的 PTY 终端会话。
#[tauri::command]
pub fn terminal_open(
    cols: u16,
    rows: u16,
    name: Option<String>,
    attach: Option<bool>,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<u32, String> {
    validate_terminal_size(cols, rows)?;
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_open_with_options(cols, rows, name, attach.unwrap_or(true))
}

/// IPC 命令：请求远端主机返回当前后台运行的终端会话列表（结果通过 `"terminal://event"` 定向推送）。
#[tauri::command]
pub fn terminal_list(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_list()
}

/// IPC 命令：附着至远端指定后台 PTY 终端（回放历史输出缓冲并开启实时流）。
#[tauri::command]
pub fn terminal_attach(
    term_id: u32,
    cols: u16,
    rows: u16,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    validate_terminal_size(cols, rows)?;
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_attach(term_id, cols, rows)
}

/// IPC 命令：脱离远端指定 PTY 终端视图（仅暂停实时流，保留远端 PTY 在后台运行）。
#[tauri::command]
pub fn terminal_detach(
    term_id: u32,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_detach(term_id)
}

/// IPC 命令：重命名远端指定 PTY 终端会话。
#[tauri::command]
pub fn terminal_rename(
    term_id: u32,
    name: String,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_rename(term_id, &name)
}

/// IPC 命令：向远端指定 PTY 终端发送键盘/粘贴文本或原始二进制输入（M10：限制单次 64 KiB 并核验终端活跃）。
#[tauri::command]
pub fn terminal_input(
    term_id: u32,
    data: Option<String>,
    data_b64: Option<String>,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let bytes = decode_terminal_input_payload(data, data_b64)?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let tools = session_tools(&state, sid)?;
    if !tools.has_active_terminal(term_id) {
        return Err("目标终端会话不存在或已关闭".to_string());
    }
    tools.terminal_input(term_id, &bytes)
}

/// IPC 命令：调整远端指定 PTY 终端尺寸（M10：校验行列范围 1–512）。
#[tauri::command]
pub fn terminal_resize(
    term_id: u32,
    cols: u16,
    rows: u16,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    validate_terminal_size(cols, rows)?;
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_resize(term_id, cols, rows)
}

/// IPC 命令：关闭并终止远端指定 PTY 终端会话。
#[tauri::command]
pub fn terminal_close(
    term_id: u32,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_close(term_id)
}

/// IPC 命令：读取指定 `sid` 会话的 W3 远程终端锁屏验证状态（含本机钥匙串是否存有已记忆系统密码）。
#[tauri::command]
pub async fn terminal_get_lock_state(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<crate::state::TerminalLockStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let (mut snap, cred_keys, keychain) = {
        let kc = state.keychain.clone();
        match state.get_session_entry(sid) {
            Some(entry) => {
                let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                match guard.active.as_ref().filter(|s| !s.disconnecting) {
                    Some(active) => {
                        let snap = active.terminal_lock_snapshot_at(std::time::Instant::now());
                        let keys = crate::commands::auto_unlock::session_cred_keys(active);
                        (snap, keys, kc)
                    }
                    None => (crate::state::TerminalLockStateSnapshot::default(), None, kc),
                }
            }
            None => (crate::state::TerminalLockStateSnapshot::default(), None, kc),
        }
    };
    snap.has_saved_password = if let Some((ref canonical, ref legacy)) = cred_keys {
        let c = canonical.clone();
        let l = legacy.clone();
        tauri::async_runtime::spawn_blocking(move || {
            keychain.has_password_with_fallback(&c, l.as_deref())
        })
        .await
        .map_err(|e| format!("查询钥匙串状态任务异常：{e}"))?
    } else {
        false
    };
    snap.device_key = cred_keys.map(|(canonical, _)| canonical);
    Ok(snap)
}

/// IPC 命令：向被控端提交 W3 远程终端系统密码校验请求（可选记忆到本机登录钥匙串）。
#[tauri::command]
pub fn terminal_unlock(
    password: String,
    username: Option<String>,
    remember: bool,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut password = zeroize::Zeroizing::new(password);
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    if password.is_empty() || password.len() > 512 {
        return Err("系统密码不能为空且长度不能超过 512 字节".to_string());
    }
    let clean_username = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());

    let Some(entry) = state.get_session_entry(sid) else {
        return Err("请先建立远控会话".to_string());
    };
    let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_mut() else {
        return Err("请先建立远控会话".to_string());
    };
    if active.disconnecting || !active.handle.is_running() {
        return Err("请先建立远控会话".to_string());
    }
    if active.watch_only {
        return Err("当前为只读观看模式，无法使用远程终端".to_string());
    }
    if !active.meta.tool_permissions.allow_terminal {
        return Err("远程终端仅限本人账号使用".to_string());
    }

    let canonical_dk = crate::commands::auto_unlock::session_cred_keys(active).map(|(c, _)| c);
    if remember {
        if let Some(dk) = canonical_dk {
            active.pending_terminal_remember = Some((
                zeroize::Zeroizing::new(dk),
                zeroize::Zeroizing::new((*password).clone()),
            ));
        } else {
            active.clear_pending_terminal_remember();
        }
    } else {
        active.clear_pending_terminal_remember();
    }
    active.terminal_auto_unlock_in_flight = false;
    active.terminal_unlock_seq = entry.next_terminal_unlock_seq();
    if let Err(err) = active
        .handle
        .submit_terminal_unlock(std::mem::take(&mut *password), clean_username)
    {
        active.clear_pending_terminal_remember();
        return Err(err);
    }
    Ok(())
}

/// IPC 命令：尝试从本机登录钥匙串读取已记忆密码并静默完成 W3 终端校验（严格校验 `(sid, handle_gen, seq)`，P0-5）。
#[tauri::command]
pub async fn terminal_try_auto_unlock(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let (handle_gen, seq, canonical_dk, legacy_dk, username, keychain) = {
        let Some(entry) = state.get_session_entry(sid) else {
            return Ok(false);
        };
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return Ok(false);
        };
        if active.disconnecting
            || !active.handle.is_running()
            || active.watch_only
            || !active.meta.tool_permissions.allow_terminal
            || !active.terminal_lock_state.required
            || active.terminal_lock_state.unlocked
            || active.terminal_auto_unlock_in_flight
        {
            return Ok(false);
        }
        let Some((canonical_dk, legacy_dk)) =
            crate::commands::auto_unlock::session_cred_keys(active)
        else {
            return Ok(false);
        };
        active.clear_pending_terminal_remember();
        let seq = entry.next_terminal_unlock_seq();
        active.terminal_unlock_seq = seq;
        active.terminal_auto_unlock_in_flight = true;
        (
            active.handle_gen,
            seq,
            canonical_dk,
            legacy_dk,
            active.terminal_lock_state.username.clone(),
            state.keychain.clone(),
        )
    };

    let load_task = tauri::async_runtime::spawn_blocking(move || {
        keychain.load_password_with_fallback(&canonical_dk, legacy_dk.as_deref())
    })
    .await;
    let Some(entry) = state.get_session_entry(sid) else {
        return Ok(false);
    };
    let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_mut() else {
        return Ok(false);
    };
    if active.id != sid
        || active.handle_gen != handle_gen
        || active.terminal_unlock_seq != seq
        || !active.terminal_auto_unlock_in_flight
    {
        return Ok(false);
    }
    if active.disconnecting
        || !active.handle.is_running()
        || active.watch_only
        || !active.meta.tool_permissions.allow_terminal
        || !active.terminal_lock_state.required
        || active.terminal_lock_state.unlocked
    {
        active.terminal_auto_unlock_in_flight = false;
        return Ok(false);
    }
    let loaded = match load_task {
        Ok(res) => res,
        Err(e) => {
            active.terminal_auto_unlock_in_flight = false;
            return Err(format!("读取钥匙串密码任务异常：{e}"));
        }
    };
    match loaded {
        Ok(Some(pw)) => {
            if let Err(err) = active
                .handle
                .submit_terminal_unlock((*pw).clone(), username)
            {
                active.terminal_auto_unlock_in_flight = false;
                return Err(err);
            }
            Ok(true)
        }
        Ok(None) => {
            active.terminal_auto_unlock_in_flight = false;
            Ok(false)
        }
        Err(e) => {
            eprintln!("[rc-ui] 钥匙串自动填充读取失败: {e}");
            active.terminal_auto_unlock_in_flight = false;
            Ok(false)
        }
    }
}

/// IPC 命令：清除本机登录钥匙串中保存的设备系统密码并级联关闭其自动解锁开关。
#[tauri::command]
pub async fn terminal_clear_saved_password(
    device_key: Option<String>,
    session_id: Option<u64>,
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let target_sid = resolve_command_session_id(&window, session_id).ok();
    let explicit_raw = device_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let active_keys = target_sid
        .and_then(|sid| state.get_session_entry(sid))
        .and_then(|entry| {
            let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .active
                .as_ref()
                .and_then(crate::commands::auto_unlock::session_cred_keys)
        });
    let resolved_keys: Option<(String, Option<String>)> = match explicit_raw {
        Some(raw) => rc_ui::auto_unlock::canonical_device_cred_key(&raw, None).map(|canonical| {
            let legacy =
                rc_ui::auto_unlock::legacy_fallback_cred_key(&raw, &canonical).or_else(|| {
                    active_keys
                        .as_ref()
                        .filter(|(c, _)| c == &canonical)
                        .and_then(|(_, l)| l.clone())
                });
            (canonical, legacy)
        }),
        None => active_keys,
    };
    if let Some((ref canonical, ref legacy)) = resolved_keys {
        let matches_target = |pending_dk: &str| {
            pending_dk == canonical.as_str()
                || legacy.as_deref() == Some(pending_dk)
                || rc_ui::auto_unlock::canonical_device_cred_key(pending_dk, None).as_deref()
                    == Some(canonical.as_str())
        };
        for entry in state.all_session_entries() {
            let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = guard.active.as_mut() {
                if active
                    .pending_terminal_remember
                    .as_ref()
                    .is_some_and(|(pending_dk, _)| matches_target(pending_dk.as_str()))
                {
                    active.clear_pending_terminal_remember();
                }
                if active
                    .pending_desktop_remember
                    .as_ref()
                    .is_some_and(|(pending_dk, _)| matches_target(pending_dk.as_str()))
                {
                    active.clear_pending_desktop_remember();
                }
            }
        }
        let app_bg = app.clone();
        let canonical = canonical.clone();
        let legacy = legacy.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let st = app_bg.state::<AppState>();
            crate::commands::auto_unlock::clear_device_auto_unlock_and_keychain_keys(
                &st,
                &canonical,
                legacy.as_deref(),
            );
        })
        .await
        .map_err(|e| format!("删除钥匙串密码任务异常：{e}"))?;
    }
    Ok(())
}

/// P2-5：多设备并发场景提升远程字体磁盘缓存上限至 16 份并按设备哈希命名防互相覆盖。
pub(super) const MAX_DISK_CACHED_TERMINAL_FONTS: usize = 16;

fn device_scoped_font_cache_key(device_key: Option<&str>, font_id: &str) -> Result<String, String> {
    let clean = sanitize_cached_font_id(font_id)?;
    let Some(dk) = device_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(clean.to_string());
    };
    // 确定性 FNV-1a 64-bit 摘要（零额外依赖、跨重启稳定），构造合法安全文件名前缀 `{hash}_{font_id}`。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in dk.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let prefix = format!("{hash:016x}_");
    let max_font_part = 64usize.saturating_sub(prefix.len());
    let truncated = if clean.len() > max_font_part {
        &clean[..max_font_part]
    } else {
        clean
    };
    Ok(format!("{prefix}{truncated}"))
}

fn sanitize_cached_font_id(font_id: &str) -> Result<&str, String> {
    let clean = font_id.trim();
    if clean.is_empty()
        || clean.len() > 64
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("非法的终端字体缓存标识".to_string());
    }
    Ok(clean)
}

fn terminal_font_cache_dir() -> PathBuf {
    config_paths::config_dir().join("terminal-fonts")
}

pub(super) fn terminal_font_cache_path(dir: &Path, font_id: &str) -> Result<PathBuf, String> {
    let clean = sanitize_cached_font_id(font_id)?;
    Ok(dir.join(format!("{clean}.font")))
}

pub(super) fn save_cached_remote_font_to_dir(
    dir: &Path,
    font_id: &str,
    bytes: &[u8],
) -> Result<(), String> {
    if bytes.is_empty() || bytes.len() as u64 > rc_tools::fonts::MAX_REMOTE_FONT_BYTES {
        return Err("终端字体缓存体积非法".to_string());
    }
    let path = terminal_font_cache_path(dir, font_id)?;
    config_paths::write_private_file(&path, bytes)?;
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some("font") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, p))
            })
            .collect();
        if files.len() > MAX_DISK_CACHED_TERMINAL_FONTS {
            files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let excess = files.len() - MAX_DISK_CACHED_TERMINAL_FONTS;
            for (_, old_path) in files.into_iter().take(excess) {
                if old_path != path {
                    let _ = std::fs::remove_file(old_path);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn load_cached_remote_font_from_dir(
    dir: &Path,
    font_id: &str,
) -> Result<Vec<u8>, String> {
    let path = terminal_font_cache_path(dir, font_id)?;
    let meta = std::fs::metadata(&path).map_err(|_| "本地尚未缓存该远程字体".to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > rc_tools::fonts::MAX_REMOTE_FONT_BYTES {
        return Err("本地缓存的远程字体已损坏".to_string());
    }
    std::fs::read(&path).map_err(|e| format!("读取本地缓存字体失败：{e}"))
}

/// IPC 命令：扫描本机系统字体（用于 W3 终端本地字体选择）。
#[tauri::command]
pub async fn terminal_list_local_fonts(
    state: State<'_, AppState>,
) -> Result<Vec<TerminalFontInfo>, String> {
    state.require_authenticated()?;
    tauri::async_runtime::spawn_blocking(rc_tools::fonts::list_local_fonts)
        .await
        .map_err(|e| format!("扫描本机字体任务异常：{e}"))
}

/// IPC 命令：读取本机已安装的字体二进制流，用于 `WKWebView` 通过 `FontFace` 直接渲染用户安装字体。
#[tauri::command]
pub async fn terminal_get_local_font_bytes(
    font_id: String,
    family: Option<String>,
    state: State<'_, AppState>,
) -> Result<tauri::ipc::Response, String> {
    state.require_authenticated()?;
    tauri::async_runtime::spawn_blocking(move || {
        let cat = rc_tools::fonts::FontCatalog::scan_system();
        let trimmed_id = font_id.trim();
        if !trimmed_id.is_empty() {
            if let Ok((_info, _fmt, bytes)) = cat.load_font_bytes(trimmed_id) {
                return Ok(tauri::ipc::Response::new(bytes));
            }
        }
        if let Some(fam) = family.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(matched) = cat
                .list()
                .into_iter()
                .find(|info| info.family.eq_ignore_ascii_case(fam))
            {
                let (_info, _fmt, bytes) = cat.load_font_bytes(&matched.id)?;
                return Ok(tauri::ipc::Response::new(bytes));
            }
        }
        Err("未找到匹配的本机系统字体".to_string())
    })
    .await
    .map_err(|e| format!("读取本机字体数据任务异常：{e}"))?
}

/// IPC 命令：请求被控端列举其已安装的系统字体（结果经 `"terminal://event"` 定向推送）。
#[tauri::command]
pub fn terminal_list_remote_fonts(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_list_remote_fonts()
}

/// IPC 命令：请求从被控端拉取指定 `font_id` 的字体二进制流（就绪后经 `"terminal://event"` 定向推送 `fontReady`）。
#[tauri::command]
pub fn terminal_fetch_remote_font(
    font_id: String,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<u32, String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    session_tools(&state, sid)?.terminal_fetch_remote_font(font_id)
}

/// IPC 命令：读取已缓存的远程字体原始二进制（按设备键隔离磁盘缓存防跨设备污染，P2-5）。
#[tauri::command]
pub async fn terminal_get_remote_font_bytes(
    font_id: String,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<tauri::ipc::Response, String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let device_key = state.get_session_entry(sid).and_then(|entry| {
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let meta = slot
                .active
                .as_ref()
                .map(|a| &a.meta)
                .or_else(|| slot.last_session_params.as_ref().map(|(_, m)| m));
            meta.map(|m| {
                if !m.device_key.trim().is_empty() {
                    m.device_key.trim().to_string()
                } else {
                    m.target.trim().to_string()
                }
            })
            .filter(|s| !s.is_empty())
        });
        let scoped_key = device_scoped_font_cache_key(device_key.as_deref(), &font_id)?;
        if let Ok(tools) = session_tools(&state, sid) {
            if let Ok(bytes) = tools.terminal_get_cached_remote_font(&font_id) {
                let _ =
                    save_cached_remote_font_to_dir(&terminal_font_cache_dir(), &scoped_key, &bytes);
                return Ok(tauri::ipc::Response::new(bytes));
            }
        }
        let dir = terminal_font_cache_dir();
        let bytes = load_cached_remote_font_from_dir(&dir, &scoped_key)
            .or_else(|_| load_cached_remote_font_from_dir(&dir, &font_id))?;
        Ok(tauri::ipc::Response::new(bytes))
    })
    .await
    .map_err(|e| format!("读取远程字体数据任务异常：{e}"))?
}

/// IPC 命令：保存 W3 终端字体偏好设置。
#[tauri::command]
pub async fn terminal_set_font_prefs(
    patch: TerminalPrefsPatch,
    app: AppHandle,
) -> Result<AppPrefs, String> {
    let st = app.state::<AppState>();
    st.require_unlocked()?;
    st.require_authenticated()?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        save_terminal_prefs_to_path(&state, patch, &app_prefs::default_prefs_path())
            .map(sanitize_app_prefs_for_ui)
    })
    .await
    .map_err(|e| format!("保存终端字体偏好任务异常：{e}"))?
}
