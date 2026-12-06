//! 真机 macOS `--dock-proxy` 控制端实机点击与键盘输入验收测试。
//!
//! 需先构建 `rc-ui` 并经 `./scripts/macos-dev-run.sh test rc-dock-proxy-macos --test proxy_real_input_macos -- --ignored --nocapture` 运行。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFNumber, CFString, CGPoint, CGRect};
use rc_client_core::display_ctrl::WindowKind;
use rc_dock_proxy_macos::{
    generate_auth_token, DockProxyIpcServer, IpcServerCallbacks, ParentToProxyControl,
    ParentToProxyWindowSpec, ProxyInputPayload, ProxyToParentControl, RC_DOCK_PROXY_AUTH_TOKEN_ENV,
};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
}

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 1 << 20;

struct CfOwned(*const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 为 Create/Copy 规则返回的非空 CoreFoundation 引用，仅释放一次。
            unsafe { CFRelease(self.0) };
        }
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn read_cf_dict_i32(dict_ptr: *const c_void, key: &CFString) -> Option<i32> {
    // SAFETY: `dict_ptr` 为有效 `CFDictionaryRef`，`key` 为合法 `CFString` 引用。
    let val_ptr =
        unsafe { CFDictionaryGetValue(dict_ptr, (key as *const CFString).cast::<c_void>()) };
    if val_ptr.is_null() {
        return None;
    }
    // SAFETY: 先校验 `CFGetTypeID == CFNumberGetTypeID()` 再按 `&CFNumber` 读取。
    if unsafe { CFGetTypeID(val_ptr) != CFNumberGetTypeID() } {
        return None;
    }
    // SAFETY: 已验证类型匹配且字典在当前作用域内存活。
    let num: &CFNumber = unsafe { &*(val_ptr.cast::<CFNumber>()) };
    num.as_i32()
}

fn find_window_bounds_for_pid(target_pid: i32) -> Option<CGRect> {
    // SAFETY: 调用 CoreGraphics 公开 API 查询当前在屏窗口列表，立即交由 `CfOwned` RAII 释放。
    let raw_list = unsafe { CGWindowListCopyWindowInfo(1 | 16, 0) };
    if raw_list.is_null() {
        return None;
    }
    let list = CfOwned(raw_list);
    let key_pid = CFString::from_str("kCGWindowOwnerPID");
    let key_layer = CFString::from_str("kCGWindowLayer");
    let key_bounds = CFString::from_str("kCGWindowBounds");
    // SAFETY: `list.0` 为非空 `CFArrayRef`。
    let count = unsafe { CFArrayGetCount(list.0) };
    for idx in 0..count {
        // SAFETY: `idx` 位于 `0..count` 合法区间。
        let dict_ptr = unsafe { CFArrayGetValueAtIndex(list.0, idx) };
        if dict_ptr.is_null() {
            continue;
        }
        if read_cf_dict_i32(dict_ptr, &key_pid) != Some(target_pid) {
            continue;
        }
        if read_cf_dict_i32(dict_ptr, &key_layer).unwrap_or(0) != 0 {
            continue;
        }
        // SAFETY: `dict_ptr` 与 `key_bounds` 均为合法 CoreFoundation 引用。
        let bounds_ptr = unsafe {
            CFDictionaryGetValue(dict_ptr, (&*key_bounds as *const CFString).cast::<c_void>())
        };
        if bounds_ptr.is_null() {
            continue;
        }
        let mut rect = CGRect::ZERO;
        // SAFETY: `bounds_ptr` 为非空字典指针，`rect` 为有效栈变量。
        if unsafe { CGRectMakeWithDictionaryRepresentation(bounds_ptr, &mut rect) }
            && rect.size.width >= 200.0
            && rect.size.height >= 150.0
        {
            return Some(rect);
        }
    }
    None
}

fn post_click(x: f64, y: f64) {
    let pt = CGPoint::new(x, y);
    // SAFETY: 向 HID 事件流投递标准左键按下事件并立即通过 `CfOwned` 释放事件对象。
    unsafe {
        let _ = CGWarpMouseCursorPosition(pt);
        let down = CGEventCreateMouseEvent(
            std::ptr::null(),
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            pt,
            K_CG_MOUSE_BUTTON_LEFT,
        );
        if !down.is_null() {
            let _guard = CfOwned(down);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
        }
    }
    std::thread::sleep(Duration::from_millis(30));
    // SAFETY: 向 HID 事件流投递标准左键抬起事件并立即通过 `CfOwned` 释放事件对象。
    unsafe {
        let up = CGEventCreateMouseEvent(
            std::ptr::null(),
            K_CG_EVENT_LEFT_MOUSE_UP,
            pt,
            K_CG_MOUSE_BUTTON_LEFT,
        );
        if !up.is_null() {
            let _guard = CfOwned(up);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
        }
    }
}

