//! macOS 原生 Bonjour / mDNS-SD 提供者（基于系统 `libSystem` `<dns_sd.h>` 与 `mDNSResponder` IPC）。
//!
//! 通过 `rc_client_core::lan_discovery::register_mdns_provider` 注入至核心层：
//! - **被控端公告**：经 `DNSServiceRegister` 发布 `_rabbitcontrol._udp`，支持 `LoginWindow` 与 `Aqua` 双会话，
//!   TXT 变更时优先调用 `DNSServiceUpdateRecord` 原地更新（零闪烁），停服/析构自动发 Goodbye (`TTL=0`)；
//! - **主控端发现**：经 `DNSServiceBrowse` → `DNSServiceResolve` → `DNSServiceGetAddrInfo`（IPv4/IPv6）
//!   事件驱动解析对端全部局域网地址，零 5353 端口冲突、零轮询、自动响应系统睡眠唤醒与 `mDNSResponder` 重启。
//! - **并发与内存安全不变量**：
//!   - 所有 `<dns_sd.h>` 句柄与 `DNSServiceProcessResult` 仅由单一 `rc-macos-mdns` 线程独占；
//!   - C 回调上下文使用 `RawCtx<T>`（`Box::into_raw` 裸指针封装，不经 `&mut` 或 `Box` 移动触发 Stacked/Tree Borrows UB），
//!     结构体字段顺序保证 `DnsServiceGuard`（`DNSServiceRefDeallocate`）先于 `RawCtx<T>` 析构；
//!   - 通过递增 `browse_epoch` + `live_services` 多网卡聚合，杜绝切网脏回调、在途查询复活已移除节点及单网卡断开误杀。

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
#[path = "mdns_macos_ffi.rs"]
mod ffi;

#[cfg(target_os = "macos")]
mod imp {
    use std::any::Any;
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::{c_int, c_void, CString};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use rc_client_core::lan_discovery::{
        encode_mdns_txt_record, format_mdns_instance_name, is_acceptable_mdns_addr,
        parse_mdns_instance_name, MdnsEvent, MdnsEventCallback, MdnsProvider, MdnsServiceRecord,
        ParsedMdnsTxt, MDNS_SERVICE_TYPE,
    };

    use super::ffi::{
        create_wake_pipe, drain_wake_pipe, on_addrinfo_reply, on_browse_reply, on_resolve_reply,
        wake_pipe_notify, AddrQueryCtx, BrowseCtx, CallbackMsg, DNSServiceBrowse,
        DNSServiceGetAddrInfo, DNSServiceRegister, DNSServiceResolve, DnsServiceGuard,
        DnsServiceRef, FdGuard, RawCtx, ResolveCtx, ServiceKey, K_DNS_SERVICE_ERR_NO_ERROR,
        K_DNS_SERVICE_PROTOCOL_IPV4, K_DNS_SERVICE_PROTOCOL_IPV6,
    };

    const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
    const ADDR_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
    pub(super) const IPV4_GRACE_AFTER_IPV6: Duration = Duration::from_millis(350);
    pub(super) const IPV6_GRACE_AFTER_IPV4: Duration = Duration::from_millis(150);
    const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
    const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
    const MAX_ACTIVE_QUERIES: usize = 64;
    const MAX_KNOWN_PEERS: usize = 256;

