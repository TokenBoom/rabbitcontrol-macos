use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_session::clipboard::{ClipboardAction, ClipboardBackend, ClipboardChannel, ClipboardConfig};
use rc_types::Result;

use super::async_backend::PasteboardWorker;
use super::*;

fn spawn_stoppable_test_backend<F>(factory: F) -> AsyncPasteboardBackend
where
    F: FnMut() -> Result<Box<dyn ClipboardBackend>> + Send + 'static,
{
    PasteboardWorker::spawn(true, Box::new(factory)).acquire_handle()
}

fn stop_worker_cleanly(worker: &PasteboardWorker) {
    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
    st.stop = true;
    worker.cv.notify_all();
}

#[derive(Default)]
struct MockClipboardState {
    change_count: u64,
    text: Option<String>,
    read_calls: usize,
    write_calls: usize,
    written_history: Vec<String>,
}

struct MockClipboardGate {
    block_reads: AtomicBool,
    in_read_notify: Mutex<bool>,
    in_read_cv: Condvar,
    release_read_cv: Condvar,
    block_writes: AtomicBool,
    release_write_cv: Condvar,
}

impl MockClipboardGate {
    fn new() -> Self {
        Self {
            block_reads: AtomicBool::new(false),
            in_read_notify: Mutex::new(false),
            in_read_cv: Condvar::new(),
            release_read_cv: Condvar::new(),
            block_writes: AtomicBool::new(false),
            release_write_cv: Condvar::new(),
        }
    }
}

struct MockClipboardBackend {
    shared: Arc<Mutex<MockClipboardState>>,
    gate: Arc<MockClipboardGate>,
}

