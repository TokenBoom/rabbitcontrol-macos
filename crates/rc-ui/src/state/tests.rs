use super::*;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rc_render::Renderer;
use rc_ui::app_prefs::{AppPrefs, ConnectionMode};
use rc_ui::host_bridge::{self, HostApprovalPrompt, HostUpdate};
use rc_ui::metal_attach::Frame;
use rc_ui::server_config::ServerConfig;
use rc_ui::session_bridge::{LayerLease, SessionCommand, SessionHandle, SessionUpdate};

pub(crate) fn build_app_state_for_test() -> AppState {
    use rand::rngs::OsRng;
    use rand::RngCore;
    let mut suffix = [0u8; 8];
    OsRng.fill_bytes(&mut suffix);
    let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let temp_dir = std::env::temp_dir().join(format!("rc-ui-appstate-test-{hex}"));
    let auth_path = temp_dir.join("auth.json");
    let certs_dir = temp_dir.join("certs");
    AppState::with_initial_configs_and_paths(
        ServerConfig::default(),
        AppPrefs::default(),
        auth_path,
        certs_dir,
        Some(temp_dir),
    )
}

pub(crate) fn insert_active_session_for_test(
    state: &AppState,
    active: ActiveSession,
) -> Arc<SessionEntry> {
    let sid = active.id;
    let ident = SessionTargetIdentity::from_meta(&active.meta);
    let entry = Arc::new(SessionEntry::new(
        sid,
        &state.clipboard_broker,
        ident.clone(),
    ));
    state.set_active_input(active.input_target());
    {
        let mut slot = entry.state.lock().unwrap();
        slot.active = Some(active);
    }
    state
        .sessions
        .write()
        .unwrap()
        .insert(Arc::clone(&entry), ident);
    entry
}

pub(crate) fn insert_empty_session_entry_for_test(
    state: &AppState,
    sid: u64,
    ident: SessionTargetIdentity,
) -> Arc<SessionEntry> {
    let entry = Arc::new(SessionEntry::new(
        sid,
        &state.clipboard_broker,
        ident.clone(),
    ));
    state
        .sessions
        .write()
        .unwrap()
        .insert(Arc::clone(&entry), ident);
    entry
}

fn prepare_stage_rect<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    frame: Frame,
    send_stage_rect: impl FnOnce(&H, Frame),
) -> Option<(u64, LayerLease, Frame)> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_mut()?;
    if active.disconnecting {
        return None;
    }
    active.last_stage_frame = Some(frame);
    let effective = active.effective_layer_frame(frame);
    send_stage_rect(&active.handle, effective);
    active
        .layer_state
        .attached_lease()
        .map(|lease| (active.id, lease, effective))
}

struct DropSpyRenderer {
    dropped: Arc<AtomicBool>,
}

impl Renderer for DropSpyRenderer {
    fn present(
        &mut self,
        _frame: rc_decode::DecodedFrame,
    ) -> rc_types::Result<rc_types::Timestamp> {
        Ok(rc_types::Timestamp(0))
    }

    fn resize(&mut self, _size: (u32, u32)) -> rc_types::Result<()> {
        Ok(())
    }

    fn set_vsync(&mut self, _on: bool) {}

    fn set_cursor(&mut self, _pos: (i32, i32), _visible: bool) {}
}

impl Drop for DropSpyRenderer {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeSessionHandle {
    commands: Mutex<Vec<SessionCommand>>,
}

impl FakeSessionHandle {
    fn send(&self, cmd: SessionCommand) {
        self.commands.lock().unwrap().push(cmd);
    }

