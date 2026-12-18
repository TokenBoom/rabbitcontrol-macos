//! macOS 剪贴板后端：基于 CarbonCore / HIServices Pasteboard 纯 C API（T20 / M2-8）。
//!
//! 本模块是 `rc-session` **唯一**允许 `unsafe` 的地方：模块头声明
//! `#![allow(unsafe_code)]` 与 `#![deny(clippy::undocumented_unsafe_blocks)]`，
//! 每个 `unsafe` 块及 `unsafe impl` 均附 `// SAFETY:` 说明（对齐
//! `crates/rc-input-macos/src/ffi/mod.rs` 的纪律）。
//!
//! # 为什么走 Pasteboard C API 而非 `NSPasteboard`
//!
//! - 不引入 `objc2` / `objc` 等重型依赖，只复用 workspace 既有的
//!   `core-foundation = "0.10"`；
//! - `com.apple.pasteboard.clipboard` 与 Cocoa `NSPasteboard.generalPasteboard`
//!   指向同一全局系统剪贴板资源，跨进程完全互通；
//! - **绝不向 `PasteboardCreate` 传 `NULL`**（`NULL` 创建的是私有粘贴板，
//!   读写永远不会触达系统剪贴板，见已知坑 3）；
//! - 每次读变更计数或读内容前必须先 `PasteboardSynchronize`（跨进程缓存
//!   一致性，见已知坑 4）。

#![deny(missing_docs)]
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::{c_ulong, c_void};
use std::io;
use std::ptr;
use std::sync::Arc;

use core_foundation::base::{CFIndex, CFRelease, CFTypeRef, TCFType};
use core_foundation::data::{CFData, CFDataRef};
use core_foundation::string::{CFString, CFStringRef};
use rc_session::clipboard::ClipboardBackend;
use rc_types::{Error, Result};

mod async_backend;
#[cfg(test)]
mod nudge_and_utf16_tests;
#[cfg(test)]
mod tests;

pub use async_backend::AsyncPasteboardBackend;

/// 将 macOS 全局系统剪贴板构造器注册到核心层 [`rc_session`]。
///
/// 默认注册非阻塞异步封装 [`AsyncPasteboardBackend`]，将所有 CarbonCore Pasteboard
/// XPC 调用迁出 120Hz 媒体主循环；同步实现 [`NspasteboardBackend`] 仍保留公开导出。
pub fn register() -> bool {
    rc_session::register_clipboard_provider(Arc::new(|| {
        Ok(Box::new(AsyncPasteboardBackend::shared_system()) as Box<dyn ClipboardBackend>)
    }))
}

/// 全局系统剪贴板名（等价 `Pasteboard.h` 的 `kPasteboardClipboard`）。
const SYSTEM_CLIPBOARD_NAME: &str = "com.apple.pasteboard.clipboard";

/// UTF-8 纯文本 UTI（等价 `kUTTypeUTF8PlainText`）。
const UTF8_PLAIN_TEXT_UTI: &str = "public.utf8-plain-text";
/// UTF-16 纯文本 UTI（等价 `kUTTypeUTF16PlainText`，主机字节序或带 BOM）。
const UTF16_PLAIN_TEXT_UTI: &str = "public.utf16-plain-text";
/// 外部 UTF-16 纯文本 UTI（等价 `kUTTypeUTF16ExternalPlainText`，带 BOM 或大端序）。
const UTF16_EXT_PLAIN_TEXT_UTI: &str = "public.utf16-external-plain-text";

/// `PasteboardSynchronize` 返回标志：全局粘贴板自上次同步后被修改。
const K_PASTEBOARD_MODIFIED: u32 = 1 << 0;

/// `PasteboardPutItemFlavor` 标志：无特殊标志。
const K_PASTEBOARD_FLAVOR_NO_FLAGS: u32 = 0;

/// `PasteboardGetItemFlavorFlags` 标志：该 flavor 为延迟承诺数据（Universal Clipboard / Handoff / 懒提供者）。
const K_PASTEBOARD_FLAVOR_PROMISED: u32 = 1 << 9;

