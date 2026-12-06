//! macOS 被控端本机扬声器系统静音与退出恢复（基于 `CoreAudio.framework` HAL 属性 API）。
//!
//! 仅在收到控制端 `SetHostMute` 时操作默认输出设备的 `kAudioDevicePropertyMute` 属性，
//! 首次修改前缓存设备 ID 与原始静音状态，会话结束调用 [`restore_host_system_audio`] 恢复。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

type OSStatus = i32;
type AudioObjectID = u32;
type AudioObjectPropertySelector = u32;
type AudioObjectPropertyScope = u32;
type AudioObjectPropertyElement = u32;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dOut");
const K_AUDIO_DEVICE_PROPERTY_MUTE: AudioObjectPropertySelector = u32::from_be_bytes(*b"mute");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: AudioObjectPropertyScope = u32::from_be_bytes(*b"glob");
const K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT: AudioObjectPropertyScope = u32::from_be_bytes(*b"outp");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: AudioObjectPropertyElement = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioObjectPropertyAddress {
    m_selector: AudioObjectPropertySelector,
    m_scope: AudioObjectPropertyScope,
    m_element: AudioObjectPropertyElement,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;

    fn AudioObjectSetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> OSStatus;

    fn AudioObjectHasProperty(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
    ) -> u8;

    fn AudioObjectIsPropertySettable(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        out_is_settable: *mut u8,
    ) -> OSStatus;
}

type SavedMuteMap = HashMap<AudioObjectID, Vec<(AudioObjectPropertyElement, u32)>>;

static SAVED_AUDIO_STATE: OnceLock<Mutex<SavedMuteMap>> = OnceLock::new();
static JOURNAL_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const JOURNAL_FILENAME: &str = "host-audio-mute-recovery.json";

fn saved_state_lock() -> &'static Mutex<SavedMuteMap> {
    SAVED_AUDIO_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 返回默认的被控端系统静音崩溃恢复日志路径（优先 Application Support，回退系统临时目录）。
pub(crate) fn default_journal_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("RabbitControl")
                .join(JOURNAL_FILENAME);
        }
    }
    std::env::temp_dir().join(format!("rabbitcontrol-{JOURNAL_FILENAME}"))
}

/// 将已保存的硬件静音快照序列化为确定性 JSON 恢复日志（零额外第三方依赖）。
pub(crate) fn serialize_journal_json(saved: &SavedMuteMap) -> String {
    let mut devices: Vec<(AudioObjectID, &Vec<(AudioObjectPropertyElement, u32)>)> =
        saved.iter().map(|(&id, els)| (id, els)).collect();
    devices.sort_by_key(|(id, _)| *id);

    let mut out = String::from("{\"version\":1,\"devices\":[");
    for (idx, (device_id, elements)) in devices.into_iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"device_id\":{device_id},\"elements\":["));
        for (el_idx, &(el, orig)) in elements.iter().enumerate() {
            if el_idx > 0 {
                out.push(',');
            }
            out.push_str(&format!("[{el},{orig}]"));
        }
        out.push_str("]}");
    }
    out.push_str("]}");
    out
}

fn skip_ws(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn expect_byte(bytes: &[u8], i: &mut usize, expected: u8) -> Option<()> {
    skip_ws(bytes, i);
    if *i < bytes.len() && bytes[*i] == expected {
        *i += 1;
        Some(())
    } else {
        None
    }
}

fn parse_u32(bytes: &[u8], i: &mut usize) -> Option<u32> {
    skip_ws(bytes, i);
    let start = *i;
    while *i < bytes.len() && bytes[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == start {
        return None;
    }
    std::str::from_utf8(&bytes[start..*i]).ok()?.parse().ok()
}

fn parse_json_key<'a>(bytes: &'a [u8], i: &mut usize) -> Option<&'a str> {
    expect_byte(bytes, i, b'"')?;
    let start = *i;
    while *i < bytes.len() && bytes[*i] != b'"' {
        if bytes[*i] == b'\\' {
            return None;
        }
        *i += 1;
    }
    let key = std::str::from_utf8(&bytes[start..*i]).ok()?;
    expect_byte(bytes, i, b'"')?;
    expect_byte(bytes, i, b':')?;
    Some(key)
}