    fn commands(&self) -> Vec<SessionCommand> {
        self.commands.lock().unwrap().clone()
    }
}

fn make_lease(addr: usize) -> (LayerLease, Arc<AtomicBool>) {
    let dropped = Arc::new(AtomicBool::new(false));
    let renderer: Arc<Mutex<Box<dyn Renderer>>> = Arc::new(Mutex::new(Box::new(DropSpyRenderer {
        dropped: Arc::clone(&dropped),
    })));
    let lease = LayerLease::from_renderer(renderer, addr).expect("non-zero addr");
    (lease, dropped)
}

fn sample_frame(w: f64, h: f64) -> Frame {
    Frame {
        x: 0.0,
        y: 0.0,
        width: w,
        height: h,
    }
}

#[test]
fn default_devices_match_spec_6_0() {
    let state = AppState::new_for_test();
    let devices = state.devices();
    assert_eq!(devices.len(), 3);
    assert_eq!(devices[0].name, "DESKTOP-Q5Q8E8R");
    assert_eq!(devices[1].name, "yii's MacBook Pro");
    assert_eq!(devices[2].name, "Y 的 Mac mini");
    assert!(devices.iter().all(|d| d.online && !d.is_local));
}

#[test]
fn dropped_key_counter_increments() {
    let state = AppState::new_for_test();
    assert_eq!(state.dropped_keys_count(), 0);
    assert_eq!(state.record_dropped_key(), 1);
    assert_eq!(state.record_dropped_key(), 2);
    assert_eq!(state.dropped_keys_count(), 2);
}

#[test]
fn with_initial_configs_restores_saved_custom_host_password() {
    let state = AppState::with_initial_configs(
        ServerConfig::default(),
        AppPrefs {
            custom_host_password: Some("SAVED420".to_string()),
            ..Default::default()
        },
    );
    let snap = state.host.lock().unwrap().snapshot();
    assert!(snap.custom_password);
    assert_eq!(snap.password, "SAVED420");
}

#[test]
fn with_initial_configs_fails_closed_on_weak_legacy_custom_host_password() {
    for weak in [
        "1",
        "SAVED42",
        "   ",
        "bad pass",
        "bad\npass",
        "中文密码1234",
    ] {
        let state = AppState::with_initial_configs(
            ServerConfig::default(),
            AppPrefs {
                custom_host_password: Some(weak.to_string()),
                ..Default::default()
            },
        );
        let snap = state.host.lock().unwrap().snapshot();
        assert!(
            !snap.custom_password,
            "weak legacy password {weak:?} must fail closed to temp code"
        );
        assert_eq!(snap.password.chars().count(), 8);
        assert_ne!(snap.password, weak);
    }

    let passwordless = AppState::with_initial_configs(
        ServerConfig::default(),
        AppPrefs {
            custom_host_password: Some(String::new()),
            ..Default::default()
        },
    );
    let pl_snap = passwordless.host.lock().unwrap().snapshot();
    assert!(pl_snap.custom_password);
    assert!(pl_snap.password.is_empty());
}

#[test]
fn apply_loaded_custom_host_password_regenerates_temp_code_on_rebind_fallback() {
    let mut rt = HostRuntime::new();
    // 场景 1：旧目录为固定自定义密码，重绑到无自定义密码目录时必须重生成 8 位临时码（不得残留旧自定义密码）
    rt.password = "OldCustom1".to_string();
    rt.custom_password = true;
    rt.apply_loaded_custom_host_password(None, "测试重绑");
    assert!(!rt.custom_password);
    assert_eq!(rt.password.chars().count(), 8);
    assert_ne!(rt.password, "OldCustom1");

    // 场景 2：旧目录为无密码空串，重绑到含不合规短口令目录时必须 fail-closed 重生成 8 位临时码
    rt.password.clear();
    rt.custom_password = true;
    rt.apply_loaded_custom_host_password(Some("1234"), "测试重绑");
    assert!(!rt.custom_password);
    assert_eq!(rt.password.chars().count(), 8);

    // 场景 3：旧目录已是合法随机临时码，重绑遇到历史弱口令时保持非自定义临时码且不空
    let prev_temp = rt.password.clone();
    rt.apply_loaded_custom_host_password(Some("weak"), "测试重绑");
    assert!(!rt.custom_password);
    assert_eq!(rt.password, prev_temp);

    // 场景 4：合规 8 位密码与显式无密码均正确切换
    rt.apply_loaded_custom_host_password(Some("Valid#99"), "测试重绑");
    assert!(rt.custom_password);
    assert_eq!(rt.password, "Valid#99");

    rt.apply_loaded_custom_host_password(Some(""), "测试重绑");
    assert!(rt.custom_password);
    assert!(rt.password.is_empty());
}

/// 回归测试（Issue 1a）：主线程 `attach_layer` 失败（如窗口不存在 / `ns_view()` 失败 /
/// `attach_layer` 返回 `Err`）后，状态必须回滚为 `LayerAttachment::None`，
/// 后续 teardown 不得对未挂载的 layer 派发 `detach_layer`。
#[test]
fn failed_attach_resets_layer_state_so_teardown_skips_detach() {
    let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
        ActiveSession::new(1, FakeSessionHandle::default(), false),
    ));
    let (lease, dropped) = make_lease(0x1001);
    let fallback = sample_frame(1920.0, 1080.0);

    let (sid, _gen, attach_lease, frame) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease, fallback)
        .expect("begin_attach should succeed");
    assert_eq!(sid, 1);

    let effective = should_attach_on_main_thread(&slot, sid, &attach_lease, frame)
        .expect("active session should proceed to attach");
    assert_eq!(effective, fallback);

    let outcome = complete_attach_on_main_thread(&slot, sid, attach_lease, effective, false);
    assert_eq!(outcome, CompleteAttachOutcome::Failed);

    // teardown 取出 old session：layer_state 应为空，不需要派发 detach_layer。
    let mut old = slot.lock().unwrap().take().unwrap();
    assert!(old.layer_state.take_lease().is_none());
    drop(old);
    assert!(dropped.load(Ordering::SeqCst));
}

/// 回归测试（Issue 1c）：主线程 `attach_layer` 执行间隙若会话被并发替换或关闭，
/// `complete_attach_on_main_thread` 必须返回 `MustDetachNow`，同时租约保活渲染器直到摘除结束。
#[test]
fn concurrent_replacement_during_attach_requests_immediate_detach_with_live_lease() {
    let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
        ActiveSession::new(1, FakeSessionHandle::default(), false),
    ));
    let (lease, dropped) = make_lease(0x1002);
    let fallback = sample_frame(1280.0, 720.0);

    let (sid, _gen, attach_lease, frame) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease, fallback)
        .unwrap();
    let effective = should_attach_on_main_thread(&slot, sid, &attach_lease, frame).unwrap();

    // 模拟主线程正在执行 attach_layer 时，并发 open_session 替换并 drop 了旧会话。
    let old = slot
        .lock()
        .unwrap()
        .replace(ActiveSession::new(2, FakeSessionHandle::default(), false))
        .unwrap();
    drop(old);
    assert!(
        !dropped.load(Ordering::SeqCst),
        "主线程闭包持有 attach_lease 期间底层渲染器必须保持存活"
    );

    let outcome = complete_attach_on_main_thread(&slot, sid, attach_lease.clone(), effective, true);
    assert_eq!(outcome, CompleteAttachOutcome::MustDetachNow);
    assert!(
        !dropped.load(Ordering::SeqCst),
        "立刻执行 detach_layer 前底层渲染器仍须存活"
    );

    // 主线程立刻 detach_layer 完成后释放租约。
    drop(attach_lease);
    assert!(dropped.load(Ordering::SeqCst));
}