/// `Pasteboard.h` 错误码：条目下标不存在。
const BAD_PASTEBOARD_INDEX_ERR: i32 = -25131;
/// `Pasteboard.h` 错误码：条目引用不存在。
const BAD_PASTEBOARD_ITEM_ERR: i32 = -25132;
/// `Pasteboard.h` 错误码：条目不含所请求 flavor。
const BAD_PASTEBOARD_FLAVOR_ERR: i32 = -25133;

/// `PasteboardRef` 不透明指针类型（`struct OpaquePasteboardRef *`）。
type PasteboardRef = *mut c_void;
/// `PasteboardItemID` 条目标识符（`void *`）。
type PasteboardItemID = *mut c_void;
/// `OSStatus`（`MacTypes.h`: `typedef SInt32 OSStatus`）。
type OSStatus = i32;
/// `PasteboardSyncFlags`（`OptionBits` = `UInt32`）。
type PasteboardSyncFlags = u32;
/// `PasteboardFlavorFlags`（`OptionBits` = `UInt32`）。
type PasteboardFlavorFlags = u32;
/// `ItemCount`（`MacTypes.h`: `typedef unsigned long ItemCount`）。
type ItemCount = c_ulong;

mod raw {
    use super::*;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) fn PasteboardCreate(
            in_name: CFStringRef,
            out_pasteboard: *mut PasteboardRef,
        ) -> OSStatus;

        pub(super) fn PasteboardSynchronize(in_pasteboard: PasteboardRef) -> PasteboardSyncFlags;

        pub(super) fn PasteboardClear(in_pasteboard: PasteboardRef) -> OSStatus;

        pub(super) fn PasteboardGetItemCount(
            in_pasteboard: PasteboardRef,
            out_item_count: *mut ItemCount,
        ) -> OSStatus;

        pub(super) fn PasteboardGetItemIdentifier(
            in_pasteboard: PasteboardRef,
            in_index: CFIndex,
            out_item: *mut PasteboardItemID,
        ) -> OSStatus;

        pub(super) fn PasteboardGetItemFlavorFlags(
            in_pasteboard: PasteboardRef,
            in_item: PasteboardItemID,
            in_flavor_type: CFStringRef,
            out_flags: *mut PasteboardFlavorFlags,
        ) -> OSStatus;

        pub(super) fn PasteboardCopyItemFlavorData(
            in_pasteboard: PasteboardRef,
            in_item: PasteboardItemID,
            in_flavor_type: CFStringRef,
            out_data: *mut CFDataRef,
        ) -> OSStatus;

        pub(super) fn PasteboardPutItemFlavor(
            in_pasteboard: PasteboardRef,
            in_item: PasteboardItemID,
            in_flavor_type: CFStringRef,
            in_data: CFDataRef,
            in_flags: PasteboardFlavorFlags,
        ) -> OSStatus;
    }
}

fn osstatus_err(op: &'static str, status: OSStatus) -> Error {
    Error::Io(io::Error::other(format!(
        "macOS Pasteboard {op} 失败 (OSStatus={status})"
    )))
}

/// macOS 系统剪贴板后端（CarbonCore / HIServices Pasteboard 纯 C API）。
///
/// 持有对全局系统粘贴板 `com.apple.pasteboard.clipboard` 的本地引用、缓存的
/// `public.utf8-plain-text` UTI `CFString`，以及由 `PasteboardSynchronize`
/// 的 `kPasteboardModified` 标志驱动的单调变更计数。
pub struct NspasteboardBackend {
    /// 非空、由本结构体独占持有的 `PasteboardRef`，`Drop` 时 `CFRelease`。
    pb: PasteboardRef,
    /// 缓存的 `"public.utf8-plain-text"` `CFString`，避免每次读写重复分配。
    utf8_flavor: CFString,
    /// 缓存的 `"public.utf16-plain-text"` `CFString`（UTF-8 缺失时的回退 flavor）。
    utf16_flavor: CFString,
    /// 缓存的 `"public.utf16-external-plain-text"` `CFString`（二级回退 flavor）。
    utf16_ext_flavor: CFString,
    /// 本地单调变更计数：每次跨进程同步观测到 `kPasteboardModified` 或本端
    /// `write_text` 成功后递增。
    change_count: u64,
}

