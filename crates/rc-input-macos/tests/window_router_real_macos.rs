//! 真机 macOS 端到端单应用窗口输入验收测试（需辅助功能权限，经
//! `./scripts/macos-dev-run.sh test rc-input-macos --test window_router_real_macos -- --ignored --nocapture` 运行）。
//!
//! 100% 自包含：测试运行期在系统临时目录即时编译轻量 Cocoa/WebKit 探测窗口，退出时自动清理。

#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rc_input::{InputEvent, MouseButton};
use rc_input_macos::MacosWindowInputRouter;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
static REAL_MACHINE_LOCK: Mutex<()> = Mutex::new(());

struct TempProbeDir(PathBuf);

impl TempProbeDir {
    fn new(tag: &str) -> Self {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rc-win-router-real-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp probe dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempProbeDir {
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

const COCOA_PROBE_SWIFT: &str = r#"
import AppKit
import Foundation

let args = CommandLine.arguments
let startBackground = args.contains("--bg")
let noPreFocus = args.contains("--no-focus")
let isCover = args.contains("--cover")
let isPrivacyCurtain = args.contains("--privacy-curtain")

class ProbeAppDelegate: NSObject, NSApplicationDelegate {
    var win: NSWindow!
    var field: NSTextField!
    var btnClicks = 0
    var btn: NSButton!

    func applicationDidFinishLaunching(_ notification: Notification) {
        if isPrivacyCurtain {
            let screenFrame = NSScreen.main?.frame ?? NSRect(x: 0, y: 0, width: 1280, height: 800)
            win = NSWindow(
                contentRect: screenFrame,
                styleMask: [],
                backing: .buffered,
                defer: false
            )
            win.isOpaque = true
            win.hasShadow = false
            win.ignoresMouseEvents = true
            win.sharingType = .none
            win.level = NSWindow.Level(rawValue: 1000)
            win.collectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary]
            win.backgroundColor = NSColor(calibratedRed: 0.06, green: 0.08, blue: 0.12, alpha: 1.0)
            win.orderFrontRegardless()
            let wid = win.windowNumber
            let pid = ProcessInfo.processInfo.processIdentifier
            print("READY pid=\(pid) wid=\(wid)")
            fflush(stdout)
            Timer.scheduledTimer(withTimeInterval: 6.0, repeats: false) { _ in
                NSApp.terminate(nil)
            }
            return
        }

        let frame = NSRect(x: 200, y: 200, width: 420, height: 220)
        win = NSWindow(
            contentRect: frame,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        win.title = isCover ? "RC_PROBE_COVER" : "RC_PROBE_TARGET"
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 420, height: 220))
        btn = NSButton(frame: NSRect(x: 20, y: 120, width: 380, height: 70))
        btn.title = isCover ? "COVER_DO_NOT_HIT" : "CLICK_ME"
        btn.target = self
        btn.action = #selector(onBtnClicked)
        content.addSubview(btn)

        field = NSTextField(frame: NSRect(x: 20, y: 30, width: 380, height: 60))
        field.stringValue = ""
        content.addSubview(field)

        win.contentView = content
        if startBackground {
            win.orderFront(nil)
        } else {
            win.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        }
        if !noPreFocus {
            win.makeFirstResponder(field)
        }

        let wid = win.windowNumber
        let pid = ProcessInfo.processInfo.processIdentifier
        print("READY pid=\(pid) wid=\(wid)")
        fflush(stdout)

        Timer.scheduledTimer(withTimeInterval: 0.15, repeats: true) { _ in
            let text = self.field.stringValue
            print("STATE clicks=\(self.btnClicks) text=\(text) front=\(NSApp.isActive)")
            fflush(stdout)
        }
        Timer.scheduledTimer(withTimeInterval: 10.0, repeats: false) { _ in
            NSApp.terminate(nil)
        }
    }

    @objc func onBtnClicked() {
        btnClicks += 1
        print("EVENT click=\(btnClicks)")
        fflush(stdout)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let del = ProbeAppDelegate()
app.delegate = del
app.run()
"#;

const WEBVIEW_PROBE_SWIFT: &str = r#"
import AppKit
import WebKit
import Foundation

let args = CommandLine.arguments
let startBackground = args.contains("--bg")

class WebProbeDelegate: NSObject, NSApplicationDelegate, WKNavigationDelegate {
    var win: NSWindow!
    var webView: WKWebView!

    func applicationDidFinishLaunching(_ notification: Notification) {
        let frame = NSRect(x: 220, y: 220, width: 420, height: 220)
        win = NSWindow(
            contentRect: frame,
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        win.title = "RC_WEBVIEW_PROBE"
        webView = WKWebView(frame: NSRect(x: 0, y: 0, width: 420, height: 220))
        webView.navigationDelegate = self
        win.contentView = webView
        if startBackground {
            win.orderFront(nil)
        } else {
            win.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        }
        win.makeFirstResponder(webView)
        webView.loadHTMLString("""
            <html><body style="margin:20px;">
            <input id="box" type="text" autofocus style="width:360px;height:60px;font-size:24px;" />
            <script>document.getElementById('box').focus();</script>
            </body></html>
        """, baseURL: nil)

        let wid = win.windowNumber
        let pid = ProcessInfo.processInfo.processIdentifier
        print("READY pid=\(pid) wid=\(wid)")
        fflush(stdout)

        Timer.scheduledTimer(withTimeInterval: 0.2, repeats: true) { _ in
            self.webView.evaluateJavaScript("document.getElementById('box').value") { val, _ in
                let s = (val as? String) ?? ""
                print("STATE text=\(s) front=\(NSApp.isActive)")
                fflush(stdout)
            }
        }
        Timer.scheduledTimer(withTimeInterval: 8.0, repeats: false) { _ in
            NSApp.terminate(nil)
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let del = WebProbeDelegate()
app.delegate = del
app.run()
"#;

fn compile_swift_probe(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.swift"));
    let bin_path = dir.join(name);
    std::fs::write(&src_path, source).expect("write swift probe source");
    let status = Command::new("swiftc")
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .status()
        .expect("invoke swiftc");
    assert!(status.success(), "swiftc failed for {name}");
    bin_path
}

fn spawn_and_wait_ready(
    bin: &Path,
    args: &[&str],
) -> (ChildGuard, BufReader<std::process::ChildStdout>, i32, u32) {
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn probe binary");
    let stdout = child.stdout.take().expect("stdout");
    let guard = ChildGuard(child);
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut pid = 0i32;
    let mut wid = 0u32;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("READY ") {
            for part in rest.split_whitespace() {
                if let Some(v) = part.strip_prefix("pid=") {
                    pid = v.parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("wid=") {
                    wid = v.parse().unwrap_or(0);
                }
            }
            break;
        }
    }
    assert!(pid > 0 && wid != 0, "probe failed to emit READY");
    (guard, reader, pid, wid)
}

fn click_normalized(router: &mut MacosWindowInputRouter, wid: u32, x: u16, y: u16) {
    router
        .inject_window_input(wid, InputEvent::MouseMove { x, y })
        .expect("move");
    router
        .inject_window_input(
            wid,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .expect("down");
    std::thread::sleep(Duration::from_millis(35));
    router
        .inject_window_input(
            wid,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .expect("up");
}

fn collect_cocoa_state(
    reader: &mut BufReader<std::process::ChildStdout>,
    timeout: Duration,
    stop_when: impl Fn(u32, &str) -> bool,
) -> (u32, String, String) {
    let mut last_clicks = 0u32;
    let mut last_text = String::new();
    let mut last_front = String::new();
    let mut line = String::new();
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("STATE ") {
            for part in rest.split_whitespace() {
                if let Some(v) = part.strip_prefix("clicks=") {
                    last_clicks = v.parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("text=") {
                    last_text = v.to_string();
                } else if let Some(v) = part.strip_prefix("front=") {
                    last_front = v.to_string();
                }
            }
            if stop_when(last_clicks, &last_text) {
                break;
            }
        }
    }
    (last_clicks, last_text, last_front)
}

#[test]
#[ignore = "真机测试：验证未遮挡点击、点击聚焦输入框、Unicode 输入与 Backspace（需辅助功能授权）"]
fn real_macos_window_router_click_focus_and_unicode_typing() {
    let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempProbeDir::new("fg");
    let bin = compile_swift_probe(tmp.path(), "cocoa_probe", COCOA_PROBE_SWIFT);
    let (_guard, mut reader, _pid, target_wid) = spawn_and_wait_ready(&bin, &["--no-focus"]);
    std::thread::sleep(Duration::from_millis(350));

    let mut router = MacosWindowInputRouter::new().expect("create MacosWindowInputRouter");

    // 1. 点击上半部按钮（y ~ 0.31）
    click_normalized(&mut router, target_wid, 32768, 20000);
    std::thread::sleep(Duration::from_millis(250));

    // 2. 点击下半部未聚焦的输入框（y ~ 0.76）使其真正获焦
    click_normalized(&mut router, target_wid, 32768, 50000);
    std::thread::sleep(Duration::from_millis(250));

    // 3. 输入 Unicode 文本（中英混排）+ Backspace 删最后一字符
    router
        .inject_window_unicode_text(target_wid, "hi你好!")
        .expect("unicode text");
    std::thread::sleep(Duration::from_millis(200));
    router
        .inject_window_input(
            target_wid,
            InputEvent::Key {
                scancode: 0x0E,
                pressed: true,
                modifiers: 0,
            },
        )
        .expect("bs down");
    router
        .inject_window_input(
            target_wid,
            InputEvent::Key {
                scancode: 0x0E,
                pressed: false,
                modifiers: 0,
            },
        )
        .expect("bs up");

    let (clicks, text, front) = collect_cocoa_state(&mut reader, Duration::from_secs(2), |c, t| {
        c >= 1 && t == "hi你好"
    });
    eprintln!("[real-fg] clicks={clicks} text={text:?} front={front}");
    assert!(clicks >= 1, "真机未遮挡点击未命中目标按钮！clicks={clicks}");
    assert_eq!(
        text, "hi你好",
        "点击聚焦后真机 Unicode/Backspace 注入失败！"
    );
}

#[test]
#[ignore = "真机测试：验证被其他常规应用窗完全遮挡时自动抬窗、精准点击目标窗而不误击遮挡窗"]
fn real_macos_window_router_raises_occluded_window_and_clicks_safely() {
    let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempProbeDir::new("occ");
    let bin = compile_swift_probe(tmp.path(), "cocoa_probe", COCOA_PROBE_SWIFT);

    // 先起目标窗（不预聚焦），再在其正上方起全覆盖的异进程遮挡窗
    let (_target_guard, mut target_reader, _tpid, target_wid) =
        spawn_and_wait_ready(&bin, &["--bg", "--no-focus"]);
    std::thread::sleep(Duration::from_millis(250));
    let (_cover_guard, mut cover_reader, _cpid, _cover_wid) =
        spawn_and_wait_ready(&bin, &["--cover", "--no-focus"]);
    std::thread::sleep(Duration::from_millis(350));

    let mut router = MacosWindowInputRouter::new().expect("create MacosWindowInputRouter");

    // 点击被遮挡的目标窗按钮与输入框，再输入文本
    click_normalized(&mut router, target_wid, 32768, 20000);
    std::thread::sleep(Duration::from_millis(250));
    click_normalized(&mut router, target_wid, 32768, 50000);
    std::thread::sleep(Duration::from_millis(250));
    router
        .inject_window_unicode_text(target_wid, "ok世界")
        .expect("unicode text");

    let (t_clicks, t_text, t_front) =
        collect_cocoa_state(&mut target_reader, Duration::from_secs(2), |c, t| {
            c >= 1 && t == "ok世界"
        });
    let (c_clicks, c_text, _c_front) =
        collect_cocoa_state(&mut cover_reader, Duration::from_millis(400), |c, _| c > 0);
    eprintln!(
        "[real-occ] target(clicks={t_clicks}, text={t_text:?}, front={t_front}) cover(clicks={c_clicks}, text={c_text:?})"
    );
    assert!(
        t_clicks >= 1,
        "被异进程常规窗遮挡后未能自动抬窗并命中目标按钮！t_clicks={t_clicks}"
    );
    assert_eq!(c_clicks, 0, "点击误击了上层遮挡应用窗！c_clicks={c_clicks}");
    assert_eq!(t_text, "ok世界", "抬窗点击聚焦后输入失败！");
}

#[test]
#[ignore = "真机测试：验证 Cocoa 与 WKWebView 后台窗口（front=false）CGEventPostToPid 输入"]
fn real_macos_window_router_background_typing_cocoa_and_webview() {
    let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempProbeDir::new("bg");
    let cocoa_bin = compile_swift_probe(tmp.path(), "cocoa_probe", COCOA_PROBE_SWIFT);
    let web_bin = compile_swift_probe(tmp.path(), "webview_probe", WEBVIEW_PROBE_SWIFT);

    // 1. Cocoa 后台窗口
    {
        let (_guard, mut reader, _pid, wid) = spawn_and_wait_ready(&cocoa_bin, &["--bg"]);
        std::thread::sleep(Duration::from_millis(350));
        let mut router = MacosWindowInputRouter::new().expect("router");
        router
            .inject_window_unicode_text(wid, "bg你好")
            .expect("bg unicode");
        std::thread::sleep(Duration::from_millis(200));
        router
            .inject_window_input(
                wid,
                InputEvent::Key {
                    scancode: 0x1E,
                    pressed: true,
                    modifiers: 0,
                },
            )
            .expect("a down");
        router
            .inject_window_input(
                wid,
                InputEvent::Key {
                    scancode: 0x1E,
                    pressed: false,
                    modifiers: 0,
                },
            )
            .expect("a up");
        let (_clicks, text, front) =
            collect_cocoa_state(&mut reader, Duration::from_secs(2), |_, t| t == "bg你好a");
        eprintln!("[real-bg-cocoa] front={front} text={text:?}");
        assert_eq!(text, "bg你好a");
    }

    // 2. WKWebView 后台窗口
    {
        let (_guard, mut reader, _pid, wid) = spawn_and_wait_ready(&web_bin, &["--bg"]);
        std::thread::sleep(Duration::from_millis(800));
        let mut router = MacosWindowInputRouter::new().expect("router");
        router
            .inject_window_unicode_text(wid, "web你好")
            .expect("web unicode");
        std::thread::sleep(Duration::from_millis(200));
        router
            .inject_window_input(
                wid,
                InputEvent::Key {
                    scancode: 0x1E,
                    pressed: true,
                    modifiers: 0,
                },
            )
            .expect("a down");
        router
            .inject_window_input(
                wid,
                InputEvent::Key {
                    scancode: 0x1E,
                    pressed: false,
                    modifiers: 0,
                },
            )
            .expect("a up");

        let mut last_text = String::new();
        let mut last_front = String::new();
        let mut line = String::new();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("STATE ") {
                for part in rest.split_whitespace() {
                    if let Some(v) = part.strip_prefix("text=") {
                        last_text = v.to_string();
                    } else if let Some(v) = part.strip_prefix("front=") {
                        last_front = v.to_string();
                    }
                }
                if last_text == "web你好a" {
                    break;
                }
            }
        }
        eprintln!("[real-bg-webview] front={last_front} text={last_text:?}");
        assert_eq!(last_text, "web你好a");
    }
}

#[test]
#[ignore = "真机测试：验证 NSScreenSaverWindowLevel=1000 隐私屏保幕布开启时，单应用窗口仍可精确点击与键盘输入"]
fn real_macos_privacy_curtain_level_1000_allows_single_app_click_and_type() {
    let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert!(
        rc_input_macos::is_accessibility_trusted(),
        "真机验收需已授予 RabbitControlDev.app 辅助功能权限"
    );

    let tmp = TempProbeDir::new("privacy");
    let cocoa_bin = compile_swift_probe(tmp.path(), "cocoa_probe", COCOA_PROBE_SWIFT);

    let (_target_guard, mut target_reader, _t_pid, target_wid) =
        spawn_and_wait_ready(&cocoa_bin, &["--no-focus"]);
    std::thread::sleep(Duration::from_millis(250));

    // 启动与 rc-capture-macos 隐私屏保同规格（level=1000, ignoresMouseEvents=true, sharingType=.none）的覆盖幕布。
    // 进程退出或 ChildGuard Drop 时自动销毁，绝不残留遮挡屏幕。
    let (_curtain_guard, _curtain_reader, _c_pid, curtain_wid) =
        spawn_and_wait_ready(&cocoa_bin, &["--privacy-curtain"]);
    std::thread::sleep(Duration::from_millis(300));

    let mut router = MacosWindowInputRouter::new().expect("router");
    // 点击目标按钮 CLICK_ME（y≈30% 处）
    click_normalized(&mut router, target_wid, 32768, 20000);
    std::thread::sleep(Duration::from_millis(250));
    // 点击文本输入框并注入中英文字符
    click_normalized(&mut router, target_wid, 32768, 50000);
    std::thread::sleep(Duration::from_millis(250));
    router
        .inject_window_unicode_text(target_wid, "隐私ok")
        .expect("unicode under privacy curtain");

    let (t_clicks, t_text, t_front) =
        collect_cocoa_state(&mut target_reader, Duration::from_secs(2), |c, t| {
            c >= 1 && t == "隐私ok"
        });
    eprintln!(
        "[real-privacy-curtain] curtain_wid={curtain_wid} target(clicks={t_clicks}, text={t_text:?}, front={t_front})"
    );
    assert!(
        t_clicks >= 1,
        "隐私屏保幕布(level=1000, ignoresMouseEvents=true)覆盖下未能命中单应用窗口按钮！t_clicks={t_clicks}"
    );
    assert_eq!(
        t_text, "隐私ok",
        "隐私屏保幕布覆盖下单应用窗口键盘/文本输入失败！t_text={t_text:?}"
    );
}