/// 回归测试（Issue 2）：`stage_rect` 与 `attach_layer_on_main_thread` 排队后若并发发生
/// `teardown_session` 并释放旧 `ActiveSession`，排队闭包仍通过 `LayerLease` 保活底层渲染器，
/// 且在主线程复核 `sid` 失败后跳过 `sync_layer_frame` / `attach_layer`。
#[test]
fn queued_main_thread_ops_keep_layer_alive_and_skip_after_teardown() {
    // 场景 A：已挂载后排队 stage_rect，随后 teardown。
    let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
        ActiveSession::new(1, FakeSessionHandle::default(), false),
    ));
    let (lease_a, dropped_a) = make_lease(0x2001);
    let frame = sample_frame(1920.0, 1080.0);
    let (sid_a, _gen_a, attach_lease_a, _) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease_a, frame)
        .unwrap();
    assert_eq!(
        complete_attach_on_main_thread(&slot, sid_a, attach_lease_a, frame, true),
        CompleteAttachOutcome::Attached {
            updated_frame: None
        }
    );

    let (sync_sid, sync_lease, _) =
        prepare_stage_rect(&slot, sample_frame(800.0, 600.0), |_, _| {})
            .expect("attached session should schedule sync");

    // 并发 teardown 移出并 drop 旧会话。
    let old = slot.lock().unwrap().take().unwrap();
    drop(old);
    assert!(
        !dropped_a.load(Ordering::SeqCst),
        "排队中的 sync_layer_frame 闭包持有 LayerLease，渲染器不得提前释放"
    );
    assert!(
        !should_sync_layer_on_main_thread(&slot, sync_sid, &sync_lease),
        "旧会话已摘除，主线程必须跳过 sync_layer_frame"
    );
    drop(sync_lease);
    assert!(dropped_a.load(Ordering::SeqCst));

    // 场景 B：begin_attach 排队后尚未执行即发生 teardown。
    let (lease_b, dropped_b) = make_lease(0x2002);
    *slot.lock().unwrap() = Some(ActiveSession::new(2, FakeSessionHandle::default(), false));
    let (sid_b, _gen_b, queued_attach_lease, queued_frame) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease_b, frame)
        .unwrap();
    let old_b = slot.lock().unwrap().take().unwrap();
    drop(old_b);
    assert!(
        !dropped_b.load(Ordering::SeqCst),
        "排队中的 attach_layer 闭包持有 LayerLease，渲染器不得提前释放"
    );
    assert!(
        should_attach_on_main_thread(&slot, sid_b, &queued_attach_lease, queued_frame).is_none(),
        "旧会话已摘除，主线程必须跳过 attach_layer"
    );
    drop(queued_attach_lease);
    assert!(dropped_b.load(Ordering::SeqCst));
}

/// 回归测试（Issue 3）：`session_command(Disconnect)` 在主线程 `detach_layer` 排队期间
/// 遭遇并发 `open_session`：
/// 1) 旧会话的 `MetalRenderer` 在 `detach_layer` 执行前必须保持存活（无 UAF）；
/// 2) 主线程闭包随后核对 `sid` 发现已切换为新会话，绝不向新会话误发 `Disconnect`。
#[test]
fn disconnect_race_with_open_session_prevents_uaf_and_wrong_session_disconnect() {
    let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
        ActiveSession::new(1, FakeSessionHandle::default(), false),
    ));
    let (lease_1, dropped_1) = make_lease(0x3001);
    let frame = sample_frame(1920.0, 1080.0);

    let (sid_1, _gen_1, attach_lease_1, _) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease_1, frame)
        .unwrap();
    assert_eq!(
        complete_attach_on_main_thread(&slot, sid_1, attach_lease_1, frame, true),
        CompleteAttachOutcome::Attached {
            updated_frame: None
        }
    );

    // 1) UI 触发 Disconnect：取出租约并排队主线程 detach。
    let (disc_sid, disc_lease) = begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect))
        .expect("attached session should defer disconnect until main-thread detach");
    assert_eq!(disc_sid, 1);

    // 2) 在主线程 detach 闭包执行之前，并发 open_session 替换槽位并 drop 旧会话。
    let old_session = slot
        .lock()
        .unwrap()
        .replace(ActiveSession::new(2, FakeSessionHandle::default(), false))
        .unwrap();
    assert!(old_session.layer_state.is_none());
    drop(old_session);

    // 关键断言 1：旧会话被 drop 后，由于主线程闭包仍持有 disc_lease，旧渲染器必须存活（无 UAF）。
    assert!(
        !dropped_1.load(Ordering::SeqCst),
        "detach_layer 执行前旧渲染器必须由 disc_lease 保活"
    );

    // 3) 主线程闭包执行 detach_layer 后调用 finish_disconnect_on_main_thread(sid = 1)。
    let sent =
        finish_disconnect_on_main_thread(&slot, disc_sid, |h| h.send(SessionCommand::Disconnect));
    assert!(
        !sent,
        "槽位已切换为新会话（id=2），旧 Disconnect 闭包不得向新会话发 Disconnect"
    );

    // 关键断言 2：新会话（id=2）未收到任何 Disconnect 命令。
    let guard = slot.lock().unwrap();
    let new_session = guard.as_ref().unwrap();
    assert_eq!(new_session.id, 2);
    assert!(new_session.handle.commands().is_empty());
    drop(guard);

    // 4) 主线程闭包释放 disc_lease，旧渲染器干净析构。
    drop(disc_lease);
    assert!(dropped_1.load(Ordering::SeqCst));
}