// SAFETY: `PasteboardRef` 是 Core Foundation 引用计数对象（`CFRelease` 线程
// 安全），`CFString` 是不可变 Core Foundation 对象。虽然 Pasteboard Manager API
// 本身不支持并发调用，但 `NspasteboardBackend` 仅通过 `&mut self` 串行访问、
// 绝不对外暴露共享引用（不需要 `Sync`），跨线程移交独占所有权是安全的。
unsafe impl Send for NspasteboardBackend {}

impl Drop for NspasteboardBackend {
    fn drop(&mut self) {
        if !self.pb.is_null() {
            // SAFETY: `self.pb` 由 `PasteboardCreate` 以 CF_RETURNS_RETAINED
            // 规则返回，且仅在 `Drop` 中释放一次，此后不再解引用。
            unsafe {
                CFRelease(self.pb as CFTypeRef);
            }
            self.pb = ptr::null_mut();
        }
    }
}

/// `PasteboardPutItemFlavor` 失败时用于回滚保护的原剪贴板快照最大字节上限（1 MiB）。
const MAX_ROLLBACK_SNAPSHOT_BYTES: usize = 1024 * 1024;

/// UTF-16 回退解码允许的最大字节上限（1 MiB，先检长度与奇偶再分配防大对象 OOM）。
const MAX_UTF16_DECODE_BYTES: usize = 1024 * 1024;

/// 将 macOS Pasteboard 返回的 UTF-16 字节序列严格解码为 Rust `String`。
///
/// - 超过 [`MAX_UTF16_DECODE_BYTES`] 或字节数为奇数时在分配前直接返回 `None`；
/// - 优先识别 2 字节 BOM（`0xFF 0xFE` 小端 / `0xFE 0xFF` 大端）；
/// - 无 BOM 时：`external == true`（`public.utf16-external-plain-text`）按大端序，
///   `external == false`（`public.utf16-plain-text`）按本机字节序；
/// - 使用严格 `String::from_utf16` 拒绝孤立代理项。
pub(crate) fn decode_utf16_pasteboard_bytes(bytes: &[u8], external: bool) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    if bytes.len() > MAX_UTF16_DECODE_BYTES || !bytes.len().is_multiple_of(2) {
        return None;
    }
    enum Endian {
        Le,
        Be,
        Native,
    }
    let (endian, payload) = match bytes {
        [0xFF, 0xFE, rest @ ..] => (Endian::Le, rest),
        [0xFE, 0xFF, rest @ ..] => (Endian::Be, rest),
        _ if external => (Endian::Be, bytes),
        _ => (Endian::Native, bytes),
    };
    let mut units = Vec::with_capacity(payload.len() / 2);
    for &pair in payload.as_chunks::<2>().0 {
        let u = match endian {
            Endian::Le => u16::from_le_bytes(pair),
            Endian::Be => u16::from_be_bytes(pair),
            Endian::Native => u16::from_ne_bytes(pair),
        };
        units.push(u);
    }
    String::from_utf16(&units).ok()
}

/// 带回滚保护的剪贴板写入状态机（先快照旧 UTF-8 文本，再 Clear → Put；若 Put 失败则尽力恢复旧内容且不递增 `change_count`）。
pub(crate) fn write_text_with_rollback<FRead, FClear, FPut, FSync>(
    text: &str,
    mut read_prev: FRead,
    mut clear: FClear,
    mut put: FPut,
    mut sync_only: FSync,
) -> Result<()>
where
    FRead: FnMut() -> Option<Vec<u8>>,
    FClear: FnMut() -> Result<()>,
    FPut: FnMut(&[u8]) -> Result<()>,
    FSync: FnMut(),
{
    let prev = if text.is_empty() { None } else { read_prev() };
    clear()?;
    if !text.is_empty() {
        if let Err(put_err) = put(text.as_bytes()) {
            if let Some(prev_bytes) = prev {
                if clear().is_ok() {
                    let _ = put(&prev_bytes);
                }
            }
            sync_only();
            return Err(put_err);
        }
    }
    sync_only();
    Ok(())
}

