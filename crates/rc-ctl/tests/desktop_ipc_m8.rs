#![cfg(unix)]
#![deny(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_ctl::desktop_ipc::{
    acquire_udp_port_lease_guard_at, lookup_cached_lan_addrs_at, parse_valid_lan_addrs,
};

fn unique_short_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let dir = std::path::PathBuf::from(format!(
        "/tmp/rc-ctl-m8-{tag}-{}-{nanos:09}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn parse_valid_lan_addrs_deduplicates_preserves_order_and_rejects_port_zero() {
    let raw = vec![
        " 192.168.1.10:9901 ".to_string(),
        "192.168.1.10:0".to_string(),
        "not-an-addr".to_string(),
        "192.168.1.10:9901".to_string(),
        "192.168.1.20:9901".to_string(),
        "[fe80::1]:9901".to_string(),
        "[fe80::2]:0".to_string(),
        "".to_string(),
    ];
    let parsed = parse_valid_lan_addrs(&raw);
    let expected: Vec<SocketAddr> = vec![
        "192.168.1.10:9901".parse().unwrap(),
        "192.168.1.20:9901".parse().unwrap(),
        "[fe80::1]:9901".parse().unwrap(),
    ];
    assert_eq!(parsed, expected);
}

#[test]
fn lookup_cached_lan_addrs_returns_multi_nic_and_falls_back_on_old_agent_error() {
    let dir = unique_short_dir("lan");
    let sock_path = dir.join("agent.sock");
    let secret_path = dir.join("ipc.secret");
    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::fs::write(&secret_path, format!("{secret}\n")).expect("write secret");

    let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let srv = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let Ok(cloned) = stream.try_clone() else {
                        continue;
                    };
                    let mut reader = BufReader::new(cloned);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let env: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
                    let req = &env["req"];
                    let did = req["target_device_id"].as_str().unwrap_or("");
                    let reply = if did == "123456789" {
                        serde_json::json!({
                            "kind": "lan_addrs",
                            "addrs": ["192.168.1.10:9901", "[fe80::1]:9901"]
                        })
                    } else {
                        // 模拟旧版 rc-host-agent 未知请求返回 Error
                        serde_json::json!({
                            "kind": "error",
                            "message": "IPC 请求解析失败: unknown variant `lookup_lan_addrs`"
                        })
                    };
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    let _ = stream.write_all(&bytes);
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let addrs = lookup_cached_lan_addrs_at(&sock_path, &secret_path, "123456789");
    assert_eq!(
        addrs,
        vec![
            "192.168.1.10:9901".to_string(),
            "[fe80::1]:9901".to_string()
        ]
    );

    let fallback = lookup_cached_lan_addrs_at(&sock_path, &secret_path, "999999999");
    assert!(
        fallback.is_empty(),
        "old-agent error must fall back cleanly to empty vec"
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn udp_port_lease_guard_survives_transient_busy_and_drops_cleanly_mid_renew() {
    let dir = unique_short_dir("lease");
    let sock_path = dir.join("agent.sock");
    let secret_path = dir.join("ipc.secret");
    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::fs::write(&secret_path, format!("{secret}\n")).expect("write secret");

    let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");

    type RecordedOps = Arc<Mutex<Vec<(String, Option<u64>)>>>;
    let stop = Arc::new(AtomicBool::new(false));
    let ops: RecordedOps = Arc::new(Mutex::new(Vec::new()));
    let renew_count = Arc::new(AtomicUsize::new(0));
    let in_second_renew = Arc::new(AtomicBool::new(false));

    let stop_bg = Arc::clone(&stop);
    let ops_bg = Arc::clone(&ops);
    let renew_bg = Arc::clone(&renew_count);
    let in_second_bg = Arc::clone(&in_second_renew);

    let srv = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let Ok(cloned) = stream.try_clone() else {
                        continue;
                    };
                    let mut reader = BufReader::new(cloned);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let env: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
                    assert_eq!(env["secret"].as_str(), Some(secret));
                    let req = &env["req"];
                    let op = req["op"].as_str().unwrap_or("").to_string();
                    let reply = match op.as_str() {
                        "acquire_p2p_udp_port" => {
                            let port = req["port"].as_u64();
                            ops_bg.lock().unwrap().push((op, port));
                            serde_json::json!({ "kind": "p2p_udp_port_lease", "lease_id": 77 })
                        }
                        "renew_p2p_udp_port" => {
                            let lid = req["lease_id"].as_u64();
                            let n = renew_bg.fetch_add(1, Ordering::AcqRel) + 1;
                            ops_bg.lock().unwrap().push((op, lid));
                            if n == 1 {
                                // 首次续期模拟瞬时并发忙碌错误，验证不会提前放弃续期循环。
                                serde_json::json!({
                                    "kind": "error",
                                    "message": "本地服务并发请求过多，请稍后重试"
                                })
                            } else {
                                // 第 2 次续期轻微慢响应，验证在途续期时 drop(guard) 无死锁且先等续期结束再释放。
                                in_second_bg.store(true, Ordering::Release);
                                std::thread::sleep(Duration::from_millis(60));
                                serde_json::json!({ "kind": "ok" })
                            }
                        }
                        "release_p2p_udp_port" => {
                            let lid = req["lease_id"].as_u64();
                            ops_bg.lock().unwrap().push((op, lid));
                            serde_json::json!({ "kind": "ok" })
                        }
                        _ => serde_json::json!({ "kind": "error", "message": "unexpected" }),
                    };
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    let _ = stream.write_all(&bytes);
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // port == 0 直接短路返回 None。
    assert!(
        acquire_udp_port_lease_guard_at(&sock_path, &secret_path, 0, 30_000, Duration::ZERO,)
            .is_none()
    );

    // renew_interval = Duration::ZERO 会被安全夹紧至 >= 10ms，不会忙等风暴。
    let guard =
        acquire_udp_port_lease_guard_at(&sock_path, &secret_path, 51234, 30_000, Duration::ZERO)
            .expect("must acquire lease guard");

    // 等待第 2 次续期进入处理中（证明第 1 次瞬时 busy 错误未杀死续期线程）。
    let deadline = Instant::now() + Duration::from_secs(2);
    while !in_second_renew.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        in_second_renew.load(Ordering::Acquire),
        "must retry renewal after transient busy error"
    );

    // 在第 2 次续期处理中释放 RAII 守卫：应无死锁并在 500ms 内完成，且 release 严格排在所有 renew 之后。
    let drop_start = Instant::now();
    drop(guard);
    assert!(
        drop_start.elapsed() < Duration::from_millis(500),
        "drop during in-flight renew must complete promptly"
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();

    let recorded = ops.lock().unwrap().clone();
    assert_eq!(
        recorded.first(),
        Some(&("acquire_p2p_udp_port".to_string(), Some(51234)))
    );
    assert!(
        renew_count.load(Ordering::Acquire) >= 2,
        "expected >=2 renew attempts, got {:?}",
        recorded
    );
    assert_eq!(
        recorded.last(),
        Some(&("release_p2p_udp_port".to_string(), Some(77)))
    );

    let _ = std::fs::remove_dir_all(&dir);
}