/// 正常路径（无并发替换）：`Disconnect` 在主线程完成 `detach_layer` 后正确发给原会话。
#[test]
fn disconnect_without_replacement_sends_to_matching_session() {
    let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
        ActiveSession::new(7, FakeSessionHandle::default(), false),
    ));
    let (lease, dropped) = make_lease(0x3002);
    let frame = sample_frame(1920.0, 1080.0);

    let (sid, _gen, attach_lease, _) = slot
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .begin_attach(lease, frame)
        .unwrap();
    assert_eq!(
        complete_attach_on_main_thread(&slot, sid, attach_lease, frame, true),
        CompleteAttachOutcome::Attached {
            updated_frame: None
        }
    );

    let (disc_sid, disc_lease) =
        begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect)).unwrap();
    assert_eq!(disc_sid, 7);

    // 重复调用 Disconnect 必须幂等忽略。
    assert!(begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect)).is_none());

    let sent =
        finish_disconnect_on_main_thread(&slot, disc_sid, |h| h.send(SessionCommand::Disconnect));
    assert!(sent);
    assert_eq!(
        slot.lock().unwrap().as_ref().unwrap().handle.commands(),
        vec![SessionCommand::Disconnect]
    );

    drop(disc_lease);
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn host_runtime_tracks_updates_and_rotates_temp_code_on_disconnect() {
    let mut rt = HostRuntime::new();
    rt.allow_remote_assist = true;
    assert!(!rt.custom_password);
    assert_eq!(rt.password.len(), host_bridge::TEMP_CODE_LEN);
    let initial_code = rt.password.clone();

    assert!(!rt.apply_update(&HostUpdate::Listening {
        listen_addr: "0.0.0.0:9901".to_string(),
        display_addr: "192.168.1.10:9901".to_string(),
        backend: "auto".to_string(),
    }));
    let snap = rt.snapshot();
    assert_eq!(snap.listen_addr.as_deref(), Some("0.0.0.0:9901"));
    assert_eq!(snap.display_addr.as_deref(), Some("192.168.1.10:9901"));
    assert_eq!(snap.backend, "auto");

    let prompt = HostApprovalPrompt {
        generation: 3,
        session_id: 99,
        remote_addr: "192.168.1.20:51234".to_string(),
        requested_res: "1920x1080".to_string(),
        requested_fps: 60,
        password_verified: true,
    };
    assert!(!rt.apply_update(&HostUpdate::ApprovalRequested(prompt.clone())));
    assert_eq!(rt.pending_approval, Some(prompt.clone()));

    // 不匹配的代次取消不应清除当前待审批请求。
    assert!(!rt.apply_update(&HostUpdate::ApprovalCancelled { generation: 2 }));
    assert_eq!(rt.pending_approval, Some(prompt));

    // 匹配代次取消应清除。
    assert!(!rt.apply_update(&HostUpdate::ApprovalCancelled { generation: 3 }));
    assert!(rt.pending_approval.is_none());

    // 连接建立后记录 peer，工作线程推送 PasswordRotated 更新临时验证码；ClientDisconnected 不再在轮询侧重复轮换。
    assert!(!rt.apply_update(&HostUpdate::ClientConnected {
        remote_addr: "192.168.1.20:51234".to_string(),
    }));
    assert_eq!(rt.connected_peer.as_deref(), Some("192.168.1.20:51234"));

    let rotated_code = "ABCD2345".to_string();
    assert_ne!(rotated_code, initial_code);
    assert!(!rt.apply_update(&HostUpdate::PasswordRotated {
        password: rotated_code.clone(),
    }));
    assert_eq!(rt.password, rotated_code);
    assert!(!rt.custom_password);

    assert!(!rt.apply_update(&HostUpdate::ClientDisconnected {
        reason: "控制端已断开".to_string(),
    }));
    assert!(rt.connected_peer.is_none());
    assert_eq!(rt.password, rotated_code);

    // 设置自定义密码后，断开或迟到的 PasswordRotated 均不得覆盖自定义密码。
    rt.password = "MyCustomPass!9".to_string();
    rt.custom_password = true;
    assert!(!rt.apply_update(&HostUpdate::PasswordRotated {
        password: "STALE999".to_string(),
    }));
    assert!(!rt.apply_update(&HostUpdate::ClientDisconnected {
        reason: "控制端已断开".to_string(),
    }));
    assert_eq!(rt.password, "MyCustomPass!9");
    assert!(rt.custom_password);

    // Stopped 应清空监听与连接字段并返回 true。
    assert!(rt.apply_update(&HostUpdate::Stopped));
    assert!(rt.listen_addr.is_none());
    assert!(rt.display_addr.is_none());
    assert!(rt.backend.is_empty());
}

#[test]
fn server_runtime_rejects_stale_status_revisions() {
    let cfg = ServerConfig::default();
    let mut rt = ServerRuntime::new(cfg.clone());
    let initial_rev = rt.last_status.revision;
    assert!(initial_rev > 0);

    let mut stale = cfg.disabled_snapshot();
    stale.revision = initial_rev.saturating_sub(1);
    stale.server_host = "stale.example.com".to_string();
    assert!(!rt.apply_status_snapshot(&stale));
    assert_eq!(rt.last_status.revision, initial_rev);
    assert_ne!(rt.last_status.server_host, "stale.example.com");

    let mut fresh = cfg.disabled_snapshot();
    fresh.server_host = "fresh.example.com".to_string();
    assert!(fresh.revision > initial_rev);
    assert!(rt.apply_status_snapshot(&fresh));
    assert_eq!(rt.last_status.server_host, "fresh.example.com");
}