impl NspasteboardBackend {
    /// 构造并取得系统剪贴板（`com.apple.pasteboard.clipboard`）本地引用。
    ///
    /// 失败返回 `Err(Error::Io)`，绝不 panic。
    pub fn new() -> Result<Self> {
        let name = CFString::new(SYSTEM_CLIPBOARD_NAME);
        let mut pb: PasteboardRef = ptr::null_mut();
        // SAFETY: `name` 是有效的非空 `CFStringRef`（绝不传 NULL，见坑 3）；
        // `out_pasteboard` 指向已初始化的局部栈槽。
        let status = unsafe { raw::PasteboardCreate(name.as_concrete_TypeRef(), &mut pb) };
        if status != 0 || pb.is_null() {
            return Err(osstatus_err("PasteboardCreate", status));
        }
        // 首次同步，将本地引用与当前全局剪贴板对齐，使后续 `kPasteboardModified`
        // 只反映构造之后的新变更。
        // SAFETY: `pb` 是刚创建成功的有效非空 `PasteboardRef`。
        let _ = unsafe { raw::PasteboardSynchronize(pb) };

        Ok(Self {
            pb,
            utf8_flavor: CFString::new(UTF8_PLAIN_TEXT_UTI),
            utf16_flavor: CFString::new(UTF16_PLAIN_TEXT_UTI),
            utf16_ext_flavor: CFString::new(UTF16_EXT_PLAIN_TEXT_UTI),
            change_count: 0,
        })
    }

    /// 同步本地引用与全局剪贴板资源；若全局资源已变更则递增 `change_count`。
    fn sync(&mut self) {
        // SAFETY: `self.pb` 在构造时保证非空有效，且 `&mut self` 保证串行访问。
        let flags = unsafe { raw::PasteboardSynchronize(self.pb) };
        if (flags & K_PASTEBOARD_MODIFIED) != 0 {
            self.change_count = self.change_count.wrapping_add(1);
        }
    }

    /// 读取指定条目的单个 flavor 原始 `CFData`；不含该 flavor 时返回 `Ok(None)`，
    /// 其余非零 `OSStatus` 返回 `Err` 供异步层重试。
    fn copy_flavor_data(
        &self,
        item_id: PasteboardItemID,
        flavor: &CFString,
    ) -> Result<Option<CFData>> {
        let mut data_ref: CFDataRef = ptr::null();
        // SAFETY: `self.pb`、`item_id`、`flavor` 均有效，`out_data` 指向有效栈槽。
        // 返回 `status == 0` 且非空时调用方拥有一次 retain 计数（CF_RETURNS_RETAINED），
        // 下方立即交给 `CFData::wrap_under_create_rule` 进行 RAII 托管，确保任何路径都不泄漏。
        let status = unsafe {
            raw::PasteboardCopyItemFlavorData(
                self.pb,
                item_id,
                flavor.as_concrete_TypeRef(),
                &mut data_ref,
            )
        };
        if status == BAD_PASTEBOARD_FLAVOR_ERR {
            return Ok(None);
        }
        if status != 0 {
            return Err(osstatus_err("PasteboardCopyItemFlavorData", status));
        }
        if data_ref.is_null() {
            return Ok(None);
        }
        // SAFETY: `PasteboardCopyItemFlavorData` 按 Create/Copy 规则返回拥有所有权的非空 `CFDataRef`。
        Ok(Some(unsafe { CFData::wrap_under_create_rule(data_ref) }))
    }

    /// 写入前在 `max_bytes` 上限内读取既有 UTF-8 剪贴板快照（绝不修改 `self.change_count`；
    /// 若该 flavor 为延迟承诺数据则直接跳过，避免覆盖写入前触发 5–10s 通用剪贴板 XPC 阻塞）。
    fn read_prev_utf8_bounded(&self, max_bytes: usize) -> Option<Vec<u8>> {
        // SAFETY: `self.pb` 有效，`&self` 仅由 `&mut self` 路径串行调用。
        let _ = unsafe { raw::PasteboardSynchronize(self.pb) };
        let mut item_count: ItemCount = 0;
        // SAFETY: `self.pb` 与 `item_count` 栈指针均有效。
        if unsafe { raw::PasteboardGetItemCount(self.pb, &mut item_count) } != 0 || item_count == 0
        {
            return None;
        }
        let mut item_id: PasteboardItemID = ptr::null_mut();
        // SAFETY: `self.pb` 有效，`in_index = 1` 在 `1..=item_count` 内。
        if unsafe { raw::PasteboardGetItemIdentifier(self.pb, 1, &mut item_id) } != 0 {
            return None;
        }
        let mut flavor_flags: PasteboardFlavorFlags = 0;
        // SAFETY: `self.pb`、`item_id`、`utf8_flavor` 与 `flavor_flags` 栈指针均有效。
        let flag_status = unsafe {
            raw::PasteboardGetItemFlavorFlags(
                self.pb,
                item_id,
                self.utf8_flavor.as_concrete_TypeRef(),
                &mut flavor_flags,
            )
        };
        if flag_status != 0 || (flavor_flags & K_PASTEBOARD_FLAVOR_PROMISED) != 0 {
            return None;
        }
        let data = self.copy_flavor_data(item_id, &self.utf8_flavor).ok()??;
        let bytes = data.bytes();
        if bytes.is_empty() || bytes.len() > max_bytes {
            return None;
        }
        Some(bytes.to_vec())
    }
}