impl ClipboardBackend for MockClipboardBackend {
    fn change_count(&mut self) -> Result<u64> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.change_count)
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        if self.gate.block_reads.load(Ordering::Acquire) {
            let mut flag = self
                .gate
                .in_read_notify
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *flag = true;
            self.gate.in_read_cv.notify_all();
            while self.gate.block_reads.load(Ordering::Acquire) {
                flag = self
                    .gate
                    .release_read_cv
                    .wait(flag)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.read_calls += 1;
        Ok(st.text.clone())
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        if self.gate.block_writes.load(Ordering::Acquire) {
            let mut flag = self
                .gate
                .in_read_notify
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while self.gate.block_writes.load(Ordering::Acquire) {
                flag = self
                    .gate
                    .release_write_cv
                    .wait(flag)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.write_calls += 1;
        st.written_history.push(text.to_string());
        // 精确模拟真实 NspasteboardBackend::write_text 的行为：
        // 写入空串清空 flavor 后 read_text 返回 None，且显式递增 change_count。
        st.text = if text.is_empty() {
            None
        } else {
            Some(text.to_string())
        };
        st.change_count = st.change_count.wrapping_add(1);
        Ok(())
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

#[test]
fn async_backend_cb5_echo_suppression_and_no_spurious_read_after_write() {
    let shared = Arc::new(Mutex::new(MockClipboardState::default()));
    let gate = Arc::new(MockClipboardGate::new());
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);

    let mut backend = spawn_stoppable_test_backend(move || {
        Ok(Box::new(MockClipboardBackend {
            shared: Arc::clone(&s_clone),
            gate: Arc::clone(&g_clone),
        }))
    });

    let mut ch = ClipboardChannel::new(ClipboardConfig::default());
    // 首拍建立基线
    assert_eq!(
        ch.pump_local(&mut backend, 1_000).unwrap(),
        ClipboardAction::Idle
    );

    // 1) 写入非空对端文本：立刻命中 CB5 回声抑制，且后台落盘后不得触发冗余 read_text 或二次自增 change_count
    ch.on_peer_text(&mut backend, "hello-peer").unwrap();
    assert_eq!(
        ch.pump_local(&mut backend, 3_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(ch.stats().echo_suppressed, 1);

    assert!(wait_until(Duration::from_millis(500), || {
        shared.lock().unwrap().write_calls == 1
    }));
    // 等待足够时间超过 2 个 50ms 轮询周期，确认后台未误判自写为本机变更
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        ch.pump_local(&mut backend, 130_000).unwrap(),
        ClipboardAction::Idle
    );
    {
        let st = shared.lock().unwrap();
        assert_eq!(st.written_history, vec!["hello-peer".to_string()]);
        assert_eq!(
            st.read_calls, 0,
            "worker must refresh raw_last_count after write_text without spurious read_text"
        );
    }

    // 2) 写入空串同样不得触发冗余 read_text 或把 latest_text 翻成 None 引发非文本丢弃计数漂移
    ch.on_peer_text(&mut backend, "").unwrap();
    assert_eq!(
        ch.pump_local(&mut backend, 141_000).unwrap(),
        ClipboardAction::Idle
    );
    assert!(wait_until(Duration::from_millis(500), || {
        shared.lock().unwrap().write_calls == 2
    }));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        ch.pump_local(&mut backend, 270_000).unwrap(),
        ClipboardAction::Idle
    );
    {
        let st = shared.lock().unwrap();
        assert_eq!(st.read_calls, 0);
    }
    assert_eq!(ch.stats().non_text_dropped, 0);
}

#[test]
fn async_backend_cb6_silent_baseline_sync_prevents_pre_session_leak() {
    let shared = Arc::new(Mutex::new(MockClipboardState {
        change_count: 10,
        text: Some("secret-before-session-1".to_string()),
        ..Default::default()
    }));
    let gate = Arc::new(MockClipboardGate::new());
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);

    // 使用非停机共享 worker 完整复现：会话 1 -> active_handles 归 0 休眠 -> 本机离线复制隐私 -> 会话 2 激活
    let worker = PasteboardWorker::spawn(
        false,
        Box::new(move || {
            Ok(Box::new(MockClipboardBackend {
                shared: Arc::clone(&s_clone),
                gate: Arc::clone(&g_clone),
            }))
        }),
    );

    // 1) 会话 1：会话前本机已有剪贴板内容绝不外发（CB6）
    let mut handle1 = worker.acquire_handle();
    let c0 = handle1.change_count().unwrap();
    assert_eq!(handle1.read_text().unwrap(), None);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        handle1.change_count().unwrap(),
        c0,
        "pre-existing clipboard before session 1 must not trigger change"
    );

    // 2) 会话 1 内本机复制新内容 -> 正常同步到共享快照
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("copied-during-session-1".to_string());
    }
    assert!(wait_until(Duration::from_millis(500), || {
        handle1.change_count().unwrap() > c0
    }));
    assert_eq!(
        handle1.read_text().unwrap().as_deref(),
        Some("copied-during-session-1")
    );

    // 3) 会话 1 结束（active_handles: 1 -> 0），工作线程进入休眠
    drop(handle1);
    std::thread::sleep(Duration::from_millis(80));

    // 4) 无会话期间用户在本机复制敏感内容
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("secret-copied-between-sessions".to_string());
    }

    // 5) 会话 2 启动（active_handles: 0 -> 1）：工作线程必须静默基线对齐，绝不把会话前隐私推给新会话！
    let mut handle2 = worker.acquire_handle();
    let mut ch2 = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        ch2.pump_local(&mut handle2, 1_000).unwrap(),
        ClipboardAction::Idle
    );
    std::thread::sleep(Duration::from_millis(140));
    assert_eq!(
        ch2.pump_local(&mut handle2, 150_000).unwrap(),
        ClipboardAction::Idle,
        "CB6 violation: clipboard copied between sessions must never leak on session 2 connect"
    );

    // 6) 会话 2 启动之后的新本机复制仍正常推送
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("copied-during-session-2".to_string());
    }
    assert!(wait_until(Duration::from_millis(500), || {
        matches!(
            ch2.pump_local(&mut handle2, 300_000).unwrap(),
            ClipboardAction::SendToPeer(ref s) if s == "copied-during-session-2"
        )
    }));

    drop(handle2);
    stop_worker_cleanly(&worker);
}

