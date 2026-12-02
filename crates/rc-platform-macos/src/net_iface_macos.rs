//! macOS 原生网络接口发现适配器（基于 POSIX `getifaddrs` + `if_nametoindex`，零子进程）。
//!
//! 通过 `rc_client_core::platform::register_interface_discoverer` 注入至核心层，
//! 替代 `ifconfig -v` 外部进程调用，直接获取精确 UTF-8 接口名、非零 `ifIndex` 与单播地址。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::sync::Arc;

use rc_client_core::net_iface::RawNetworkInterface;

#[cfg(target_os = "macos")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::ptr;

    use rc_client_core::net_iface::RawNetworkInterface;

    struct IfAddrsGuard(*mut libc::ifaddrs);

    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由成功的 `libc::getifaddrs` 分配，且仅在此释放一次。
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    pub(super) fn discover_macos_interfaces() -> Vec<RawNetworkInterface> {
        let mut head: *mut libc::ifaddrs = ptr::null_mut();
        // SAFETY: 传入有效可写栈指针 `head`，返回值 0 时由 `IfAddrsGuard` 保证释放。
        let rc = unsafe { libc::getifaddrs(&mut head) };
        if rc != 0 || head.is_null() {
            return Vec::new();
        }
        let _guard = IfAddrsGuard(head);

        let mut out: Vec<RawNetworkInterface> = Vec::new();
        let mut idx_by_name: HashMap<String, usize> = HashMap::new();
        let mut cur = head;

        while !cur.is_null() {
            // SAFETY: `cur` 为 `getifaddrs` 链表有效节点，生命周期覆盖本轮循环。
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;

            let flags = ifa.ifa_flags as i32;
            if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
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

            // SAFETY: `ifa_addr` 非空，先读取 `sa_family` 再按地址族强转。
            let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
            let mut v4_opt: Option<Ipv4Addr> = None;
            let mut v6_opt: Option<Ipv6Addr> = None;

            if family == libc::AF_INET {
                // SAFETY: `sa_family == AF_INET`，`ifa_addr` 指向对齐的 `libc::sockaddr_in`。
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                v4_opt = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            } else if family == libc::AF_INET6 {
                // SAFETY: `sa_family == AF_INET6`，`ifa_addr` 指向对齐的 `libc::sockaddr_in6`。
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                v6_opt = Some(Ipv6Addr::from(sin6.sin6_addr.s6_addr));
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
            if let Some(v6) = v6_opt {
                if !entry.global_ipv6s.contains(&v6) {
                    entry.global_ipv6s.push(v6);
                }
            }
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
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn macos_getifaddrs_discoverer_returns_valid_non_loopback_interfaces() {
        let ifaces = discover_macos_interfaces();
        for iface in &ifaces {
            assert!(!iface.name.is_empty());
            assert!(
                iface.index.is_some_and(|n| n > 0),
                "macOS interface {} must carry non-zero ifIndex",
                iface.name
            );
            assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
        }

        register();
        let snap = rc_client_core::net_iface::discover_interfaces();
        for iface in &snap.interfaces {
            assert!(!iface.name.is_empty());
            assert!(iface.index.is_some_and(|n| n > 0));
        }
    }
}