fn post_key(vk: u16, flags: u64) {
    // SAFETY: 向 HID 事件流投递键盘按下事件并立即通过 `CfOwned` 释放。
    unsafe {
        let down = CGEventCreateKeyboardEvent(std::ptr::null(), vk, true);
        if !down.is_null() {
            let _guard = CfOwned(down);
            CGEventSetFlags(down, flags);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
        }
    }
    std::thread::sleep(Duration::from_millis(20));
    // SAFETY: 向 HID 事件流投递键盘抬起事件并立即通过 `CfOwned` 释放。
    unsafe {
        let up = CGEventCreateKeyboardEvent(std::ptr::null(), vk, false);
        if !up.is_null() {
            let _guard = CfOwned(up);
            CGEventSetFlags(up, flags);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
        }
    }
}

fn locate_rc_ui_bin() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ws = manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let debug_bin = ws.join("target/debug/rc-ui");
    if debug_bin.exists() {
        return debug_bin;
    }
    ws.join("target/release/rc-ui")
}

#[test]
#[ignore = "真机测试：拉起真实 --dock-proxy 进程并注入鼠标点击与键盘事件，经 macos-dev-run.sh 运行"]
fn real_macos_dock_proxy_receives_clicks_and_typing() {
    let rc_ui_bin = locate_rc_ui_bin();
    assert!(
        rc_ui_bin.exists(),
        "请先构建 rc-ui: {}",
        rc_ui_bin.display()
    );

    let sock_dir = std::env::temp_dir().join(format!("rc-proxy-real-input-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sock_dir);
    let _sock_dir_guard = TempDirGuard(sock_dir.clone());
    let sock_path = sock_dir.join("proxy.sock");
    let token = generate_auth_token();
    let fake_sha = "0".repeat(64);
    let received: Arc<Mutex<Vec<ProxyToParentControl>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_cb = Arc::clone(&received);

    let server = DockProxyIpcServer::bind(
        sock_path.clone(),
        fake_sha.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(|app_key, pid| {
                eprintln!("[proxy-test] Connected app_key={app_key} pid={pid}");
            })),
            on_child_disconnected: Some(Arc::new(|app_key, gen| {
                eprintln!("[proxy-test] Disconnected app_key={app_key} gen={gen}");
            })),
            on_control_message: Some(Arc::new(move |_app_key, msg| {
                eprintln!("[proxy-test] CTRL <= {msg:?}");
                rec_cb.lock().unwrap().push(msg);
            })),
            on_video_chain_broken: None,
        },
    )
    .expect("bind DockProxyIpcServer");

    server.prepare_expected_child("com.test.proxy", 1, token.clone());
    let child = Command::new(&rc_ui_bin)
        .args([
            "--dock-proxy",
            "--socket",
            sock_path.to_str().unwrap(),
            "--app-key",
            "com.test.proxy",
            "--app-name",
            "ProxyInputTest",
            "--generation",
            "1",
            "--parent-pid",
            &std::process::id().to_string(),
            "--parent-sha256",
            &fake_sha,
        ])
        .env(RC_DOCK_PROXY_AUTH_TOKEN_ENV, &token)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn --dock-proxy");
    let child_pid = child.id();
    let _child_guard = ChildGuard(child);
    server.confirm_expected_child_pid("com.test.proxy", 1, child_pid);

    server.send_control(
        "com.test.proxy",
        &ParentToProxyControl::SyncInitialState {
            watch_only: false,
            audio_muted: true,
            debug_hud: false,
            security: Default::default(),
        },
    );
    server.send_control(
        "com.test.proxy",
        &ParentToProxyControl::WindowTopologyItem {
            spec: ParentToProxyWindowSpec {
                window_id: 9001,
                stream_id: 1,
                title: "Proxy Input Probe".to_string(),
                kind: WindowKind::Main,
                parent_window_id: None,
                rel_x: 0,
                rel_y: 0,
                width: 520,
                height: 360,
                scale_factor: 200,
                resizable: true,
                is_overlay_preview: false,
                suggested_origin_x: 240.0,
                suggested_origin_y: 240.0,
                content_inset: None,
                minimized: false,
                z_order: 0,
            },
        },
    );

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut shown = false;
    while Instant::now() < deadline {
        if received.lock().unwrap().iter().any(|m| {
            matches!(
                m,
                ProxyToParentControl::FirstWindowShown { window_id: 9001 }
            )
        }) {
            shown = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(shown, "未收到 FirstWindowShown");

    server.send_control(
        "com.test.proxy",
        &ParentToProxyControl::FocusWindows {
            window_id: Some(9001),
        },
    );
    std::thread::sleep(Duration::from_millis(500));

    // 阶段 1：聚焦后不先点击，直接按键 'a' (vk=0) 验证初始 firstResponder。
    post_key(0, 0);
    std::thread::sleep(Duration::from_millis(250));
    let typed_before_click = received.lock().unwrap().iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::UnicodeText { window_id: 9001, text } if text.contains('a')
        )
    });
    eprintln!("[proxy-test] typed_before_click={typed_before_click}");

    // 阶段 2：找到代理窗口真实屏幕坐标，点击视频区中心，再按 'b' (vk=11)、Backspace (vk=51)、Cmd+A (vk=0)。
    let bounds = find_window_bounds_for_pid(child_pid as i32).expect("find proxy window bounds");
    eprintln!("[proxy-test] proxy bounds={bounds:?}");
    let click_x = bounds.origin.x + bounds.size.width * 0.5;
    let click_y = bounds.origin.y + bounds.size.height * 0.6;
    post_click(click_x, click_y);
    std::thread::sleep(Duration::from_millis(250));
    post_key(11, 0); // 'b'
    std::thread::sleep(Duration::from_millis(150));
    post_key(51, 0); // Backspace
    std::thread::sleep(Duration::from_millis(150));
    post_key(0, K_CG_EVENT_FLAG_MASK_COMMAND); // Cmd+A
    std::thread::sleep(Duration::from_millis(200));

    // 阶段 3：点击顶栏静音按钮（右侧第 3 个按钮），不点视频区直接按 'c' (vk=8)，验证顶栏按钮不抢焦点。
    let mute_x = bounds.origin.x + bounds.size.width - 70.0;
    let mute_y = bounds.origin.y + 14.0;
    post_click(mute_x, mute_y);
    std::thread::sleep(Duration::from_millis(200));
    post_key(8, 0); // 'c'
    std::thread::sleep(Duration::from_millis(250));

    let msgs = received.lock().unwrap();
    let got_toggle_mute = msgs
        .iter()
        .any(|m| matches!(m, ProxyToParentControl::ToggleAudioMute));
    let got_c_after_topbar_click = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::UnicodeText { window_id: 9001, text } if text.contains('c')
        )
    });
    let got_mouse_down = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::Input {
                window_id: 9001,
                event: ProxyInputPayload::MouseButton {
                    button: 0,
                    pressed: true
                }
            }
        )
    });
    let got_mouse_up = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::Input {
                window_id: 9001,
                event: ProxyInputPayload::MouseButton {
                    button: 0,
                    pressed: false
                }
            }
        )
    });
    let got_unicode_b = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::UnicodeText { window_id: 9001, text } if text.contains('b')
        )
    });
    let got_backspace = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::Input {
                window_id: 9001,
                event: ProxyInputPayload::Key {
                    scancode: 0x0E,
                    pressed: true,
                    ..
                }
            }
        )
    });
    let got_cmd_a = msgs.iter().any(|m| {
        matches!(
            m,
            ProxyToParentControl::Input {
                window_id: 9001,
                event: ProxyInputPayload::Key {
                    scancode: 0x1E,
                    pressed: true,
                    modifiers,
                }
            } if *modifiers != 0
        )
    });

    eprintln!(
        "[proxy-test-summary] typed_before_click={typed_before_click} down={got_mouse_down} up={got_mouse_up} b={got_unicode_b} bs={got_backspace} cmd_a={got_cmd_a} mute={got_toggle_mute} c_after_topbar={got_c_after_topbar_click}"
    );
    assert!(
        typed_before_click,
        "FocusWindows 后未点击直接打字失败（缺失 firstResponder）！"
    );
    assert!(
        got_mouse_down && got_mouse_up,
        "点击代理窗口未收到 MouseButton！"
    );
    assert!(got_unicode_b, "点击代理窗口后输入 'b' 未收到 UnicodeText！");
    assert!(got_backspace, "在代理窗口按 Backspace 未收到 Key(0x0E)！");
    assert!(got_cmd_a, "在代理窗口按 Cmd+A 未收到 Key(0x1E)！");
    assert!(got_toggle_mute, "点击顶栏静音按钮未收到 ToggleAudioMute！");
    assert!(
        got_c_after_topbar_click,
        "点击顶栏按钮后未点视频区直接打字失败（顶栏按钮抢走了 firstResponder）！"
    );
}
