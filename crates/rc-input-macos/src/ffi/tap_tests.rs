use super::*;

/// 掩码覆盖表（离线，纯函数）：14 种类型一个不多一个不少。
/// 逐个按 CGEventType 判别值断言，防止表被误删/误改。
#[test]
fn interest_types_cover_exactly_the_contract_set() {
    let types = interest_types();
    let discriminants: Vec<u32> = types.iter().map(|t| *t as u32).collect();
    assert_eq!(
        discriminants,
        vec![
            5,  // MouseMoved
            6,  // LeftMouseDragged
            7,  // RightMouseDragged
            27, // OtherMouseDragged
            1,  // LeftMouseDown
            2,  // LeftMouseUp
            3,  // RightMouseDown
            4,  // RightMouseUp
            25, // OtherMouseDown
            26, // OtherMouseUp
            22, // ScrollWheel
            12, // FlagsChanged
            10, // KeyDown
            11, // KeyUp
        ],
        "事件源 mask 必须与文档列出的类型一一对应"
    );
    // 重复订阅同一类型是常见笔误，显式排除。
    let mut seen = std::collections::HashSet::new();
    for t in &types {
        assert!(seen.insert(*t as u32), "重复订阅 {t:?}");
    }
}

/// flags_state_snapshot 是纯查询：调用不 panic，且值能安全穿过
/// `modifiers_from_state_flags` 的位过滤——真实机器上快照可能带
/// 设备相关位（本机实测见过 0x2000_0000，随输入设备而变），映射
/// 必须只认四个设备无关修饰键位、其余一律忽略。
#[test]
fn flags_state_snapshot_is_queriable() {
    use rc_input::batch::modifier_bits as b;
    let snap = flags_state_snapshot();
    let mapped = crate::capture::modifiers_from_state_flags(snap);
    assert_eq!(
        mapped & !(b::LEFT_CTRL | b::LEFT_SHIFT | b::LEFT_ALT | b::LEFT_GUI),
        0,
        "快照 {snap:#x} 里设备相关位必须被映射过滤，不得泄漏进 rc 修饰键位"
    );
}

/// tap 线程生命周期（真机，**无需授权**）：未授权机器上
/// `CGEventTapCreate` 返回 NULL → 立即 [`InputError::TapCreateFailed`]
/// （显式失败而非静默空转）；授权机器上握手 `Ok` 且 stop 后线程在
/// 一个 100ms 分片内干净退出（发送端 drop → 接收端 Disconnected）。
/// 两种机器形态都不得悬挂。
#[test]
fn tap_thread_lifecycle_never_hangs() {
    match spawn_tap_thread() {
        Ok((rx, ctl)) => {
            ctl.stop.store(true, Ordering::Release);
            // 线程退出时会 drop 发送端：500ms 余量（分片 100ms）后
            // 通道必然断开。
            std::thread::sleep(Duration::from_millis(500));
            let rx = rx.lock().expect("tap channel lock");
            assert!(
                matches!(
                    rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Disconnected)
                ),
                "stop 置位后 tap 线程必须退出（通道应已断开）"
            );
        }
        Err(e @ InputError::TapCreateFailed(_)) => {
            // 未授权机器（无辅助功能/输入监控）：tap 创建被系统拒绝，
            // 这是设计内的显式失败路径。
            let msg = e.to_string();
            assert!(msg.contains("辅助功能"), "错误信息应指向授权路径：{msg}");
        }
        Err(other) => panic!("意外错误（既不是成功也不是 TapCreateFailed）：{other:?}"),
    }
}

/// 有界通道容量常量回归锁：改小会放大正常突发下的丢弃，改大失去
/// 背压意义——审计修复（无界 → 有界 256）的数值不许悄悄漂移。
#[test]
fn tap_channel_capacity_is_256() {
    assert_eq!(TAP_CHANNEL_CAP, 256);
}

/// 丢最旧语义（离线，纯逻辑）：容量 2 填满后投第 3 条 → 最旧被丢、
/// 最新两按序保留、丢弃计数 +1；消费侧持锁时降级丢当前并计数。
///
/// （Disconnected 分支在当前接线里不可达——回调闭包自身持有接收端
/// 的 Arc 强引用，接收端不可能在回调运行中被释放——该分支是防御
/// 性保留，行为与旧版 `let _ = tx.send(..)` 一致：静默忽略。）
#[test]
fn send_drop_oldest_drops_oldest_and_counts() {
    use crate::capture::RawKind;

    fn scroll(wheel1: i64) -> RawCgEvent {
        RawCgEvent {
            kind: RawKind::Scroll,
            x: 0.0,
            y: 0.0,
            button: 0,
            keycode: 0,
            wheel1,
            wheel2: 0,
            event_flags: 0,
            state_flags: 0,
        }
    }

    // 常规路径：满 → 丢最旧 → 新事件入队
    let (tx, rx) = std::sync::mpsc::sync_channel(2);
    let rx = Mutex::new(rx);
    let dropped = AtomicU64::new(0);
    tx.send(scroll(1)).unwrap();
    tx.send(scroll(2)).unwrap();
    assert!(
        send_drop_oldest(&tx, &rx, &dropped, scroll(3)),
        "腾位后当前事件必须入队"
    );
    assert_eq!(dropped.load(Ordering::Relaxed), 1, "恰丢 1 条（最旧）");
    {
        let guard = rx.lock().unwrap();
        assert_eq!(guard.try_recv().unwrap().wheel1, 2, "最旧（1）被丢");
        assert_eq!(guard.try_recv().unwrap().wheel1, 3, "最新（3）在队");
        assert!(guard.try_recv().is_err(), "通道里只剩 2 条");
    }

    // 消费侧持锁（模拟正在收干）：try_lock 失败 → 丢当前、计数，
    // 队列原样保留、绝不阻塞。
    tx.send(scroll(4)).unwrap();
    tx.send(scroll(5)).unwrap(); // 重新填满
    {
        let _guard = rx.lock().unwrap();
        assert!(
            !send_drop_oldest(&tx, &rx, &dropped, scroll(6)),
            "持锁时当前事件只能丢弃（降级路径，不等待锁）"
        );
    }
    assert_eq!(dropped.load(Ordering::Relaxed), 2, "丢当前也计 1");
    {
        let guard = rx.lock().unwrap();
        assert_eq!(guard.try_recv().unwrap().wheel1, 4, "队头未被触碰");
        assert_eq!(guard.try_recv().unwrap().wheel1, 5, "队尾未被触碰");
        assert!(guard.try_recv().is_err(), "当前事件（6）被丢");
    }
}
