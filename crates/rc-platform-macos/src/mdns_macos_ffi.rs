//! macOS `<dns_sd.h>` 底层 FFI 绑定、RAII 句柄与 C 回调桥接。
//!
//! 仅由 `mdns_macos.rs` 的单线程 `rc-macos-mdns` 事件循环调用：
//! - `RawCtx<T>` 使用 `Box::into_raw` 裸指针托管回调上下文，避免移动或 `&mut` 触发 Stacked/Tree Borrows 别名 UB；
//! - `parse_sockaddr_ip` 校检 BSD `sa_len` 并使用 `ptr::read_unaligned`，彻底消除 `sockaddr` (1B) → `sockaddr_in(6)` (4B) 未对齐 UB。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::mpsc::Sender;

use rc_client_core::lan_discovery::{decode_mdns_txt_record, ParsedMdnsTxt};

pub(super) type DnsServiceRef = *mut c_void;
pub(super) type DnsRecordRef = *mut c_void;
pub(super) type DnsServiceFlags = u32;
pub(super) type DnsServiceErrorType = i32;
pub(super) type DnsServiceProtocol = u32;

pub(super) const K_DNS_SERVICE_ERR_NO_ERROR: DnsServiceErrorType = 0;
pub(super) const K_DNS_SERVICE_ERR_NO_SUCH_RECORD: DnsServiceErrorType = -65554;
pub(super) const K_DNS_SERVICE_FLAGS_MORE_COMING: DnsServiceFlags = 0x1;
pub(super) const K_DNS_SERVICE_FLAGS_ADD: DnsServiceFlags = 0x2;
pub(super) const K_DNS_SERVICE_PROTOCOL_IPV4: DnsServiceProtocol = 0x01;
pub(super) const K_DNS_SERVICE_PROTOCOL_IPV6: DnsServiceProtocol = 0x02;

pub(super) type DnsServiceRegisterReply = Option<
    unsafe extern "C" fn(
        sd_ref: DnsServiceRef,
        flags: DnsServiceFlags,
        error_code: DnsServiceErrorType,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        context: *mut c_void,
    ),
>;

pub(super) type DnsServiceBrowseReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
);

pub(super) type DnsServiceResolveReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
);

pub(super) type DnsServiceGetAddrInfoReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    hostname: *const c_char,
    address: *const libc::sockaddr,
    ttl: u32,
    context: *mut c_void,
);

