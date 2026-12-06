//! `--dock-proxy` 独立子进程入口与双保险防孤儿看门狗（`kqueue(EVFILT_PROC, NOTE_EXIT)` + UDS EOF）。
//!
//! 供 `crates/rc-ui/src/main.rs` **最首行**调用：
//! - 若命令行不包含 `--dock-proxy`，[`try_run_dock_proxy_from_args`] 立即返回 `None`，零副作用进入正常 Tauri GUI 路径；
//! - 若包含 `--dock-proxy`，则完全跳过 Tauri/WebView，以纯原生 `NSApplication(.regular)` 形态运行，
//!   同时启动后台轻量 `kqueue` 线程监听 `--parent-pid` 退出事件：即便父进程被 `SIGKILL` 或系统关机，
//!   子进程也能在 `< 5ms` 内优雅退出并自删自身临时 `.app` 槽位目录（红队 M-P0-1）。

use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::ipc::{set_fd_cloexec, RC_DOCK_PROXY_AUTH_TOKEN_ENV};
use crate::manager::default_dock_proxies_cache_root;

/// 代理子进程解析后的启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyLaunchArgs {
    /// 父进程 UDS 路径。
    pub socket_path: PathBuf,
    /// 所属远端应用唯一标识键。
    pub app_key: String,
    /// 应用本地化展示名称（用于菜单栏与默认窗标题）。
    pub app_name: String,
    /// 启动代际号。
    pub generation: u64,
    /// 父进程 PID（用于 `kqueue(EVFILT_PROC, NOTE_EXIT)` 防孤儿监控）。
    pub parent_pid: i32,
    /// 父进程启动期可执行文件 SHA-256 指纹（用于 UDS `Hello` 防版本撕裂校验）。
    pub parent_exe_sha256: String,
    /// 父进程经环境变量 `RC_DOCK_PROXY_AUTH_TOKEN` 下发的 256-bit 随机认证令牌（绝不走 CLI `argv`）。
    pub auth_token: Option<String>,
    /// 自身临时 `.app` 槽位目录（退出时安全自清理）。
    pub wrapper_dir: Option<PathBuf>,
    /// 合成品牌角标 PNG 路径（用于设置 `NSApp.applicationIconImage`）。
    pub icon_path: Option<PathBuf>,
}

