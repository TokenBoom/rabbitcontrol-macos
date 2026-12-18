//! UTF-16 回退解码、后台瞬态读重试止损与即时唤醒（nudge）确定性回归测试。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_session::clipboard::{ClipboardAction, ClipboardBackend, ClipboardChannel, ClipboardConfig};
use rc_types::{Error, Result};

use super::async_backend::{wait_for_poll_interval, PasteboardWorker};
use super::{decode_utf16_pasteboard_bytes, AsyncPasteboardBackend, MAX_UTF16_DECODE_BYTES};

fn spawn_stoppable_test_backend<F>(factory: F) -> AsyncPasteboardBackend
where
    F: FnMut() -> Result<Box<dyn ClipboardBackend>> + Send + 'static,
{
    PasteboardWorker::spawn(true, Box::new(factory)).acquire_handle()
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
fn decode_utf16_pasteboard_bytes_handles_bom_endianness_surrogates_and_bounds() {
    let sample = "RabbitControl 粘贴测试 🐰";
    let units: Vec<u16> = sample.encode_utf16().collect();

    // 空字节与仅 BOM 均合法返回空串
    assert_eq!(
        decode_utf16_pasteboard_bytes(&[], false).as_deref(),
        Some("")
    );
    assert_eq!(
        decode_utf16_pasteboard_bytes(&[0xFF, 0xFE], true).as_deref(),
        Some("")
    );
    assert_eq!(
        decode_utf16_pasteboard_bytes(&[0xFE, 0xFF], false).as_deref(),
        Some("")
    );

    // UTF-16LE + BOM
    let mut le_bom = vec![0xFF, 0xFE];
    for &u in &units {
        le_bom.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(
        decode_utf16_pasteboard_bytes(&le_bom, true).as_deref(),
        Some(sample)
    );

    // UTF-16BE + BOM
    let mut be_bom = vec![0xFE, 0xFF];
    for &u in &units {
        be_bom.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(
        decode_utf16_pasteboard_bytes(&be_bom, false).as_deref(),
        Some(sample)
    );

    // 无 BOM：internal 按本机字节序，external 按大端序
    let mut ne_no_bom = Vec::with_capacity(units.len() * 2);
    let mut be_no_bom = Vec::with_capacity(units.len() * 2);
    for &u in &units {
        ne_no_bom.extend_from_slice(&u.to_ne_bytes());
        be_no_bom.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(
        decode_utf16_pasteboard_bytes(&ne_no_bom, false).as_deref(),
        Some(sample)
    );
    assert_eq!(
        decode_utf16_pasteboard_bytes(&be_no_bom, true).as_deref(),
        Some(sample)
    );

    // 奇数长度拒绝
    assert_eq!(
        decode_utf16_pasteboard_bytes(&[0x41, 0x00, 0x42], false),
        None
    );

    // 孤立代理项拒绝（0xD800）
    let mut lone_surrogate = vec![0xFF, 0xFE];
    lone_surrogate.extend_from_slice(&0xD800u16.to_le_bytes());
    assert_eq!(decode_utf16_pasteboard_bytes(&lone_surrogate, false), None);

    // 超限（> MAX_UTF16_DECODE_BYTES）拒绝
    let oversized = vec![0u8; MAX_UTF16_DECODE_BYTES + 2];
    assert_eq!(decode_utf16_pasteboard_bytes(&oversized, false), None);
}

#[test]
fn async_backend_retries_transient_read_error_and_bounds_at_six_attempts() {
    struct FlakyReadState {
        change_count: u64,
        change_count_calls: usize,
        text: Option<String>,
        fail_remaining: usize,
        read_attempts: usize,
    }
    struct FlakyReadBackend {
        st: Arc<Mutex<FlakyReadState>>,
    }
    impl ClipboardBackend for FlakyReadBackend {
        fn change_count(&mut self) -> Result<u64> {
            let mut st = self.st.lock().unwrap();
            st.change_count_calls += 1;
            Ok(st.change_count)
        }
        fn read_text(&mut self) -> Result<Option<String>> {
            let mut st = self.st.lock().unwrap();
            st.read_attempts += 1;
            if st.fail_remaining > 0 {
                st.fail_remaining -= 1;
                return Err(Error::Io(std::io::Error::other("transient xpc error")));
            }
            Ok(st.text.clone())
        }
        fn write_text(&mut self, _text: &str) -> Result<()> {
            Ok(())
        }
    }

    let state = Arc::new(Mutex::new(FlakyReadState {
        change_count: 10,
        change_count_calls: 0,
        text: None,
        fail_remaining: 0,
        read_attempts: 0,
    }));
    let s_clone = Arc::clone(&state);
    let mut backend = spawn_stoppable_test_backend(move || {
        Ok(Box::new(FlakyReadBackend {
            st: Arc::clone(&s_clone),
        }))
    });
    let mut ch = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        ch.pump_local(&mut backend, 0).unwrap(),
        ClipboardAction::Idle
    );
    // 确定性等待后台线程完成首拍基线采样，杜绝固定 sleep 启动竞态
    assert!(
        wait_until(Duration::from_secs(1), || {
            state.lock().unwrap().change_count_calls >= 1
        }),
        "worker must establish initial raw_last_count baseline"
    );

    // 1) 瞬态失败 2 次后第 3 次成功：绝不丢复制
    {
        let mut st = state.lock().unwrap();
        st.change_count = 11;
        st.text = Some("recovered-copy".to_string());
        st.fail_remaining = 2;
        st.read_attempts = 0;
    }
    let mut sent = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut now_us = 200_000u64;
    while Instant::now() < deadline {
        backend.request_immediate_poll();
        if let ClipboardAction::SendToPeer(txt) = ch.pump_local(&mut backend, now_us).unwrap() {
            sent = Some(txt);
            break;
        }
        now_us += 150_000;
        std::thread::sleep(Duration::from_millis(12));
    }
    assert_eq!(sent.as_deref(), Some("recovered-copy"));
    assert_eq!(state.lock().unwrap().read_attempts, 3);

    // 2) 持续损坏的条目最多重试 6 次后推进游标止损，不再无限重读
    {
        let mut st = state.lock().unwrap();
        st.change_count = 12;
        st.text = Some("broken-copy".to_string());
        st.fail_remaining = 100;
        st.read_attempts = 0;
    }
    assert!(wait_until(Duration::from_secs(1), || {
        backend.request_immediate_poll();
        state.lock().unwrap().read_attempts >= 6
    }));
    // 再多等 120ms（超过 2 个 50ms 周期），确认 read_attempts 停在 6，不再增长
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(state.lock().unwrap().read_attempts, 6);

    // 3) 止损后用户产生新复制（change_count=13）拥有全新重试预算，可正常恢复
    {
        let mut st = state.lock().unwrap();
        st.change_count = 13;
        st.text = Some("fresh-after-stoploss".to_string());
        st.fail_remaining = 1;
        st.read_attempts = 0;
    }
    let mut recovered = None;
    let deadline2 = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline2 {
        backend.request_immediate_poll();
        if let ClipboardAction::SendToPeer(txt) = ch.pump_local(&mut backend, now_us).unwrap() {
            recovered = Some(txt);
            break;
        }
        now_us += 150_000;
        std::thread::sleep(Duration::from_millis(12));
    }
    assert_eq!(recovered.as_deref(), Some("fresh-after-stoploss"));
    assert_eq!(state.lock().unwrap().read_attempts, 2);
}

#[test]
fn async_backend_request_immediate_poll_wakes_early_respects_floor_and_factory_backoff() {
    // 1) 确定性早醒验证：将正常周期设为 2s，验证 request_immediate_poll() 在 ~10ms 地板处早醒
    //    （既严格快于正常周期，又绝不 0ms 空转），且覆盖“调用前已达 nudge”（mid-read）与“睡眠中到达 nudge”。
    let worker = PasteboardWorker::new_unstarted();
    let mut handle = worker.acquire_handle();
    let (baseline_gen, nudge_before) = {
        let st = worker.state.lock().unwrap();
        (st.baseline_gen, st.poll_nudge_gen)
    };
    // 1a) mid-read nudge：进入 wait_for_poll_interval 前 poll_nudge_gen 已递增
    handle.request_immediate_poll();
    let t0 = Instant::now();
    let stopped = wait_for_poll_interval(
        &worker,
        baseline_gen,
        nudge_before,
        t0,
        Duration::from_secs(2),
    );
    let elapsed_mid_read = t0.elapsed();
    assert!(!stopped);
    assert!(
        elapsed_mid_read >= Duration::from_millis(8)
            && elapsed_mid_read < Duration::from_millis(500),
        "mid-read nudge 应在 10ms 地板处早醒并远快于 2s 周期，实际 {elapsed_mid_read:?}"
    );

    // 1b) mid-sleep nudge：进入睡眠后 20ms（已超 10ms 地板）通过真实 handle.request_immediate_poll() 唤醒 → 立刻醒来
    let nudge_before_sleep = worker.state.lock().unwrap().poll_nudge_gen;
    let t1 = Instant::now();
    let mut nudge_handle = worker.acquire_handle();
    let nudger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        nudge_handle.request_immediate_poll();
    });
    let stopped_sleep = wait_for_poll_interval(
        &worker,
        baseline_gen,
        nudge_before_sleep,
        t1,
        Duration::from_secs(2),
    );
    let elapsed_mid_sleep = t1.elapsed();
    nudger.join().unwrap();
    assert!(!stopped_sleep);
    assert!(
        elapsed_mid_sleep >= Duration::from_millis(18)
            && elapsed_mid_sleep < Duration::from_millis(500),
        "mid-sleep nudge 应在到达后立即唤醒并远快于 2s 周期，实际 {elapsed_mid_sleep:?}"
    );
    drop(handle);

    // 2) 真实工作线程读中途 nudge 端到端闭环（有界 Condvar 等待 + 确定性基线等待）
    struct BlockReadState {
        change_count: u64,
        change_count_calls: usize,
        text: Option<String>,
        read_calls: usize,
    }
    struct BlockReadGate {
        block_reads: AtomicBool,
        entered: Mutex<bool>,
        entered_cv: Condvar,
        release_cv: Condvar,
    }
    struct BlockReadBackend {
        st: Arc<Mutex<BlockReadState>>,
        gate: Arc<BlockReadGate>,
    }
    impl ClipboardBackend for BlockReadBackend {
        fn change_count(&mut self) -> Result<u64> {
            let mut st = self.st.lock().unwrap();
            st.change_count_calls += 1;
            Ok(st.change_count)
        }
        fn read_text(&mut self) -> Result<Option<String>> {
            if self.gate.block_reads.load(Ordering::Acquire) {
                let mut flag = self.gate.entered.lock().unwrap();
                *flag = true;
                self.gate.entered_cv.notify_all();
                while self.gate.block_reads.load(Ordering::Acquire) {
                    flag = self.gate.release_cv.wait(flag).unwrap();
                }
            }
            let mut st = self.st.lock().unwrap();
            st.read_calls += 1;
            Ok(st.text.clone())
        }
        fn write_text(&mut self, _text: &str) -> Result<()> {
            Ok(())
        }
    }

    let shared = Arc::new(Mutex::new(BlockReadState {
        change_count: 1,
        change_count_calls: 0,
        text: Some("copy-1".to_string()),
        read_calls: 0,
    }));
    let gate = Arc::new(BlockReadGate {
        block_reads: AtomicBool::new(true),
        entered: Mutex::new(false),
        entered_cv: Condvar::new(),
        release_cv: Condvar::new(),
    });
    let s_clone = Arc::clone(&shared);
    let g_clone = Arc::clone(&gate);
    let mut backend = spawn_stoppable_test_backend(move || {
        Ok(Box::new(BlockReadBackend {
            st: Arc::clone(&s_clone),
            gate: Arc::clone(&g_clone),
        }))
    });
    // 确定性等待后台线程建立初始基线（change_count == 1 不触发 read_text）
    assert!(
        wait_until(Duration::from_secs(1), || {
            shared.lock().unwrap().change_count_calls >= 1
        }),
        "worker must establish initial baseline before mutating change_count"
    );

    {
        let mut st = shared.lock().unwrap();
        st.change_count = 2;
        st.text = Some("copy-2".to_string());
    }
    backend.request_immediate_poll();
    {
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        let mut entered = gate.entered.lock().unwrap();
        while !*entered {
            let now = Instant::now();
            assert!(
                now < wait_deadline,
                "timed out waiting for worker to enter read_text"
            );
            let (next, _) = gate
                .entered_cv
                .wait_timeout(entered, wait_deadline.saturating_duration_since(now))
                .unwrap();
            entered = next;
        }
    }
    // 读中途产生第三次复制并立刻 nudge，再放行阻塞读
    {
        let mut st = shared.lock().unwrap();
        st.change_count = 3;
        st.text = Some("copy-3".to_string());
    }
    backend.request_immediate_poll();
    let unblocked_at = Instant::now();
    gate.block_reads.store(false, Ordering::Release);
    gate.release_cv.notify_all();

    assert!(wait_until(Duration::from_secs(1), || {
        shared.lock().unwrap().read_calls >= 2
    }));
    let elapsed = unblocked_at.elapsed();
    assert!(
        elapsed >= Duration::from_millis(8),
        "mid-read nudge 必须遵守 10ms 最小轮询地板，实际耗时 {elapsed:?}"
    );
    assert!(wait_until(Duration::from_millis(500), || {
        backend.read_text().ok().flatten().as_deref() == Some("copy-3")
    }));
    drop(backend);

    // 3) factory() 初始化失败退避期间（wait_for_retry_interval）：高频 nudge 绝不得击穿 50ms 退避引发空转
    let factory_calls = Arc::new(AtomicUsize::new(0));
    let fc_clone = Arc::clone(&factory_calls);
    let mut failing = spawn_stoppable_test_backend(move || {
        fc_clone.fetch_add(1, Ordering::AcqRel);
        Err(Error::Io(std::io::Error::other("pasteboard unavailable")))
    });
    let start = Instant::now();
    for _ in 0..10 {
        failing.request_immediate_poll();
        std::thread::sleep(Duration::from_millis(3));
    }
    let elapsed_retry = start.elapsed();
    let calls = factory_calls.load(Ordering::Acquire);
    assert!(
        calls <= 3,
        "factory 退避期间收到 10 次 nudge 不得击穿 50ms 退避（elapsed={elapsed_retry:?}, calls={calls}）"
    );
}
