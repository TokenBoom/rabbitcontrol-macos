use super::*;

#[test]
fn format_controller_menu_label_renders_owner_assist_modes_and_fallbacks() {
    let base = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "s1".to_string(),
        controller_device_id: "604928235".to_string(),
        controller_device_name: "Alice MacBook".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };
    assert_eq!(
        format_controller_menu_label(&base),
        "Alice MacBook · 本人 · 远控"
    );

    let watch = rc_client_core::host_bridge::ActiveControllerSession {
        controller_device_name: "  ".to_string(),
        is_owner: false,
        mode: "watch_only".to_string(),
        ..base.clone()
    };
    assert_eq!(
        format_controller_menu_label(&watch),
        "设备 604928235 · 协助 · 仅观看"
    );

    let tools = rc_client_core::host_bridge::ActiveControllerSession {
        controller_device_name: String::new(),
        controller_device_id: String::new(),
        is_owner: false,
        mode: "tools".to_string(),
        ..base
    };
    assert_eq!(
        format_controller_menu_label(&tools),
        "未知控制端 · 协助 · 工具箱"
    );
}

#[test]
fn rc_wake_event_filter_matches_only_dedicated_magic_constants() {
    assert!(is_rc_wake_event(
        NSEVENT_TYPE_APPLICATION_DEFINED,
        WAKE_EVENT_SUBTYPE,
        WAKE_EVENT_DATA1
    ));
    // 外部/AppKit 自发 ApplicationDefined 事件（subtype/data1 不匹配）不得被误吞
    assert!(!is_rc_wake_event(NSEVENT_TYPE_APPLICATION_DEFINED, 0, 0));
    assert!(!is_rc_wake_event(
        NSEVENT_TYPE_APPLICATION_DEFINED,
        WAKE_EVENT_SUBTYPE,
        0
    ));
    assert!(!is_rc_wake_event(
        NSEVENT_TYPE_APPLICATION_DEFINED,
        0,
        WAKE_EVENT_DATA1
    ));
    // 非 ApplicationDefined 类型绝不匹配
    assert!(!is_rc_wake_event(1, WAKE_EVENT_SUBTYPE, WAKE_EVENT_DATA1));
}

#[test]
fn accessory_wake_slot_coalesces_and_noops_when_loop_inactive() {
    // 未启动事件循环时安全空操作且不置脏 pending 标志
    ACCESSORY_LOOP_ACTIVE.store(false, Ordering::SeqCst);
    ACCESSORY_WAKE_PENDING.store(false, Ordering::SeqCst);
    wake_agent_app_loop();
    assert!(!try_claim_wake_slot());
    assert!(!ACCESSORY_WAKE_PENDING.load(Ordering::SeqCst));

    // 激活后首次认领成功、高频重复认领被合并去重，消费清零后可再次认领
    ACCESSORY_LOOP_ACTIVE.store(true, Ordering::SeqCst);
    assert!(try_claim_wake_slot());
    assert!(!try_claim_wake_slot());
    ACCESSORY_WAKE_PENDING.swap(false, Ordering::SeqCst);
    assert!(try_claim_wake_slot());

    // 清理全局测试状态
    ACCESSORY_LOOP_ACTIVE.store(false, Ordering::SeqCst);
    ACCESSORY_WAKE_PENDING.store(false, Ordering::SeqCst);
}

#[test]
fn first_tick_never_blocks_and_steady_state_blocks_only_on_first_event() {
    // 冷启动首拍一律非阻塞（防止循环前已入队的信令/托盘事件延迟 500ms）
    assert!(!should_block_event_wait(true, 0));
    assert!(!should_block_event_wait(true, 1));
    // 稳态仅 i == 0 阻塞等待，取到首个事件后后续排空全部非阻塞
    assert!(should_block_event_wait(false, 0));
    assert!(!should_block_event_wait(false, 1));
    assert!(!should_block_event_wait(false, 63));
}
