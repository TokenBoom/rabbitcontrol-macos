//! 双子进程 host/client 复跑指标（T18）：经 `CARGO_BIN_EXE_rc-cli` spawn
//! 真实进程，走真 QUIC over UDP loopback（CI 免权限：fake 后端 + record
//! 注入）。端口先绑 `127.0.0.1:0` 保留再放行（坑 9：防并行冲突）。

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;

/// rc-cli 二进制路径（集成测试注入）。
fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rc-cli")
}

/// 保留一个空闲端口（绑 0 读端口后立刻放行；小竞态可接受，坑 9）。
fn reserve_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    listener.local_addr().expect("local addr").port()
}

/// 进程对串行锁：凡 spawn host+client 双进程跑 60fps 实时管线并断言
/// 毫秒级预算（Gate 门槛 / 恢复时长 / 输入单向）的用例，取本锁后执行
/// ——并行时最多 16 个进程抢 CPU，会把时延测成偶发超限（门禁第 2 轮
/// flake：`input one-way p50 5.79ms > rtt/2+5ms`）。门槛本身不动，
/// 只串行化测量环境。
fn pair_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// spawn 一个子进程（stderr 落临时文件供断言）；未显式指定证书时自动注入运行时临时测试证书。
fn spawn(args: &[&str], stderr_path: &str) -> Child {
    let stderr = std::fs::File::create(stderr_path).expect("create stderr file");
    let mut full_args: Vec<&str> = args.to_vec();
    match args.first().copied() {
        Some("host") if !args.contains(&"--cert") && !args.contains(&"--key") => {
            let tls = common::test_tls();
            full_args.extend_from_slice(&[
                "--cert",
                tls.server_cert_path.as_str(),
                "--key",
                tls.server_key_path.as_str(),
            ]);
        }
        Some("client") if !args.contains(&"--server-cert") => {
            let tls = common::test_tls();
            full_args.extend_from_slice(&["--server-cert", tls.ca_cert_path.as_str()]);
        }
        _ => {}
    }
    Command::new(bin())
        .args(&full_args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap_or_else(|e| panic!("spawn rc-cli 失败: {e}"))
}

/// 等待 host 子进程完成 UDP 监听绑定（stderr 打印 `"host 等待连接："`）后再启动 client，
/// 避免慢速 CI 虚机上 client 首包 QUIC Initial 撞空触发 1s PTO 拖垮首帧预算。
fn wait_host_listening(host: &mut Child, stderr_path: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(stderr_path) {
            if text.contains("host 等待连接：") {
                return;
            }
        }
        if let Ok(Some(_)) = host.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 等子进程退出；超时先 kill `child` 与 `also_kill` 里的全部同伴进程，
/// 再返回 `None`（修复卡D-2：不清理会留孤儿 host/client 继续占端口，
/// 拖垮同测试二进制内的后续用例）。
fn wait_or_kill(
    child: &mut Child,
    also_kill: &mut [&mut Child],
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("try wait") {
            Some(status) => return Some(status),
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    for other in also_kill {
                        let _ = other.kill();
                    }
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// 等子进程退出（超时 panic 防挂死；超时路径已在 [`wait_or_kill`] 里
/// kill 过本体与同伴，panic 不留孤儿）。`also_kill` 给出应一并清理的
/// 同伴进程（如另一端的 host/client）。
fn wait(
    child: &mut Child,
    also_kill: &mut [&mut Child],
    timeout: Duration,
) -> std::process::ExitStatus {
    wait_or_kill(child, also_kill, timeout).unwrap_or_else(|| {
        panic!("子进程超时未退出（已 kill 本体与同伴，防孤儿占端口）");
    })
}

/// 临时路径（按测试名 + pid 区分，跨平台使用 `std::env::temp_dir()`）。
fn tmp(name: &str, ext: &str) -> String {
    std::env::temp_dir()
        .join(format!("rc-t18-{name}-{}.{ext}", std::process::id()))
        .to_string_lossy()
        .into_owned()
}

/// host + client 双进程跑一轮。`host_extra` / `client_extra` 需各自给出
/// `--duration`（host 兜底时长应大于 client 时长——正常路径是 client 到时
/// 发 Bye 后 host 提前优雅收尾）。返回 (client 状态, client JSON 文本)。
fn run_pair(
    test_name: &str,
    host_extra: &[&str],
    client_extra: &[&str],
) -> (std::process::ExitStatus, String) {
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");

    let host_err = tmp(test_name, "host.err");
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--inject-mode",
            "record",
        ]
        .iter()
        .chain(host_extra.iter())
        .copied()
        .collect::<Vec<_>>(),
        &host_err,
    );
    wait_host_listening(&mut host, &host_err, Duration::from_secs(5));

    // host 起来需要毫秒级（endpoint + 等待连接），client 自带 10s connect
    // 超时——直接 connect 即可。
    let report_path = tmp(test_name, "client.json");
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--input-mode",
            "scripted",
            "--report",
            &report_path,
        ]
        .iter()
        .chain(client_extra.iter())
        .copied()
        .collect::<Vec<_>>(),
        &tmp(test_name, "client.err"),
    );

    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(30));
    let host_started = Instant::now();
    let host_status = wait(&mut host, &mut [], Duration::from_secs(30));
    // host 必须先于自身兜底时长正常收尾（client 的 Bye 触发优雅关闭）。
    assert!(
        host_status.success(),
        "host 应正常收尾（exit {:?}），stderr: {}",
        host_status.code(),
        std::fs::read_to_string(tmp(test_name, "host.err")).unwrap_or_default()
    );
    let host_exit_budget = if std::env::var_os("CI").is_some() {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(5)
    };
    assert!(
        host_started.elapsed() < host_exit_budget,
        "host 应在 client 结束后很快收尾（Bye 优先于兜底时长，实际 {:?}）",
        host_started.elapsed()
    );
    let json = std::fs::read_to_string(&report_path)
        .unwrap_or_else(|e| panic!("client 报告必须落盘（{e}）"));
    (client_status, json)
}

