//! macOS 系统硬件信息、系统代理与主网卡 MAC 解析纯函数。

use std::collections::HashMap;

use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};

#[cfg(target_os = "macos")]
use rc_client_core::platform::DeviceHardwareInfo;

#[cfg(target_os = "macos")]
fn run_stdout_trimmed(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_primary_mac_address() -> Option<String> {
    let default_if = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_default_route_interface(&String::from_utf8_lossy(&o.stdout)));

    if let Some(ref iface) = default_if {
        if let Some(out) = run_stdout_trimmed("/usr/sbin/networksetup", &["-getmacaddress", iface])
        {
            if let Some(mac) = parse_networksetup_mac_output(&out) {
                return Some(mac);
            }
        }
        if let Some(out) = run_stdout_trimmed("/sbin/ifconfig", &[iface]) {
            if let Some(mac) = parse_ifconfig_mac(&out) {
                return Some(mac);
            }
        }
    }

    if let Some(ports_out) =
        run_stdout_trimmed("/usr/sbin/networksetup", &["-listallhardwareports"])
    {
        if let Some(mac) = parse_networksetup_hardware_ports_mac(&ports_out, default_if.as_deref())
        {
            return Some(mac);
        }
    }

    let all_out = run_stdout_trimmed("/sbin/ifconfig", &["-a"])?;
    parse_ifconfig_all_primary_mac(&all_out, default_if.as_deref())
}

#[cfg(target_os = "macos")]
pub(crate) fn collect_macos_device_hardware_info() -> DeviceHardwareInfo {
    let cpu_model = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "machdep.cpu.brand_string"])
        .map(|s| parse_sysctl_cpu_brand(&s))
        .unwrap_or_default();
    let total_memory_mb = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "hw.memsize"])
        .map(|s| parse_sysctl_memsize_mb(&s))
        .unwrap_or(0);
    let os_version = run_stdout_trimmed("/usr/bin/sw_vers", &["-productVersion"])
        .map(|s| parse_sw_vers_product_version(&s))
        .unwrap_or_default();
    let profiler_json = run_stdout_trimmed(
        "/usr/sbin/system_profiler",
        &["SPDisplaysDataType", "-json"],
    );
    let gpu_model = resolve_macos_gpu_model(profiler_json.as_deref(), &cpu_model);
    let mac_address = resolve_primary_mac_address().unwrap_or_default();

    DeviceHardwareInfo {
        cpu_model,
        mac_address,
        total_memory_mb,
        os_version,
        gpu_model,
    }
    .sanitized()
}

/// 返回 macOS 硬件探测缓存指纹 `(gpu_id, driver_version)`（`OnceLock` 缓存静态机型与 OS Build，
/// 驱动与 VideoToolbox 能力严格随 macOS Build 升级自动失效旧缓存）。
#[cfg(target_os = "macos")]
pub(crate) fn macos_hardware_cache_fingerprint() -> (String, String) {
    static STATIC_BASE: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    STATIC_BASE
        .get_or_init(|| {
            let model = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "hw.model"])
                .map(|s| parse_sysctl_cpu_brand(&s))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "macos-unknown".to_string());
            let gpu_id = format!("{model}-{}", std::env::consts::ARCH);

            let os_build = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "kern.osversion"])
                .map(|s| parse_sysctl_cpu_brand(&s))
                .filter(|s| !s.is_empty());
            let os_release = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "kern.osrelease"])
                .map(|s| parse_sysctl_cpu_brand(&s))
                .filter(|s| !s.is_empty());
            let driver = match (os_build, os_release) {
                (Some(b), Some(r)) => format!("{b}-{r}"),
                (Some(b), None) => b,
                (None, Some(r)) => r,
                (None, None) => std::env::consts::OS.to_string(),
            };
            (gpu_id, driver)
        })
        .clone()
}

