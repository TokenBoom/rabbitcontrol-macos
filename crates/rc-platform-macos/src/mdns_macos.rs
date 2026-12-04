//! macOS 原生 Bonjour / mDNS-SD 提供者（基于系统 `libSystem` `<dns_sd.h>` 与 `mDNSResponder` IPC）。
//!
//! 通过 `rc_client_core::lan_discovery::register_mdns_provider` 注入至核心层：
//! - **被控端公告**：经 `DNSServiceRegister` 发布 `_rabbitcontrol._udp`，支持 `LoginWindow` 与 `Aqua` 双会话，
//!   TXT 变更时优先调用 `DNSServiceUpdateRecord` 原地更新（零闪烁），停服/析构自动发 Goodbye (`TTL=0`)；
//! - **主控端发现**：经 `DNSServiceBrowse` → `DNSServiceResolve` → `DNSServiceGetAddrInfo`（IPv4/IPv6）
//!   事件驱动解析对端全部局域网地址，零 5353 端口冲突、零轮询、自动响应系统睡眠唤醒。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::sync::Arc;

/// 向 `rc-client-core` 幂等注册 macOS 原生 Bonjour / mDNS-SD 提供者。
pub(crate) fn register() {
    #[cfg(target_os = "macos")]
    {
        let _ = rc_client_core::lan_discovery::register_mdns_provider(Arc::new(
            imp::MacosMdnsProvider::new(),
        ));
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::any::Any;
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use rc_client_core::lan_discovery::{
        decode_mdns_txt_record, encode_mdns_txt_record, format_mdns_instance_name,
        is_acceptable_mdns_addr, parse_mdns_instance_name, MdnsEvent, MdnsEventCallback,
        MdnsProvider, MdnsServiceRecord, ParsedMdnsTxt, MDNS_SERVICE_TYPE,
    };

    type DnsServiceRef = *mut c_void;
    type DnsRecordRef = *mut c_void;
    type DnsServiceFlags = u32;
    type DnsServiceErrorType = i32;
    type DnsServiceProtocol = u32;

    const K_DNS_SERVICE_ERR_NO_ERROR: DnsServiceErrorType = 0;
    const K_DNS_SERVICE_FLAGS_MORE_COMING: DnsServiceFlags = 0x1;
    const K_DNS_SERVICE_FLAGS_ADD: DnsServiceFlags = 0x2;
    const K_DNS_SERVICE_PROTOCOL_IPV4: DnsServiceProtocol = 0x01;
    const K_DNS_SERVICE_PROTOCOL_IPV6: DnsServiceProtocol = 0x02;

    const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
    const ADDR_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_TIMEOUT_MS: c_int = 250;
    const MAX_ACTIVE_QUERIES: usize = 64;

    type DnsServiceRegisterReply = Option<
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

    type DnsServiceBrowseReply = unsafe extern "C" fn(
        sd_ref: DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        error_code: DnsServiceErrorType,
        service_name: *const c_char,
        regtype: *const c_char,
        reply_domain: *const c_char,
        context: *mut c_void,
    );

    type DnsServiceResolveReply = unsafe extern "C" fn(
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

    type DnsServiceGetAddrInfoReply = unsafe extern "C" fn(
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
        fn DNSServiceRegister(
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

        fn DNSServiceUpdateRecord(
            sd_ref: DnsServiceRef,
            record_ref: DnsRecordRef,
            flags: DnsServiceFlags,
            rdlen: u16,
            rdata: *const c_void,
            ttl: u32,
        ) -> DnsServiceErrorType;

        fn DNSServiceBrowse(
            sd_ref: *mut DnsServiceRef,
            flags: DnsServiceFlags,
            interface_index: u32,
            regtype: *const c_char,
            domain: *const c_char,
            call_back: DnsServiceBrowseReply,
            context: *mut c_void,
        ) -> DnsServiceErrorType;

        fn DNSServiceResolve(
            sd_ref: *mut DnsServiceRef,
            flags: DnsServiceFlags,
            interface_index: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            call_back: DnsServiceResolveReply,
            context: *mut c_void,
        ) -> DnsServiceErrorType;

        fn DNSServiceGetAddrInfo(
            sd_ref: *mut DnsServiceRef,
            flags: DnsServiceFlags,
            interface_index: u32,
            protocol: DnsServiceProtocol,
            hostname: *const c_char,
            call_back: DnsServiceGetAddrInfoReply,
            context: *mut c_void,
        ) -> DnsServiceErrorType;

        fn DNSServiceRefSockFD(sd_ref: DnsServiceRef) -> c_int;
        fn DNSServiceProcessResult(sd_ref: DnsServiceRef) -> DnsServiceErrorType;
        fn DNSServiceRefDeallocate(sd_ref: DnsServiceRef);
    }

    struct DnsServiceGuard(DnsServiceRef);

    impl DnsServiceGuard {
        fn sock_fd(&self) -> c_int {
            if self.0.is_null() {
                return -1;
            }
            // SAFETY: `self.0` 是成功的 DNSService* 调用返回且尚未释放的有效句柄。
            unsafe { DNSServiceRefSockFD(self.0) }
        }

        fn process_result(&self) -> DnsServiceErrorType {
            if self.0.is_null() {
                return -1;
            }
            // SAFETY: `self.0` 仅由单一工作线程独占调用，无并发竞争。
            unsafe { DNSServiceProcessResult(self.0) }
        }

        fn update_txt_record(&self, txt: &[u8]) -> DnsServiceErrorType {
            if self.0.is_null() || txt.len() > usize::from(u16::MAX) {
                return -1;
            }
            // SAFETY: `self.0` 为有效 `DNSServiceRegister` 句柄，`record_ref = NULL` 表示原地更新主 TXT 记录。
            unsafe {
                DNSServiceUpdateRecord(
                    self.0,
                    std::ptr::null_mut(),
                    0,
                    txt.len() as u16,
                    txt.as_ptr().cast::<c_void>(),
                    0,
                )
            }
        }
    }

    impl Drop for DnsServiceGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由此守卫独占，仅在 Drop 时释放一次；由结构体字段声明顺序保证先于回调上下文释放。
                unsafe { DNSServiceRefDeallocate(self.0) };
                self.0 = std::ptr::null_mut();
            }
        }
    }

    struct FdGuard(c_int);

    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                // SAFETY: `self.0` 是本结构独占的有效管道文件描述符。
                unsafe { libc::close(self.0) };
                self.0 = -1;
            }
        }
    }

    fn create_wake_pipe() -> Option<(FdGuard, FdGuard)> {
        let mut fds = [-1 as c_int; 2];
        // SAFETY: `fds` 为 2 元素栈数组，`pipe` 写入读写端 fd。
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for &fd in &fds {
            // SAFETY: 对刚创建的管道 fd 设置 `O_NONBLOCK` 与 `FD_CLOEXEC`。
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
        }
        Some((FdGuard(fds[0]), FdGuard(fds[1])))
    }

    fn wake_pipe_notify(write_fd: c_int) {
        if write_fd < 0 {
            return;
        }
        let byte = 1u8;
        // SAFETY: 非阻塞管道写入单字节用于唤醒 `poll()`。
        let _ = unsafe { libc::write(write_fd, (&byte as *const u8).cast::<c_void>(), 1) };
    }

    fn drain_wake_pipe(read_fd: c_int) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: 非阻塞管道读空直至 `EAGAIN`。
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct ServiceKey {
        name: String,
        regtype: String,
        domain: String,
        interface_index: u32,
    }

    enum WorkerCmd {
        SetAdvertising {
            owner_id: u64,
            record: Option<MdnsServiceRecord>,
        },
        AddSubscriber {
            sub_id: u64,
            cb: MdnsEventCallback,
        },
        RemoveSubscriber {
            sub_id: u64,
        },
        Refresh,
    }

    enum CallbackMsg {
        Browse {
            added: bool,
            key: ServiceKey,
        },
        Resolved {
            key: ServiceKey,
            hosttarget: String,
            port: u16,
            txt: ParsedMdnsTxt,
        },
        AddrInfo {
            query_id: u64,
            added: bool,
            more_coming: bool,
            ip: Option<IpAddr>,
        },
    }

    struct BrowseCtx {
        tx: Sender<CallbackMsg>,
    }

    struct ResolveCtx {
        tx: Sender<CallbackMsg>,
        key: ServiceKey,
    }

    struct AddrQueryCtx {
        tx: Sender<CallbackMsg>,
        query_id: u64,
    }

    struct ActiveRegistration {
        guard: DnsServiceGuard,
        record: MdnsServiceRecord,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveBrowse {
        guard: DnsServiceGuard,
        _ctx: Pin<Box<BrowseCtx>>,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveResolve {
        guard: DnsServiceGuard,
        _ctx: Pin<Box<ResolveCtx>>,
        started_at: Instant,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveAddrQuery {
        guard: DnsServiceGuard,
        _ctx: Pin<Box<AddrQueryCtx>>,
        port: u16,
        txt: ParsedMdnsTxt,
        addrs: Vec<SocketAddr>,
        started_at: Instant,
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
        // SAFETY: 系统 `DNSServiceGetAddrInfo` 回调传入有效 `sockaddr` 指针。
        let family = i32::from(unsafe { (*sa).sa_family });
        if family == libc::AF_INET {
            // SAFETY: `sa_family == AF_INET` 时可安全按 `sockaddr_in` 读取 4 字节 IPv4 地址。
            let sin = unsafe { &*(sa.cast::<libc::sockaddr_in>()) };
            let octets = sin.sin_addr.s_addr.to_ne_bytes();
            return Some(IpAddr::V4(Ipv4Addr::from(octets)));
        }
        if family == libc::AF_INET6 {
            // SAFETY: `sa_family == AF_INET6` 时可安全按 `sockaddr_in6` 读取 16 字节 IPv6 地址。
            let sin6 = unsafe { &*(sa.cast::<libc::sockaddr_in6>()) };
            return Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
        }
        None
    }

    unsafe extern "C" fn on_browse_reply(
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
            // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `Pin<Box<BrowseCtx>>`。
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

    unsafe extern "C" fn on_resolve_reply(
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
            // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `Pin<Box<ResolveCtx>>`。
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
                key: ctx.key.clone(),
                hosttarget: host,
                port,
                txt,
            });
        });
    }

    unsafe extern "C" fn on_addrinfo_reply(
        _sd_ref: DnsServiceRef,
        flags: DnsServiceFlags,
        _interface_index: u32,
        error_code: DnsServiceErrorType,
        _hostname: *const c_char,
        address: *const libc::sockaddr,
        _ttl: u32,
        context: *mut c_void,
    ) {
        if error_code != K_DNS_SERVICE_ERR_NO_ERROR || context.is_null() {
            return;
        }
        let _ = std::panic::catch_unwind(|| {
            // SAFETY: `context` 指向存活期长于 `DNSServiceRef` 的 `Pin<Box<AddrQueryCtx>>`。
            let ctx = unsafe { &*(context.cast::<AddrQueryCtx>()) };
            // SAFETY: `address` 为系统回调传入的 `sockaddr` 指针。
            let ip = unsafe { parse_sockaddr_ip(address) };
            let _ = ctx.tx.send(CallbackMsg::AddrInfo {
                query_id: ctx.query_id,
                added: (flags & K_DNS_SERVICE_FLAGS_ADD) != 0,
                more_coming: (flags & K_DNS_SERVICE_FLAGS_MORE_COMING) != 0,
                ip,
            });
        });
    }

    struct WorkerState {
        cmd_rx: Receiver<WorkerCmd>,
        cb_tx: Sender<CallbackMsg>,
        cb_rx: Receiver<CallbackMsg>,
        wake_read: FdGuard,
        registrations: HashMap<u64, ActiveRegistration>,
        desired_registrations: HashMap<u64, MdnsServiceRecord>,
        subscribers: BTreeMap<u64, MdnsEventCallback>,
        browse: Option<ActiveBrowse>,
        resolves: HashMap<ServiceKey, ActiveResolve>,
        addr_queries: HashMap<u64, ActiveAddrQuery>,
        known_peers: HashMap<u64, MdnsEvent>,
        next_query_id: u64,
    }

    impl WorkerState {
        fn emit_event(&mut self, event: MdnsEvent) {
            match &event {
                MdnsEvent::Upsert { instance_id, .. } => {
                    self.known_peers.insert(*instance_id, event.clone());
                }
                MdnsEvent::Remove { instance_id } => {
                    self.known_peers.remove(instance_id);
                }
            }
            for cb in self.subscribers.values() {
                cb(event.clone());
            }
        }

        fn ensure_registration(&mut self, owner_id: u64, record: MdnsServiceRecord) {
            let txt = encode_mdns_txt_record(&record);
            if let Some(existing) = self.registrations.get_mut(&owner_id) {
                if existing.record.instance_id == record.instance_id
                    && existing.record.listen_port == record.listen_port
                    && existing.guard.update_txt_record(&txt) == K_DNS_SERVICE_ERR_NO_ERROR
                {
                    existing.record = record;
                    return;
                }
            }
            self.registrations.remove(&owner_id);

            let Ok(name_c) = CString::new(format_mdns_instance_name(record.instance_id)) else {
                return;
            };
            let Ok(regtype_c) = CString::new(MDNS_SERVICE_TYPE) else {
                return;
            };
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: 全部 C 字符串以 NUL 结尾，`port` 按网络字节序传入，回调为 `None`。
            let err = unsafe {
                DNSServiceRegister(
                    &mut sd_ref,
                    0,
                    0,
                    name_c.as_ptr(),
                    regtype_c.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    record.listen_port.to_be(),
                    txt.len() as u16,
                    txt.as_ptr().cast::<c_void>(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.registrations.insert(
                    owner_id,
                    ActiveRegistration {
                        guard: DnsServiceGuard(sd_ref),
                        record,
                    },
                );
            }
        }

        fn ensure_browse(&mut self) {
            if self.subscribers.is_empty() {
                self.browse = None;
                self.resolves.clear();
                self.addr_queries.clear();
                self.known_peers.clear();
                return;
            }
            if self.browse.is_some() {
                return;
            }
            let Ok(regtype_c) = CString::new(MDNS_SERVICE_TYPE) else {
                return;
            };
            let ctx = Box::pin(BrowseCtx {
                tx: self.cb_tx.clone(),
            });
            let ctx_ptr = (&*ctx as *const BrowseCtx).cast_mut().cast::<c_void>();
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx_ptr` 指向堆固定 `Pin<Box<BrowseCtx>>`，将在 `ActiveBrowse` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceBrowse(
                    &mut sd_ref,
                    0,
                    0,
                    regtype_c.as_ptr(),
                    std::ptr::null(),
                    on_browse_reply,
                    ctx_ptr,
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.browse = Some(ActiveBrowse {
                    guard: DnsServiceGuard(sd_ref),
                    _ctx: ctx,
                });
            }
        }

        fn start_resolve(&mut self, key: ServiceKey) {
            if self.resolves.len() >= MAX_ACTIVE_QUERIES || self.resolves.contains_key(&key) {
                return;
            }
            let (Ok(name_c), Ok(regtype_c), Ok(domain_c)) = (
                CString::new(key.name.as_str()),
                CString::new(key.regtype.as_str()),
                CString::new(key.domain.as_str()),
            ) else {
                return;
            };
            let ctx = Box::pin(ResolveCtx {
                tx: self.cb_tx.clone(),
                key: key.clone(),
            });
            let ctx_ptr = (&*ctx as *const ResolveCtx).cast_mut().cast::<c_void>();
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx_ptr` 指向 `Pin<Box<ResolveCtx>>`，在 `ActiveResolve` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceResolve(
                    &mut sd_ref,
                    0,
                    key.interface_index,
                    name_c.as_ptr(),
                    regtype_c.as_ptr(),
                    domain_c.as_ptr(),
                    on_resolve_reply,
                    ctx_ptr,
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.resolves.insert(
                    key,
                    ActiveResolve {
                        guard: DnsServiceGuard(sd_ref),
                        _ctx: ctx,
                        started_at: Instant::now(),
                    },
                );
            }
        }

        fn start_addr_query(
            &mut self,
            interface_index: u32,
            hosttarget: String,
            port: u16,
            txt: ParsedMdnsTxt,
        ) {
            if self.addr_queries.len() >= MAX_ACTIVE_QUERIES {
                return;
            }
            let Ok(host_c) = CString::new(hosttarget.as_str()) else {
                return;
            };
            self.next_query_id = self.next_query_id.wrapping_add(1).max(1);
            let query_id = self.next_query_id;
            let ctx = Box::pin(AddrQueryCtx {
                tx: self.cb_tx.clone(),
                query_id,
            });
            let ctx_ptr = (&*ctx as *const AddrQueryCtx).cast_mut().cast::<c_void>();
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx_ptr` 指向 `Pin<Box<AddrQueryCtx>>`，在 `ActiveAddrQuery` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceGetAddrInfo(
                    &mut sd_ref,
                    0,
                    interface_index,
                    K_DNS_SERVICE_PROTOCOL_IPV4 | K_DNS_SERVICE_PROTOCOL_IPV6,
                    host_c.as_ptr(),
                    on_addrinfo_reply,
                    ctx_ptr,
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.addr_queries.insert(
                    query_id,
                    ActiveAddrQuery {
                        guard: DnsServiceGuard(sd_ref),
                        _ctx: ctx,
                        port,
                        txt,
                        addrs: Vec::new(),
                        started_at: Instant::now(),
                    },
                );
            }
        }

        fn handle_commands(&mut self) {
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    WorkerCmd::SetAdvertising { owner_id, record } => match record {
                        Some(rec) => {
                            self.desired_registrations.insert(owner_id, rec.clone());
                            self.ensure_registration(owner_id, rec);
                        }
                        None => {
                            self.desired_registrations.remove(&owner_id);
                            self.registrations.remove(&owner_id);
                        }
                    },
                    WorkerCmd::AddSubscriber { sub_id, cb } => {
                        for existing in self.known_peers.values() {
                            cb(existing.clone());
                        }
                        self.subscribers.insert(sub_id, cb);
                        self.ensure_browse();
                    }
                    WorkerCmd::RemoveSubscriber { sub_id } => {
                        self.subscribers.remove(&sub_id);
                        self.ensure_browse();
                    }
                    WorkerCmd::Refresh => {
                        self.browse = None;
                        self.resolves.clear();
                        self.addr_queries.clear();
                        self.known_peers.clear();
                        self.ensure_browse();
                        let desired: Vec<(u64, MdnsServiceRecord)> = self
                            .desired_registrations
                            .iter()
                            .map(|(&k, v)| (k, v.clone()))
                            .collect();
                        for (owner_id, rec) in desired {
                            self.registrations.remove(&owner_id);
                            self.ensure_registration(owner_id, rec);
                        }
                    }
                }
            }
        }

        fn handle_callbacks(&mut self) {
            while let Ok(msg) = self.cb_rx.try_recv() {
                match msg {
                    CallbackMsg::Browse { added, key } => {
                        if added {
                            self.start_resolve(key);
                        } else {
                            self.resolves.remove(&key);
                            if let Some(iid) = parse_mdns_instance_name(&key.name) {
                                self.emit_event(MdnsEvent::Remove { instance_id: iid });
                            }
                        }
                    }
                    CallbackMsg::Resolved {
                        key,
                        hosttarget,
                        port,
                        txt,
                    } => {
                        self.resolves.remove(&key);
                        self.start_addr_query(key.interface_index, hosttarget, port, txt);
                    }
                    CallbackMsg::AddrInfo {
                        query_id,
                        added,
                        more_coming,
                        ip,
                    } => {
                        let mut finished_event: Option<MdnsEvent> = None;
                        let mut finish_query = false;
                        if let Some(q) = self.addr_queries.get_mut(&query_id) {
                            if added {
                                if let Some(ip_addr) = ip {
                                    let sa = SocketAddr::new(ip_addr, q.port);
                                    if is_acceptable_mdns_addr(sa) && !q.addrs.contains(&sa) {
                                        q.addrs.push(sa);
                                    }
                                }
                            }
                            if !more_coming {
                                if !q.addrs.is_empty() {
                                    finished_event = Some(MdnsEvent::Upsert {
                                        instance_id: q.txt.instance_id,
                                        name: q.txt.name.clone(),
                                        addrs: q.addrs.clone(),
                                        requires_password: q.txt.requires_password,
                                        device_id: q.txt.device_id.clone(),
                                    });
                                }
                                finish_query = true;
                            }
                        }
                        if finish_query {
                            self.addr_queries.remove(&query_id);
                        }
                        if let Some(ev) = finished_event {
                            self.emit_event(ev);
                        }
                    }
                }
            }
        }

        fn expire_stale_queries(&mut self) {
            let now = Instant::now();
            self.resolves
                .retain(|_, r| now.saturating_duration_since(r.started_at) < RESOLVE_TIMEOUT);
            let expired_ids: Vec<u64> = self
                .addr_queries
                .iter()
                .filter(|(_, q)| now.saturating_duration_since(q.started_at) >= ADDR_QUERY_TIMEOUT)
                .map(|(&id, _)| id)
                .collect();
            for qid in expired_ids {
                if let Some(q) = self.addr_queries.remove(&qid) {
                    if !q.addrs.is_empty() {
                        self.emit_event(MdnsEvent::Upsert {
                            instance_id: q.txt.instance_id,
                            name: q.txt.name,
                            addrs: q.addrs,
                            requires_password: q.txt.requires_password,
                            device_id: q.txt.device_id,
                        });
                    }
                }
            }
        }

        fn run(mut self) {
            enum FdSlot {
                Wake,
                Reg(u64),
                Browse,
                Resolve(ServiceKey),
                Addr(u64),
            }

            loop {
                self.handle_commands();
                self.handle_callbacks();
                self.expire_stale_queries();

                let mut pfds: Vec<libc::pollfd> = Vec::new();
                let mut slots: Vec<FdSlot> = Vec::new();

                pfds.push(libc::pollfd {
                    fd: self.wake_read.0,
                    events: libc::POLLIN,
                    revents: 0,
                });
                slots.push(FdSlot::Wake);

                for (&owner_id, reg) in &self.registrations {
                    let fd = reg.guard.sock_fd();
                    if fd >= 0 {
                        pfds.push(libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        slots.push(FdSlot::Reg(owner_id));
                    }
                }
                if let Some(ref b) = self.browse {
                    let fd = b.guard.sock_fd();
                    if fd >= 0 {
                        pfds.push(libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        slots.push(FdSlot::Browse);
                    }
                }
                for (key, res) in &self.resolves {
                    let fd = res.guard.sock_fd();
                    if fd >= 0 {
                        pfds.push(libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        slots.push(FdSlot::Resolve(key.clone()));
                    }
                }
                for (&qid, q) in &self.addr_queries {
                    let fd = q.guard.sock_fd();
                    if fd >= 0 {
                        pfds.push(libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        slots.push(FdSlot::Addr(qid));
                    }
                }

                // SAFETY: `pfds` 为有效连续数组，长度为 `pfds.len()`。
                let ready = unsafe {
                    libc::poll(
                        pfds.as_mut_ptr(),
                        pfds.len() as libc::nfds_t,
                        POLL_TIMEOUT_MS,
                    )
                };
                if ready <= 0 {
                    continue;
                }

                let mut broken_regs = Vec::new();
                let mut browse_broken = false;
                let mut broken_resolves = Vec::new();
                let mut broken_addrs = Vec::new();

                for (pfd, slot) in pfds.iter().zip(slots) {
                    if pfd.revents == 0 {
                        continue;
                    }
                    match slot {
                        FdSlot::Wake => drain_wake_pipe(self.wake_read.0),
                        FdSlot::Reg(owner_id) => {
                            if let Some(reg) = self.registrations.get(&owner_id) {
                                if reg.guard.process_result() != K_DNS_SERVICE_ERR_NO_ERROR {
                                    broken_regs.push(owner_id);
                                }
                            }
                        }
                        FdSlot::Browse => {
                            if let Some(ref b) = self.browse {
                                if b.guard.process_result() != K_DNS_SERVICE_ERR_NO_ERROR {
                                    browse_broken = true;
                                }
                            }
                        }
                        FdSlot::Resolve(key) => {
                            if let Some(r) = self.resolves.get(&key) {
                                if r.guard.process_result() != K_DNS_SERVICE_ERR_NO_ERROR {
                                    broken_resolves.push(key);
                                }
                            }
                        }
                        FdSlot::Addr(qid) => {
                            if let Some(q) = self.addr_queries.get(&qid) {
                                if q.guard.process_result() != K_DNS_SERVICE_ERR_NO_ERROR {
                                    broken_addrs.push(qid);
                                }
                            }
                        }
                    }
                }

                for owner_id in broken_regs {
                    self.registrations.remove(&owner_id);
                    if let Some(rec) = self.desired_registrations.get(&owner_id).cloned() {
                        self.ensure_registration(owner_id, rec);
                    }
                }
                if browse_broken {
                    self.browse = None;
                    self.ensure_browse();
                }
                for key in broken_resolves {
                    self.resolves.remove(&key);
                }
                for qid in broken_addrs {
                    self.addr_queries.remove(&qid);
                }
            }
        }
    }

    struct WorkerHandle {
        cmd_tx: Mutex<Sender<WorkerCmd>>,
        wake_write: FdGuard,
    }

    impl WorkerHandle {
        fn send(&self, cmd: WorkerCmd) {
            if let Ok(tx) = self.cmd_tx.lock() {
                let _ = tx.send(cmd);
            }
            wake_pipe_notify(self.wake_write.0);
        }
    }

    struct BrowseSubscriptionGuard {
        sub_id: u64,
        worker: Arc<WorkerHandle>,
    }

    impl Drop for BrowseSubscriptionGuard {
        fn drop(&mut self) {
            self.worker.send(WorkerCmd::RemoveSubscriber {
                sub_id: self.sub_id,
            });
        }
    }

    pub(super) struct MacosMdnsProvider {
        worker: OnceLock<Option<Arc<WorkerHandle>>>,
        next_sub_id: AtomicU64,
    }

    impl MacosMdnsProvider {
        pub(super) fn new() -> Self {
            Self {
                worker: OnceLock::new(),
                next_sub_id: AtomicU64::new(1),
            }
        }

        fn ensure_worker(&self) -> Option<Arc<WorkerHandle>> {
            self.worker
                .get_or_init(|| {
                    let (wake_read, wake_write) = create_wake_pipe()?;
                    let (cmd_tx, cmd_rx) = mpsc::channel();
                    let spawned = thread::Builder::new()
                        .name("rc-macos-mdns".to_string())
                        .spawn(move || {
                            let (cb_tx, cb_rx) = mpsc::channel();
                            let state = WorkerState {
                                cmd_rx,
                                cb_tx,
                                cb_rx,
                                wake_read,
                                registrations: HashMap::new(),
                                desired_registrations: HashMap::new(),
                                subscribers: BTreeMap::new(),
                                browse: None,
                                resolves: HashMap::new(),
                                addr_queries: HashMap::new(),
                                known_peers: HashMap::new(),
                                next_query_id: 1,
                            };
                            state.run();
                        });
                    if spawned.is_err() {
                        return None;
                    }
                    Some(Arc::new(WorkerHandle {
                        cmd_tx: Mutex::new(cmd_tx),
                        wake_write,
                    }))
                })
                .clone()
        }
    }

    impl MdnsProvider for MacosMdnsProvider {
        fn set_advertising(
            &self,
            owner_id: u64,
            record: Option<MdnsServiceRecord>,
        ) -> Result<(), String> {
            let Some(worker) = self.ensure_worker() else {
                return Err("macOS Bonjour 工作线程不可用".to_string());
            };
            worker.send(WorkerCmd::SetAdvertising { owner_id, record });
            Ok(())
        }

        fn start_browsing(
            &self,
            on_event: MdnsEventCallback,
        ) -> Result<Box<dyn Any + Send>, String> {
            let Some(worker) = self.ensure_worker() else {
                return Err("macOS Bonjour 工作线程不可用".to_string());
            };
            let sub_id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
            worker.send(WorkerCmd::AddSubscriber {
                sub_id,
                cb: on_event,
            });
            Ok(Box::new(BrowseSubscriptionGuard { sub_id, worker }))
        }

        fn refresh(&self) {
            if let Some(Some(worker)) = self.worker.get() {
                worker.send(WorkerCmd::Refresh);
            }
        }
    }
}