/// 回归测试（U-H2 / U-H3）：
/// 1) 无活动会话（`session == None`）时，`current_session_snapshot` 绝不返回残留的 `Ended`；
/// 2) 活动会话切为新代际号 `sid = 2` 后，旧代际号 `sid = 1` 的快照不被返回，且
///    `should_emit_session_updates(..., 1)` 返回 `false` 阻止旧事件污染新会话；
/// 3) `clear_session_snapshot_if_idle` 仅在无活动会话时清空快照，不影响活动会话。
#[test]
fn session_snapshot_guards_stale_ended_and_cross_generation_updates() {
    let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
    let snap_slot: Mutex<Option<(u64, SessionUpdate)>> = Mutex::new(None);

    // 即使快照槽残留旧会话的 Ended，无活动会话时也必须返回 None（U-H2）。
    record_session_update_locked(
        &snap_slot,
        1,
        SessionUpdate::Ended {
            reason: "旧会话已结束".to_string(),
            recoverable: false,
            ui_error: None,
        },
    );
    assert_eq!(current_session_snapshot(&session_slot, &snap_slot), None);

    // open_session_window 在无活动会话时调用 clear_session_snapshot_if_idle 应彻底清空。
    clear_session_snapshot_if_idle(&session_slot, &snap_slot);
    assert!(snap_slot.lock().unwrap().is_none());

    // 启动新会话 sid = 2，但假设快照里仍存在 sid = 1 的更新：代际号不匹配必须过滤。
    *session_slot.lock().unwrap() =
        Some(ActiveSession::new(2, FakeSessionHandle::default(), false));
    record_session_update_locked(
        &snap_slot,
        1,
        SessionUpdate::Ended {
            reason: "过期事件".to_string(),
            recoverable: false,
            ui_error: None,
        },
    );
    assert_eq!(current_session_snapshot(&session_slot, &snap_slot), None);
    assert!(
        !should_emit_session_updates(&session_slot, 1, false),
        "旧会话 sid=1 不得向新会话 sid=2 发射事件"
    );
    assert!(
        !should_emit_session_updates(&session_slot, 1, true),
        "旧会话 sid=1 即便携带 Ended 也不得污染新会话 sid=2"
    );
    assert!(
        should_emit_session_updates(&session_slot, 2, false),
        "当前活动会话 sid=2 应允许发射事件"
    );

    // 记录 sid = 2 的更新后，current_session_snapshot 正常返回，且 clear_if_idle 不误清。
    let connecting = SessionUpdate::Connecting {
        phase: rc_ui::session_bridge::ConnectPhase::Connecting,
        watch_only: true,
    };
    record_session_update_locked(&snap_slot, 2, connecting.clone());
    assert_eq!(
        current_session_snapshot(&session_slot, &snap_slot),
        Some(connecting.clone())
    );
    clear_session_snapshot_if_idle(&session_slot, &snap_slot);
    assert_eq!(
        current_session_snapshot(&session_slot, &snap_slot),
        Some(connecting)
    );
}

/// 回归测试（H11）：当 `disconnect_active_session` 已清空会话槽（`slot == None`）时，
/// 后台轮询器在 `saw_ended == false` 的陈旧批次必须被阻止发射（避免复活死终端或旧端口映射），
/// 而轮询器自身观察到 `SessionUpdate::Ended` 并摘除会话的终态批次（`saw_ended == true`）允许发射。
#[test]
fn should_emit_session_updates_blocks_stale_non_ended_when_slot_cleared() {
    let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
    assert!(
        !should_emit_session_updates(&session_slot, 42, false),
        "槽位已清空且 saw_ended=false 时不得发射陈旧非终态事件"
    );
    assert!(
        should_emit_session_updates(&session_slot, 42, true),
        "槽位已清空且 saw_ended=true 时应允许发射本批次终态事件"
    );
}

#[test]
fn current_session_snapshot_and_screen_state_atomic_guards() {
    let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
    let snap_slot: Mutex<Option<(u64, SessionUpdate)>> = Mutex::new(None);

    assert_eq!(
        current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
        (None, None)
    );

    let mut active = ActiveSession::new(7, FakeSessionHandle::default(), false);
    active.host_screen_state = Some(CachedHostScreenState {
        locked: true,
        capture_suspended: true,
        ..CachedHostScreenState::default()
    });
    *session_slot.lock().unwrap() = Some(active);

    let connecting = SessionUpdate::Connecting {
        phase: rc_ui::session_bridge::ConnectPhase::Connecting,
        watch_only: false,
    };
    record_session_update_locked(&snap_slot, 7, connecting.clone());
    assert_eq!(
        current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
        (Some(connecting.clone()), Some((true, true)))
    );

    // Once disconnecting=true, both snapshot and screen_state must be suppressed atomically.
    session_slot.lock().unwrap().as_mut().unwrap().disconnecting = true;
    assert_eq!(
        current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
        (None, None)
    );

    // Non-locked & non-suspended state returns None for replay screen_state.
    let mut active2 = ActiveSession::new(8, FakeSessionHandle::default(), false);
    active2.host_screen_state = Some(CachedHostScreenState::default());
    *session_slot.lock().unwrap() = Some(active2);
    record_session_update_locked(&snap_slot, 8, connecting.clone());
    assert_eq!(
        current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
        (Some(connecting.clone()), None)
    );

    // no_display_output alone must still be replayed to late-mounting S1 windows with its hint.
    let mut active3 = ActiveSession::new(9, FakeSessionHandle::default(), false);
    active3.host_screen_state = Some(CachedHostScreenState {
        no_display_output: true,
        no_display_hint: Some("被控端未检测到可用显示器输出".to_string()),
        ..CachedHostScreenState::default()
    });
    *session_slot.lock().unwrap() = Some(active3);
    record_session_update_locked(&snap_slot, 9, connecting.clone());
    let (snap3, aux3) = current_session_snapshot_and_aux(&session_slot, &snap_slot);
    assert_eq!(snap3, Some(connecting));
    let screen3 = aux3
        .screen_state
        .expect("no_display_output must trigger replay");
    assert!(screen3.no_display_output);
    assert_eq!(
        screen3.no_display_hint.as_deref(),
        Some("被控端未检测到可用显示器输出")
    );
}