/// 清洗并解析 `sysctl -n machdep.cpu.brand_string` 输出的 CPU 型号字符串。
pub fn parse_sysctl_cpu_brand(output: &str) -> String {
    output
        .chars()
        .filter(|&ch| !ch.is_control() && ch != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// 解析 `sysctl -n hw.memsize` 输出的字节数并换算为 MiB（除以 `1048576`）。
pub fn parse_sysctl_memsize_mb(output: &str) -> u64 {
    output
        .trim()
        .parse::<u64>()
        .ok()
        .map(|bytes| bytes / 1_048_576)
        .unwrap_or(0)
}

/// 清洗并解析 `sw_vers -productVersion` 输出的 macOS 版本号（如 `"27.2"` / `"15.3"`）。
pub fn parse_sw_vers_product_version(output: &str) -> String {
    output
        .chars()
        .filter(|&ch| !ch.is_control() && ch != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// 解析 `system_profiler SPDisplaysDataType -json` 输出中的 GPU Chipset Model（优先 `sppci_model`，回退 `_name`）。
pub fn parse_system_profiler_gpu_model(json_output: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(json_output).ok()?;
    let displays = val.get("SPDisplaysDataType")?.as_array()?;
    let mut models: Vec<String> = Vec::new();

    for entry in displays {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if let Some(dev_type) = obj.get("sppci_device_type").and_then(|v| v.as_str()) {
            if dev_type != "spdisplays_gpu" {
                continue;
            }
        }
        let raw_model = obj
            .get("sppci_model")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("_name").and_then(|v| v.as_str()));
        if let Some(model) = raw_model {
            let cleaned = parse_sysctl_cpu_brand(model);
            if !cleaned.is_empty() && !models.contains(&cleaned) {
                models.push(cleaned);
            }
        }
    }

    if models.is_empty() {
        None
    } else {
        Some(models.join(" / "))
    }
}

/// 结合 `system_profiler` JSON 与 CPU 型号推导 macOS 显卡型号：
/// 优先采用 `system_profiler` 提取的 Chipset Model；失败时仅对 Apple Silicon（统一内存 GPU）回落至 `cpu_model`，其余返回空串。
pub fn resolve_macos_gpu_model(profiler_json: Option<&str>, cpu_model: &str) -> String {
    if let Some(gpu) = profiler_json.and_then(parse_system_profiler_gpu_model) {
        return gpu;
    }
    let trimmed_cpu = parse_sysctl_cpu_brand(cpu_model);
    if trimmed_cpu.to_ascii_lowercase().starts_with("apple ") {
        return trimmed_cpu;
    }
    String::new()
}

/// 解析 macOS `scutil --proxy` 标准输出中的系统代理设置。
///
/// 仅提取顶层字典中已启用的代理项，按 `SOCKS5` → `HTTPS (HTTP CONNECT)` → `HTTP` 优先级返回首个
/// 经 [`ProxyConfig::validate`] 校验合法的代理端点；未启用或解析失败时返回 `None`，交由核心层环境变量兜底。
pub fn parse_scutil_proxy_output(output: &str) -> Option<ProxyConfig> {
    let mut top_level: HashMap<&str, &str> = HashMap::new();
    let mut brace_depth: usize = 0;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "}" {
            brace_depth = brace_depth.saturating_sub(1);
            continue;
        }
        if line.ends_with('{') {
            brace_depth = brace_depth.saturating_add(1);
            continue;
        }
        if brace_depth == 1 {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if !key.is_empty() {
                    top_level.insert(key, val);
                }
            }
        }
    }

    let candidates: [(&str, &str, &str, ProxyProtocol); 3] = [
        (
            "SOCKSEnable",
            "SOCKSProxy",
            "SOCKSPort",
            ProxyProtocol::Socks5,
        ),
        (
            "HTTPSEnable",
            "HTTPSProxy",
            "HTTPSPort",
            ProxyProtocol::Http,
        ),
        ("HTTPEnable", "HTTPProxy", "HTTPPort", ProxyProtocol::Http),
    ];

    for (enable_key, host_key, port_key, protocol) in candidates {
        let enabled = top_level
            .get(enable_key)
            .is_some_and(|v| v.trim() == "1" || v.eq_ignore_ascii_case("true"));
        if !enabled {
            continue;
        }
        let Some(raw_host) = top_level.get(host_key).map(|v| v.trim()) else {
            continue;
        };
        let Some(raw_port) = top_level.get(port_key).map(|v| v.trim()) else {
            continue;
        };
        let Ok(port) = raw_port.parse::<u16>() else {
            continue;
        };
        if raw_host.is_empty() || port == 0 {
            continue;
        }
        let cfg = ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(protocol),
            host: raw_host.to_string(),
            port,
            username: None,
            password: None,
        };
        if cfg.validate().is_ok() {
            return Some(cfg);
        }
    }

    None
}