/// 解析原子静音恢复 JSON 日志；格式非法或版本号不匹配时返回 `None`。
pub(crate) fn parse_journal_json(raw: &str) -> Option<SavedMuteMap> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    expect_byte(bytes, &mut i, b'{')?;
    let mut version: Option<u32> = None;
    let mut devices: Option<SavedMuteMap> = None;
    loop {
        skip_ws(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b'}' {
            i += 1;
            break;
        }
        let key = parse_json_key(bytes, &mut i)?;
        match key {
            "version" => {
                version = Some(parse_u32(bytes, &mut i)?);
            }
            "devices" => {
                expect_byte(bytes, &mut i, b'[')?;
                let mut map: SavedMuteMap = HashMap::new();
                loop {
                    skip_ws(bytes, &mut i);
                    if i < bytes.len() && bytes[i] == b']' {
                        i += 1;
                        break;
                    }
                    expect_byte(bytes, &mut i, b'{')?;
                    let mut dev_id: Option<AudioObjectID> = None;
                    let mut elems: Option<Vec<(AudioObjectPropertyElement, u32)>> = None;
                    loop {
                        skip_ws(bytes, &mut i);
                        if i < bytes.len() && bytes[i] == b'}' {
                            i += 1;
                            break;
                        }
                        let dkey = parse_json_key(bytes, &mut i)?;
                        match dkey {
                            "device_id" => dev_id = Some(parse_u32(bytes, &mut i)?),
                            "elements" => {
                                expect_byte(bytes, &mut i, b'[')?;
                                let mut list = Vec::new();
                                loop {
                                    skip_ws(bytes, &mut i);
                                    if i < bytes.len() && bytes[i] == b']' {
                                        i += 1;
                                        break;
                                    }
                                    expect_byte(bytes, &mut i, b'[')?;
                                    let el = parse_u32(bytes, &mut i)?;
                                    expect_byte(bytes, &mut i, b',')?;
                                    let orig = parse_u32(bytes, &mut i)?;
                                    expect_byte(bytes, &mut i, b']')?;
                                    list.push((el, orig));
                                    skip_ws(bytes, &mut i);
                                    if i < bytes.len() && bytes[i] == b',' {
                                        i += 1;
                                    }
                                }
                                elems = Some(list);
                            }
                            _ => return None,
                        }
                        skip_ws(bytes, &mut i);
                        if i < bytes.len() && bytes[i] == b',' {
                            i += 1;
                        }
                    }
                    map.insert(dev_id?, elems?);
                    skip_ws(bytes, &mut i);
                    if i < bytes.len() && bytes[i] == b',' {
                        i += 1;
                    }
                }
                devices = Some(map);
            }
            _ => return None,
        }
        skip_ws(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
    skip_ws(bytes, &mut i);
    if i != bytes.len() || version != Some(1) {
        return None;
    }
    devices
}

/// 原子持久化静音恢复日志（同目录临时文件写入 + `sync_all` + `rename`）。
pub(crate) fn write_journal_atomic(path: &Path, saved: &SavedMuteMap) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建静音恢复日志目录失败 ({}): {e}", parent.display()))?;
    }
    let seq = JOURNAL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(JOURNAL_FILENAME);
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    let json = serialize_journal_json(saved);

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let mut f = opts.open(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入静音恢复临时日志失败: {err}"));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("原子替换静音恢复日志失败: {err}"));
    }
    Ok(())
}

/// 删除静音恢复日志（文件不存在时静默成功）。
pub(crate) fn remove_journal(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "[rc-audio-macos] remove mute recovery journal failed ({}): {err}",
                path.display()
            );
        }
    }
}

/// 按给定日志路径执行崩溃/重启恢复（便于测试注入自定义路径与硬件写入回调）。
///
/// 若原记录 `AudioObjectID` 已因重启变更而写入失败且原始状态包含未静音（`0`），
/// 则调用 `fallback_unmute_default` 解除当前默认输出设备静音，最后清除过期日志。
pub(crate) fn recover_from_journal_at<W, D>(
    path: &Path,
    mut write_fn: W,
    mut fallback_unmute_default: D,
) -> bool
where
    W: FnMut(AudioObjectID, AudioObjectPropertyElement, u32) -> Result<(), String>,
    D: FnMut(),
{
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        eprintln!(
            "[rc-audio-macos] refusing symlink/non-regular mute recovery journal: {}",
            path.display()
        );
        return false;
    }
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return false,
    };
    let Some(saved) = parse_journal_json(&raw) else {
        eprintln!(
            "[rc-audio-macos] discarding malformed mute recovery journal: {}",
            path.display()
        );
        remove_journal(path);
        return false;
    };

    let mut need_default_unmute_fallback = false;
    for (device_id, elements) in saved {
        for (el, orig) in elements {
            if write_fn(device_id, el, orig).is_err() && orig == 0 {
                need_default_unmute_fallback = true;
            }
        }
    }
    if need_default_unmute_fallback {
        fallback_unmute_default();
    }
    remove_journal(path);
    true
}

fn unmute_current_default_output_device() {
    if let Ok(device_id) = default_output_device() {
        for el in settable_mute_elements(device_id) {
            let _ = write_mute(device_id, el, 0);
        }
    }
}