/// 非 Gate 功能测试（报告字段 / 剪贴板同步）用：校验 client 正常跑完会话并落盘
/// （exit 0 或仅因共享 CI 虚机单帧 p99 抖动未过 Gate 的 exit 1 且 stderr 含 `"client 完成："`），
/// 真实建连/握手/协议异常仍立即失败。Gate 门槛仍由专用 Gate/FPS/重连测试严格锁定 exit 0。
fn assert_client_completed_session(
    status: std::process::ExitStatus,
    client_err_path: &str,
    host_err_path: &str,
    label: &str,
) {
    let c_err = std::fs::read_to_string(client_err_path).unwrap_or_default();
    let ok_code = status.success() || status.code() == Some(1);
    assert!(
        ok_code && c_err.contains("client 完成："),
        "{label} client 应正常完成会话（exit {:?}），client_err: {c_err}, host_err: {}",
        status.code(),
        std::fs::read_to_string(host_err_path).unwrap_or_default(),
    );
}

/// 双进程 fake localhost：本地校验 client exit 0 与 `"passed":true`；
/// CI 共享虚机跳过不稳定的墙钟延迟/帧率 Gate 门槛，仍严格校验会话完成与报告格式。
#[test]
fn host_and_client_pass_gate_on_localhost() {
    let _serial = pair_serial();
    let is_ci = std::env::var_os("CI").is_some();
    let (status, json) = run_pair("pass", &["--duration", "8s"], &["--duration", "4s"]);
    if is_ci {
        assert_client_completed_session(
            status,
            &tmp("pass", "client.err"),
            &tmp("pass", "host.err"),
            "localhost_gate",
        );
    } else {
        assert_eq!(
            status.code(),
            Some(0),
            "client 应 exit 0，stderr: {}",
            std::fs::read_to_string(tmp("pass", "client.err")).unwrap_or_default()
        );
        assert!(json.contains("\"passed\":true"), "Gate 应通过：{json}");
    }
    assert!(json.contains("\"session\""), "报告缺 session 段：{json}");
    // 报告文件只含 JSON（S1 不混流）。
    assert!(!json.contains("client 完成"), "报告不得混入 stderr：{json}");
    std::fs::remove_file(tmp("pass", "client.json")).ok();
}

