//! 本机网络路由与接口切换轻量监测器。
//!
//! 每 `4s` 通过零发包 UDP `connect` 路由表查询采集本机可用局域网地址与默认出站本地地址，
//! 排序去重生成 [`NetworkFingerprint`]；当检测到「有网→无网」、「无网→有网」或「IP/网卡/VPN 切换」
//! 时立即通过回调通知调用方触发信令快重连、局域网表刷新与活动会话快检。
//!
//! 全模块 `#![deny(unsafe_code)]` 与 `#![deny(missing_docs)]`。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 默认网络指纹轮询周期（4 秒，远快于 25 秒信令失活阈值且大幅降低待机内核 socket 建拆开销）。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(4);

/// IPv4 路由指纹探测目标集合（合并原 3 外网目标 + `192.0.2.1:9`，仅 UDP `connect` 查内核路由表、零发包，
/// 消除此前对 `1.1.1.1`/`8.8.8.8`/`223.5.5.5` 的重复建拆）。
const DEFAULT_IPV4_FINGERPRINT_TARGETS: [SocketAddr; 4] = [
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(8, 8, 8, 8), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(223, 5, 5, 5), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9)),
];

/// IPv6 外网路由探测目标集合（仅 UDP `connect` 查内核路由表，发送 0 个报文；
/// 结果按 `/64` 前缀规范化写入指纹，双栈主机上既能感知 IPv6 上下线与前缀变更，又免疫 RFC 4941 隐私后缀轮换）。
const DEFAULT_IPV6_PROBE_TARGETS: [SocketAddr; 2] = [
    SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
        53,
        0,
        0,
    )),
    SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
        53,
        0,
        0,
    )),
];

/// 本机网络指纹（排序去重后的本地出站/局域网地址集合）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkFingerprint {
    /// 排序去重后的地址字符串列表；为空表示当前无有效外网/局域网出站路由。
    pub addrs: Vec<String>,
}

impl NetworkFingerprint {
    /// 由任意地址字符串序列构建规范化指纹（去空白、排序、去重）。
    pub fn from_addrs<I, S>(addrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut normalized: Vec<String> = addrs
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        Self { addrs: normalized }
    }

    /// 当前指纹是否具备有效网络连通性。
    pub fn has_connectivity(&self) -> bool {
        !self.addrs.is_empty()
    }
}

/// 本机网络路由/接口变更事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkChangeEvent {
    /// 变更前是否具备有效网络连通性。
    pub had_connectivity: bool,
    /// 变更后是否具备有效网络连通性。
    pub has_connectivity: bool,
    /// 变更后的最新本机网络指纹（排序去重后的地址字符串列表）。
    pub fingerprint: Vec<String>,
}

/// 切网路由抖动时的信令快重连 / 自动重连唤醒合并冷却窗口（3 秒）。
pub const NETWORK_RECONNECT_COOLDOWN: Duration = Duration::from_secs(3);

/// 判断本次本机网络路由变更事件是否应触发信令快重连与自动重连退避唤醒：
/// - `online -> offline`（`!ev.has_connectivity`）：绝不触发，避免对着无网路由空耗重试与重置退避；
/// - `offline -> online`（`!ev.had_connectivity && ev.has_connectivity`）：视为真实恢复联网，
///   可绕过冷却窗立即放行并刷新 `last_trigger`，保证恢复联网首轮零等待；
/// - `online -> online`（网卡/IP/VPN 切换）：在 [`NETWORK_RECONNECT_COOLDOWN`]（3 秒）内合并去抖，
///   超过冷却窗口或首次触发时放行并更新 `last_trigger`。
pub fn should_trigger_network_reconnect(
    ev: &NetworkChangeEvent,
    last_trigger: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !ev.has_connectivity {
        return false;
    }
    if ev.had_connectivity
        && last_trigger
            .is_some_and(|prev| now.saturating_duration_since(prev) < NETWORK_RECONNECT_COOLDOWN)
    {
        return false;
    }
    *last_trigger = Some(now);
    true
}

/// 比较前后网络指纹，仅在指纹发生实质变化时产出 [`NetworkChangeEvent`]。
pub fn diff_fingerprint(
    prev: &NetworkFingerprint,
    next: &NetworkFingerprint,
) -> Option<NetworkChangeEvent> {
    if prev == next {
        return None;
    }
    Some(NetworkChangeEvent {
        had_connectivity: prev.has_connectivity(),
        has_connectivity: next.has_connectivity(),
        fingerprint: next.addrs.clone(),
    })
}

fn is_usable_outbound_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => rc_client_core::lan_discovery::is_usable_lan_ipv4(v4),
        IpAddr::V6(v6) => {
            rc_client_core::nat::is_global_unicast_ipv6(v6) || rc_client_core::nat::is_ula_ipv6(v6)
        }
    }
}

/// 将本机出站 IP 规范化为指纹条目：
/// - IPv4 保留完整地址；
/// - IPv6 归并为 `/64` 网络前缀，屏蔽 RFC 4941 临时隐私地址接口标识（后 64 位）轮换导致的重连风暴。
fn format_fingerprint_ip(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let prefix = Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
            format!("{prefix}/64")
        }
    }
}