/// 校验 macOS 网络接口名是否安全（防命令行标志注入与非法字符）。
fn is_valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// 解析 macOS `route -n get default` 输出中的默认路由网络接口名（如 `"en0"`）。
pub fn parse_default_route_interface(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("interface:") {
            let iface = rest.trim();
            if is_valid_interface_name(iface) {
                return Some(iface.to_string());
            }
        }
    }
    None
}

/// 判断 MAC 地址是否为 macOS 26/27 非特权 `ifconfig` 返回的 Wi-Fi 隐私保护占位假 MAC（`02:00:00:00:00:00`）。
///
/// 仅精确拦截 `02:00:00:00:00:00` / `02-00-00-00-00-00`（不依赖 `normalize_mac_addr`，避免新版 `core` 拦截后出现逻辑互斥），
/// 放行其他合法单播 MAC（如 `02:11:22:33:44:55`）。
pub fn is_placeholder_mac(mac: &str) -> bool {
    let trimmed = mac.trim();
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('-') {
        '-'
    } else {
        return false;
    };
    let mut parts = trimmed.split(sep);
    let mut bytes = [0u8; 6];
    for slot in &mut bytes {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(val) = u8::from_str_radix(part, 16) else {
            return false;
        };
        *slot = val;
    }
    parts.next().is_none() && bytes == [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// 解析 `/usr/sbin/networksetup -getmacaddress <iface>` 输出中的合法非占位单播 MAC 地址
/// （如 `Ethernet Address: f8:4d:89:81:29:c0 (Device: en0)`），归一化为小写 `aa:bb:cc:dd:ee:ff`。
pub fn parse_networksetup_mac_output(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("Ethernet Address") {
            continue;
        }
        let Some(raw_mac) = rest.split_whitespace().next() else {
            continue;
        };
        if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
            if !is_placeholder_mac(&norm) {
                return Some(norm);
            }
        }
    }
    None
}

/// 解析 `/usr/sbin/networksetup -listallhardwareports` 输出中的合法非占位单播 MAC 地址：
/// 1. 优先匹配 `preferred_if`（默认路由接口，如 `en0`）；
/// 2. 否则按最小序号 `en<N>` 顺序返回首个合法非占位单播 MAC。
pub fn parse_networksetup_hardware_ports_mac(
    output: &str,
    preferred_if: Option<&str>,
) -> Option<String> {
    struct PortEntry {
        name: String,
        mac: String,
    }

    let mut entries: Vec<PortEntry> = Vec::new();
    let mut cur_device: Option<String> = None;
    let mut cur_mac: Option<String> = None;

    let flush =
        |entries: &mut Vec<PortEntry>, device: &mut Option<String>, mac: &mut Option<String>| {
            if let (Some(name), Some(addr)) = (device.take(), mac.take()) {
                entries.push(PortEntry { name, mac: addr });
            } else {
                *device = None;
                *mac = None;
            }
        };

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("VLAN Configurations") {
            flush(&mut entries, &mut cur_device, &mut cur_mac);
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key_trimmed = key.trim();
        if key_trimmed.eq_ignore_ascii_case("Hardware Port") {
            flush(&mut entries, &mut cur_device, &mut cur_mac);
        } else if key_trimmed.eq_ignore_ascii_case("Device") {
            let iface = rest.trim();
            if is_valid_interface_name(iface) {
                cur_device = Some(iface.to_string());
            }
        } else if key_trimmed.eq_ignore_ascii_case("Ethernet Address") {
            if let Some(raw_mac) = rest.split_whitespace().next() {
                if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
                    if !is_placeholder_mac(&norm) {
                        cur_mac = Some(norm);
                    }
                }
            }
        }
    }
    flush(&mut entries, &mut cur_device, &mut cur_mac);

    if let Some(pref) = preferred_if {
        if let Some(hit) = entries.iter().find(|e| e.name == pref) {
            return Some(hit.mac.clone());
        }
    }

    let mut en_candidates: Vec<(u32, &str)> = entries
        .iter()
        .filter_map(|e| {
            let idx = parse_en_interface_index(&e.name)?;
            Some((idx, e.mac.as_str()))
        })
        .collect();
    en_candidates.sort_by_key(|&(idx, _)| idx);
    en_candidates.first().map(|&(_, mac)| mac.to_string())
}