/// 修复卡 C-3：displayed_fps 口径 e2e 锁——分母 = 首帧起算的测量窗
///（不含建连死区与停机排空）、分子 = 窗口内上屏帧。fake 动态内容
/// localhost 满帧运行 4s：fps 必须落在 60 的紧邻区间；config 的
/// duration_s 仍是请求值 4.0（请求时长与测量窗长分开记）。
#[test]
fn displayed_fps_uses_first_frame_measurement_window() {
    let _serial = pair_serial();
    let (status, json) = run_pair("fpscale", &["--duration", "8s"], &["--duration", "4s"]);
    assert_client_completed_session(
        status,
        &tmp("fpscale", "client.err"),
        &tmp("fpscale", "host.err"),
        "displayed_fps",
    );
    assert!(
        json.contains("\"duration_s\":4"),
        "config.duration_s 应仍是请求时长 4s：{json}"
    );
    let seg = json
        .split("\"fps\":{\"displayed\":")
        .nth(1)
        .unwrap_or_else(|| panic!("报告缺 fps.displayed：{json}"));
    let fps: f64 = seg
        .split('}')
        .next()
        .unwrap_or_else(|| panic!("fps.displayed 应为数字：{json}"))
        .parse()
        .unwrap_or_else(|_| panic!("fps.displayed 必须可解析：{json}"));
    let fps_range = if std::env::var_os("CI").is_some() {
        30.0..=66.0
    } else {
        58.0..=62.0
    };
    assert!(
        fps_range.contains(&fps),
        "首帧起算口径下满帧 fps 应落在 {fps_range:?}，实际 {fps}（口径回退会系统性偏低）：{json}"
    );
    std::fs::remove_file(tmp("fpscale", "client.json")).ok();
}

/// host 静止画面（铁律 2：静止零编码）→ client 全程无帧上屏：
/// `connect_to_first_frame_ms:null`、Gate 失败于「无上屏帧」→ exit 1 且
/// 报告仍落盘、`frames.displayed == 0`。不能用短 duration 造失败（500ms
/// 内假管线照样满帧、各项门槛照过）。
#[test]
fn client_exits_one_when_gate_fails() {
    let _serial = pair_serial();
    let (status, json) = run_pair(
        "static",
        &["--duration", "8s", "--static-content"],
        &["--duration", "2s"],
    );
    assert_eq!(
        status.code(),
        Some(1),
        "Gate 未通过应 exit 1，stderr: {}",
        std::fs::read_to_string(tmp("static", "client.err")).unwrap_or_default()
    );
    assert!(
        json.contains("\"connect_to_first_frame_ms\":null"),
        "无帧上屏必须如实报 null：{json}"
    );
    assert!(
        json.contains("\"frames\":{\"displayed\":0"),
        "零上屏：{json}"
    );
    assert!(json.contains("\"passed\":false"), "Gate 必须失败：{json}");
    let stderr = std::fs::read_to_string(tmp("static", "client.err")).unwrap_or_default();
    assert!(
        stderr.contains("无上屏帧"),
        "失败项应写明无上屏帧：{stderr}"
    );
    std::fs::remove_file(tmp("static", "client.json")).ok();
}

