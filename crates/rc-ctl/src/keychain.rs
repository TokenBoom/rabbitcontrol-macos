//! macOS 登录钥匙串凭据存储后端（服务名 `com.rabbitcontrol.rcctl`，`WhenUnlockedThisDeviceOnly`）。

use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::CredentialSlot;

/// `rcctl` 专属 macOS 钥匙串服务名（与桌面端 W3 终端解锁槽位完全隔离）。
pub const RCCTL_KEYCHAIN_SERVICE: &str = "com.rabbitcontrol.rcctl";

fn account_key(device_key: &str, slot: CredentialSlot) -> Result<String, CtlError> {
    let trimmed = device_key.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed.chars().any(|c| c == '\0' || c.is_control())
    {
        return Err(CtlError::new(
            CtlErrorCode::InvalidArgs,
            "钥匙串设备标识无效",
        ));
    }
    Ok(format!("{trimmed}:{}", slot.key_suffix()))
}

/// 从 macOS 登录钥匙串读取指定设备与槽位的凭据。
pub fn get_secret(device_key: &str, slot: CredentialSlot) -> Result<Option<String>, CtlError> {
    let account = account_key(device_key, slot)?;
    rc_capture_macos::keychain_load_generic_password(RCCTL_KEYCHAIN_SERVICE, &account)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 向 macOS 登录钥匙串写入或更新指定设备与槽位的凭据。
pub fn set_secret(device_key: &str, slot: CredentialSlot, secret: &str) -> Result<(), CtlError> {
    let account = account_key(device_key, slot)?;
    rc_capture_macos::keychain_save_generic_password(RCCTL_KEYCHAIN_SERVICE, &account, secret)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 从 macOS 登录钥匙串删除指定设备与槽位的凭据（不存在视为成功）。
pub fn delete_secret(device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
    let account = account_key(device_key, slot)?;
    rc_capture_macos::keychain_delete_generic_password(RCCTL_KEYCHAIN_SERVICE, &account)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}