extern "C" {
    pub(super) fn DNSServiceRegister(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt_record: *const c_void,
        call_back: DnsServiceRegisterReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    pub(super) fn DNSServiceUpdateRecord(
        sd_ref: DnsServiceRef,
        record_ref: DnsRecordRef,
        flags: DnsServiceFlags,
        rdlen: u16,
        rdata: *const c_void,
        ttl: u32,
    ) -> DnsServiceErrorType;

    pub(super) fn DNSServiceBrowse(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        regtype: *const c_char,
        domain: *const c_char,
        call_back: DnsServiceBrowseReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    pub(super) fn DNSServiceResolve(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        call_back: DnsServiceResolveReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    pub(super) fn DNSServiceGetAddrInfo(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        protocol: DnsServiceProtocol,
        hostname: *const c_char,
        call_back: DnsServiceGetAddrInfoReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    pub(super) fn DNSServiceRefSockFD(sd_ref: DnsServiceRef) -> c_int;
    pub(super) fn DNSServiceProcessResult(sd_ref: DnsServiceRef) -> DnsServiceErrorType;
    pub(super) fn DNSServiceRefDeallocate(sd_ref: DnsServiceRef);
}

/// 以裸指针托管堆上 C 回调上下文：移动外层结构体或对其取 `&mut` 时不触发 `Box` `noalias` 别名 UB。
pub(super) struct RawCtx<T>(*mut T);

impl<T> RawCtx<T> {
    pub(super) fn new(value: T) -> Self {
        Self(Box::into_raw(Box::new(value)))
    }

    pub(super) fn as_void_ptr(&self) -> *mut c_void {
        self.0.cast::<c_void>()
    }
}

impl<T> Drop for RawCtx<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 `Box::into_raw` 唯一分配；外层结构体字段顺序确保 `DnsServiceGuard` 已先析构，
            // 不再有任何 C 回调可访问该指针。
            unsafe { drop(Box::from_raw(self.0)) };
            self.0 = std::ptr::null_mut();
        }
    }
}

pub(super) struct DnsServiceGuard(pub(super) DnsServiceRef);

impl DnsServiceGuard {
    pub(super) fn sock_fd(&self) -> c_int {
        if self.0.is_null() {
            return -1;
        }
        // SAFETY: `self.0` 是成功的 DNSService* 调用返回且尚未释放的有效句柄。
        unsafe { DNSServiceRefSockFD(self.0) }
    }

    pub(super) fn process_result(&self) -> DnsServiceErrorType {
        if self.0.is_null() {
            return -1;
        }
        // SAFETY: `self.0` 仅由单一工作线程独占调用，无并发竞争。
        unsafe { DNSServiceProcessResult(self.0) }
    }

    pub(super) fn update_txt_record(&self, txt: &[u8]) -> DnsServiceErrorType {
        let Ok(txt_len) = u16::try_from(txt.len()) else {
            return -1;
        };
        if self.0.is_null() {
            return -1;
        }
        let ptr = if txt.is_empty() {
            std::ptr::null()
        } else {
            txt.as_ptr().cast::<c_void>()
        };
        // SAFETY: `self.0` 为有效 `DNSServiceRegister` 句柄，`record_ref = NULL` 表示原地更新主 TXT 记录。
        unsafe { DNSServiceUpdateRecord(self.0, std::ptr::null_mut(), 0, txt_len, ptr, 0) }
    }
}

impl Drop for DnsServiceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由此守卫独占，仅在 Drop 时释放一次；字段声明顺序保证先于 `RawCtx` 释放。
            unsafe { DNSServiceRefDeallocate(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

pub(super) struct FdGuard(pub(super) c_int);

impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` 是本结构独占的有效管道文件描述符。
            unsafe { libc::close(self.0) };
            self.0 = -1;
        }
    }
}

pub(super) fn create_wake_pipe() -> Option<(FdGuard, FdGuard)> {
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` 为 2 元素栈数组，`pipe` 写入读写端 fd。
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let read_guard = FdGuard(fds[0]);
    let write_guard = FdGuard(fds[1]);
    for fd in [read_guard.0, write_guard.0] {
        // SAFETY: 对刚创建的管道 fd 强制设置 `O_NONBLOCK` 与 `FD_CLOEXEC`，并校验返回值。
        let ok = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            let set_nb =
                flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0;
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            let set_ce =
                fd_flags >= 0 && libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) >= 0;
            set_nb && set_ce
        };
        if !ok {
            return None;
        }
    }
    Some((read_guard, write_guard))
}

pub(super) fn wake_pipe_notify(write_fd: c_int) {
    if write_fd < 0 {
        return;
    }
    let byte = 1u8;
    // SAFETY: 已确认 `O_NONBLOCK` 的管道写入单字节唤醒 `poll()`，管道满时立即返回 `EAGAIN` 不阻塞。
    let _ = unsafe { libc::write(write_fd, (&byte as *const u8).cast::<c_void>(), 1) };
}

pub(super) fn drain_wake_pipe(read_fd: c_int) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: 非阻塞管道读空直至 `EAGAIN` 或 EOF。
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ServiceKey {
    pub(super) name: String,
    pub(super) regtype: String,
    pub(super) domain: String,
    pub(super) interface_index: u32,
}

pub(super) enum CallbackMsg {
    Browse {
        epoch: u64,
        added: bool,
        key: ServiceKey,
    },
    Resolved {
        epoch: u64,
        key: ServiceKey,
        hosttarget: String,
        port: u16,
        txt: ParsedMdnsTxt,
    },
    AddrInfo {
        epoch: u64,
        query_id: u64,
        added: bool,
        more_coming: bool,
        ip: Option<IpAddr>,
    },
}

pub(super) struct BrowseCtx {
    pub(super) tx: Sender<CallbackMsg>,
    pub(super) epoch: u64,
}

pub(super) struct ResolveCtx {
    pub(super) tx: Sender<CallbackMsg>,
    pub(super) epoch: u64,
    pub(super) key: ServiceKey,
}

pub(super) struct AddrQueryCtx {
    pub(super) tx: Sender<CallbackMsg>,
    pub(super) epoch: u64,
    pub(super) query_id: u64,
}

unsafe fn c_str_to_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: 调用方保证非空 `ptr` 为系统 `mDNSResponder` 回调传入的有效 NUL 结尾 C 字符串。
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_string)
}

