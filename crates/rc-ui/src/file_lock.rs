//! 跨进程配置文件锁 fail-closed 辅助模块（零 `unsafe`）。
//!
//! 统一封装 [`crate::config_paths::acquire_file_lock`]，防止写路径在抢锁超时（返回 `None`）时
//! 静默退化为无锁 `load -> modify -> save` 覆写并发进程的更新。

use std::path::Path;
use std::time::Duration;

use crate::config_paths::{self, FileLockGuard};

/// 在限定 `timeout` 内获取 `path` 对应的跨进程排他文件锁；超时 fail-closed 返回中文错误提示。
pub fn acquire_file_lock_or_err(path: &Path, timeout: Duration) -> Result<FileLockGuard, String> {
    config_paths::acquire_file_lock(path, timeout)
        .ok_or_else(|| "配置文件正被其他进程占用，请稍后重试".to_string())
}

#[cfg(test)]
#[path = "file_lock_tests.rs"]
mod tests;