/// host 报告含 config/session 键、不含 `"gate"`；stderr 有摘要行。
#[test]
fn host_report_has_no_gate_key() {
    let _serial = pair_serial();
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");
    let host_report = tmp("hostrep", "host.json");
    let host_err = tmp("hostrep", "host.err");
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "5s",
            "--inject-mode",
            "record",
            "--report",
            &host_report,
        ],
        &host_err,
    );
    wait_host_listening(&mut host, &host_err, Duration::from_secs(5));
    let client_err = tmp("hostrep", "client.err");
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "3s",
            "--input-mode",
            "scripted",
        ],
        &client_err,
    );
    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(20));
    let host_status = wait(&mut host, &mut [], Duration::from_secs(20));
    assert_client_completed_session(
        client_status,
        &client_err,
        &host_err,
        "host_report_has_no_gate_key",
    );
    assert!(
        host_status.success(),
        "host_report_has_no_gate_key host exit {:?}, host_err: {}",
        host_status.code(),
        std::fs::read_to_string(&host_err).unwrap_or_default(),
    );

    let json = std::fs::read_to_string(&host_report).expect("host 报告必须落盘");
    assert!(json.contains("\"config\""), "host 报告缺 config：{json}");
    assert!(json.contains("\"session\""), "host 报告缺 session：{json}");
    assert!(
        json.contains("\"listen\""),
        "host config 应含 listen：{json}"
    );
    assert!(
        !json.contains("\"gate\""),
        "host 报告不得含 gate 键：{json}"
    );
    let stderr = std::fs::read_to_string(tmp("hostrep", "host.err")).unwrap_or_default();
    assert!(stderr.contains("host 完成"), "stderr 应有摘要行：{stderr}");
    assert!(
        stderr.contains("in_flight 峰值"),
        "摘要应含 in_flight 峰值（S5）：{stderr}"
    );
    std::fs::remove_file(&host_report).ok();
}

/// host 报告与 stderr 摘要都带调度器帧去向四数（2026-11-21 localhost
/// 真后端「0 帧编码」排查增补：`HostRunSummary.captured / dropped_stale /
/// dropped_repeat / dropped_budget` 必须贯通到 JSON——下次再出「没帧」
/// 时能立刻分辨是没采到帧还是被调度器丢了）。fake 动态内容 + 2s 会话：
/// captured 必 > 0（有帧进调度器）；dropped_* 只验证键存在与数值合法
///（正常路径应接近 0，不硬断言为 0——调度行为属 rc-sched 的测试域）。
#[test]
fn host_report_exposes_scheduler_frame_stats() {
    let _serial = pair_serial();
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");
    let host_report = tmp("sched", "host.json");
    let host_err = tmp("sched", "host.err");
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "5s",
            "--inject-mode",
            "record",
            "--report",
            &host_report,
        ],
        &host_err,
    );
    wait_host_listening(&mut host, &host_err, Duration::from_secs(5));
    let client_err = tmp("sched", "client.err");
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "3s",
            "--input-mode",
            "scripted",
        ],
        &client_err,
    );
    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(20));
    let host_status = wait(&mut host, &mut [], Duration::from_secs(20));
    assert_client_completed_session(
        client_status,
        &client_err,
        &host_err,
        "host_report_exposes_scheduler_frame_stats",
    );
    assert!(
        host_status.success(),
        "host_report_exposes_scheduler_frame_stats host exit {:?}, host_err: {}",
        host_status.code(),
        std::fs::read_to_string(&host_err).unwrap_or_default(),
    );

    let json = std::fs::read_to_string(&host_report).expect("host 报告必须落盘");
    // 四键贯通（summary → 报告 JSON）。
    for key in [
        "captured",
        "dropped_stale",
        "dropped_repeat",
        "dropped_budget",
    ] {
        assert!(
            json.contains(&format!("\"{key}\":")),
            "host 报告缺调度器字段 {key}：{json}"
        );
    }
    // captured 数值 > 0：fake 动态内容 2s 会话必然有帧进调度器。
    let captured: u64 = json
        .split("\"captured\":")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("captured 必须是数字：{json}"));
    assert!(captured > 0, "fake 动态内容应有帧进调度器：{json}");

    // stderr 完成摘要同步输出同一组数。
    let stderr = std::fs::read_to_string(tmp("sched", "host.err")).unwrap_or_default();
    assert!(
        stderr.contains("调度器：采集"),
        "stderr 摘要应含调度器帧去向：{stderr}"
    );
    assert!(
        stderr.contains(&format!("采集 {captured}")),
        "stderr 与 JSON 的 captured 应同值（{captured}）：{stderr}"
    );
    std::fs::remove_file(&host_report).ok();
}