#[test]
fn async_backend_aba_stale_read_never_overwrites_newer_peer_write() {
    let shared = Arc::new(Mutex::new(MockClipboardState::default()));
    let gate = Arc::new(MockClipboardGate::new());
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);

    let mut backend = spawn_stoppable_test_backend(move || {
        Ok(Box::new(MockClipboardBackend {
            shared: Arc::clone(&s_clone),
            gate: Arc::clone(&g_clone),
        }))
    });

    // 等 worker 初始化完毕
    std::thread::sleep(Duration::from_millis(80));

    // 让下一次底层 read_text 阻塞（模拟 Handoff XPC 卡顿）
    gate.block_reads.store(true, Ordering::Release);
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("stale-local-handoff".to_string());
    }

    // 等待 worker 进入阻塞的 read_text
    {
        let mut flag = gate.in_read_notify.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !*flag && Instant::now() < deadline {
            let (next, _) = gate
                .in_read_cv
                .wait_timeout(flag, Duration::from_millis(50))
                .unwrap();
            flag = next;
        }
        assert!(*flag, "worker must enter blocked read_text");
    }

    // 当 worker 卡在旧读期间，主线程的 change_count / read_text / write_text 必须全部 < 5ms 非阻塞返回！
    let t0 = Instant::now();
    let _ = backend.change_count().unwrap();
    let _ = backend.read_text().unwrap();
    backend.write_text("newer-peer-wins").unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(20),
        "main-thread clipboard calls must stay non-blocking while worker XPC is stalled: {:?}",
        t0.elapsed()
    );
    let cc_after_write = backend.change_count().unwrap();
    assert_eq!(
        backend.read_text().unwrap().as_deref(),
        Some("newer-peer-wins")
    );

    // 放行被卡住的陈旧 read_text，验证陈旧读结果被 write_gen 护栏丢弃，且 "newer-peer-wins" 最终落盘
    gate.block_reads.store(false, Ordering::Release);
    gate.release_read_cv.notify_all();

    assert!(wait_until(Duration::from_millis(500), || {
        shared
            .lock()
            .unwrap()
            .written_history
            .last()
            .map(String::as_str)
            == Some("newer-peer-wins")
    }));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        backend.read_text().unwrap().as_deref(),
        Some("newer-peer-wins"),
        "stale read must never overwrite newer peer write"
    );
    assert_eq!(
        backend.change_count().unwrap(),
        cc_after_write,
        "discarded stale read must not bump change_count"
    );
}

#[test]
fn async_backend_drop_is_bounded_even_when_worker_blocked_in_xpc() {
    let shared = Arc::new(Mutex::new(MockClipboardState::default()));
    let gate = Arc::new(MockClipboardGate::new());
    let factory_calls = Arc::new(AtomicUsize::new(0));
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);
    let fc_clone = Arc::clone(&factory_calls);

    let mut backend = spawn_stoppable_test_backend(move || {
        fc_clone.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(MockClipboardBackend {
            shared: Arc::clone(&s_clone),
            gate: Arc::clone(&g_clone),
        }))
    });

    assert!(wait_until(Duration::from_millis(500), || {
        factory_calls.load(Ordering::Acquire) == 1
    }));

    // 让底层 write_text 永久卡住（模拟 10s XPC 阻塞），触发一次写入后立刻 Drop
    gate.block_writes.store(true, Ordering::Release);
    backend.write_text("stalled-write").unwrap();
    std::thread::sleep(Duration::from_millis(30));

    let drop_start = Instant::now();
    drop(backend);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(300),
        "Drop must stay bounded (<=150ms + margin) even when worker is stuck in XPC: {drop_elapsed:?}"
    );

    // 释放阻塞以便后台线程整洁退出
    gate.block_writes.store(false, Ordering::Release);
    gate.release_write_cv.notify_all();
}