fn default_output_device() -> Result<AudioObjectID, String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut device_id: AudioObjectID = 0;
    let mut size = std::mem::size_of::<AudioObjectID>() as u32;
    // SAFETY: `addr`, `size`, `device_id` 均为栈上有效指针且字节大小匹配 `AudioObjectID`。
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut device_id as *mut AudioObjectID).cast::<c_void>(),
        )
    };
    if status != 0 || device_id == 0 {
        return Err(format!("获取默认音频输出设备失败 (OSStatus={status})"));
    }
    Ok(device_id)
}

fn settable_mute_elements(device_id: AudioObjectID) -> Vec<AudioObjectPropertyElement> {
    let mut found = Vec::new();
    for elem in 0u32..=8 {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
            m_scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
            m_element: elem,
        };
        // SAFETY: `addr` 指向有效的 CoreAudio 属性地址。
        let has = unsafe { AudioObjectHasProperty(device_id, &addr) } != 0;
        if !has {
            continue;
        }
        let mut settable: u8 = 0;
        // SAFETY: `addr` 与 `settable` 为有效指针。
        let st = unsafe { AudioObjectIsPropertySettable(device_id, &addr, &mut settable) };
        if st == 0 && settable != 0 {
            found.push(elem);
            if elem == 0 {
                // 主声道支持静音控制时优先只操作主声道。
                break;
            }
        }
    }
    found
}

fn read_mute(device_id: AudioObjectID, element: AudioObjectPropertyElement) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
        m_scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
        m_element: element,
    };
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `addr`, `size`, `val` 均为有效指针且尺寸匹配 u32 (`kAudioDevicePropertyMute`)。
    let st = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut val as *mut u32).cast::<c_void>(),
        )
    };
    (st == 0).then_some(val)
}

fn write_mute(
    device_id: AudioObjectID,
    element: AudioObjectPropertyElement,
    val: u32,
) -> Result<(), String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
        m_scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
        m_element: element,
    };
    // SAFETY: `addr` 与 `val` 均为栈上有效指针，长度精确为 4 字节。
    let st = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            &addr,
            0,
            std::ptr::null(),
            std::mem::size_of::<u32>() as u32,
            (&val as *const u32).cast::<c_void>(),
        )
    };
    if st != 0 {
        return Err(format!(
            "设置系统扬声器静音失败 (elem={element}, OSStatus={st})"
        ));
    }
    Ok(())
}

/// 设置当前默认输出设备的系统静音状态；首次调用前自动保存原始状态，
/// 并在 `muted == true` 时原子落盘 JSON 恢复日志供异常崩溃/重启后自动恢复。
pub fn set_host_system_muted(muted: bool) -> Result<bool, String> {
    let device_id = default_output_device()?;
    let elements = settable_mute_elements(device_id);
    if elements.is_empty() {
        return Err("当前默认音频输出设备不支持系统静音属性".to_string());
    }

    let snapshot_for_journal = {
        let mut map = saved_state_lock().lock().unwrap_or_else(|e| e.into_inner());
        map.entry(device_id).or_insert_with(|| {
            let mut snap = Vec::with_capacity(elements.len());
            for &el in &elements {
                if let Some(orig) = read_mute(device_id, el) {
                    snap.push((el, orig));
                }
            }
            snap
        });
        muted.then(|| map.clone())
    };

    if let Some(ref snap) = snapshot_for_journal {
        let journal_path = default_journal_path();
        if let Err(err) = write_journal_atomic(&journal_path, snap) {
            eprintln!("[rc-audio-macos] persist mute recovery journal failed: {err}");
        }
    }

    let target: u32 = if muted { 1 } else { 0 };
    for &el in &elements {
        write_mute(device_id, el, target)?;
    }
    Ok(muted)
}

/// 恢复会话前记录的全部输出设备静音状态（幂等；兼容会话中切换默认输出设备）并清理恢复日志。
pub fn restore_host_system_audio() {
    let saved = {
        let mut map = saved_state_lock().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *map)
    };
    for (device_id, elements) in saved {
        for (el, orig) in elements {
            let _ = write_mute(device_id, el, orig);
        }
    }
    remove_journal(&default_journal_path());
}

/// 清除已保存的原始静音快照与恢复日志而不改动当前硬件静音状态（用于 `restore_on_exit == false` 结束会话，防止污染下次会话）。
pub fn clear_host_audio_snapshot() {
    saved_state_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    remove_journal(&default_journal_path());
}

/// 启动时检查是否存在上次异常崩溃/断电遗留的系统静音恢复日志；若存在则自动恢复未静音状态并删除日志。
pub fn recover_host_audio_mute_on_startup() {
    let journal_path = default_journal_path();
    let _ = recover_from_journal_at(
        &journal_path,
        write_mute,
        unmute_current_default_output_device,
    );
}

#[cfg(test)]
#[path = "macos_host_mute_tests.rs"]
mod tests;