/// 解析进程参数：不含 `--dock-proxy` 时返回 `None`；含 `--dock-proxy` 时校验必填参数并返回 `Some(Result)`。
pub fn parse_proxy_args<I, S>(args: I) -> Option<Result<ProxyLaunchArgs, String>>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let items: Vec<String> = args.into_iter().map(Into::into).collect();
    if !items.iter().any(|a| a == "--dock-proxy") {
        return None;
    }

    let mut socket_path: Option<PathBuf> = None;
    let mut app_key: Option<String> = None;
    let mut app_name: Option<String> = None;
    let mut generation: u64 = 0;
    let mut parent_pid: Option<i32> = None;
    let mut parent_exe_sha256: Option<String> = None;
    let mut wrapper_dir: Option<PathBuf> = None;
    let mut icon_path: Option<PathBuf> = None;

    let mut idx = 0usize;
    while idx < items.len() {
        let key = items[idx].as_str();
        let next_val = |i: usize| -> Result<&str, String> {
            items
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {key}"))
        };
        match key {
            "--socket" => match next_val(idx) {
                Ok(v) => {
                    socket_path = Some(PathBuf::from(v));
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            "--app-key" => match next_val(idx) {
                Ok(v) => {
                    app_key = Some(v.to_string());
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            "--app-name" => match next_val(idx) {
                Ok(v) => {
                    app_name = Some(v.to_string());
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            "--generation" => match next_val(idx) {
                Ok(v) => match v.parse::<u64>() {
                    Ok(g) => {
                        generation = g;
                        idx += 2;
                    }
                    Err(e) => return Some(Err(format!("invalid --generation: {e}"))),
                },
                Err(e) => return Some(Err(e)),
            },
            "--parent-pid" => match next_val(idx) {
                Ok(v) => match v.parse::<i32>() {
                    Ok(pid) if pid > 0 => {
                        parent_pid = Some(pid);
                        idx += 2;
                    }
                    _ => return Some(Err("invalid --parent-pid".to_string())),
                },
                Err(e) => return Some(Err(e)),
            },
            "--parent-sha256" => match next_val(idx) {
                Ok(v) => {
                    parent_exe_sha256 = Some(v.to_string());
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            "--wrapper-dir" => match next_val(idx) {
                Ok(v) => {
                    wrapper_dir = Some(PathBuf::from(v));
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            "--icon-path" => match next_val(idx) {
                Ok(v) => {
                    icon_path = Some(PathBuf::from(v));
                    idx += 2;
                }
                Err(e) => return Some(Err(e)),
            },
            _ => idx += 1,
        }
    }

    let socket_path = match socket_path {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Some(Err("missing required --socket".to_string())),
    };
    let app_key = match app_key {
        Some(k) if !k.is_empty() => k,
        _ => return Some(Err("missing required --app-key".to_string())),
    };
    let parent_pid = match parent_pid {
        Some(pid) => pid,
        None => return Some(Err("missing required --parent-pid".to_string())),
    };
    let parent_exe_sha256 = match parent_exe_sha256 {
        Some(s) if !s.is_empty() => s,
        _ => return Some(Err("missing required --parent-sha256".to_string())),
    };

    let auth_token = std::env::var(RC_DOCK_PROXY_AUTH_TOKEN_ENV)
        .ok()
        .filter(|s| !s.is_empty());

    Some(Ok(ProxyLaunchArgs {
        socket_path,
        app_key: app_key.clone(),
        app_name: app_name.filter(|s| !s.is_empty()).unwrap_or(app_key),
        generation,
        parent_pid,
        parent_exe_sha256,
        auth_token,
        wrapper_dir,
        icon_path,
    }))
}

fn is_valid_slot_dir_name(name: &str) -> bool {
    name.strip_prefix("slot")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn parent_matches_allowed_dock_proxies_root(canon_parent: &Path) -> bool {
    let default_root = default_dock_proxies_cache_root();
    if let Ok(canon_default) = std::fs::canonicalize(&default_root) {
        if canon_parent == canon_default {
            return true;
        }
    } else if canon_parent == default_root {
        return true;
    }

    if let Ok(canon_tmp) = std::fs::canonicalize(std::env::temp_dir()) {
        if canon_parent.starts_with(&canon_tmp) {
            return true;
        }
    }
    if let Ok(canon_slash_tmp) = std::fs::canonicalize(Path::new("/tmp")) {
        if canon_parent.starts_with(&canon_slash_tmp) {
            return true;
        }
    }
    false
}

/// 安全自清理代理槽位目录：同时满足
/// 1. 目录名为 `slot<digits>` **且** 父目录名为 `DockProxies`；
/// 2. 目标目录本身与父目录均非符号链接；
/// 3. 规范化后的父目录严格匹配默认 `DockProxies` 缓存根或测试临时目录；
///
/// 彻底杜绝异常参数或符号链接误删任意系统/用户路径。
pub fn cleanup_wrapper_dir_safely(dir: &Path) -> bool {
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let Some(parent) = dir.parent() else {
        return false;
    };
    let parent_is_dock_proxies = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == "DockProxies");
    if !(is_valid_slot_dir_name(dir_name) && parent_is_dock_proxies) {
        return false;
    }

    // 校验父目录存在、为真实目录且非符号链接，并校验其规范路径处于允许根下。
    let Ok(parent_meta) = std::fs::symlink_metadata(parent) else {
        return false;
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return false;
    }
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return false;
    };
    if canon_parent.file_name().and_then(|n| n.to_str()) != Some("DockProxies")
        || !parent_matches_allowed_dock_proxies_root(&canon_parent)
    {
        return false;
    }

    let safe_dir = canon_parent.join(dir_name);
    match std::fs::symlink_metadata(&safe_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return false;
            }
            let _ = std::fs::remove_dir_all(&safe_dir);
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// 基于 macOS `kqueue(EVFILT_PROC, NOTE_EXIT)` 的毫秒级父进程退出看门狗。
///
/// 当父进程退出（包括 `SIGKILL` 强杀）或注册时已不存在（`ESRCH`），立即触发回调。
/// `Drop` 时通过 `EVFILT_USER` 干净唤醒并回收后台线程与 `kq` 文件描述符。
pub struct ParentExitWatchdog {
    kq_fd: RawFd,
    stopped: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// 用于主动取消 `kqueue` 阻塞的用户事件标识。
#[cfg(target_os = "macos")]
const KQUEUE_CANCEL_IDENT: usize = 0x5243_5058;

/// 启动 `kqueue(EVFILT_PROC, NOTE_EXIT)` 看门狗线程监听 `parent_pid` 退出。
#[cfg(target_os = "macos")]
pub fn spawn_parent_exit_watchdog<F>(
    parent_pid: i32,
    on_parent_exit: F,
) -> io::Result<ParentExitWatchdog>
where
    F: FnOnce() + Send + 'static,
{
    // SAFETY: `libc::kqueue()` 无前置条件，返回新的内核事件队列 fd 或 -1。
    let kq_fd = unsafe { libc::kqueue() };
    if kq_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(e) = set_fd_cloexec(kq_fd) {
        // SAFETY: `kq_fd >= 0` 为刚刚打开的有效 fd，失败路径立即关闭防泄漏。
        unsafe { libc::close(kq_fd) };
        return Err(e);
    }

    // 注册自定义取消事件（供 Drop 优雅停止看门狗线程）。
    let cancel_reg = libc::kevent {
        ident: KQUEUE_CANCEL_IDENT,
        filter: libc::EVFILT_USER,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq_fd` 有效，`&cancel_reg` 指向 1 个合法的 `kevent` 结构体。
    let rc = unsafe {
        libc::kevent(
            kq_fd,
            &raw const cancel_reg,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        // SAFETY: 关闭刚打开的 `kq_fd`。
        unsafe { libc::close(kq_fd) };
        return Err(err);
    }

    // 注册父进程退出事件 `EVFILT_PROC | NOTE_EXIT`。
    let proc_reg = libc::kevent {
        ident: parent_pid as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq_fd` 有效，`&proc_reg` 指向合法 `kevent`。
    let proc_rc = unsafe {
        libc::kevent(
            kq_fd,
            &raw const proc_reg,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };

    let stopped = Arc::new(AtomicBool::new(false));
    if proc_rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            // 父进程在注册瞬间已经退出：立刻触发回调并返回已完结的看门狗句柄。
            let stopped_clone = Arc::clone(&stopped);
            let handle = match thread::Builder::new()
                .name("rc-dock-kqueue-exit".to_string())
                .spawn(move || {
                    if !stopped_clone.load(Ordering::Acquire) {
                        on_parent_exit();
                    }
                }) {
                Ok(h) => h,
                Err(spawn_err) => {
                    // SAFETY: 线程创建失败，立即关闭 `kq_fd` 防止文件描述符泄漏。
                    unsafe { libc::close(kq_fd) };
                    return Err(spawn_err);
                }
            };
            return Ok(ParentExitWatchdog {
                kq_fd,
                stopped,
                handle: Some(handle),
            });
        }
        // SAFETY: 非 `ESRCH` 错误时关闭 `kq_fd`。
        unsafe { libc::close(kq_fd) };
        return Err(err);
    }

    let stopped_w = Arc::clone(&stopped);
    let handle = match thread::Builder::new()
        .name("rc-dock-kqueue".to_string())
        .spawn(move || {
            let mut out = libc::kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let mut callback = Some(on_parent_exit);
            while !stopped_w.load(Ordering::Acquire) {
                // SAFETY: `kq_fd` 在 `Drop` 中仅于本线程 `join()` 之后才关闭，期间始终有效；
                // `&mut out` 为合法可写 `kevent` 槽位。
                let n = unsafe {
                    libc::kevent(
                        kq_fd,
                        std::ptr::null(),
                        0,
                        &raw mut out,
                        1,
                        std::ptr::null(),
                    )
                };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    continue;
                }
                if out.filter == libc::EVFILT_USER && out.ident == KQUEUE_CANCEL_IDENT {
                    break;
                }
                if out.filter == libc::EVFILT_PROC {
                    if !stopped_w.load(Ordering::Acquire) {
                        if let Some(cb) = callback.take() {
                            cb();
                        }
                    }
                    break;
                }
            }
        }) {
        Ok(h) => h,
        Err(spawn_err) => {
            // SAFETY: 线程创建失败，立即关闭 `kq_fd` 防止文件描述符泄漏。
            unsafe { libc::close(kq_fd) };
            return Err(spawn_err);
        }
    };

    Ok(ParentExitWatchdog {
        kq_fd,
        stopped,
        handle: Some(handle),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn spawn_parent_exit_watchdog<F>(
    _parent_pid: i32,
    _on_parent_exit: F,
) -> io::Result<ParentExitWatchdog>
where
    F: FnOnce() + Send + 'static,
{
    Ok(ParentExitWatchdog {
        kq_fd: -1,
        stopped: Arc::new(AtomicBool::new(false)),
        handle: None,
    })
}

impl ParentExitWatchdog {
    /// 提前停止看门狗线程并释放内核资源。
    pub fn stop(&mut self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(target_os = "macos")]
        if self.kq_fd >= 0 {
            let trigger = libc::kevent {
                ident: KQUEUE_CANCEL_IDENT,
                filter: libc::EVFILT_USER,
                flags: 0,
                fflags: libc::NOTE_TRIGGER,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: `kq_fd` 尚未关闭，向用户事件发 `NOTE_TRIGGER` 唤醒阻塞中的 `kevent`。
            let _ = unsafe {
                libc::kevent(
                    self.kq_fd,
                    &raw const trigger,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if self.kq_fd >= 0 {
            let fd = self.kq_fd;
            self.kq_fd = -1;
            // SAFETY: 工作线程已 `join()` 退出，独占关闭 `kq_fd`。
            unsafe { libc::close(fd) };
        }
    }
}

impl Drop for ParentExitWatchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 供 `rc-ui/src/main.rs` 最首行调用的 `--dock-proxy` 拦截入口。
///
/// - 若当前进程不是 `--dock-proxy` 子进程，直接返回 `None`；
/// - 若是 `--dock-proxy` 子进程，则完整运行纯原生 AppKit 窗口代理直至退出，并返回进程退出码 `Some(code)`。
#[must_use]
pub fn try_run_dock_proxy_from_args() -> Option<i32> {
    let parsed = parse_proxy_args(std::env::args())?;
    let args = match parsed {
        Ok(a) => a,
        Err(msg) => {
            tracing::error!("rc-dock-proxy invalid args: {msg}");
            return Some(2);
        }
    };
    Some(run_dock_proxy_process(args))
}

/// 运行完整 `--dock-proxy` 原生子进程主循环（挂 `kqueue` 看门狗 + UDS IPC + 原生 `NSApplication`）。
pub fn run_dock_proxy_process(args: ProxyLaunchArgs) -> i32 {
    let wrapper_for_watchdog = args.wrapper_dir.clone();
    let wrapper_for_exit = args.wrapper_dir.clone();

    let watchdog = spawn_parent_exit_watchdog(args.parent_pid, move || {
        #[cfg(target_os = "macos")]
        crate::drag_drop_appkit::drag_out_runtime().cleanup_all();
        if let Some(dir) = &wrapper_for_watchdog {
            let _ = cleanup_wrapper_dir_safely(dir);
        }
        crate::proxy_window::request_proxy_app_terminate();
        // 兜底确保即便 AppKit RunLoop 卡在模态追踪中也在极短时间自退，绝不残留孤儿进程。
        thread::sleep(Duration::from_millis(80));
        std::process::exit(0);
    });

    let exit_code = crate::proxy_window::run_proxy_appkit_session(&args);

    drop(watchdog);
    #[cfg(target_os = "macos")]
    crate::drag_drop_appkit::drag_out_runtime().cleanup_all();
    if let Some(dir) = &wrapper_for_exit {
        let _ = cleanup_wrapper_dir_safely(dir);
    }
    exit_code
}

use std::time::Duration;