#[test]
fn async_backend_factory_error_throttles_without_busy_spin_and_recovers() {
    let shared = Arc::new(Mutex::new(MockClipboardState::default()));
    let gate = Arc::new(MockClipboardGate::new());
    let factory_attempts = Arc::new(AtomicUsize::new(0));
    let allow_init = Arc::new(AtomicBool::new(false));
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);
    let attempts_clone = Arc::clone(&factory_attempts);
    let allow_clone = Arc::clone(&allow_init);

    let mut backend = spawn_stoppable_test_backend(move || {
        attempts_clone.fetch_add(1, Ordering::AcqRel);
        if !allow_clone.load(Ordering::Acquire) {
            return Err(rc_types::Error::Io(std::io::Error::other(
                "simulated unavailable pasteboard",
            )));
        }
        Ok(Box::new(MockClipboardBackend {
            shared: Arc::clone(&s_clone),
            gate: Arc::clone(&g_clone),
        }))
    });

    // 并发写入 pending_write，同时 factory 持续报错约 160ms：
    // 若存在忙等空转，160ms 内调用次数会飙升到数万次；正确退避（50ms）下应严格 <= 8 次。
    backend.write_text("pending-while-unavailable").unwrap();
    std::thread::sleep(Duration::from_millis(160));
    let calls_during_err = factory_attempts.load(Ordering::Acquire);
    assert!(
        (1..=8).contains(&calls_during_err),
        "factory error retry must throttle to ~50ms without busy-spin, got {calls_during_err} calls in 160ms"
    );

    // 恢复粘贴板可用后，之前排队的写入必须被正常落盘，且后续恢复正常工作
    allow_init.store(true, Ordering::Release);
    assert!(wait_until(Duration::from_millis(500), || {
        shared.lock().unwrap().written_history == vec!["pending-while-unavailable".to_string()]
    }));
}