/// 经 UDP `connect` 查询到达 `target` 的本机默认出站 IP（零发包）。
fn probe_outbound_local_ip(target: SocketAddr) -> Option<IpAddr> {
    let bind_addr: SocketAddr = match target {
        SocketAddr::V4(_) => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
    };
    let sock = UdpSocket::bind(bind_addr).ok()?;
    sock.connect(target).ok()?;
    let ip = sock.local_addr().ok()?.ip().to_canonical();
    is_usable_outbound_ip(ip).then_some(ip)
}

/// 从网卡快照中仅提取 `InterfaceKind::Physical` 物理网卡的 GUA/ULA IPv6 `/64` 指纹条目。
///
/// 严格排除 `OverlayVpn`（如 Tailscale/WireGuard `utun` 在关闭 Wi-Fi 后仍保持 `IFF_UP | IFF_RUNNING`
/// 与 ULA `fd7a:115c:a1e0::/48`）、`ProxyFakeTun` 与 `ContainerBridge`，避免断网时被虚拟网卡遮蔽
/// `online -> offline` 迁移并误触离线重连。
fn extract_isolated_physical_v6_fingerprints(
    snapshot: &rc_client_core::net_iface::InterfaceSnapshot,
) -> Vec<String> {
    let mut out = Vec::new();
    for iface in snapshot
        .interfaces
        .iter()
        .filter(|i| i.kind == rc_client_core::net_iface::InterfaceKind::Physical)
    {
        for &v6 in iface.global_ipv6s.iter().chain(iface.ula_ipv6s.iter()) {
            let ip = IpAddr::V6(v6);
            if is_usable_outbound_ip(ip) {
                out.push(format_fingerprint_ip(ip));
            }
        }
    }
    out
}

/// 采集当前本机双栈网络指纹（局域网候选 IPv4 + IPv4/IPv6 默认出站路由地址，IPv6 归并至 `/64` 前缀；
/// 若无公网默认路由则仅从活跃物理网卡兜底采样 GUA/ULA `/64` 以支持隔离 IPv6 局域网）。
///
/// 注：macOS 生产入口已通过 `rc_platform_macos::register_all()` 注册进程内 `getifaddrs` 发现器，
/// 离线兜底路径零子进程开销。
pub fn capture_network_fingerprint() -> NetworkFingerprint {
    let mut addrs: Vec<String> = Vec::with_capacity(
        DEFAULT_IPV4_FINGERPRINT_TARGETS.len() + DEFAULT_IPV6_PROBE_TARGETS.len(),
    );

    for target in DEFAULT_IPV4_FINGERPRINT_TARGETS {
        if let Some(ip) = probe_outbound_local_ip(target) {
            addrs.push(format_fingerprint_ip(ip));
        }
    }

    for target in DEFAULT_IPV6_PROBE_TARGETS {
        if let Some(ip) = probe_outbound_local_ip(target) {
            addrs.push(format_fingerprint_ip(ip));
        }
    }

    if addrs.is_empty() {
        let snapshot = rc_client_core::net_iface::discover_interfaces();
        addrs.extend(extract_isolated_physical_v6_fingerprints(&snapshot));
    }

    NetworkFingerprint::from_addrs(addrs)
}

/// 后台网络切换监测线程句柄。
///
/// 通过 `Condvar` 休眠与唤醒，调用 [`Self::stop`] 或释放（`Drop`）时零延迟干净退出。
pub struct NetworkMonitorHandle {
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl NetworkMonitorHandle {
    /// 以默认 `4s` 轮询周期启动本机网络切换监测线程。
    pub fn spawn<F>(on_change: F) -> Self
    where
        F: FnMut(NetworkChangeEvent) + Send + 'static,
    {
        Self::spawn_with_sampler(
            DEFAULT_POLL_INTERVAL,
            capture_network_fingerprint,
            on_change,
        )
    }

    /// 使用自定义轮询间隔与指纹采集器启动监测线程（便于离线确定性测试）。
    pub fn spawn_with_sampler<S, F>(
        poll_interval: Duration,
        mut sampler: S,
        mut on_change: F,
    ) -> Self
    where
        S: FnMut() -> NetworkFingerprint + Send + 'static,
        F: FnMut(NetworkChangeEvent) + Send + 'static,
    {
        let interval = poll_interval.max(Duration::from_millis(1));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_stop = Arc::clone(&stop_signal);

        let thread = thread::Builder::new()
            .name("rc-ui-net-monitor".to_string())
            .spawn(move || {
                let mut last = sampler();
                loop {
                    let should_stop = {
                        let mut guard = bg_stop.0.lock().unwrap_or_else(|e| e.into_inner());
                        let deadline = Instant::now() + interval;
                        while !*guard {
                            let now = Instant::now();
                            if now >= deadline {
                                break;
                            }
                            let (next_guard, _) = bg_stop
                                .1
                                .wait_timeout(guard, deadline - now)
                                .unwrap_or_else(|e| e.into_inner());
                            guard = next_guard;
                        }
                        *guard
                    };
                    if should_stop {
                        break;
                    }

                    let current = sampler();
                    if let Some(ev) = diff_fingerprint(&last, &current) {
                        last = current;
                        on_change(ev);
                    }
                }
            })
            .ok();

        Self {
            stop_signal,
            thread,
        }
    }

    /// 立即通知后台线程停止并等待回收（幂等，零退出延迟）。
    pub fn stop(&mut self) {
        {
            let mut stopped = self.stop_signal.0.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
        }
        self.stop_signal.1.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for NetworkMonitorHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "network_monitor_tests.rs"]
mod tests;