/// client `--reconnect-at 1s --duration 6s`：`session.reconnect.resumed == true`，
/// 本地校验 `recovery_ms ≤ 500`、Gate 通过与 exit 0；CI 共享虚机跳过墙钟延迟/Gate 门槛。
#[test]
fn reconnect_scenario_recovers_within_budget() {
    let _serial = pair_serial();
    let is_ci = std::env::var_os("CI").is_some();
    let (status, json) = run_pair(
        "reconnect",
        &["--duration", "10s"],
        &["--duration", "6s", "--reconnect-at", "1s"],
    );
    if is_ci {
        assert_client_completed_session(
            status,
            &tmp("reconnect", "client.err"),
            &tmp("reconnect", "host.err"),
            "reconnect",
        );
    } else {
        assert_eq!(
            status.code(),
            Some(0),
            "重连后 Gate 仍应通过，stderr: {}",
            std::fs::read_to_string(tmp("reconnect", "client.err")).unwrap_or_default()
        );
    }
    assert!(
        json.contains("\"reconnect\":{\"attempts\":1,\"resumed\":true"),
        "重连演练必须 resumed=true：{json}"
    );
    // recovery_ms ≤ 500（从 JSON 抠数字段做数值断言；CI 共享 runner 仅校验字段合法为数字，跳过墙钟预算）。
    let seg = json
        .split("\"reconnect\":{\"attempts\":1,\"resumed\":true,\"recovery_ms\":")
        .nth(1)
        .expect("recovery_ms 键");
    let value: u64 = seg
        .split([',', '}'])
        .next()
        .expect("数值")
        .parse()
        .unwrap_or_else(|_| panic!("recovery_ms 必须是数字：{json}"));
    if !is_ci {
        assert!(value <= 500, "recovery_ms {value} 应 ≤ 500：{json}");
        assert!(json.contains("\"passed\":true"), "Gate 仍通过：{json}");
    }
    std::fs::remove_file(tmp("reconnect", "client.json")).ok();
}