impl ClipboardBackend for NspasteboardBackend {
    fn change_count(&mut self) -> Result<u64> {
        self.sync();
        Ok(self.change_count)
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        self.sync();

        let mut item_count: ItemCount = 0;
        // SAFETY: `self.pb` 有效，`out_item_count` 指向有效可写栈内存。
        let status = unsafe { raw::PasteboardGetItemCount(self.pb, &mut item_count) };
        if status != 0 {
            return Err(osstatus_err("PasteboardGetItemCount", status));
        }
        if item_count == 0 {
            return Ok(None);
        }

        // Pasteboard Manager 条目索引为 1-based，取第 1 条主剪贴板项。
        let mut item_id: PasteboardItemID = ptr::null_mut();
        // SAFETY: `self.pb` 有效，`in_index = 1` 在 `1..=item_count` 范围内，
        // `out_item` 指向有效栈内存。
        let status = unsafe { raw::PasteboardGetItemIdentifier(self.pb, 1, &mut item_id) };
        if status == BAD_PASTEBOARD_INDEX_ERR || status == BAD_PASTEBOARD_ITEM_ERR {
            return Ok(None);
        }
        if status != 0 {
            return Err(osstatus_err("PasteboardGetItemIdentifier", status));
        }

        if let Some(data) = self.copy_flavor_data(item_id, &self.utf8_flavor)? {
            if let Ok(s) = std::str::from_utf8(data.bytes()) {
                return Ok(Some(s.to_string()));
            }
        }
        if let Some(data) = self.copy_flavor_data(item_id, &self.utf16_flavor)? {
            if let Some(s) = decode_utf16_pasteboard_bytes(data.bytes(), false) {
                return Ok(Some(s));
            }
        }
        if let Some(data) = self.copy_flavor_data(item_id, &self.utf16_ext_flavor)? {
            if let Some(s) = decode_utf16_pasteboard_bytes(data.bytes(), true) {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        let pb = self.pb;
        let flavor_ref = self.utf8_flavor.as_concrete_TypeRef();
        write_text_with_rollback(
            text,
            || self.read_prev_utf8_bounded(MAX_ROLLBACK_SNAPSHOT_BYTES),
            || {
                // SAFETY: `pb` 有效，`&mut self` 保证串行访问。
                let status = unsafe { raw::PasteboardClear(pb) };
                if status != 0 {
                    return Err(osstatus_err("PasteboardClear", status));
                }
                Ok(())
            },
            |bytes| {
                let data = CFData::from_buffer(bytes);
                let item_id = 1usize as PasteboardItemID;
                // SAFETY: `pb` 已由上方 `PasteboardClear` 取得所有权；`flavor_ref` 与 `data` 调用期间有效。
                let status = unsafe {
                    raw::PasteboardPutItemFlavor(
                        pb,
                        item_id,
                        flavor_ref,
                        data.as_concrete_TypeRef(),
                        K_PASTEBOARD_FLAVOR_NO_FLAGS,
                    )
                };
                if status != 0 {
                    return Err(osstatus_err("PasteboardPutItemFlavor", status));
                }
                Ok(())
            },
            || {
                // 将本端引用同步到当前版本，防止下次 `change_count()` 重复观测到本端写入或回滚写入的 `kPasteboardModified`。
                // SAFETY: `pb` 有效，`&mut self` 保证串行访问。
                let _ = unsafe { raw::PasteboardSynchronize(pb) };
            },
        )?;
        self.change_count = self.change_count.wrapping_add(1);
        Ok(())
    }
}
