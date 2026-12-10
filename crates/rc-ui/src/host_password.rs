//! 被控端自定义访问验证码强度校验与历史配置 fail-closed 归一化模块。
//!
//! 统一收口桌面端单机托管、代理 IPC、`rc-host-agent` 后台服务以及安全设置补丁的自定义验证码校验规则，
//! 并为磁盘 `prefs.json` 中的历史不合规弱口令提供 fail-closed 回退判定（绝不在日志或返回值中回显明文）。

/// 被控端自定义访问验证码允许的最短长度（与随机 8 位临时码基线对齐）。
pub const MIN_CUSTOM_HOST_PASSWORD_LEN: usize = 8;

/// 被控端自定义访问验证码允许的最长长度。
pub const MAX_CUSTOM_HOST_PASSWORD_LEN: usize = 64;

/// 从磁盘配置加载被控端自定义验证码后的归一化结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedHostPassword {
    /// 未配置自定义密码：使用随机 8 位临时验证码（`LoginWindow` 下禁外部临时码协助）。
    TempCode,
    /// 显式保存空串 `""`：关闭密码（仅机主交互审批；`LoginWindow` 下禁无密码外部协助）。
    Passwordless,
    /// 合规的固定自定义验证码（8..=64 位可打印非空白 ASCII）。
    Custom(String),
    /// 历史配置存在不合规弱口令：fail-closed 回退至随机 8 位临时验证码（附脱敏原因，绝不含明文）。
    RejectedFallback(&'static str),
}

/// 校验非空自定义验证码是否满足字符集与长度要求（与前端 JS 校验严格同序）。
fn validate_non_empty_custom_host_password(s: &str) -> Result<(), &'static str> {
    if s.chars().any(|c| c.is_control() || c == '\0') {
        return Err("自定义验证码不能包含控制字符");
    }
    if s.chars().any(char::is_whitespace) {
        return Err("自定义验证码不能包含空格或空白字符");
    }
    if s.chars().any(|c| !c.is_ascii_graphic()) {
        return Err("自定义验证码仅支持英文字母、数字及常用英文符号");
    }
    let len = s.chars().count();
    if len < MIN_CUSTOM_HOST_PASSWORD_LEN {
        return Err("自定义验证码长度至少为 8 个字符");
    }
    if len > MAX_CUSTOM_HOST_PASSWORD_LEN {
        return Err("自定义验证码长度不能超过 64 个字符");
    }
    Ok(())
}

/// 校验用户提交的被控端自定义访问验证码。
///
/// - `None` 或 `Some("")` 显式表示「关闭密码（仅机主交互审批）」，返回 `Ok(None)`；
/// - 任何非空值（包括纯空格）均按「控制字符 → 空白字符 → 可打印 ASCII → `8..=64` 长度」顺序校验，
///   通过返回 `Ok(Some(pw))`，否则返回用户可读的中文错误提示（绝不含输入明文）。
pub fn validate_custom_host_password(raw: Option<String>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => {
            validate_non_empty_custom_host_password(&s).map_err(str::to_string)?;
            Ok(Some(s))
        }
    }
}

/// 对从磁盘 `prefs.json` 读取的历史 `custom_host_password` 做 fail-closed 归一化。
///
/// - `None` → [`LoadedHostPassword::TempCode`]；
/// - `Some("")` → [`LoadedHostPassword::Passwordless`]；
/// - `Some(valid)` → [`LoadedHostPassword::Custom`]；
/// - 任何历史短口令、空白串或非法字符 → [`LoadedHostPassword::RejectedFallback`]（由调用方回退随机 8 位临时码）。
pub fn sanitize_loaded_custom_host_password(loaded: Option<&str>) -> LoadedHostPassword {
    match loaded {
        None => LoadedHostPassword::TempCode,
        Some("") => LoadedHostPassword::Passwordless,
        Some(s) => match validate_non_empty_custom_host_password(s) {
            Ok(()) => LoadedHostPassword::Custom(s.to_string()),
            Err(reason) => LoadedHostPassword::RejectedFallback(reason),
        },
    }
}

#[cfg(test)]
#[path = "host_password_tests.rs"]
mod tests;