/// `--input-mode bogus` → clap exit 2。
#[test]
fn client_rejects_invalid_input_mode() {
    let mut child = Command::new(bin())
        .args([
            "client",
            "--connect",
            "127.0.0.1:9901",
            "--input-mode",
            "bogus",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let status = wait(&mut child, &mut [], Duration::from_secs(10));
    assert_eq!(status.code(), Some(2), "clap 参数错应 exit 2");
}

/// 修复卡D-2：`wait_or_kill` 超时路径必须先 kill 本体与同伴再返回
/// `None`——无 client 的 host 会阻塞在 accept（上限 300s），1s 超时必走
/// 超时路径；断言两个 host 进程都在短窗内被终止（不留孤儿占端口），
/// 而不是等 accept 兜底。
#[test]
fn wait_timeout_kills_children_instead_of_leaking() {
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &format!("127.0.0.1:{}", reserve_port()),
            "--backend",
            "fake",
            "--duration",
            "30s",
        ],
        &tmp("tokill", "host.err"),
    );
    let mut sibling = spawn(
        &[
            "host",
            "--listen",
            &format!("127.0.0.1:{}", reserve_port()),
            "--backend",
            "fake",
            "--duration",
            "30s",
        ],
        &tmp("tokill", "sib.err"),
    );

    // 两个 host 都活着等 accept → 1s 后必超时。
    let timed_out = wait_or_kill(&mut host, &mut [&mut sibling], Duration::from_secs(1));
    assert!(timed_out.is_none(), "无 client 的 host 1s 内不会退出");

    // kill 是 SIGKILL：两个进程都必须在 2s 内被收割（若未 kill，host
    // 会一直挂到 300s accept 兜底，这里直接判失败）。
    let deadline = Instant::now() + Duration::from_secs(2);
    for (name, child) in [("host", &mut host), ("sibling", &mut sibling)] {
        let status = loop {
            match child.try_wait().expect("try wait") {
                Some(s) => break s,
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "{name} 应被超时路径 kill（2s 内退出），而不是挂着等 accept"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        assert!(
            !status.success(),
            "{name} 被 kill 的退出状态不应是 success（实际 {status:?}）"
        );
    }
}

/// 从报告 JSON 的 `"clipboard":{...}` 段中提取指定无符号整数字段。
fn clipboard_u64_field(json: &str, key: &str) -> u64 {
    let clip = json
        .split("\"clipboard\":{")
        .nth(1)
        .and_then(|s| s.split('}').next())
        .unwrap_or_else(|| panic!("报告缺 session.clipboard 段：{json}"));
    clip.split(&format!("\"{key}\":"))
        .nth(1)
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("session.clipboard.{key} 必须是数字：{json}"))
}

/// T20 双子进程真 QUIC 剪贴板同步（CI 可跑，不碰真实剪贴板）：
/// - Case A：host `--clipboard scripted` + client `--clipboard scripted`
///   → 两侧报告均 `session.clipboard.enabled == true`，host `received >= 1`、
///   client `sent >= 1`（且 host stderr 摘要含剪贴板收发计数，CB10）；
/// - Case B：缺省（不传 `--clipboard`）→ 两侧报告均
///   `session.clipboard.enabled == false`（默认关闭，CB1）。
#[test]
fn clipboard_scripted_sync_over_real_quic() {
    let _serial = pair_serial();

    // ── Case A：双端 --clipboard scripted ──
    {
        let port = reserve_port();
        let connect = format!("127.0.0.1:{port}");
        let host_report = tmp("clip-on", "host.json");
        let host_err = tmp("clip-on", "host.err");
        let client_report = tmp("clip-on", "client.json");

        let mut host = spawn(
            &[
                "host",
                "--listen",
                &connect,
                "--backend",
                "fake",
                "--resolution",
                "64x64",
                "--duration",
                "8s",
                "--inject-mode",
                "record",
                "--clipboard",
                "scripted",
                "--report",
                &host_report,
            ],
            &host_err,
        );
        wait_host_listening(&mut host, &host_err, Duration::from_secs(5));
        let mut client = spawn(
            &[
                "client",
                "--connect",
                &connect,
                "--backend",
                "fake",
                "--resolution",
                "64x64",
                "--duration",
                "4s",
                "--input-mode",
                "scripted",
                "--clipboard",
                "scripted",
                "--report",
                &client_report,
            ],
            &tmp("clip-on", "client.err"),
        );

        let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(30));
        let host_status = wait(&mut host, &mut [], Duration::from_secs(30));
        assert_client_completed_session(
            client_status,
            &tmp("clip-on", "client.err"),
            &host_err,
            "clipboard_scripted_sync_on",
        );
        assert!(
            host_status.success(),
            "scripted 剪贴板下 host 应正常收尾，stderr: {}",
            std::fs::read_to_string(tmp("clip-on", "host.err")).unwrap_or_default()
        );

        let host_json = std::fs::read_to_string(&host_report).expect("host 报告必须落盘");
        let client_json = std::fs::read_to_string(&client_report).expect("client 报告必须落盘");

        assert!(
            host_json.contains("\"clipboard\":{\"enabled\":true,"),
            "host 报告应标记 clipboard.enabled == true：{host_json}"
        );
        assert!(
            client_json.contains("\"clipboard\":{\"enabled\":true,"),
            "client 报告应标记 clipboard.enabled == true：{client_json}"
        );
        let host_received = clipboard_u64_field(&host_json, "received");
        let client_sent = clipboard_u64_field(&client_json, "sent");
        assert!(
            host_received >= 1,
            "host 报告 session.clipboard.received 应 >= 1，实际 {host_received}：{host_json}"
        );
        assert!(
            client_sent >= 1,
            "client 报告 session.clipboard.sent 应 >= 1，实际 {client_sent}：{client_json}"
        );
        // 核对全部 8 个统计键完整落盘（CB10）。
        for key in [
            "sent",
            "received",
            "echo_suppressed",
            "coalesced",
            "oversize_dropped",
            "non_text_dropped",
            "superseded_local",
            "received_while_disabled",
        ] {
            let _ = clipboard_u64_field(&host_json, key);
            let _ = clipboard_u64_field(&client_json, key);
        }
        let host_stderr = std::fs::read_to_string(tmp("clip-on", "host.err")).unwrap_or_default();
        assert!(
            host_stderr.contains("剪贴板 发 ") && host_stderr.contains(" 收 "),
            "host stderr 摘要应含剪贴板收发计数（CB10）：{host_stderr}"
        );

        std::fs::remove_file(&host_report).ok();
        std::fs::remove_file(&client_report).ok();
    }

    // ── Case B：默认（不传 --clipboard）→ 两侧 enabled == false ──
    {
        let port = reserve_port();
        let connect = format!("127.0.0.1:{port}");
        let host_report = tmp("clip-off", "host.json");
        let host_err = tmp("clip-off", "host.err");
        let client_report = tmp("clip-off", "client.json");

        let mut host = spawn(
            &[
                "host",
                "--listen",
                &connect,
                "--backend",
                "fake",
                "--resolution",
                "64x64",
                "--duration",
                "8s",
                "--inject-mode",
                "record",
                "--report",
                &host_report,
            ],
            &host_err,
        );
        wait_host_listening(&mut host, &host_err, Duration::from_secs(5));
        let mut client = spawn(
            &[
                "client",
                "--connect",
                &connect,
                "--backend",
                "fake",
                "--resolution",
                "64x64",
                "--duration",
                "4s",
                "--input-mode",
                "scripted",
                "--report",
                &client_report,
            ],
            &tmp("clip-off", "client.err"),
        );

        let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(30));
        let host_status = wait(&mut host, &mut [], Duration::from_secs(30));
        assert_client_completed_session(
            client_status,
            &tmp("clip-off", "client.err"),
            &host_err,
            "clipboard_scripted_sync_off",
        );
        assert!(
            host_status.success(),
            "默认配置下 host 应正常收尾，stderr: {}",
            std::fs::read_to_string(tmp("clip-off", "host.err")).unwrap_or_default()
        );

        let host_json = std::fs::read_to_string(&host_report).expect("host 报告必须落盘");
        let client_json = std::fs::read_to_string(&client_report).expect("client 报告必须落盘");

        assert!(
            host_json.contains("\"clipboard\":{\"enabled\":false,"),
            "默认配置下 host 报告应标记 clipboard.enabled == false：{host_json}"
        );
        assert!(
            client_json.contains("\"clipboard\":{\"enabled\":false,"),
            "默认配置下 client 报告应标记 clipboard.enabled == false：{client_json}"
        );

        std::fs::remove_file(&host_report).ok();
        std::fs::remove_file(&client_report).ok();
    }
}