#[test]
fn active_session_info_exposes_media_phase_and_connection_mode() {
    let inactive = ActiveSessionInfo::inactive();
    assert!(!inactive.active);
    assert!(!inactive.media_active);
    assert!(inactive.phase.is_empty());
    assert_eq!(inactive.connection_mode, ConnectionMode::Auto);

    let mut active = ActiveSession::new(9, FakeSessionHandle::default(), false);
    active.set_meta(ActiveSessionMeta {
        target: "604928235".to_string(),
        device_key: "604928235".to_string(),
        device_name: "Studio Mac".to_string(),
        media_active: false,
        tools_only: true,
        phase: "connecting".to_string(),
        connection_mode: ConnectionMode::P2pOnly,
        ..Default::default()
    });
    let info = active.info();
    assert!(info.active);
    assert!(!info.media_active);
    assert_eq!(info.phase, "connecting");
    assert_eq!(info.connection_mode, ConnectionMode::P2pOnly);

    let serialized = serde_json::to_value(&info).expect("serialize ActiveSessionInfo");
    assert_eq!(serialized["mediaActive"], serde_json::json!(false));
    assert_eq!(serialized["phase"], serde_json::json!("connecting"));
    assert_eq!(serialized["connectionMode"], serde_json::json!("p2p_only"));

    // Reconnecting snapshot falls back to last_session_params while auto_reconnect_active is non-zero at current epoch.
    let app_state = AppState::new_for_test();
    let entry = insert_empty_session_entry_for_test(
        &app_state,
        9,
        SessionTargetIdentity::from_meta(&active.meta),
    );
    entry.save_last_params(false, active.meta.clone());
    assert!(!entry.session_info().active);

    entry.auto_reconnect_active.store(1, Ordering::Release);
    let reconn = entry.session_info();
    assert!(reconn.active);
    assert!(!reconn.connected);
    assert_eq!(reconn.session_id, 9);
    assert_eq!(reconn.phase, "reconnecting");
    assert_eq!(reconn.connection_mode, ConnectionMode::P2pOnly);
    assert!(!reconn.media_active);

    // wake_auto_reconnect increments wake sequence monotonically.
    let before = *entry.auto_reconnect_wake.0.lock().unwrap();
    entry.wake_auto_reconnect();
    let after = *entry.auto_reconnect_wake.0.lock().unwrap();
    assert_eq!(after, before.wrapping_add(1));
}

#[test]
fn auto_reconnect_active_guard_token_cas_does_not_clobber_successor() {
    let state = AppState::new_for_test();
    let entry = insert_empty_session_entry_for_test(&state, 11, SessionTargetIdentity::default());
    entry.open_epoch.store(1, Ordering::Release);

    // Task A acquires token for epoch 1.
    let guard_a = entry
        .try_acquire_auto_reconnect(1, 1, "网络中断".to_string())
        .expect("Task A should acquire epoch 1");
    let token_a = guard_a.token;
    assert_ne!(token_a, 0);
    assert!(entry.is_auto_reconnect_active());

    // Same-epoch duplicate acquisition must be rejected.
    assert!(entry
        .try_acquire_auto_reconnect(1, 1, "重复".to_string())
        .is_none());

    // Epoch advances to 2 (e.g. user reconnected or switched mode) while Task A is still unwinding.
    entry.open_epoch.store(2, Ordering::Release);
    assert!(
        !entry.is_auto_reconnect_active(),
        "old epoch token must not report active for new epoch 2"
    );

    // Task B for epoch 2 takes over cleanly even before Task A drops.
    let guard_b = entry
        .try_acquire_auto_reconnect(2, 1, "新会话断开".to_string())
        .expect("Task B should take over stale token");
    let token_b = guard_b.token;
    assert!(token_b > token_a);
    assert_eq!(entry.auto_reconnect_active.load(Ordering::Acquire), token_b);
    assert!(entry.is_auto_reconnect_active());

    // Task A finally exits and drops its guard: CAS(token_a -> 0) must NOT clobber Task B.
    drop(guard_a);
    assert_eq!(
        entry.auto_reconnect_active.load(Ordering::Acquire),
        token_b,
        "stale Task A drop must not clear Task B token"
    );
    assert!(entry.is_auto_reconnect_active());

    // Task B exits and drops its guard: CAS(token_b -> 0) clears cleanly.
    drop(guard_b);
    assert_eq!(entry.auto_reconnect_active.load(Ordering::Acquire), 0);
    assert!(!entry.is_auto_reconnect_active());
}

#[test]
fn active_session_info_reports_connecting_during_signaling_negotiation() {
    let state = AppState::new_for_test();
    let headless_meta = ActiveSessionMeta {
        target: "604928235".to_string(),
        device_key: "604928235".to_string(),
        device_name: "Studio Mac".to_string(),
        tools_only: true,
        media_active: false,
        phase: "connecting".to_string(),
        connection_mode: ConnectionMode::Auto,
        ..Default::default()
    };
    let entry = insert_empty_session_entry_for_test(
        &state,
        12,
        SessionTargetIdentity::from_meta(&headless_meta),
    );
    let epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    entry.save_last_params(false, headless_meta);
    assert!(!entry.session_info().active);

    // Entering signaling negotiation sets connecting_epoch = current epoch.
    entry.connecting_epoch.store(epoch, Ordering::Release);
    let info = entry.session_info();
    assert!(info.active);
    assert!(!info.connected);
    assert_eq!(info.phase, "connecting");
    assert!(
        !info.media_active,
        "tools_only=true must yield media_active=false"
    );
    assert_eq!(info.target.as_deref(), Some("604928235"));
    assert_eq!(info.device_key.as_deref(), Some("604928235"));
    assert_eq!(info.device_name.as_deref(), Some("Studio Mac"));
    assert_eq!(info.connection_mode, ConnectionMode::Auto);

    // Desktop meta sets media_active=true.
    entry
        .state
        .lock()
        .unwrap()
        .last_session_params
        .as_mut()
        .unwrap()
        .1
        .tools_only = false;
    let desktop_info = entry.session_info();
    assert!(desktop_info.active);
    assert!(desktop_info.media_active);
    assert_eq!(desktop_info.phase, "connecting");

    // Clearing connecting_epoch restores inactive when slot is None.
    entry.clear_connecting_epoch(epoch);
    assert!(!entry.session_info().active);
}