#[test]
fn async_backend_multi_handle_isolation_prevents_cross_session_leak_and_clears_stale_dedup() {
    let shared = Arc::new(Mutex::new(MockClipboardState {
        change_count: 42,
        text: Some("pre-existing".to_string()),
        ..Default::default()
    }));
    let gate = Arc::new(MockClipboardGate::new());
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);

    let worker = PasteboardWorker::spawn(
        false,
        Box::new(move || {
            Ok(Box::new(MockClipboardBackend {
                shared: Arc::clone(&s_clone),
                gate: Arc::clone(&g_clone),
            }))
        }),
    );

    let mut handle_a = worker.acquire_handle();
    let mut handle_b = worker.acquire_handle();
    let mut handle_host = worker.acquire_handle();

    let mut ch_a = ClipboardChannel::new(ClipboardConfig::default());
    let mut ch_b = ClipboardChannel::new(ClipboardConfig::default());
    let mut ch_host = ClipboardChannel::new(ClipboardConfig::default());

    // 1) CB6 首拍建立基线，且三路 local_copy_generation 完全一致
    assert_eq!(
        ch_a.pump_local(&mut handle_a, 1_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_b.pump_local(&mut handle_b, 1_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_host.pump_local(&mut handle_host, 1_000).unwrap(),
        ClipboardAction::Idle
    );
    let gen0 = handle_a.local_copy_generation().unwrap();
    assert_eq!(handle_b.local_copy_generation(), Some(gen0));
    assert_eq!(handle_host.local_copy_generation(), Some(gen0));

    // 2) 远端 A 写入敏感内容 -> 仅触发 A 自身 CB5 回声抑制，绝不触发 B 或本机 Host 外发！
    assert_eq!(
        ch_a.on_peer_text(&mut handle_a, "secret-from-a").unwrap(),
        ClipboardAction::WrittenLocal("secret-from-a".to_string())
    );
    assert_eq!(
        ch_a.pump_local(&mut handle_a, 200_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(ch_a.stats().echo_suppressed, 1);
    assert_eq!(
        ch_b.pump_local(&mut handle_b, 200_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_host.pump_local(&mut handle_host, 200_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(handle_a.local_copy_generation(), Some(gen0));
    assert_eq!(handle_b.local_copy_generation(), Some(gen0));
    assert_eq!(handle_host.local_copy_generation(), Some(gen0));

    assert!(wait_until(Duration::from_millis(500), || {
        shared.lock().unwrap().written_history == vec!["secret-from-a".to_string()]
    }));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        ch_b.pump_local(&mut handle_b, 400_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_host.pump_local(&mut handle_host, 400_000).unwrap(),
        ClipboardAction::Idle
    );

    // 3) 远端 B 写入 "from-b" 后，A 的旧 last_written("secret-from-a") 被外部写失效通知清除，
    //    随后远端 A 再次发送 "secret-from-a" 时不得被 CB7 误吞，且仍绝不触发 A/Host 外发。
    assert_eq!(
        ch_b.on_peer_text(&mut handle_b, "from-b").unwrap(),
        ClipboardAction::WrittenLocal("from-b".to_string())
    );
    assert_eq!(
        ch_a.pump_local(&mut handle_a, 500_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_a.on_peer_text(&mut handle_a, "secret-from-a").unwrap(),
        ClipboardAction::WrittenLocal("secret-from-a".to_string()),
        "B 覆盖本机剪贴板后，A 再次发送旧文本不得被 CB7 误判重复"
    );
    assert!(wait_until(Duration::from_millis(500), || {
        shared
            .lock()
            .unwrap()
            .written_history
            .last()
            .map(String::as_str)
            == Some("secret-from-a")
            && shared.lock().unwrap().written_history.len() >= 2
    }));

    // 4) 真正的本机外部复制发生后，三路同步观测到相同的 local_copy_generation 递增并读到新文本。
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("real-local-mac-copy".to_string());
    }
    assert!(wait_until(Duration::from_millis(500), || {
        handle_a.local_copy_generation() == Some(gen0 + 1)
    }));
    assert_eq!(handle_b.local_copy_generation(), Some(gen0 + 1));
    assert_eq!(handle_host.local_copy_generation(), Some(gen0 + 1));
    assert_eq!(
        handle_a.read_text().unwrap().as_deref(),
        Some("real-local-mac-copy")
    );
    assert_eq!(
        handle_b.read_text().unwrap().as_deref(),
        Some("real-local-mac-copy")
    );
    assert_eq!(
        handle_host.read_text().unwrap().as_deref(),
        Some("real-local-mac-copy")
    );

    drop(handle_a);
    drop(handle_b);
    drop(handle_host);
    stop_worker_cleanly(&worker);
}

#[test]
fn async_backend_host_overwritten_before_pump_never_leaks_prior_local_text_and_same_tick_cb7_works()
{
    let shared = Arc::new(Mutex::new(MockClipboardState {
        change_count: 10,
        text: Some("initial".to_string()),
        ..Default::default()
    }));
    let gate = Arc::new(MockClipboardGate::new());
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);

    let worker = PasteboardWorker::spawn(
        false,
        Box::new(move || {
            Ok(Box::new(MockClipboardBackend {
                shared: Arc::clone(&s_clone),
                gate: Arc::clone(&g_clone),
            }))
        }),
    );

    // 1) P0-1 回归：先由 B 激活并完成 worker 基线初始化，再产生一次本机复制，使 st.local_latest_text 非空；
    let mut handle_b = worker.acquire_handle();
    let mut ch_b = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        ch_b.pump_local(&mut handle_b, 1_000).unwrap(),
        ClipboardAction::Idle
    );
    std::thread::sleep(Duration::from_millis(80));
    {
        let mut st = shared.lock().unwrap();
        st.change_count += 1;
        st.text = Some("secret-before-host".to_string());
    }
    assert!(wait_until(Duration::from_millis(500), || {
        handle_b.local_copy_generation() == Some(1)
    }));

    // 2) 新接入 HostHandle 建立 CB6 基线，收到远端写入后不先 pump，立刻被 B 覆盖写入：
    //    Host 下一次 pump 必须返回 Idle（绝不外发 "secret-before-host"），且 non_text_dropped == 0！
    let mut handle_host = worker.acquire_handle();
    let mut ch_host = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        ch_host.pump_local(&mut handle_host, 2_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(
        ch_host
            .on_peer_text(&mut handle_host, "from-controller")
            .unwrap(),
        ClipboardAction::WrittenLocal("from-controller".to_string())
    );
    assert_eq!(
        ch_b.on_peer_text(&mut handle_b, "from-b").unwrap(),
        ClipboardAction::WrittenLocal("from-b".to_string())
    );
    assert_eq!(
        ch_host.pump_local(&mut handle_host, 200_000).unwrap(),
        ClipboardAction::Idle,
        "P0-1: 被他路覆盖的未消费自写绝不得触发旧 local_latest_text 隐私外发"
    );
    assert_eq!(ch_host.stats().non_text_dropped, 0);

    // 3) P1-1 回归：write_text 之后 st.local_latest_text 必须立刻作废，避免旧本机文本被失焦句柄复活读出。
    assert_eq!(handle_host.read_text().unwrap(), None);

    // 4) P2-2 回归：同拍不经 pump_local，B 覆盖写入后 Host 再次收到 "from-controller" 不得被 CB7 误吞。
    assert_eq!(
        ch_host
            .on_peer_text(&mut handle_host, "from-controller")
            .unwrap(),
        ClipboardAction::WrittenLocal("from-controller".to_string())
    );
    assert_eq!(
        ch_b.on_peer_text(&mut handle_b, "overwrite-same-tick")
            .unwrap(),
        ClipboardAction::WrittenLocal("overwrite-same-tick".to_string())
    );
    assert_eq!(
        ch_host
            .on_peer_text(&mut handle_host, "from-controller")
            .unwrap(),
        ClipboardAction::WrittenLocal("from-controller".to_string()),
        "P2-2: 同拍未 pump 前已被他路覆盖，重发同文本不得命中陈旧 CB7 去重"
    );

    drop(handle_host);
    drop(handle_b);
    stop_worker_cleanly(&worker);
}

#[test]
fn write_text_with_rollback_restores_previous_clipboard_on_put_failure() {
    use std::cell::RefCell;

    let current: RefCell<Option<Vec<u8>>> = RefCell::new(Some(b"precious-local-text".to_vec()));
    let mut put_calls = 0usize;
    let mut sync_calls = 0usize;

    let res = crate::write_text_with_rollback(
        "remote-payload",
        || current.borrow().clone(),
        || {
            *current.borrow_mut() = None;
            Ok(())
        },
        |bytes| {
            put_calls += 1;
            if put_calls == 1 {
                return Err(rc_types::Error::Io(std::io::Error::other("put failed")));
            }
            *current.borrow_mut() = Some(bytes.to_vec());
            Ok(())
        },
        || {
            sync_calls += 1;
        },
    );
    assert!(res.is_err());
    assert_eq!(
        current.borrow().as_deref(),
        Some(b"precious-local-text".as_slice())
    );
    assert_eq!(sync_calls, 1);

    // 空串显式清空不得读取旧快照或触发回滚
    let mut read_prev_called = false;
    let res_clear = crate::write_text_with_rollback(
        "",
        || {
            read_prev_called = true;
            current.borrow().clone()
        },
        || {
            *current.borrow_mut() = None;
            Ok(())
        },
        |_bytes| panic!("empty write must not call put"),
        || {
            sync_calls += 1;
        },
    );
    assert!(res_clear.is_ok());
    assert!(!read_prev_called);
    assert!(current.borrow().is_none());
}

#[test]
fn async_backend_write_failure_handles_both_timings_and_allows_retry() {
    use std::sync::atomic::AtomicU64;

    struct FailOnceBackend {
        fail_writes: Arc<AtomicBool>,
        block_writes: Arc<AtomicBool>,
        release_cv: Arc<(Mutex<bool>, std::sync::Condvar)>,
        text: Arc<Mutex<Option<String>>>,
        count: Arc<AtomicU64>,
    }

    impl ClipboardBackend for FailOnceBackend {
        fn change_count(&mut self) -> rc_types::Result<u64> {
            Ok(self.count.load(Ordering::Acquire))
        }
        fn read_text(&mut self) -> rc_types::Result<Option<String>> {
            Ok(self.text.lock().unwrap().clone())
        }
        fn write_text(&mut self, text: &str) -> rc_types::Result<()> {
            if self.block_writes.load(Ordering::Acquire) {
                let (lock, cv) = &*self.release_cv;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(rc_types::Error::Io(std::io::Error::other("pasteboard err")));
            }
            *self.text.lock().unwrap() = Some(text.to_string());
            self.count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    // 时序 1：worker 写入失败早于 change_count() → 不伪造 own_write_count，且 take_external_invalidation 清理 CB7 缓存允许重试
    {
        let fail_writes = Arc::new(AtomicBool::new(true));
        let block_writes = Arc::new(AtomicBool::new(false));
        let release_cv = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let text = Arc::new(Mutex::new(None));
        let count = Arc::new(AtomicU64::new(0));

        let f_clone = Arc::clone(&fail_writes);
        let b_clone = Arc::clone(&block_writes);
        let r_clone = Arc::clone(&release_cv);
        let t_clone = Arc::clone(&text);
        let c_clone = Arc::clone(&count);
        let worker = PasteboardWorker::spawn(
            true,
            Box::new(move || {
                Ok(Box::new(FailOnceBackend {
                    fail_writes: Arc::clone(&f_clone),
                    block_writes: Arc::clone(&b_clone),
                    release_cv: Arc::clone(&r_clone),
                    text: Arc::clone(&t_clone),
                    count: Arc::clone(&c_clone),
                }))
            }),
        );
        let mut handle = worker.acquire_handle();
        let mut ch = ClipboardChannel::new(ClipboardConfig::default());
        ch.pump_local(&mut handle, 0).unwrap();
        let cc_before = handle.change_count().unwrap();

        assert_eq!(
            ch.on_peer_text(&mut handle, "retry-me").unwrap(),
            ClipboardAction::WrittenLocal("retry-me".to_string())
        );
        assert!(wait_until(Duration::from_millis(500), || {
            handle.write_error_count() == 1
        }));
        assert_eq!(
            handle.change_count().unwrap(),
            cc_before,
            "时序 1：失败写入不得递增 own_write_count"
        );
        assert!(handle.read_text().unwrap().is_none());
        // 下次 pump_local 经 take_external_invalidation 清空 CB7 last_written
        ch.pump_local(&mut handle, 100_000).unwrap();
        fail_writes.store(false, Ordering::Release);
        assert_eq!(
            ch.on_peer_text(&mut handle, "retry-me").unwrap(),
            ClipboardAction::WrittenLocal("retry-me".to_string()),
            "时序 1：写入失败后重试相同文本不得被 CB7 去重吞掉"
        );
        drop(handle);
        stop_worker_cleanly(&worker);
    }

    // 时序 2：change_count() 发生于 worker 写入失败之前 → 后续 take_external_invalidation 仍必须清掉 last_written 允许重试
    {
        let fail_writes = Arc::new(AtomicBool::new(true));
        let block_writes = Arc::new(AtomicBool::new(true));
        let release_cv = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let text = Arc::new(Mutex::new(None));
        let count = Arc::new(AtomicU64::new(0));

        let f_clone = Arc::clone(&fail_writes);
        let b_clone = Arc::clone(&block_writes);
        let r_clone = Arc::clone(&release_cv);
        let t_clone = Arc::clone(&text);
        let c_clone = Arc::clone(&count);
        let worker = PasteboardWorker::spawn(
            true,
            Box::new(move || {
                Ok(Box::new(FailOnceBackend {
                    fail_writes: Arc::clone(&f_clone),
                    block_writes: Arc::clone(&b_clone),
                    release_cv: Arc::clone(&r_clone),
                    text: Arc::clone(&t_clone),
                    count: Arc::clone(&c_clone),
                }))
            }),
        );
        let mut handle = worker.acquire_handle();
        let mut ch = ClipboardChannel::new(ClipboardConfig::default());
        ch.pump_local(&mut handle, 0).unwrap();

        assert_eq!(
            ch.on_peer_text(&mut handle, "retry-late").unwrap(),
            ClipboardAction::WrittenLocal("retry-late".to_string())
        );
        // 在 worker 阻塞完成前先 pump_local（消费 pending_own_echo）
        ch.pump_local(&mut handle, 100_000).unwrap();

        // 放行 worker，让 write_text 失败
        {
            let (lock, cv) = &*release_cv;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        assert!(wait_until(Duration::from_millis(500), || {
            handle.write_error_count() == 1
        }));

        // 后续 pump_local 经 take_external_invalidation 感知失败并允许同文本重试
        ch.pump_local(&mut handle, 200_000).unwrap();
        block_writes.store(false, Ordering::Release);
        fail_writes.store(false, Ordering::Release);
        assert_eq!(
            ch.on_peer_text(&mut handle, "retry-late").unwrap(),
            ClipboardAction::WrittenLocal("retry-late".to_string()),
            "时序 2：延迟失败后重试相同文本不得被 CB7 去重吞掉"
        );
        drop(handle);
        stop_worker_cleanly(&worker);
    }
}

/// 真机剪贴板读写回环（`#[ignore]`：无需 TCC，但会覆盖当前登录会话的真实剪贴板）。
///
/// 验证：
/// 1. `write_text` 递增 `change_count`，另一个独立 `NspasteboardBackend` 实例
///    经 `PasteboardSynchronize` 也能观测到变更并回读一致的 UTF-8 文本（排除坑 3
///    私有粘贴板假绿）；
/// 2. 清空（无文本 flavor）后 `read_text` 返回 `Ok(None)` 而非错误。
#[test]
#[ignore = "会读写当前登录会话的真实系统剪贴板，需手动触发"]
fn real_pasteboard_write_read_roundtrip() {
    let mut writer = NspasteboardBackend::new().expect("创建 writer 剪贴板后端");
    let mut reader = NspasteboardBackend::new().expect("创建 reader 剪贴板后端");

    let w0 = writer.change_count().expect("writer 初始 change_count");
    let r0 = reader.change_count().expect("reader 初始 change_count");

    let payload = "RabbitControl 剪贴板测试 🐰 line1\nline2";
    writer.write_text(payload).expect("write_text");

    let w1 = writer.change_count().expect("writer 写后 change_count");
    assert!(w1 > w0, "写入后本端 change_count 必须递增: {w0} -> {w1}");

    let r1 = reader.change_count().expect("reader 同步 change_count");
    assert!(
        r1 > r0,
        "独立实例必须通过全局剪贴板观测到变更（排除私有粘贴板坑 3）: {r0} -> {r1}"
    );

    let got = reader.read_text().expect("read_text");
    assert_eq!(got.as_deref(), Some(payload));

    // 写入空串（clear-only）→ 无文本 flavor 状态 → read_text 返回 Ok(None)
    writer.write_text("").expect("clear pasteboard");
    let cleared = reader.read_text().expect("read_text after clear");
    assert_eq!(cleared, None);
}