    /// 计算 `libc::poll` 事件驱动阻塞超时（毫秒）：
    /// - 无任何在途 `resolves` / `addr_queries` / `next_retry_at` 定时器时返回 `-1`（纯待机 0.00 Hz 零唤醒，
    ///   由 `wake_read` 管道与 DNSService socket FD 即时唤醒）；
    /// - 存在在途定时器时取全部截止时刻的最小值并钳位至 `[10, c_int::MAX]`，既不截断长退避也防已过期紧循环。
    pub(super) fn compute_poll_timeout_ms(
        now: Instant,
        resolve_deadlines: impl Iterator<Item = Instant>,
        addr_deadlines: impl Iterator<Item = Instant>,
        next_retry_at: Option<Instant>,
    ) -> c_int {
        let mut earliest: Option<Instant> = next_retry_at;
        for d in resolve_deadlines.chain(addr_deadlines) {
            earliest = Some(match earliest {
                Some(cur) => cur.min(d),
                None => d,
            });
        }
        match earliest {
            None => -1,
            Some(deadline) => deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(10, c_int::MAX as u128) as c_int,
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum AddrQueryFinishAction {
        KeepWaiting,
        StartGrace(Duration),
        FinishNow,
    }

    /// 根据当前已收集地址与 `more_coming` 决定地址查询是立即结束还是启动异族短宽限窗口：
    /// - IPv4 与 IPv6 均已凑齐且 `!more_coming`：立即结束查询；
    /// - 仅收到单族且尚未启动宽限窗：立即对外可用（上层已 reconcile），并启动短宽限窗等待另一地址族补齐
    ///   （仅 IPv4 保留 150ms 等 AAAA；仅 IPv6 保留 350ms 等 A）。
    pub(super) fn decide_addr_query_finish(
        addrs: &[SocketAddr],
        more_coming: bool,
        grace_already_set: bool,
    ) -> AddrQueryFinishAction {
        if more_coming || addrs.is_empty() {
            return AddrQueryFinishAction::KeepWaiting;
        }
        let has_v4 = addrs.iter().any(|a| a.is_ipv4());
        let has_v6 = addrs.iter().any(|a| a.is_ipv6());
        if has_v4 && has_v6 {
            AddrQueryFinishAction::FinishNow
        } else if grace_already_set {
            AddrQueryFinishAction::KeepWaiting
        } else if has_v4 {
            AddrQueryFinishAction::StartGrace(IPV6_GRACE_AFTER_IPV4)
        } else {
            AddrQueryFinishAction::StartGrace(IPV4_GRACE_AFTER_IPV6)
        }
    }

    #[derive(Default, Clone)]
    struct LiveInterfacePeer {
        instance_id: Option<u64>,
        txt: Option<ParsedMdnsTxt>,
        addrs: Vec<SocketAddr>,
        updated_at: Option<Instant>,
    }

    pub(crate) enum WorkerCmd {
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

    struct ActiveRegistration {
        guard: DnsServiceGuard,
        record: MdnsServiceRecord,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveBrowse {
        guard: DnsServiceGuard,
        _ctx: RawCtx<BrowseCtx>,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveResolve {
        guard: DnsServiceGuard,
        _ctx: RawCtx<ResolveCtx>,
        started_at: Instant,
    }

    /// 字段声明顺序保证 `guard`（`DNSServiceRefDeallocate`）一定先于 `_ctx` 析构。
    struct ActiveAddrQuery {
        guard: DnsServiceGuard,
        _ctx: RawCtx<AddrQueryCtx>,
        key: ServiceKey,
        port: u16,
        txt: ParsedMdnsTxt,
        addrs: Vec<SocketAddr>,
        started_at: Instant,
        grace_deadline: Option<Instant>,
    }

    pub(crate) struct WorkerState {
        cmd_rx: Receiver<WorkerCmd>,
        cb_tx: Sender<CallbackMsg>,
        cb_rx: Receiver<CallbackMsg>,
        wake_read: FdGuard,
        registrations: HashMap<u64, ActiveRegistration>,
        desired_registrations: HashMap<u64, MdnsServiceRecord>,
        pub(crate) subscribers: BTreeMap<u64, MdnsEventCallback>,
        browse: Option<ActiveBrowse>,
        pub(crate) browse_epoch: u64,
        live_services: HashMap<ServiceKey, LiveInterfacePeer>,
        resolves: HashMap<ServiceKey, ActiveResolve>,
        addr_queries: HashMap<u64, ActiveAddrQuery>,
        pub(crate) known_peers: HashMap<u64, MdnsEvent>,
        next_query_id: u64,
        reconnect_backoff: Duration,
        next_retry_at: Option<Instant>,
        #[cfg(test)]
        pub(crate) browse_start_attempts: usize,
    }

    impl WorkerState {
        fn new(cmd_rx: Receiver<WorkerCmd>, wake_read: FdGuard) -> Self {
            let (cb_tx, cb_rx) = mpsc::channel();
            Self {
                cmd_rx,
                cb_tx,
                cb_rx,
                wake_read,
                registrations: HashMap::new(),
                desired_registrations: HashMap::new(),
                subscribers: BTreeMap::new(),
                browse: None,
                browse_epoch: 1,
                live_services: HashMap::new(),
                resolves: HashMap::new(),
                addr_queries: HashMap::new(),
                known_peers: HashMap::new(),
                next_query_id: 1,
                reconnect_backoff: INITIAL_RECONNECT_BACKOFF,
                next_retry_at: None,
                #[cfg(test)]
                browse_start_attempts: 0,
            }
        }

        #[cfg(test)]
        pub(crate) fn new_for_test(cmd_rx: Receiver<WorkerCmd>) -> Self {
            Self::new(cmd_rx, FdGuard(-1))
        }

        fn reset_browsing_state(&mut self) {
            self.browse_epoch = self.browse_epoch.wrapping_add(1);
            self.browse = None;
            self.resolves.clear();
            self.addr_queries.clear();
            self.live_services.clear();
            self.known_peers.clear();
            while self.cb_rx.try_recv().is_ok() {}
        }

        pub(crate) fn emit_event(&mut self, event: MdnsEvent) {
            match &event {
                MdnsEvent::Upsert { instance_id, .. } => {
                    if !self.known_peers.contains_key(instance_id)
                        && self.known_peers.len() >= MAX_KNOWN_PEERS
                    {
                        return;
                    }
                    self.known_peers.insert(*instance_id, event.clone());
                }
                MdnsEvent::Remove { instance_id } => {
                    if self.known_peers.remove(instance_id).is_none() {
                        return;
                    }
                }
            }
            for cb in self.subscribers.values() {
                cb(event.clone());
            }
        }

        /// 按 `instance_id` 汇总全部存活物理网卡接口地址并决定发射 `Upsert` 或 `Remove`，
        /// 防止多网卡互覆及单网卡断开误杀仍在主网卡在线的节点。
        fn reconcile_instance(&mut self, instance_id: u64) {
            let mut merged_addrs: Vec<SocketAddr> = Vec::new();
            let mut latest_txt: Option<(Instant, ParsedMdnsTxt)> = None;
            for peer in self.live_services.values() {
                if peer.instance_id != Some(instance_id) {
                    continue;
                }
                for &sa in &peer.addrs {
                    if !merged_addrs.contains(&sa) {
                        merged_addrs.push(sa);
                    }
                }
                if let (Some(ts), Some(ref txt)) = (peer.updated_at, &peer.txt) {
                    let replace = latest_txt
                        .as_ref()
                        .map(|(cur_ts, _)| ts >= *cur_ts)
                        .unwrap_or(true);
                    if replace {
                        latest_txt = Some((ts, txt.clone()));
                    }
                }
            }
            if merged_addrs.is_empty() {
                self.emit_event(MdnsEvent::Remove { instance_id });
            } else if let Some((_, txt)) = latest_txt {
                self.emit_event(MdnsEvent::Upsert {
                    instance_id: txt.instance_id,
                    name: txt.name,
                    addrs: merged_addrs,
                    requires_password: txt.requires_password,
                    device_id: txt.device_id,
                });
            }
        }

        fn ensure_registration(&mut self, owner_id: u64, record: MdnsServiceRecord) -> bool {
            let txt = encode_mdns_txt_record(&record);
            let Ok(txt_len) = u16::try_from(txt.len()) else {
                return false;
            };
            if let Some(existing) = self.registrations.get_mut(&owner_id) {
                if existing.record.instance_id == record.instance_id
                    && existing.record.listen_port == record.listen_port
                    && existing.guard.update_txt_record(&txt) == K_DNS_SERVICE_ERR_NO_ERROR
                {
                    existing.record = record;
                    return true;
                }
            }
            self.registrations.remove(&owner_id);

            let Ok(name_c) = CString::new(format_mdns_instance_name(record.instance_id)) else {
                return false;
            };
            let Ok(regtype_c) = CString::new(MDNS_SERVICE_TYPE) else {
                return false;
            };
            let txt_ptr = if txt.is_empty() {
                std::ptr::null()
            } else {
                txt.as_ptr().cast::<c_void>()
            };
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: 全部 C 字符串以 NUL 结尾，`port` 按网络字节序传入，`txt_len` 已校验，回调为 `None`。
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
                    txt_len,
                    txt_ptr,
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
                true
            } else {
                false
            }
        }

        fn ensure_browse(&mut self) -> bool {
            if self.subscribers.is_empty() {
                self.reset_browsing_state();
                return true;
            }
            if self.browse.is_some() {
                return true;
            }
            #[cfg(test)]
            {
                self.browse_start_attempts += 1;
            }
            let Ok(regtype_c) = CString::new(MDNS_SERVICE_TYPE) else {
                return false;
            };
            let ctx = RawCtx::new(BrowseCtx {
                tx: self.cb_tx.clone(),
                epoch: self.browse_epoch,
            });
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx` 托管堆上 `BrowseCtx`，将在 `ActiveBrowse` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceBrowse(
                    &mut sd_ref,
                    0,
                    0,
                    regtype_c.as_ptr(),
                    std::ptr::null(),
                    on_browse_reply,
                    ctx.as_void_ptr(),
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.browse = Some(ActiveBrowse {
                    guard: DnsServiceGuard(sd_ref),
                    _ctx: ctx,
                });
                true
            } else {
                false
            }
        }

        fn schedule_reconnect(&mut self) {
            self.next_retry_at = Some(Instant::now() + self.reconnect_backoff);
            self.reconnect_backoff = (self.reconnect_backoff * 2).min(MAX_RECONNECT_BACKOFF);
        }

        fn maybe_retry_daemon_handles(&mut self) {
            let needs_browse = !self.subscribers.is_empty() && self.browse.is_none();
            let missing_regs: Vec<(u64, MdnsServiceRecord)> = self
                .desired_registrations
                .iter()
                .filter(|(k, _)| !self.registrations.contains_key(k))
                .map(|(&k, v)| (k, v.clone()))
                .collect();
            if !needs_browse && missing_regs.is_empty() {
                self.reconnect_backoff = INITIAL_RECONNECT_BACKOFF;
                self.next_retry_at = None;
                return;
            }
            if let Some(deadline) = self.next_retry_at {
                if Instant::now() < deadline {
                    return;
                }
            }
            let mut all_ok = true;
            if needs_browse && !self.ensure_browse() {
                all_ok = false;
            }
            for (owner_id, rec) in missing_regs {
                if !self.ensure_registration(owner_id, rec) {
                    all_ok = false;
                }
            }
            if all_ok {
                self.reconnect_backoff = INITIAL_RECONNECT_BACKOFF;
                self.next_retry_at = None;
            } else {
                self.schedule_reconnect();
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
            let ctx = RawCtx::new(ResolveCtx {
                tx: self.cb_tx.clone(),
                epoch: self.browse_epoch,
                key: key.clone(),
            });
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx` 托管堆上 `ResolveCtx`，在 `ActiveResolve` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceResolve(
                    &mut sd_ref,
                    0,
                    key.interface_index,
                    name_c.as_ptr(),
                    regtype_c.as_ptr(),
                    domain_c.as_ptr(),
                    on_resolve_reply,
                    ctx.as_void_ptr(),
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
            key: ServiceKey,
            hosttarget: String,
            port: u16,
            txt: ParsedMdnsTxt,
        ) {
            // 替换同 key 在途地址查询，避免同一接口重复查询。
            self.addr_queries.retain(|_, q| q.key != key);
            if self.addr_queries.len() >= MAX_ACTIVE_QUERIES {
                return;
            }
            let Ok(host_c) = CString::new(hosttarget.as_str()) else {
                return;
            };
            self.next_query_id = self.next_query_id.wrapping_add(1).max(1);
            let query_id = self.next_query_id;
            let ctx = RawCtx::new(AddrQueryCtx {
                tx: self.cb_tx.clone(),
                epoch: self.browse_epoch,
                query_id,
            });
            let mut sd_ref: DnsServiceRef = std::ptr::null_mut();
            // SAFETY: `ctx` 托管堆上 `AddrQueryCtx`，在 `ActiveAddrQuery` 中晚于 `DnsServiceGuard` 释放。
            let err = unsafe {
                DNSServiceGetAddrInfo(
                    &mut sd_ref,
                    0,
                    key.interface_index,
                    K_DNS_SERVICE_PROTOCOL_IPV4 | K_DNS_SERVICE_PROTOCOL_IPV6,
                    host_c.as_ptr(),
                    on_addrinfo_reply,
                    ctx.as_void_ptr(),
                )
            };
            if err == K_DNS_SERVICE_ERR_NO_ERROR && !sd_ref.is_null() {
                self.addr_queries.insert(
                    query_id,
                    ActiveAddrQuery {
                        guard: DnsServiceGuard(sd_ref),
                        _ctx: ctx,
                        key,
                        port,
                        txt,
                        addrs: Vec::new(),
                        started_at: Instant::now(),
                        grace_deadline: None,
                    },
                );
            }
        }

        /// 处理命令队列；通道断开返回 `false` 触发工作线程干净退出。
        pub(crate) fn handle_commands(&mut self) -> bool {
            let mut pending_adv: HashMap<u64, Option<MdnsServiceRecord>> = HashMap::new();
            let mut do_refresh = false;
            let mut subscribers_changed = false;
            loop {
                match self.cmd_rx.try_recv() {
                    Ok(WorkerCmd::SetAdvertising { owner_id, record }) => {
                        pending_adv.insert(owner_id, record);
                    }
                    Ok(WorkerCmd::AddSubscriber { sub_id, cb }) => {
                        for existing in self.known_peers.values() {
                            cb(existing.clone());
                        }
                        self.subscribers.insert(sub_id, cb);
                        subscribers_changed = true;
                    }
                    Ok(WorkerCmd::RemoveSubscriber { sub_id }) => {
                        if self.subscribers.remove(&sub_id).is_some() {
                            if self.subscribers.is_empty() {
                                self.reset_browsing_state();
                            }
                            subscribers_changed = true;
                        }
                    }
                    Ok(WorkerCmd::Refresh) => {
                        // 严格按 FIFO 语义立即清空浏览缓存与旧浏览态并递增 epoch，
                        // 确保同批排在 Refresh 之后的 AddSubscriber 绝不回放旧 known_peers，
                        // 同时合并同批连续 Refresh 并在循环末统一重建一次 DNSServiceBrowse。
                        if !do_refresh {
                            self.reset_browsing_state();
                            do_refresh = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return false,
                }
            }

            // 合并同一 owner 的突发 SetAdvertising，仅落盘最终态。
            for (owner_id, record) in pending_adv {
                match record {
                    Some(rec) => {
                        self.desired_registrations.insert(owner_id, rec.clone());
                        if !do_refresh && !self.ensure_registration(owner_id, rec) {
                            self.schedule_reconnect();
                        }
                    }
                    None => {
                        self.desired_registrations.remove(&owner_id);
                        self.registrations.remove(&owner_id);
                    }
                }
            }

            if do_refresh {
                self.reconnect_backoff = INITIAL_RECONNECT_BACKOFF;
                self.next_retry_at = None;
                if !self.subscribers.is_empty() && !self.ensure_browse() {
                    self.schedule_reconnect();
                }
                let desired: Vec<(u64, MdnsServiceRecord)> = self
                    .desired_registrations
                    .iter()
                    .map(|(&k, v)| (k, v.clone()))
                    .collect();
                for (owner_id, rec) in desired {
                    self.registrations.remove(&owner_id);
                    if !self.ensure_registration(owner_id, rec) {
                        self.schedule_reconnect();
                    }
                }
            } else if subscribers_changed && !self.subscribers.is_empty() && !self.ensure_browse() {
                self.schedule_reconnect();
            }
            true
        }

        fn handle_callbacks(&mut self) {
            while let Ok(msg) = self.cb_rx.try_recv() {
                match msg {
                    CallbackMsg::Browse { epoch, added, key } => {
                        if epoch != self.browse_epoch || self.subscribers.is_empty() {
                            continue;
                        }
                        if added {
                            if self.live_services.len() < MAX_KNOWN_PEERS * 4
                                || self.live_services.contains_key(&key)
                            {
                                let entry = self.live_services.entry(key.clone()).or_default();
                                if entry.instance_id.is_none() {
                                    entry.instance_id = parse_mdns_instance_name(&key.name);
                                }
                                self.start_resolve(key);
                            }
                        } else {
                            self.resolves.remove(&key);
                            self.addr_queries.retain(|_, q| q.key != key);
                            let removed = self.live_services.remove(&key);
                            let iid = removed
                                .and_then(|s| s.instance_id)
                                .or_else(|| parse_mdns_instance_name(&key.name));
                            if let Some(iid) = iid {
                                self.reconcile_instance(iid);
                            }
                        }
                    }
                    CallbackMsg::Resolved {
                        epoch,
                        key,
                        hosttarget,
                        port,
                        txt,
                    } => {
                        if epoch != self.browse_epoch || self.subscribers.is_empty() {
                            continue;
                        }
                        self.resolves.remove(&key);
                        // 仅当该服务仍处于活跃列表才启动地址解析，杜绝同轮 Remove+Resolved 复活僵尸节点。
                        let Some(live) = self.live_services.get_mut(&key) else {
                            continue;
                        };
                        if let Some(name_iid) = parse_mdns_instance_name(&key.name) {
                            if name_iid != txt.instance_id {
                                continue;
                            }
                        }
                        live.instance_id = Some(txt.instance_id);
                        live.txt = Some(txt.clone());
                        live.updated_at = Some(Instant::now());
                        self.start_addr_query(key, hosttarget, port, txt);
                    }
                    CallbackMsg::AddrInfo {
                        epoch,
                        query_id,
                        added,
                        more_coming,
                        ip,
                    } => {
                        if epoch != self.browse_epoch || self.subscribers.is_empty() {
                            continue;
                        }
                        let mut reconcile_iid: Option<u64> = None;
                        let mut finish_query = false;
                        if let Some(q) = self.addr_queries.get_mut(&query_id) {
                            if let Some(live) = self.live_services.get_mut(&q.key) {
                                let mut changed = false;
                                if let Some(ip_addr) = ip {
                                    let sa = SocketAddr::new(ip_addr, q.port);
                                    if added {
                                        if is_acceptable_mdns_addr(sa) && !q.addrs.contains(&sa) {
                                            q.addrs.push(sa);
                                            changed = true;
                                        }
                                    } else {
                                        let prev_len = q.addrs.len();
                                        q.addrs.retain(|a| *a != sa);
                                        if q.addrs.len() != prev_len {
                                            changed = true;
                                        }
                                    }
                                }
                                if changed {
                                    live.instance_id = Some(q.txt.instance_id);
                                    live.txt = Some(q.txt.clone());
                                    live.addrs = q.addrs.clone();
                                    live.updated_at = Some(Instant::now());
                                    reconcile_iid = Some(q.txt.instance_id);
                                }
                                match decide_addr_query_finish(
                                    &q.addrs,
                                    more_coming,
                                    q.grace_deadline.is_some(),
                                ) {
                                    AddrQueryFinishAction::FinishNow => {
                                        finish_query = true;
                                    }
                                    AddrQueryFinishAction::StartGrace(grace) => {
                                        q.grace_deadline = Some(Instant::now() + grace);
                                    }
                                    AddrQueryFinishAction::KeepWaiting => {}
                                }
                            } else {
                                finish_query = true;
                            }
                        }
                        if finish_query {
                            self.addr_queries.remove(&query_id);
                        }
                        if let Some(iid) = reconcile_iid {
                            self.reconcile_instance(iid);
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
                .filter(|(_, q)| {
                    now.saturating_duration_since(q.started_at) >= ADDR_QUERY_TIMEOUT
                        || q.grace_deadline.is_some_and(|d| now >= d)
                })
                .map(|(&id, _)| id)
                .collect();
            for qid in expired_ids {
                if let Some(q) = self.addr_queries.remove(&qid) {
                    if !q.addrs.is_empty() {
                        let iid = q.txt.instance_id;
                        let updated = if let Some(live) = self.live_services.get_mut(&q.key) {
                            let needs_sync = live.instance_id != Some(iid)
                                || live.txt.as_ref() != Some(&q.txt)
                                || live.addrs != q.addrs;
                            if needs_sync {
                                live.instance_id = Some(iid);
                                live.txt = Some(q.txt);
                                live.addrs = q.addrs;
                                live.updated_at = Some(now);
                            }
                            needs_sync
                        } else {
                            false
                        };
                        if updated {
                            self.reconcile_instance(iid);
                        }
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
                if !self.handle_commands() {
                    break;
                }
                self.handle_callbacks();
                self.expire_stale_queries();
                self.maybe_retry_daemon_handles();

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

                let now = Instant::now();
                let poll_timeout_ms = compute_poll_timeout_ms(
                    now,
                    self.resolves
                        .values()
                        .map(|r| r.started_at + RESOLVE_TIMEOUT),
                    self.addr_queries.values().map(|q| {
                        let hard = q.started_at + ADDR_QUERY_TIMEOUT;
                        q.grace_deadline.map_or(hard, |g| g.min(hard))
                    }),
                    self.next_retry_at,
                );

                // SAFETY: `pfds` 为有效连续数组，长度为 `pfds.len()`。
                let ready = unsafe {
                    libc::poll(
                        pfds.as_mut_ptr(),
                        pfds.len() as libc::nfds_t,
                        poll_timeout_ms,
                    )
                };
                if ready == 0 {
                    continue;
                }
                if ready < 0 {
                    if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                }

                let mut broken_regs = Vec::new();
                let mut browse_broken = false;
                let mut broken_resolves = Vec::new();
                let mut broken_addrs = Vec::new();
                let mut wake_closed = false;

                for (pfd, slot) in pfds.iter().zip(slots) {
                    if pfd.revents == 0 {
                        continue;
                    }
                    match slot {
                        FdSlot::Wake => {
                            if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                            {
                                wake_closed = true;
                            } else {
                                drain_wake_pipe(self.wake_read.0);
                            }
                        }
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

                if wake_closed {
                    break;
                }

                let mut any_daemon_broken = false;
                for owner_id in broken_regs {
                    self.registrations.remove(&owner_id);
                    any_daemon_broken = true;
                }
                if browse_broken {
                    self.reset_browsing_state();
                    any_daemon_broken = true;
                }
                for key in broken_resolves {
                    self.resolves.remove(&key);
                }
                for qid in broken_addrs {
                    self.addr_queries.remove(&qid);
                }
                // 使用指数退避重连 `mDNSResponder`，避免守护进程重启瞬间触发 100% CPU 重连风暴或永久失联。
                if any_daemon_broken {
                    self.schedule_reconnect();
                }
            }
        }
    }

    pub(super) struct WorkerHandle {
        pub(super) cmd_tx: Mutex<Sender<WorkerCmd>>,
        pub(super) wake_write: FdGuard,
        pub(super) alive: Arc<AtomicBool>,
    }

    struct AliveDropGuard(Arc<AtomicBool>);

    impl Drop for AliveDropGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    impl WorkerHandle {
        fn send(&self, cmd: WorkerCmd) {
            if let Ok(tx) = self.cmd_tx.lock() {
                let _ = tx.send(cmd);
            }
            wake_pipe_notify(self.wake_write.0);
        }

        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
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
        worker: Mutex<Option<Arc<WorkerHandle>>>,
        next_sub_id: AtomicU64,
    }

    impl MacosMdnsProvider {
        pub(super) fn new() -> Self {
            Self {
                worker: Mutex::new(None),
                next_sub_id: AtomicU64::new(1),
            }
        }

        fn spawn_default_worker() -> Option<Arc<WorkerHandle>> {
            let (wake_read, wake_write) = create_wake_pipe()?;
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let alive = Arc::new(AtomicBool::new(true));
            let alive_for_thread = Arc::clone(&alive);
            let spawned = thread::Builder::new()
                .name("rc-macos-mdns".to_string())
                .spawn(move || {
                    let _alive_guard = AliveDropGuard(alive_for_thread);
                    WorkerState::new(cmd_rx, wake_read).run();
                });
            if spawned.is_err() {
                alive.store(false, Ordering::Release);
                return None;
            }
            Some(Arc::new(WorkerHandle {
                cmd_tx: Mutex::new(cmd_tx),
                wake_write,
                alive,
            }))
        }

        pub(super) fn ensure_worker_with<F>(&self, spawner: F) -> Option<Arc<WorkerHandle>>
        where
            F: FnOnce() -> Option<Arc<WorkerHandle>>,
        {
            let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref() {
                if existing.is_alive() {
                    return Some(Arc::clone(existing));
                }
                *slot = None;
            }
            let created = spawner()?;
            *slot = Some(Arc::clone(&created));
            Some(created)
        }

        fn ensure_worker(&self) -> Option<Arc<WorkerHandle>> {
            self.ensure_worker_with(Self::spawn_default_worker)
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
            let worker = {
                let slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
                slot.as_ref().filter(|w| w.is_alive()).map(Arc::clone)
            };
            if let Some(worker) = worker {
                worker.send(WorkerCmd::Refresh);
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) use imp::{WorkerCmd, WorkerState};

#[cfg(all(test, target_os = "macos"))]
#[path = "mdns_macos_tests.rs"]
mod tests;