#[test]
fn terminal_lock_state_snapshot_defaults_and_camel_case_serialization() {
    let snap = TerminalLockStateSnapshot::default();
    assert!(!snap.required);
    assert!(!snap.unlocked);
    assert!(snap.allow_terminal);
    let json = serde_json::to_value(&snap).expect("serialize TerminalLockStateSnapshot");
    assert_eq!(json["required"], serde_json::Value::Bool(false));
    assert_eq!(json["unlocked"], serde_json::Value::Bool(false));
    assert_eq!(json["retryAfterSecs"], serde_json::Value::Number(0.into()));
    assert_eq!(json["hasSavedPassword"], serde_json::Value::Bool(false));
    assert_eq!(json["allowTerminal"], serde_json::Value::Bool(true));

    let mut active = ActiveSession::new(10, FakeSessionHandle::default(), false);
    active.pending_terminal_remember = Some((
        zeroize::Zeroizing::new("604928235".to_string()),
        zeroize::Zeroizing::new("secret-pw".to_string()),
    ));
    active.clear_pending_terminal_remember();
    assert!(active.pending_terminal_remember.is_none());

    let t0 = std::time::Instant::now();
    active.set_terminal_cooldown(30, t0);
    assert_eq!(active.terminal_lock_snapshot_at(t0).retry_after_secs, 30);
    assert_eq!(
        active
            .terminal_lock_snapshot_at(t0 + std::time::Duration::from_secs(12))
            .retry_after_secs,
        18
    );
    assert_eq!(
        active
            .terminal_lock_snapshot_at(
                t0 + std::time::Duration::from_secs(12) + std::time::Duration::from_millis(500)
            )
            .retry_after_secs,
        18
    );
    assert_eq!(
        active
            .terminal_lock_snapshot_at(t0 + std::time::Duration::from_secs(30))
            .retry_after_secs,
        0
    );
}

#[test]
fn cap_drawable_size_to_video_caps_hi_dpi_stage_rect_to_video_resolution() {
    // Retina 2x 物理容器 (3024x1890) 渲染 1920x1080 等比视口（16:9 fit => 3024x1701）
    // 必须上限钳制至远端源分辨率 (1920, 1080)，避免 2.48x~4x 浪费 GPU 填充。
    assert_eq!(
        cap_drawable_size_to_video(3024, 1701, Some((1920, 1080))),
        (1920, 1080)
    );
    // 窗口小于视频源分辨率时不放大（保持实际物理像素尺寸）。
    assert_eq!(
        cap_drawable_size_to_video(1280, 720, Some((1920, 1080))),
        (1280, 720)
    );
    // 未协商视频尺寸时原样透传。
    assert_eq!(cap_drawable_size_to_video(2560, 1440, None), (2560, 1440));
}

#[test]
fn send_input_fast_dispatches_without_blocking_on_session_prefs_or_server_locks() {
    let state = AppState::new_for_test();
    state.client_locked.store(false, Ordering::Release);
    state.input_gate_ok.store(true, Ordering::Release);

    let handle = SessionHandle::spawn(rc_ui::session_bridge::UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let active = ActiveSession::new(77, Arc::new(handle), false);
    active.handle.set_watch_only(true);
    let entry = insert_active_session_for_test(&state, active);

    // 模拟其他后台线程/IPC 正在长期占用 sessions、entry.state、prefs、server 四把锁：
    // send_input_fast 仍必须在零阻塞下完成门禁检查与分发。
    let _sess_reg_g = state.sessions.write().unwrap();
    let _entry_g = entry.state.lock().unwrap();
    let _prefs_g = state.prefs.lock().unwrap();
    let _srv_g = state.server.lock().unwrap();

    let res = state.send_input_fast(
        77,
        &UiInputEvent::MouseMove {
            x: 100.0,
            y: 100.0,
            stage_w: 800.0,
            stage_h: 600.0,
        },
    );
    assert!(res.is_ok());

    // 锁定时原子快路径立即拦截，不回落慢路径触碰 prefs 锁。
    state.client_locked.store(true, Ordering::Release);
    let locked_err = state
        .send_input_fast(
            77,
            &UiInputEvent::MouseMove {
                x: 10.0,
                y: 10.0,
                stage_w: 800.0,
                stage_h: 600.0,
            },
        )
        .expect_err("client_locked=true 必须拒收输入");
    assert!(locked_err.contains("已锁定"));
}

#[test]
fn held_input_tracker_releases_buttons_and_normal_keys_before_modifiers_and_ignores_capslock() {
    let mut tracker = HeldInputTracker::default();
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "ShiftLeft".to_string(),
        pressed: true,
        ctrl: false,
        shift: true,
        alt: false,
        meta: false,
    });
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "MetaLeft".to_string(),
        pressed: true,
        ctrl: false,
        shift: true,
        alt: false,
        meta: true,
    });
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "KeyA".to_string(),
        pressed: true,
        ctrl: false,
        shift: true,
        alt: false,
        meta: true,
    });
    // CapsLock 为锁存键，不得纳入瞬时自动释放集合。
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "CapsLock".to_string(),
        pressed: true,
        ctrl: false,
        shift: true,
        alt: false,
        meta: true,
    });
    tracker.record_ui_input(&UiInputEvent::MouseButton {
        button: 0,
        pressed: true,
    });
    tracker.record_ui_input(&UiInputEvent::MouseButton {
        button: 2,
        pressed: true,
    });
    // 已正常抬起的鼠标右键不应重复补发。
    tracker.record_ui_input(&UiInputEvent::MouseButton {
        button: 2,
        pressed: false,
    });

    let released = tracker.drain_release_events();
    assert_eq!(released.len(), 4);
    assert!(matches!(
        &released[0],
        UiInputEvent::MouseButton {
            button: 0,
            pressed: false
        }
    ));
    assert!(matches!(
        &released[1],
        UiInputEvent::Key {
            code,
            pressed: false,
            shift: true,
            meta: true,
            ..
        } if code == "KeyA"
    ));
    assert!(matches!(
        &released[2],
        UiInputEvent::Key {
            code,
            pressed: false,
            shift: true,
            meta: false,
            ..
        } if code == "MetaLeft"
    ));
    assert!(matches!(
        &released[3],
        UiInputEvent::Key {
            code,
            pressed: false,
            shift: false,
            meta: false,
            ..
        } if code == "ShiftLeft"
    ));
    // 再次排空幂等为空。
    assert!(tracker.drain_release_events().is_empty());
}