/// 解析单个接口 `ifconfig <iface>` 输出中的合法单播 MAC 地址并经核心层归一化为小写 `aa:bb:cc:dd:ee:ff`。
///
/// 自动过滤 macOS 26/27 非特权 `ifconfig` 返回的隐私打码占位 MAC（`02:00:00:00:00:00`）。
pub fn parse_ifconfig_mac(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if key == "ether" || key == "lladdr" {
            if let Some(raw_mac) = parts.next() {
                if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
                    if !is_placeholder_mac(&norm) {
                        return Some(norm);
                    }
                }
            }
        }
    }
    None
}

/// 解析物理以太网/Wi-Fi 接口名 `en<N>` 的数字序号，用于回退选择主网卡。
fn parse_en_interface_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("en")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

/// 从 `ifconfig -a` 全量输出中提取主网卡合法单播 MAC 地址：
/// 1. 优先采用 `preferred_if`（默认路由接口，如 `en0`）上的合法单播 MAC；
/// 2. 若默认路由为无以太网 MAC 的隧道接口（如 VPN `utun*`），回退至 `status: active` 的最小序号 `en<N>`；
/// 3. 仍无匹配时回退至任意带合法单播 MAC 的最小序号 `en<N>`（排除 `lo*`/`awdl*`/`llw*`/`utun*` 等虚拟接口）。
pub fn parse_ifconfig_all_primary_mac(output: &str, preferred_if: Option<&str>) -> Option<String> {
    struct IfaceEntry {
        name: String,
        mac: String,
        active: bool,
    }

    let mut entries: Vec<IfaceEntry> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_mac: Option<String> = None;
    let mut cur_active = false;

    let flush = |entries: &mut Vec<IfaceEntry>,
                 name: &mut Option<String>,
                 mac: &mut Option<String>,
                 active: &mut bool| {
        if let (Some(n), Some(m)) = (name.take(), mac.take()) {
            entries.push(IfaceEntry {
                name: n,
                mac: m,
                active: *active,
            });
        } else {
            *name = None;
            *mac = None;
        }
        *active = false;
    };

    for raw_line in output.lines() {
        let is_header = !raw_line.starts_with(char::is_whitespace) && raw_line.contains(':');
        if is_header {
            flush(&mut entries, &mut cur_name, &mut cur_mac, &mut cur_active);
            if let Some((ifname, _)) = raw_line.split_once(':') {
                let trimmed = ifname.trim();
                if is_valid_interface_name(trimmed) {
                    cur_name = Some(trimmed.to_string());
                }
            }
            continue;
        }
        if cur_name.is_none() {
            continue;
        }
        let trimmed = raw_line.trim();
        if cur_mac.is_none() {
            if let Some(mac) = parse_ifconfig_mac(trimmed) {
                cur_mac = Some(mac);
            }
        }
        if let Some(status_val) = trimmed.strip_prefix("status:") {
            if status_val.trim().eq_ignore_ascii_case("active") {
                cur_active = true;
            }
        }
    }
    flush(&mut entries, &mut cur_name, &mut cur_mac, &mut cur_active);

    if let Some(pref) = preferred_if {
        if let Some(hit) = entries.iter().find(|e| e.name == pref) {
            return Some(hit.mac.clone());
        }
    }

    let mut en_candidates: Vec<(u32, bool, &str)> = entries
        .iter()
        .filter_map(|e| {
            let idx = parse_en_interface_index(&e.name)?;
            Some((idx, e.active, e.mac.as_str()))
        })
        .collect();
    en_candidates.sort_by_key(|&(idx, active, _)| (!active, idx));
    en_candidates.first().map(|&(_, _, mac)| mac.to_string())
}
