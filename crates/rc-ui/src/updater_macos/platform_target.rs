//! 跨平台远程更新目标系统归一化、GitHub Releases 仓库映射与安装包匹配器。

use crate::updater::{normalize_arch, select_asset_for_target, ReleaseAsset, ReleaseInfo};

/// GitHub Windows 客户端最新 Release API 地址。
pub const WINDOWS_GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/TokenBoom/rabbitcontrol-win/releases/latest";

/// 支持通过 macOS 主控端执行检查更新与远程升级的目标操作系统。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateTargetPlatform {
    /// macOS（`TokenBoom/rabbitcontrol-macos`，`.dmg` 安装包）。
    Macos,
    /// Windows（`TokenBoom/rabbitcontrol-win`，`.exe` 安装程序）。
    Windows,
}

impl UpdateTargetPlatform {
    /// 将系统标识字符串归一化为支持的远程更新目标平台（非桌面端或未知系统返回 `None`）。
    pub fn from_os(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" => Some(Self::Macos),
            "windows" | "win" | "win32" => Some(Self::Windows),
            _ => None,
        }
    }

    /// 解析可选目标平台参数：`None` 或空串默认本机 `Macos`，其余不支持平台 fail-closed 返回错误。
    pub fn from_optional_os(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Macos),
            Some(os) => {
                Self::from_os(os).ok_or_else(|| format!("暂不支持检查或远程更新 {os} 平台设备"))
            }
        }
    }

    /// 返回该平台对应的 GitHub Releases `/releases/latest` API 地址。
    pub const fn latest_release_api_url(self) -> &'static str {
        match self {
            Self::Macos => super::GITHUB_LATEST_RELEASE_URL,
            Self::Windows => WINDOWS_GITHUB_LATEST_RELEASE_URL,
        }
    }

    /// 返回缺失 `SHA256SUMS.txt` 条目时需要回退拉取 `.sha256` sidecar 的安装包扩展名。
    pub const fn sidecar_asset_extension(self) -> &'static str {
        match self {
            Self::Macos => ".dmg",
            Self::Windows => ".exe",
        }
    }

    /// 面向用户报错/日志展示的平台名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Macos => "macOS",
            Self::Windows => "Windows",
        }
    }
}

fn is_arm64_asset_name(lower_name: &str) -> bool {
    lower_name.contains("arm64") || lower_name.contains("aarch64")
}

/// 为指定目标平台与 CPU 架构挑选远程自动更新安装包（Windows 严格仅匹配可静默安装的 `.exe`，绝不回退 `.zip`）。
pub fn select_asset_for_platform(
    release: &ReleaseInfo,
    platform: UpdateTargetPlatform,
    arch: &str,
) -> Option<ReleaseAsset> {
    match platform {
        UpdateTargetPlatform::Macos => select_asset_for_target(release, "macos", arch),
        UpdateTargetPlatform::Windows => {
            let norm_arch = normalize_arch(arch);
            if norm_arch == "x86_64" {
                let exact_v = format!("rabbitcontrol-win-v{}-setup.exe", release.version);
                let exact_plain = format!("rabbitcontrol-win-{}-setup.exe", release.version);
                if let Some(a) = release.assets.iter().find(|a| {
                    a.name.eq_ignore_ascii_case(&exact_v)
                        || a.name.eq_ignore_ascii_case(&exact_plain)
                }) {
                    return Some(a.clone());
                }
                if let Some(a) = release.assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.starts_with("rabbitcontrol-win")
                        && lower.ends_with(".exe")
                        && !is_arm64_asset_name(&lower)
                }) {
                    return Some(a.clone());
                }
                return release
                    .assets
                    .iter()
                    .find(|a| {
                        let lower = a.name.to_ascii_lowercase();
                        lower.ends_with(".exe") && !is_arm64_asset_name(&lower)
                    })
                    .cloned();
            }
            if norm_arch == "arm64" {
                if let Some(a) = release.assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.starts_with("rabbitcontrol-win")
                        && lower.ends_with(".exe")
                        && is_arm64_asset_name(&lower)
                }) {
                    return Some(a.clone());
                }
                return release
                    .assets
                    .iter()
                    .find(|a| {
                        let lower = a.name.to_ascii_lowercase();
                        lower.ends_with(".exe") && is_arm64_asset_name(&lower)
                    })
                    .cloned();
            }
            None
        }
    }
}