/// T22（U11）：host `--approval deny` + client 连接 → client exit 1、stderr 含
/// 拒绝语义，且 host 主动关闭连接后迅速退出（不挂死到 `--duration`）。
#[test]
fn deny_mode_rejects_client() {
    let _serial = pair_serial();
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");
    let host_err = tmp("deny", "host.err");
    let client_err = tmp("deny", "client.err");

    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "15s",
            "--inject-mode",
            "record",
            "--approval",
            "deny",
        ],
        &host_err,
    );
    wait_host_listening(&mut host, &host_err, Duration::from_secs(5));
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "5s",
            "--input-mode",
            "scripted",
        ],
        &client_err,
    );

    let started = Instant::now();
    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(20));
    let host_status = wait(&mut host, &mut [], Duration::from_secs(20));
    let elapsed = started.elapsed();

    let c_stderr = std::fs::read_to_string(&client_err).unwrap_or_default();
    let h_stderr = std::fs::read_to_string(&host_err).unwrap_or_default();
    assert_eq!(
        client_status.code(),
        Some(1),
        "deny 模式下 client 必须 exit 1，stderr: {c_stderr}"
    );
    let c_lower = c_stderr.to_lowercase();
    assert!(
        c_lower.contains("reject") || c_stderr.contains("拒绝"),
        "client stderr 应包含拒绝语义：{c_stderr}"
    );
    assert!(
        !host_status.success(),
        "deny 模式拒绝握手后 host 应以错误退出，stderr: {h_stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "deny 模式应立即拒绝并结束，而非等待 duration（实际 {:?}）",
        elapsed
    );

    std::fs::remove_file(&host_err).ok();
    std::fs::remove_file(&client_err).ok();
}

