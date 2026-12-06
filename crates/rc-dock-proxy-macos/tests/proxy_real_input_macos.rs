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
            on_session_video_chain_broken: None,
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

#[test]
#[ignore = "真机测试：双会话并发拉起同名应用（s1/s2 复合键）两个真实 --dock-proxy 进程，验证 Focus/Blur/输入隔离与单路关闭隔离"]
fn real_macos_multi_session_two_dock_proxies_focus_blur_and_isolation() {
    let rc_ui_bin = locate_rc_ui_bin();
    assert!(
        rc_ui_bin.exists(),
        "请先构建 rc-ui: {}",
        rc_ui_bin.display()
    );

    let sock_dir = std::env::temp_dir().join(format!("rc-proxy-multi-sess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sock_dir);
    let _sock_dir_guard = TempDirGuard(sock_dir.clone());
    let sock_path = sock_dir.join("proxy.sock");
    let token_a = generate_auth_token();
    let token_b = generate_auth_token();
    let fake_sha = "0".repeat(64);
    let key_a = "s1:com.test.shared";
    let key_b = "s2:com.test.shared";

    let received: Arc<Mutex<Vec<(String, ProxyToParentControl)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let disconnected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_cb = Arc::clone(&received);
    let disc_cb = Arc::clone(&disconnected);

    let server = DockProxyIpcServer::bind(
        sock_path.clone(),
        fake_sha.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(|app_key, pid| {
                eprintln!("[multi-proxy-test] Connected app_key={app_key} pid={pid}");
            })),
            on_child_disconnected: Some(Arc::new(move |app_key, gen| {
                eprintln!("[multi-proxy-test] Disconnected app_key={app_key} gen={gen}");
                disc_cb.lock().unwrap().push(app_key.to_string());
            })),
            on_control_message: Some(Arc::new(move |app_key, msg| {
                eprintln!("[multi-proxy-test] CTRL[{app_key}] <= {msg:?}");
                rec_cb.lock().unwrap().push((app_key.to_string(), msg));
            })),
            on_video_chain_broken: None,
            on_session_video_chain_broken: None,
        },
    )
    .expect("bind DockProxyIpcServer");

    server.prepare_expected_child(key_a, 1, token_a.clone());
    server.prepare_expected_child(key_b, 2, token_b.clone());

    let spawn_proxy = |key: &str, name: &str, gen: &str, tok: &str| {
        Command::new(&rc_ui_bin)
            .args([
                "--dock-proxy",
                "--socket",
                sock_path.to_str().unwrap(),
                "--app-key",
                key,
                "--app-name",
                name,
                "--generation",
                gen,
                "--parent-pid",
                &std::process::id().to_string(),
                "--parent-sha256",
                &fake_sha,
            ])
            .env(RC_DOCK_PROXY_AUTH_TOKEN_ENV, tok)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn --dock-proxy")
    };

    let child_a = spawn_proxy(key_a, "SharedApp-MacA", "1", &token_a);
    let pid_a = child_a.id();
    let _guard_a = ChildGuard(child_a);
    server.confirm_expected_child_pid(key_a, 1, pid_a);

    let child_b = spawn_proxy(key_b, "SharedApp-MacB", "2", &token_b);
    let pid_b = child_b.id();
    let _guard_b = ChildGuard(child_b);
    server.confirm_expected_child_pid(key_b, 2, pid_b);

    for (key, wid, title, ox) in [
        (key_a, 9101_u32, "MacA Shared Window", 160.0_f32),
        (key_b, 9202_u32, "MacB Shared Window", 720.0_f32),
    ] {
        server.send_control(
            key,
            &ParentToProxyControl::SyncInitialState {
                watch_only: false,
                audio_muted: true,
                debug_hud: false,
                security: Default::default(),
            },
        );
        server.send_control(
            key,
            &ParentToProxyControl::WindowTopologyItem {
                spec: ParentToProxyWindowSpec {
                    window_id: wid,
                    stream_id: 1,
                    title: title.to_string(),
                    kind: WindowKind::Main,
                    parent_window_id: None,
                    rel_x: 0,
                    rel_y: 0,
                    width: 460,
                    height: 320,
                    scale_factor: 200,
                    resizable: true,
                    is_overlay_preview: false,
                    suggested_origin_x: ox,
                    suggested_origin_y: 220.0,
                    content_inset: None,
                    minimized: false,
                    z_order: 0,
                },
            },
        );
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut both_shown = false;
    while Instant::now() < deadline {
        let msgs = received.lock().unwrap();
        let shown_a = msgs.iter().any(|(k, m)| {
            k == key_a
                && matches!(
                    m,
                    ProxyToParentControl::FirstWindowShown { window_id: 9101 }
                )
        });
        let shown_b = msgs.iter().any(|(k, m)| {
            k == key_b
                && matches!(
                    m,
                    ProxyToParentControl::FirstWindowShown { window_id: 9202 }
                )
        });
        if shown_a && shown_b {
            both_shown = true;
            break;
        }
        drop(msgs);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        both_shown,
        "双会话并发 --dock-proxy 未全部上报 FirstWindowShown"
    );

    // 1. 聚焦会话 1 的代理窗 -> 收到 s1 FocusWindow(9101)。
    server.send_control(
        key_a,
        &ParentToProxyControl::FocusWindows {
            window_id: Some(9101),
        },
    );
    std::thread::sleep(Duration::from_millis(450));

    // 2. 切焦至会话 2 的代理窗 -> s1 必须发出 BlurWindow(9101)，s2 必须发出 FocusWindow(9202)！
    server.send_control(
        key_b,
        &ParentToProxyControl::FocusWindows {
            window_id: Some(9202),
        },
    );
    std::thread::sleep(Duration::from_millis(500));

    // 在 s2 获焦状态下输入 'b' (vk=11)，必须只路由到 s2:com.test.shared，绝不串线到 s1！
    let count_before_type = received.lock().unwrap().len();
    post_key(11, 0);
    std::thread::sleep(Duration::from_millis(250));

    {
        let msgs = received.lock().unwrap();
        let s1_focused = msgs.iter().any(|(k, m)| {
            k == key_a && matches!(m, ProxyToParentControl::FocusWindow { window_id: 9101 })
        });
        let s1_blurred = msgs.iter().any(|(k, m)| {
            k == key_a && matches!(m, ProxyToParentControl::BlurWindow { window_id: 9101 })
        });
        let s2_focused = msgs.iter().any(|(k, m)| {
            k == key_b && matches!(m, ProxyToParentControl::FocusWindow { window_id: 9202 })
        });
        let post_type = &msgs[count_before_type..];
        let s2_typed = post_type.iter().any(|(k, m)| {
            k == key_b
                && matches!(m, ProxyToParentControl::UnicodeText { window_id: 9202, text } if text.contains('b'))
        });
        let s1_leaked_type = post_type
            .iter()
            .any(|(k, m)| k == key_a && matches!(m, ProxyToParentControl::UnicodeText { .. }));
        eprintln!(
            "[multi-proxy-summary] s1_focused={s1_focused} s1_blurred={s1_blurred} s2_focused={s2_focused} s2_typed={s2_typed} s1_leaked={s1_leaked_type}"
        );
        assert!(s1_focused, "会话 1 代理窗未上报 FocusWindow(9101)");
        assert!(
            s1_blurred,
            "切焦至会话 2 后会话 1 代理窗未上报 BlurWindow(9101)"
        );
        assert!(s2_focused, "会话 2 代理窗未上报 FocusWindow(9202)");
        assert!(s2_typed, "会话 2 获焦时按键未路由至 s2");
        assert!(!s1_leaked_type, "会话 2 获焦时按键发生串线泄漏至 s1");
    }

    // 3. 单独关闭会话 1 代理 -> 仅 s1 断开，s2 保持存活并可继续接收按键 'c' (vk=8)！
    server.send_control(key_a, &ParentToProxyControl::Terminate);
    let disc_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < disc_deadline {
        if disconnected.lock().unwrap().iter().any(|k| k == key_a) {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        disconnected.lock().unwrap().iter().any(|k| k == key_a),
        "关闭 s1 代理后未收到 s1 断开回调"
    );
    assert!(
        !disconnected.lock().unwrap().iter().any(|k| k == key_b),
        "关闭 s1 代理误伤了 s2 代理"
    );

    let count_after_s1_close = received.lock().unwrap().len();
    post_key(8, 0); // 'c'
    std::thread::sleep(Duration::from_millis(250));
    let s2_still_alive = received.lock().unwrap()[count_after_s1_close..]
        .iter()
        .any(|(k, m)| {
            k == key_b
                && matches!(m, ProxyToParentControl::UnicodeText { window_id: 9202, text } if text.contains('c'))
        });
    assert!(s2_still_alive, "s1 代理关闭后 s2 代理无法继续响应输入");

    server.send_control(key_b, &ParentToProxyControl::Terminate);
}