#[test]
fn network_diagnostics_cached_in_aux_and_suppressed_when_disconnecting() {
    use rc_ui::session_bridge::{NetworkDiagnostics, NetworkStageTiming};

    let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
    let snap_slot: Mutex<Option<(u64, SessionUpdate)>> = Mutex::new(None);

    let mut active = ActiveSession::new(88, FakeSessionHandle::default(), false);
    assert!(active.last_network_diagnostics.is_none());

    let diag = SessionUpdate::NetworkDiagnostics(NetworkDiagnostics {
        self_nat_type: "apdm_seq".to_string(),
        self_nat_port_delta: Some(3),
        self_nat_filtering: Some("address_port_dependent".to_string()),
        peer_nat_type: "cone_verified".to_string(),
        peer_nat_port_delta: Some(0),
        peer_nat_filtering: Some("port_independent".to_string()),
        active_transport: Some("TCP Relay".to_string()),
        stages: vec![NetworkStageTiming {
            stage: "udp_p2p".to_string(),
            outcome: "failed".to_string(),
            elapsed_ms: 350,
            detail: None,
        }],
        direct_fail_reasons: vec!["UDP P2P 超时".to_string()],
    });
    active.last_network_diagnostics = Some(diag.clone());
    *session_slot.lock().unwrap() = Some(active);

    let connecting = SessionUpdate::Connecting {
        phase: rc_ui::session_bridge::ConnectPhase::Connecting,
        watch_only: false,
    };
    record_session_update_locked(&snap_slot, 88, connecting.clone());

    let (snap, aux) = current_session_snapshot_and_aux(&session_slot, &snap_slot);
    assert_eq!(snap, Some(connecting));
    assert_eq!(aux.network_diagnostics, Some(diag));

    // disconnecting 后禁止向晚挂载 S1 重放任何网络诊断缓存。
    session_slot.lock().unwrap().as_mut().unwrap().disconnecting = true;
    let (snap2, aux2) = current_session_snapshot_and_aux(&session_slot, &snap_slot);
    assert!(snap2.is_none());
    assert!(aux2.network_diagnostics.is_none());
}

#[test]
fn held_input_tracker_drains_native_keys_normal_first_then_modifiers_and_ignores_caps_lock() {
    use rc_input::batch::modifier_bits;

    let mut tracker = HeldInputTracker::default();
    tracker.record_native_key(0xE05C, true); // RightCommand
    tracker.record_native_key(0x002A, true); // LeftShift
    tracker.record_native_key(0x000F, true); // Tab
    tracker.record_native_key(rc_input::KEY_SCANCODE_CAPS_LOCK, true); // CapsLock 不入账

    let released = tracker.drain_release_native_events();
    assert_eq!(released.len(), 3);
    assert_eq!(
        released[0],
        rc_input::InputEvent::Key {
            scancode: 0x000F,
            pressed: false,
            modifiers: modifier_bits::RIGHT_GUI | modifier_bits::LEFT_SHIFT,
        }
    );
    assert_eq!(
        released[1],
        rc_input::InputEvent::Key {
            scancode: 0x002A,
            pressed: false,
            modifiers: modifier_bits::RIGHT_GUI,
        }
    );
    assert_eq!(
        released[2],
        rc_input::InputEvent::Key {
            scancode: 0xE05C,
            pressed: false,
            modifiers: 0,
        }
    );
    assert!(tracker.drain_release_native_events().is_empty());
}

#[test]
fn focus_epoch_advances_monotonically_on_focus_gain_and_clear() {
    let state = AppState::new_for_test();
    let e0 = state.focus_epoch.load(Ordering::Acquire);
    state.set_focused_session(1);
    let e1 = state.focus_epoch.load(Ordering::Acquire);
    assert!(e1 > e0);

    // 非匹配 sid 的 clear 不递增 epoch、不覆写焦点
    assert!(!state.clear_focused_session_if_sid(2));
    assert_eq!(state.focus_epoch.load(Ordering::Acquire), e1);
    assert_eq!(state.focused_session_id(), 1);

    // 匹配 sid 的 clear 归零焦点并递增 epoch，淘汰并发过期快照
    assert!(state.clear_focused_session_if_sid(1));
    let e2 = state.focus_epoch.load(Ordering::Acquire);
    assert!(e2 > e1);
    assert_eq!(state.focused_session_id(), 0);
}