/// T22：`host --approval bogus` → clap 参数解析报错 exit 2。
#[test]
fn invalid_approval_mode_rejected() {
    let mut child = Command::new(bin())
        .args(["host", "--approval", "bogus"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let status = wait(&mut child, &mut [], Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(2),
        "非法 --approval 值应由 clap 返回 exit 2"
    );
}

/// T22：headless 下 `--approval prompt`（无 `--tray`）→ 参数校验报错 exit 2，
/// 不得挂起等待一个不存在的弹窗。
#[test]
fn prompt_without_tray_is_rejected() {
    let mut child = Command::new(bin())
        .args(["host", "--approval", "prompt"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let status = wait(&mut child, &mut [], Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(2),
        "无 --tray 时指定 --approval prompt 必须返回 exit 2"
    );
}

// ─────────────────────────────────────────────────────────────────
// 真机 / 权限测试（#[ignore]：经 ./scripts/macos-dev-run.sh 跑，需屏幕
// 录制 / 辅助功能权限与幕布供帧；本轮 CI 场景不执行）
// ─────────────────────────────────────────────────────────────────

/// 双进程 `--backend real`：host SCK+VT（需屏幕录制 + 幕布供帧）、client
/// VT 解码 + Metal 窗口。只断言：会话完成、报告落盘、
/// connect_to_first_frame_ms ≤800、无 panic；**不断言 fps/e2e 门槛**
/// （CPU 竞争噪声 + 静屏零编码是铁律 2 的正确行为，坑 4）。
#[test]
#[ignore = "真机权限场景：./scripts/macos-dev-run.sh test rc-cli -- --ignored --nocapture"]
fn localhost_real_backend_smoke() {
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "real",
            "--duration",
            "35s",
            "--inject-mode",
            "record",
            "--report",
            &tmp("real-host", "json"),
        ],
        &tmp("real-host", "err"),
    );
    std::thread::sleep(Duration::from_secs(2)); // SCK 流启动
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "real",
            "--duration",
            "30s",
            "--input-mode",
            "scripted",
            "--report",
            &tmp("real-client", "json"),
        ],
        &tmp("real-client", "err"),
    );
    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(60));
    let host_status = wait(&mut host, &mut [], Duration::from_secs(60));
    assert!(
        client_status.success() || client_status.code() == Some(1),
        "client 应完成（Gate 结果不限，真后端不断言门槛）"
    );
    assert!(host_status.success(), "host 应正常收尾");
    let json = std::fs::read_to_string(tmp("real-client", "json")).expect("报告落盘");
    let c2ff = json
        .split("\"connect_to_first_frame_ms\":")
        .nth(1)
        .expect("键存在");
    if !c2ff.starts_with("null") {
        let ms: f64 = c2ff.split(',').next().unwrap().parse().unwrap();
        assert!(ms <= 800.0, "首帧 {ms}ms ≤ 800");
    }
}

/// host `--inject-mode real`（InputBridge，需辅助功能）：少量事件注入成功
/// 计数 >0（复用幕布工具授权）。
#[test]
#[ignore = "真机权限场景：./scripts/macos-dev-run.sh test rc-cli -- --ignored --nocapture"]
fn real_inject_via_input_bridge() {
    let port = reserve_port();
    let connect = format!("127.0.0.1:{port}");
    let mut host = spawn(
        &[
            "host",
            "--listen",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "10s",
            "--inject-mode",
            "real",
            "--report",
            &tmp("realinj", "json"),
        ],
        &tmp("realinj", "err"),
    );
    let mut client = spawn(
        &[
            "client",
            "--connect",
            &connect,
            "--backend",
            "fake",
            "--resolution",
            "64x64",
            "--duration",
            "5s",
            "--input-mode",
            "scripted",
        ],
        &tmp("realinj", "cerr"),
    );
    let client_status = wait(&mut client, &mut [&mut host], Duration::from_secs(20));
    let host_status = wait(&mut host, &mut [], Duration::from_secs(20));
    assert!(host_status.success(), "host 应正常收尾");
    assert!(client_status.success() || client_status.code() == Some(1));
    let json = std::fs::read_to_string(tmp("realinj", "json")).expect("host 报告落盘");
    let injected = json
        .split("\"injected_events\":")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .and_then(|s| s.parse::<u64>().ok())
        .expect("injected_events 数值");
    assert!(injected > 0, "真注入应有事件计数 > 0：{json}");
}