unsafe fn parse_sockaddr_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: 使用 `read_unaligned` 读取头部，避免 `sockaddr` (1B 对齐) 强转 `sockaddr_in(6)` (4B 对齐) 的未对齐 UB。
    let header = unsafe { std::ptr::read_unaligned(sa) };
    let sa_len = usize::from(header.sa_len);
    let family = i32::from(header.sa_family);
    if family == libc::AF_INET {
        if sa_len != 0 && sa_len < std::mem::size_of::<libc::sockaddr_in>() {
            return None;
        }
        // SAFETY: 已校验 `sa_family == AF_INET` 且长度合法，`read_unaligned` 零对齐要求。
        let sin = unsafe { std::ptr::read_unaligned(sa.cast::<libc::sockaddr_in>()) };
        let octets = sin.sin_addr.s_addr.to_ne_bytes();
        return Some(IpAddr::V4(Ipv4Addr::from(octets)));
    }
    if family == libc::AF_INET6 {
        if sa_len != 0 && sa_len < std::mem::size_of::<libc::sockaddr_in6>() {
            return None;
        }
        // SAFETY: 已校验 `sa_family == AF_INET6` 且长度合法，`read_unaligned` 零对齐要求。
        let sin6 = unsafe { std::ptr::read_unaligned(sa.cast::<libc::sockaddr_in6>()) };
        return Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
    }
    None
}

pub(super) unsafe extern "C" fn on_browse_reply(
    _sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
) {
    if error_code != K_DNS_SERVICE_ERR_NO_ERROR || context.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `RawCtx<BrowseCtx>`（只读共享访问）。
        let ctx = unsafe { &*(context.cast::<BrowseCtx>()) };
        // SAFETY: 系统回调传入的有效 C 字符串指针。
        let (Some(name), Some(rt), Some(domain)) = (
            unsafe { c_str_to_string(service_name) },
            unsafe { c_str_to_string(regtype) },
            unsafe { c_str_to_string(reply_domain) },
        ) else {
            return;
        };
        let _ = ctx.tx.send(CallbackMsg::Browse {
            epoch: ctx.epoch,
            added: (flags & K_DNS_SERVICE_FLAGS_ADD) != 0,
            key: ServiceKey {
                name,
                regtype: rt,
                domain,
                interface_index,
            },
        });
    });
}

pub(super) unsafe extern "C" fn on_resolve_reply(
    _sd_ref: DnsServiceRef,
    _flags: DnsServiceFlags,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _fullname: *const c_char,
    hosttarget: *const c_char,
    port_be: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
) {
    if error_code != K_DNS_SERVICE_ERR_NO_ERROR || context.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `RawCtx<ResolveCtx>`（只读共享访问）。
        let ctx = unsafe { &*(context.cast::<ResolveCtx>()) };
        // SAFETY: `hosttarget` 为系统回调传入的有效 C 字符串指针。
        let Some(host) = (unsafe { c_str_to_string(hosttarget) }) else {
            return;
        };
        let port = u16::from_be(port_be);
        if port == 0 || txt_record.is_null() || txt_len == 0 {
            return;
        }
        // SAFETY: `txt_record` 指向 `txt_len` 字节有效只读缓冲区。
        let raw_txt = unsafe { std::slice::from_raw_parts(txt_record, usize::from(txt_len)) };
        let Some(txt) = decode_mdns_txt_record(raw_txt) else {
            return;
        };
        let _ = ctx.tx.send(CallbackMsg::Resolved {
            epoch: ctx.epoch,
            key: ctx.key.clone(),
            hosttarget: host,
            port,
            txt,
        });
    });
}

pub(super) unsafe extern "C" fn on_addrinfo_reply(
    _sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _hostname: *const c_char,
    address: *const libc::sockaddr,
    _ttl: u32,
    context: *mut c_void,
) {
    if context.is_null() {
        return;
    }
    if error_code != K_DNS_SERVICE_ERR_NO_ERROR && error_code != K_DNS_SERVICE_ERR_NO_SUCH_RECORD {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `RawCtx<AddrQueryCtx>`（只读共享访问）。
        let ctx = unsafe { &*(context.cast::<AddrQueryCtx>()) };
        let ip = if error_code == K_DNS_SERVICE_ERR_NO_ERROR {
            // SAFETY: `address` 为系统回调传入的 `sockaddr` 指针。
            unsafe { parse_sockaddr_ip(address) }
        } else {
            None
        };
        let _ = ctx.tx.send(CallbackMsg::AddrInfo {
            epoch: ctx.epoch,
            query_id: ctx.query_id,
            added: error_code == K_DNS_SERVICE_ERR_NO_ERROR
                && (flags & K_DNS_SERVICE_FLAGS_ADD) != 0,
            more_coming: (flags & K_DNS_SERVICE_FLAGS_MORE_COMING) != 0,
            ip,
        });
    });
}
