//! macOS 原生网络接口发现适配器（基于 POSIX `getifaddrs` + `if_nametoindex` + `SIOCGIFMEDIA`/`SIOCGIFAFLAG_IN6`，零子进程）。
//!
//! 通过 `rc_client_core::platform::register_interface_discoverer` 注入至核心层，
//! 替代 `ifconfig -v` 外部进程调用，直接获取精确 UTF-8 接口名、非零 `ifIndex` 与有效单播地址，
//! 并与旧 `ifconfig -v` 语义严格对齐：剔除未运行（`!IFF_RUNNING`）、无载波（`status: inactive`）
//! 及 `deprecated` / `tentative` / `duplicated` / `detached` 的 IPv6 地址。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::sync::Arc;

use rc_client_core::net_iface::RawNetworkInterface;

#[cfg(target_os = "macos")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::mem;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::ptr;

    use rc_client_core::nat::{is_global_unicast_ipv6, is_ula_ipv6};
    use rc_client_core::net_iface::RawNetworkInterface;

    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    const IFM_AVALID: libc::c_int = 0x0000_0001;
    const IFM_ACTIVE: libc::c_int = 0x0000_0002;

    const SIOCGIFAFLAG_IN6: libc::c_ulong = 0xc120_6949;
    pub(super) const IN6_IFF_TENTATIVE: libc::c_int = 0x0002;
    pub(super) const IN6_IFF_DUPLICATED: libc::c_int = 0x0004;
    pub(super) const IN6_IFF_DETACHED: libc::c_int = 0x0008;
    pub(super) const IN6_IFF_DEPRECATED: libc::c_int = 0x0010;
    pub(super) const IN6_IFF_TEMPORARY: libc::c_int = 0x0080;
    pub(super) const IN6_IFF_OPTIMISTIC: libc::c_int = 0x0200;
    pub(super) const IN6_IFF_CLAT46: libc::c_int = 0x1000;
    const IN6_IFF_SKIP_MASK: libc::c_int = IN6_IFF_TENTATIVE
        | IN6_IFF_DUPLICATED
        | IN6_IFF_DETACHED
        | IN6_IFF_DEPRECATED
        | IN6_IFF_CLAT46;

    #[repr(C, packed(4))]
    struct IfMediaReq {
        ifm_name: [libc::c_char; libc::IFNAMSIZ],
        ifm_current: libc::c_int,
        ifm_mask: libc::c_int,
        ifm_status: libc::c_int,
        ifm_active: libc::c_int,
        ifm_count: libc::c_int,
        ifm_ulist: *mut libc::c_int,
    }

    #[repr(C)]
    union In6IfReqU {
        ifru_addr: libc::sockaddr_in6,
        ifru_flags6: libc::c_int,
        _pad: [u8; 272],
    }

    #[repr(C)]
    struct In6IfReq {
        ifr_name: [libc::c_char; libc::IFNAMSIZ],
        ifr_ifru: In6IfReqU,
    }

    const _: () = {
        assert!(mem::size_of::<IfMediaReq>() == 44);
        assert!(mem::size_of::<In6IfReq>() == 288);
    };

    struct IfAddrsGuard(*mut libc::ifaddrs);

    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由成功的 `libc::getifaddrs` 分配，且仅在此释放一次。
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    struct SocketFdGuard(libc::c_int);

    impl SocketFdGuard {
        fn open_dgram(domain: libc::c_int) -> Option<Self> {
            // SAFETY: 打开无连接只读 ioctl 探测套接字，成功时由 `Drop` 负责关闭。
            let fd = unsafe { libc::socket(domain, libc::SOCK_DGRAM, 0) };
            if fd >= 0 {
                Some(Self(fd))
            } else {
                None
            }
        }
    }

    impl Drop for SocketFdGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 是本结构独占的有效文件描述符。
            unsafe { libc::close(self.0) };
        }
    }

    fn copy_ifname(name: &str) -> Option<[libc::c_char; libc::IFNAMSIZ]> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut buf = [0 as libc::c_char; libc::IFNAMSIZ];
        for (dst, &src) in buf.iter_mut().zip(bytes.iter()) {
            *dst = src as libc::c_char;
        }
        Some(buf)
    }

    fn is_media_inactive(fd: libc::c_int, name: &str) -> bool {
        let Some(ifm_name) = copy_ifname(name) else {
            return false;
        };
        let mut req = IfMediaReq {
            ifm_name,
            ifm_current: 0,
            ifm_mask: 0,
            ifm_status: 0,
            ifm_active: 0,
            ifm_count: 0,
            ifm_ulist: ptr::null_mut(),
        };
        // SAFETY: `fd` 为有效套接字，`req` 精确匹配 Darwin `struct ifmediareq` 布局且 `ifm_count == 0`。
        let rc = unsafe { libc::ioctl(fd, SIOCGIFMEDIA, &mut req) };
        if rc != 0 {
            return false;
        }
        let status = req.ifm_status;
        (status & IFM_AVALID) != 0 && (status & IFM_ACTIVE) == 0
    }

    /// 根据 Darwin `SIOCGIFAFLAG_IN6` 标志位评估 IPv6 地址可用性与优先级：
    /// - 返回 `None`：丢弃（`tentative`/`duplicated`/`detached`/`deprecated`/`clat46`）；
    /// - `Some(0)`：稳定地址（非 `temporary` 且非 `optimistic`，优先作为候选与展示地址）；
    /// - `Some(1)`：RFC 4941 临时隐私地址（`IN6_IFF_TEMPORARY`），排在稳定地址之后；
    /// - `Some(2)`：`optimistic` 地址或 `ioctl` 查询失败时的保守降权档位。
    pub(super) fn classify_darwin_ipv6_flags(flags6: Option<libc::c_int>) -> Option<u8> {
        let Some(flags) = flags6 else {
            return Some(2);
        };
        if (flags & IN6_IFF_SKIP_MASK) != 0 {
            return None;
        }
        if (flags & IN6_IFF_OPTIMISTIC) != 0 {
            return Some(2);
        }
        if (flags & IN6_IFF_TEMPORARY) != 0 {
            return Some(1);
        }
        Some(0)
    }

    pub(super) fn sort_and_dedup_ranked_v6s(candidates: &[(u8, Ipv6Addr)]) -> Vec<Ipv6Addr> {
        let mut best: Vec<(u8, Ipv6Addr)> = Vec::with_capacity(candidates.len());
        for &(rank, ip) in candidates {
            if let Some(existing) = best.iter_mut().find(|(_, existing_ip)| *existing_ip == ip) {
                if rank < existing.0 {
                    existing.0 = rank;
                }
            } else {
                best.push((rank, ip));
            }
        }
        best.sort_by_key(|(rank, _)| *rank);
        best.into_iter().map(|(_, ip)| ip).collect()
    }

    fn query_ipv6_addr_flags(
        fd6: libc::c_int,
        name: &str,
        sin6: libc::sockaddr_in6,
    ) -> Option<libc::c_int> {
        let ifr_name = copy_ifname(name)?;
        let mut req = In6IfReq {
            ifr_name,
            ifr_ifru: In6IfReqU { ifru_addr: sin6 },
        };
        // SAFETY: `fd6` 为有效 `AF_INET6` 套接字，`req` 精确匹配 Darwin `struct in6_ifreq` 布局。
        let rc = unsafe { libc::ioctl(fd6, SIOCGIFAFLAG_IN6, &mut req) };
        if rc != 0 {
            return None;
        }
        // SAFETY: `SIOCGIFAFLAG_IN6` 成功返回时内核向 `ifr_ifru.ifru_flags6` 写入标志位。
        Some(unsafe { req.ifr_ifru.ifru_flags6 })
    }

    pub(super) fn discover_macos_interfaces() -> Vec<RawNetworkInterface> {
        let mut head: *mut libc::ifaddrs = ptr::null_mut();
        // SAFETY: 传入有效可写栈指针 `head`，返回值 0 时由 `IfAddrsGuard` 保证释放。
        let rc = unsafe { libc::getifaddrs(&mut head) };
        if rc != 0 || head.is_null() {
            return Vec::new();
        }
        let _guard = IfAddrsGuard(head);

        let fd6_guard = SocketFdGuard::open_dgram(libc::AF_INET6);
        let fd4_guard = if fd6_guard.is_none() {
            SocketFdGuard::open_dgram(libc::AF_INET)
        } else {
            None
        };
        let media_fd = fd6_guard.as_ref().or(fd4_guard.as_ref()).map(|g| g.0);
        let fd6 = fd6_guard.as_ref().map(|g| g.0);

        let mut out: Vec<RawNetworkInterface> = Vec::new();
        let mut ranked_v6s: Vec<Vec<(u8, Ipv6Addr)>> = Vec::new();
        let mut idx_by_name: HashMap<String, usize> = HashMap::new();
        let mut inactive_cache: HashMap<String, bool> = HashMap::new();
        let mut cur = head;

        while !cur.is_null() {
            // SAFETY: `cur` 为 `getifaddrs` 链表有效节点，生命周期覆盖本轮循环。
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;

            let flags = ifa.ifa_flags as i32;
            if (flags & libc::IFF_UP) == 0
                || (flags & libc::IFF_RUNNING) == 0
                || (flags & libc::IFF_LOOPBACK) != 0
            {
                continue;
            }
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            // SAFETY: `ifa_name` 为内核返回的以 NUL 结尾的接口名 C 字符串。
            let Ok(name_str) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
                continue;
            };
            let name = name_str.trim();
            if name.is_empty() {
                continue;
            }

            if let Some(mfd) = media_fd {
                let inactive = *inactive_cache
                    .entry(name.to_string())
                    .or_insert_with(|| is_media_inactive(mfd, name));
                if inactive {
                    continue;
                }
            }

            // SAFETY: `ifa_addr` 非空，按未对齐安全值拷贝读取 `sa_family` 与 `sa_len`。
            let sa = unsafe { ptr::read_unaligned(ifa.ifa_addr) };
            let family = i32::from(sa.sa_family);
            let sa_len = usize::from(sa.sa_len);
            let mut v4_opt: Option<Ipv4Addr> = None;
            let mut v6_opt: Option<(u8, Ipv6Addr)> = None;

            if family == libc::AF_INET {
                if sa_len < mem::size_of::<libc::sockaddr_in>() {
                    continue;
                }
                // SAFETY: `sa_family == AF_INET` 且 `sa_len >= size_of::<sockaddr_in>()`，按未对齐安全值拷贝。
                let sin = unsafe { ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                v4_opt = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            } else if family == libc::AF_INET6 {
                if sa_len < mem::size_of::<libc::sockaddr_in6>() {
                    continue;
                }
                // SAFETY: `sa_family == AF_INET6` 且 `sa_len >= size_of::<sockaddr_in6>()`，按未对齐安全值拷贝。
                let sin6 =
                    unsafe { ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                let v6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                if !is_global_unicast_ipv6(v6) && !is_ula_ipv6(v6) {
                    continue;
                }
                let flags6 = fd6.and_then(|s6| query_ipv6_addr_flags(s6, name, sin6));
                let Some(rank) = classify_darwin_ipv6_flags(flags6) else {
                    continue;
                };
                v6_opt = Some((rank, v6));
            } else {
                continue;
            }

            // SAFETY: `ifa_name` 为有效 NUL 结尾 C 字符串，`if_nametoindex` 失败返回 0。
            let if_index = match unsafe { libc::if_nametoindex(ifa.ifa_name) } {
                0 => None,
                n => Some(n),
            };

            let pos = if let Some(&existing) = idx_by_name.get(name) {
                existing
            } else {
                let p = out.len();
                out.push(RawNetworkInterface {
                    name: name.to_string(),
                    index: if_index,
                    ipv4s: Vec::new(),
                    global_ipv6s: Vec::new(),
                    kind_hint: None,
                });
                ranked_v6s.push(Vec::new());
                idx_by_name.insert(name.to_string(), p);
                p
            };

            let entry = &mut out[pos];
            if entry.index.is_none() {
                entry.index = if_index;
            }
            if let Some(v4) = v4_opt {
                if !entry.ipv4s.contains(&v4) {
                    entry.ipv4s.push(v4);
                }
            }
            if let Some(ranked_v6) = v6_opt {
                ranked_v6s[pos].push(ranked_v6);
            }
        }

        for (entry, v6_list) in out.iter_mut().zip(ranked_v6s.iter()) {
            entry.global_ipv6s = sort_and_dedup_ranked_v6s(v6_list);
        }

        out
    }
}

/// 枚举当前 macOS 活跃非回环网卡（含非零 `ifIndex` 与单播 IPv4/IPv6）。
pub(crate) fn discover_macos_interfaces() -> Vec<RawNetworkInterface> {
    #[cfg(target_os = "macos")]
    {
        imp::discover_macos_interfaces()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// 幂等向 `rc-client-core` 注册 macOS 原生 `getifaddrs` 网卡发现钩子。
pub(crate) fn register() {
    let _ = rc_client_core::platform::register_interface_discoverer(Arc::new(
        discover_macos_interfaces,
    ));
}

#[cfg(all(test, target_os = "macos"))]
#[path = "net_iface_macos_tests.rs"]
mod tests;
