//! 多设备并发会话注册表（`SessionRegistry` + `SessionEntry`）。
//!
//! 将旧版挂在 `AppState` 上的全部单会话全局字段整体下沉至每路独立的 [`SessionEntry`]，
//! 遵循严格无环锁序 DAG：
//! `Level 2: sessions (RwLock<SessionRegistry>) -> Level 3: entry.state (Mutex<SessionSlotState>)`；
//! 批量操作必须先在 `sessions.read()` 内克隆 `Vec<Arc<SessionEntry>>` 并立即释放注册表锁，
//! 严禁在持有 `sessions` 锁期间嵌套获取 `entry.state` 或同时锁住两条不同 `SessionEntry`。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rc_ui::metal_attach::Frame;
use rc_ui::model::{self, ConnectTarget};
use rc_ui::session_bridge::{
    ClipboardOutboundBroker, ClipboardOutboundGate, LayerLease, SessionHandle, SessionUpdate,
};
use rc_ui::ui_error::UiError;

use super::session_sync::{
    ActiveSession, ActiveSessionInfo, ActiveSessionMeta, CachedSessionAuxUpdates,
    CompleteAttachOutcome, LayerAttachment,
};
use super::AutoReconnectActiveGuard;

/// 控制端默认最大并发出站远控会话数（防误开过多 2K/4K 硬解通道拖垮 GPU/带宽）。
pub const MAX_CONCURRENT_SESSIONS: usize = 6;

/// 会话目标规范化三键标识（用于三键等价去重，解决 LAN IP 与 9 位设备码双键失步问题，P1-2）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionTargetIdentity {
    /// 原始连接目标（`ip:port` 或 9 位设备码）。
    pub target: String,
    /// 规范化设备键（9 位码、`lan:<id>` 或 `ip:port`）。
    pub device_key: String,
    /// 可用于中继或同设备等价判定的 9 位设备码。
    pub relay_target_id: Option<String>,
}

impl SessionTargetIdentity {
    /// 从 [`ActiveSessionMeta`] 提取三键标识。
    pub fn from_meta(meta: &ActiveSessionMeta) -> Self {
        Self {
            target: meta.target.clone(),
            device_key: meta.device_key.clone(),
            relay_target_id: meta.relay_target_id.clone(),
        }
    }

    /// 三键等价判定：只要 `device_key`、规范化 9 位 `device_id` 或解析后的 `ConnectTarget` 任一匹配即视为同一设备。
    pub fn matches(
        &self,
        raw_target: &str,
        parsed: &ConnectTarget,
        device_key: &str,
        relay_target_id: Option<&str>,
    ) -> bool {
        let active_key = self.device_key.trim();
        let next_key = device_key.trim();
        if !active_key.is_empty() && !next_key.is_empty() && active_key == next_key {
            return true;
        }
        let active_did = self
            .relay_target_id
            .as_deref()
            .map(normalize_device_id_digits)
            .filter(|s| !s.is_empty())
            .or_else(|| match model::parse_connect_input(&self.target) {
                Ok(ConnectTarget::DeviceId(id)) => Some(normalize_device_id_digits(&id)),
                _ => None,
            });
        let next_did = relay_target_id
            .map(normalize_device_id_digits)
            .filter(|s| !s.is_empty())
            .or_else(|| match parsed {
                ConnectTarget::DeviceId(id) => Some(normalize_device_id_digits(id)),
                ConnectTarget::Direct(_) => None,
            });
        if let (Some(a), Some(b)) = (active_did.as_deref(), next_did.as_deref()) {
            if a == b {
                return true;
            }
        }
        let active_target = self.target.trim();
        let next_target = raw_target.trim();
        if !active_target.is_empty() && !next_target.is_empty() {
            if active_target == next_target {
                return true;
            }
            if let Ok(active_parsed) = model::parse_connect_input(active_target) {
                if active_parsed == *parsed {
                    return true;
                }
            }
        }
        false
    }
}

fn normalize_device_id_digits(raw: &str) -> String {
    raw.chars().filter(char::is_ascii_digit).collect()
}

/// 多设备并发端口映射恢复时因本地端口冲突被自动暂停的待提示项（P1-4）。
#[derive(Debug, Clone)]
pub struct PortMapConflictNotice {
    /// 冲突发生时对应的 `ActiveSession::handle_gen`（防跨重连旧提示串入）。
    pub handle_gen: u64,
    /// 目标设备显示名。
    pub device_name: String,
    /// 冲突的本地监听端口。
    pub local_port: u16,
    /// 被自动暂停的规则名称。
    pub rule_name: String,
    /// 冲突原因说明。
    pub reason: String,
}

/// 控制端发起在线系统密码预校验（`VerifySystemPasswordRequest`）的同步回执载荷。
#[derive(Debug, Clone)]
pub struct VerifyPasswordReply {
    /// 校验是否通过。
    pub ok: bool,
    /// 是否由系统密码明确错误导致。
    pub invalid_password: bool,
    /// 可读错误信息。
    pub error: Option<String>,
    /// 防爆破冷却剩余秒数。
    pub retry_after_secs: u32,
}

/// 挂在会话槽位上的单在途在线系统密码校验等待器（绑定 `handle_gen` 防跨重连串答）。
pub struct PendingPasswordVerify {
    /// 绑定的会话连接代次。
    pub handle_gen: u64,
    /// 一次性应答发送端。
    pub tx: std::sync::mpsc::SyncSender<VerifyPasswordReply>,
}

/// 单路远控会话槽位内的可变状态（由 `SessionEntry::state` 单叶锁保护）。
pub struct SessionSlotState {
    /// 底层运行中的 [`ActiveSession`]（处于协商中 / 重连中 / 终态错误面板时为 `None`）。
    pub active: Option<ActiveSession>,
    /// 本会话最近一次生命周期状态更新快照（绑定 `(handle_gen, upd)`）。
    pub last_session_update: Option<(u64, SessionUpdate)>,
    /// 绑定 `open_epoch` 的最近一次不可恢复终态错误（供晚挂载 S1 补领失败面板）。
    pub last_terminal_error: Option<(u64, String, Option<UiError>)>,
    /// 最近一次连接参数（供自动重连 / 切换路由 / 切换 mTLS / `SessionSwitching` 复用）。
    pub last_session_params: Option<(bool, ActiveSessionMeta)>,
    /// 本会话自动重连最新状态 `(epoch, attempt, reason)`。
    pub auto_reconnect_status: Option<(u64, u32, String)>,
    /// 本会话对端被控端上报的版本与更新能力元数据（绑定 `handle_gen`）。
    pub host_version: Option<(u64, rc_ui::updater::RemoteHostVersion)>,
    /// 归一化目标三键标识（随 `last_session_params` / `active.meta` 同步刷新）。
    pub target_identity: SessionTargetIdentity,
    /// 尚未送达 W4 窗口的端口映射冲突待补发队列（上限 16 条，首次 `portmap_list` 时排出）。
    pub pending_portmap_conflicts: Vec<PortMapConflictNotice>,
    /// 本会话的 W4 `portmap-{sid}` WebView 是否已完成 JS 挂载并首次调用 `portmap_list`（防冷启竞态丢冲突事件）。
    pub portmap_window_ready: bool,
    /// 本会话「连接时自动解锁锁屏」状态机（跨自动重连保留 `user_locked_in_session`）。
    pub auto_unlock: rc_ui::auto_unlock::AutoDesktopUnlockMachine,
    /// 当前会话在途的在线系统密码预校验等待器。
    pub pending_password_verify: Option<PendingPasswordVerify>,
    /// 已发 `DesktopUnlockCancel` 但尚未收到对端最终 `DesktopUnlockResult` 的自动解锁回执计数（防串染手动解锁）。
    pub canceled_auto_unlock_replies: u32,
    /// 因 8s 超时放弃等待但对端仍可能回传的 `VerifySystemPasswordResult` 计数（防误校验后续新密码）。
    pub orphaned_verify_replies: u32,
}

impl Default for SessionSlotState {
    fn default() -> Self {
        Self {
            active: None,
            last_session_update: None,
            last_terminal_error: None,
            last_session_params: None,
            auto_reconnect_status: None,
            host_version: None,
            target_identity: SessionTargetIdentity::default(),
            pending_portmap_conflicts: Vec::new(),
            portmap_window_ready: false,
            auto_unlock: rc_ui::auto_unlock::AutoDesktopUnlockMachine::new(0),
            pending_password_verify: None,
            canceled_auto_unlock_replies: 0,
            orphaned_verify_replies: 0,
        }
    }
}

impl SessionSlotState {
    /// 复位自动解锁与在线验密的瞬态等待计数；`Some(gen)` 表示新句柄上线，`None` 表示断开取消。
    pub fn reset_auto_unlock_transient(&mut self, next_handle_gen: Option<u64>) {
        self.pending_password_verify = None;
        self.canceled_auto_unlock_replies = 0;
        self.orphaned_verify_replies = 0;
        match next_handle_gen {
            Some(handle_gen) if self.auto_unlock.handle_gen() == 0 => {
                self.auto_unlock.reset_for_new_session(handle_gen);
            }
            Some(handle_gen) => self.auto_unlock.on_reconnected(handle_gen),
            None => {
                let _ = self.auto_unlock.on_cancel_auto_unlock();
            }
        }
    }
}

/// 单路远控会话的稳定槽位容器（`sid` 在自动重连、模式热切与失败重试期间保持不变）。
pub struct SessionEntry {
    /// 全局唯一稳定会话槽位 ID（绑定 `session-{sid}` / `terminal-{sid}` / `transfer-{sid}` / `portmap-{sid}`）。
    pub sid: u64,
    /// 本会话可变状态单叶锁。
    pub state: Mutex<SessionSlotState>,
    /// 本会话打开/重连/断开代次计数器（替代原全局 `AppState::session_open_epoch`）。
    pub open_epoch: AtomicU64,
    /// 本槽位被 `reserve_or_find_slot` 认领/复用的单调序号（与 `sessions.write()` 串行化，彻底消除 TOCTOU 回收竞态）。
    pub claim_seq: AtomicU64,
    /// 本会话当前在途信令/安全协商代次（`0` 表示空闲）。
    pub connecting_epoch: AtomicU64,
    /// 本会话最近一次由 `close_session_window` 主动关闭的代次。
    pub programmatic_close_epoch: AtomicU64,
    /// 本会话出站剪贴板单消费者焦点门控句柄。
    pub clipboard_outbound_gate: Arc<ClipboardOutboundGate>,
    /// 本会话独立自动重连退避期唤醒条件变量。
    pub auto_reconnect_wake: Arc<(Mutex<u64>, Condvar)>,
    /// 本会话当前活跃自动重连任务令牌（`0` 表示空闲）。
    pub auto_reconnect_active: Arc<AtomicU64>,
    /// 本会话自动重连任务令牌单调序列。
    pub auto_reconnect_token_seq: AtomicU64,
    /// 本会话当前活跃自动重连绑定的 `open_epoch`。
    pub auto_reconnect_epoch: AtomicU64,
    /// 本会话连续自动重连已消耗尝试次数。
    pub auto_reconnect_attempts: AtomicU32,
    /// [P0-5] 提升至槽位级的单调终端解锁代次（不随 `ActiveSession` 重建清零，杜绝跨重连 ABA）。
    pub terminal_unlock_seq: AtomicU64,
    /// [P0-5] 提升至槽位级的单调桌面解锁代次（不随 `ActiveSession` 重建清零，杜绝跨重连 ABA）。
    pub desktop_unlock_seq: AtomicU64,
}

impl SessionEntry {
    /// 构造新建会话槽位（初始处于未连接态）。
    pub fn new(
        sid: u64,
        clipboard_broker: &Arc<ClipboardOutboundBroker>,
        initial_identity: SessionTargetIdentity,
    ) -> Self {
        Self {
            sid,
            state: Mutex::new(SessionSlotState {
                target_identity: initial_identity,
                ..SessionSlotState::default()
            }),
            open_epoch: AtomicU64::new(0),
            claim_seq: AtomicU64::new(0),
            connecting_epoch: AtomicU64::new(0),
            programmatic_close_epoch: AtomicU64::new(0),
            clipboard_outbound_gate: clipboard_broker.make_gate(false),
            auto_reconnect_wake: Arc::new((Mutex::new(0), Condvar::new())),
            auto_reconnect_active: Arc::new(AtomicU64::new(0)),
            auto_reconnect_token_seq: AtomicU64::new(0),
            auto_reconnect_epoch: AtomicU64::new(0),
            auto_reconnect_attempts: AtomicU32::new(0),
            terminal_unlock_seq: AtomicU64::new(0),
            desktop_unlock_seq: AtomicU64::new(0),
        }
    }

    /// 递增本会话终端解锁单调代次。
    pub fn next_terminal_unlock_seq(&self) -> u64 {
        self.terminal_unlock_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// 递增本会话桌面解锁单调代次。
    pub fn next_desktop_unlock_seq(&self) -> u64 {
        self.desktop_unlock_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// 唤醒本会话处于自动重连退避期的后台任务。
    pub fn wake_auto_reconnect(&self) {
        let (lock, cv) = &*self.auto_reconnect_wake;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    /// 取消本会话自动重连计数并唤醒睡眠任务自行退场。
    pub fn cancel_auto_reconnect(&self) {
        self.auto_reconnect_attempts.store(0, Ordering::Release);
        self.wake_auto_reconnect();
    }

    /// 本会话当前代次是否处于活跃自动重连中。
    pub fn is_auto_reconnect_active(&self) -> bool {
        self.auto_reconnect_active.load(Ordering::Acquire) != 0
            && self.auto_reconnect_epoch.load(Ordering::Acquire)
                == self.open_epoch.load(Ordering::Acquire)
    }

    /// 本会话当前代次是否处于信令/安全协商期。
    pub fn is_connecting_current_epoch(&self) -> bool {
        let cur = self.open_epoch.load(Ordering::Acquire);
        cur != 0 && self.connecting_epoch.load(Ordering::Acquire) == cur
    }

    /// 原子清零指定代次的信令/安全协商期标记。
    pub fn clear_connecting_epoch(&self, epoch: u64) {
        let _ =
            self.connecting_epoch
                .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    /// 抢占本会话指定代次的自动重连任务令牌。
    pub fn try_acquire_auto_reconnect(
        &self,
        expected_epoch: u64,
        initial_attempt: u32,
        initial_reason: String,
    ) -> Option<AutoReconnectActiveGuard> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.open_epoch.load(Ordering::Acquire) != expected_epoch {
            return None;
        }
        let mut my_token = self
            .auto_reconnect_token_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if my_token == 0 {
            my_token = self
                .auto_reconnect_token_seq
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
        }
        loop {
            let cur = self.auto_reconnect_active.load(Ordering::Acquire);
            if cur == 0 {
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(0, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            } else {
                let cur_ep = self.auto_reconnect_epoch.load(Ordering::Acquire);
                if cur_ep == expected_epoch {
                    return None;
                }
                if self.open_epoch.load(Ordering::Acquire) != expected_epoch {
                    return None;
                }
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(cur, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            }
        }
        st.auto_reconnect_status = Some((expected_epoch, initial_attempt, initial_reason));
        Some(AutoReconnectActiveGuard::new(
            Arc::clone(&self.auto_reconnect_active),
            my_token,
        ))
    }

    /// 更新本会话自动重连最新状态。
    pub fn update_auto_reconnect_status(&self, epoch: u64, attempt: u32, reason: String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.open_epoch.load(Ordering::Acquire) == epoch {
            st.auto_reconnect_status = Some((epoch, attempt, reason));
        }
    }

    /// 读取本会话自动重连最新尝试次数与原因。
    pub fn current_auto_reconnect_status(&self, max_attempts: u32) -> (u32, String) {
        let cur_epoch = self.open_epoch.load(Ordering::Acquire);
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ep, attempt, ref reason)) = st.auto_reconnect_status {
            if ep == cur_epoch {
                return (attempt.clamp(1, max_attempts.max(1)), reason.clone());
            }
        }
        let attempts = self.auto_reconnect_attempts.load(Ordering::Acquire);
        (
            attempts.clamp(1, max_attempts.max(1)),
            "网络中断，正在自动重连".to_string(),
        )
    }

    /// 在本会话当前代次仍等于 `epoch` 时记录不可恢复终态错误。
    pub fn record_terminal_error_with_ui_if_epoch(
        &self,
        epoch: u64,
        reason: String,
        ui_error: Option<UiError>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.open_epoch.load(Ordering::Acquire) == epoch {
            st.last_terminal_error = Some((epoch, reason, ui_error));
        }
    }

    /// 清空本会话终态错误。
    pub fn clear_terminal_error(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_terminal_error = None;
    }

    /// 写入本会话最近一次连接参数并同步更新三键目标标识。
    pub fn save_last_params(&self, watch_only: bool, meta: ActiveSessionMeta) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.target_identity = SessionTargetIdentity::from_meta(&meta);
        st.last_session_params = Some((watch_only, meta));
    }

    /// 判断本会话是否仍有活跃出站活动（已建连、协商中或自动重连中）。
    pub fn has_outbound_activity(&self) -> bool {
        let has_active = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .as_ref()
            .is_some_and(|a| !a.disconnecting);
        has_active || self.is_connecting_current_epoch() || self.is_auto_reconnect_active()
    }

    /// 导出本会话只读状态快照（`session_id` 恒等于 `self.sid`）。
    pub fn session_info(&self) -> ActiveSessionInfo {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = st.active.as_ref() {
            return active.info();
        }
        if self.is_auto_reconnect_active() {
            if let Some((watch_only, ref meta)) = st.last_session_params {
                return ActiveSessionInfo::reconnecting_from_meta(self.sid, watch_only, meta);
            }
        }
        if self.is_connecting_current_epoch() {
            if let Some((watch_only, ref meta)) = st.last_session_params {
                return ActiveSessionInfo::connecting_from_meta(self.sid, watch_only, meta);
            }
        }
        ActiveSessionInfo::inactive_for_sid(self.sid)
    }

    /// 主线程 `attach_layer` 前按 `(sid, handle_gen)` 复核槽位并返回应挂载的最新等比物理 `Frame`。
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn should_attach_on_main_thread(
        &self,
        handle_gen: u64,
        lease: &LayerLease,
        fallback_frame: Frame,
    ) -> Option<Frame> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = st.active.as_ref()?;
        if active.handle_gen == handle_gen
            && !active.disconnecting
            && active.layer_state.is_attaching(lease)
        {
            Some(active.effective_layer_frame(fallback_frame))
        } else {
            None
        }
    }

    /// 主线程完成 `attach_layer` 后按 `(sid, handle_gen)` 收敛图层状态机。
    pub fn complete_attach_on_main_thread(
        &self,
        handle_gen: u64,
        lease: LayerLease,
        attached_frame: Frame,
        attach_ok: bool,
    ) -> CompleteAttachOutcome {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !attach_ok {
            if let Some(active) = st.active.as_mut() {
                if active.handle_gen == handle_gen && active.layer_state.is_attaching(&lease) {
                    active.layer_state = LayerAttachment::None;
                }
            }
            return CompleteAttachOutcome::Failed;
        }
        if let Some(active) = st.active.as_mut() {
            if active.handle_gen == handle_gen
                && !active.disconnecting
                && active.layer_state.is_attaching(&lease)
            {
                active.layer_state = LayerAttachment::Attached(lease);
                let updated_frame = active
                    .last_stage_frame
                    .map(|_| active.effective_layer_frame(attached_frame))
                    .filter(|f| *f != attached_frame);
                return CompleteAttachOutcome::Attached { updated_frame };
            }
        }
        CompleteAttachOutcome::MustDetachNow
    }

    /// 处理 `stage_rect`：更新本会话 `last_stage_frame` 与可选 CSS 矩形缓存、发送按远端视频分辨率钳制的 `StageRect` 并返回同步参数。
    pub fn prepare_stage_rect_capped(
        &self,
        frame: Frame,
        css_rect: Option<(f64, f64, f64, f64)>,
        send_stage_rect: impl FnOnce(&Arc<SessionHandle>, u32, u32),
    ) -> Option<(u64, LayerLease, Frame)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = st.active.as_mut()?;
        if active.disconnecting {
            return None;
        }
        if let Some((x, y, w, h)) = css_rect {
            if x.is_finite()
                && y.is_finite()
                && w.is_finite()
                && h.is_finite()
                && w > 0.0
                && h > 0.0
            {
                active.last_css_stage_rect = Some((x, y, w, h));
            }
        }
        active.last_stage_frame = Some(frame);
        let effective = active.effective_layer_frame(frame);
        let (cap_w, cap_h) = active.capped_stage_rect_size(effective);
        send_stage_rect(&active.handle, cap_w, cap_h);
        active
            .layer_state
            .attached_lease()
            .map(|lease| (active.handle_gen, lease, effective))
    }

    /// 跨 DPI 显示器移动窗口（`ScaleFactorChanged`）时，用已缓存的 CSS 舞台矩形与实时 `scale_factor`
    /// 重算物理 `Frame`、更新 `drawableSize` 并返回需要主线程同步 `contentsScale` 的租约参数。
    pub fn prepare_scale_factor_resync(
        &self,
        scale_factor: f64,
        send_stage_rect: impl FnOnce(&Arc<SessionHandle>, u32, u32),
    ) -> Option<(u64, LayerLease, Frame)> {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return None;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = st.active.as_mut()?;
        if active.disconnecting {
            return None;
        }
        let (x, y, w, h) = active.last_css_stage_rect?;
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
        {
            return None;
        }
        let frame = Frame {
            x: x * scale_factor,
            y: y * scale_factor,
            width: (w * scale_factor).max(0.0),
            height: (h * scale_factor).max(0.0),
        };
        active.last_stage_frame = Some(frame);
        let effective = active.effective_layer_frame(frame);
        let (cap_w, cap_h) = active.capped_stage_rect_size(effective);
        send_stage_rect(&active.handle, cap_w, cap_h);
        active
            .layer_state
            .attached_lease()
            .map(|lease| (active.handle_gen, lease, effective))
    }

    /// 主线程 `sync_layer_frame` 前按 `handle_gen` 复核租约仍归属当前活动会话。
    pub fn should_sync_layer_on_main_thread(&self, handle_gen: u64, lease: &LayerLease) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active.as_ref().is_some_and(|a| {
            a.handle_gen == handle_gen && !a.disconnecting && a.layer_state.is_attached(lease)
        })
    }

    /// 主线程 `detach_layer` 完成后按 `handle_gen` 发送 `Disconnect`（绝不误断重连后的新句柄）。
    pub fn finish_disconnect_on_main_thread(
        &self,
        handle_gen: u64,
        send_disconnect: impl FnOnce(&Arc<SessionHandle>),
    ) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = st.active.as_ref() {
            if active.handle_gen == handle_gen {
                send_disconnect(&active.handle);
                return true;
            }
        }
        false
    }

    /// 在单次 `entry.state` 锁内原子读取本会话最新状态快照与缓存辅助状态（供晚挂载 S1 重放）。
    pub fn current_snapshot_and_aux(&self) -> (Option<SessionUpdate>, CachedSessionAuxUpdates) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = st.active.as_ref() else {
            return (None, CachedSessionAuxUpdates::default());
        };
        if active.disconnecting {
            return (None, CachedSessionAuxUpdates::default());
        }
        let snap = st
            .last_session_update
            .as_ref()
            .filter(|(snap_gen, _)| *snap_gen == active.handle_gen)
            .map(|(_, upd)| upd.clone());
        let aux = CachedSessionAuxUpdates {
            screen_state: active.host_screen_state.clone().filter(|s| {
                s.locked || s.capture_suspended || s.login_window || s.no_display_output
            }),
            negotiated: active.last_negotiated.clone(),
            network_diagnostics: active.last_network_diagnostics.clone(),
            display_config: active.last_display_config.clone(),
            codec_choice_state: active.last_codec_choice_state.clone(),
            privacy_state: active.last_privacy_state.clone(),
            host_mute_state: active.last_host_mute_state.clone(),
            mouse_mode_state: active.last_mouse_mode_state.clone(),
            displays_state: active.last_displays_state.clone(),
            cursor_shape_state: active.last_cursor_shape_state.clone(),
        };
        (snap, aux)
    }

    /// 轮询器发射本会话事件前复核 `handle_gen` 与 `open_epoch`（U-H3 + H11 + P0-5 + P1-4）。
    pub fn resolve_update_emit(
        &self,
        handle_gen: u64,
        open_epoch_at_poll: u64,
        saw_ended: bool,
    ) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.active.as_ref() {
            Some(active) => active.handle_gen == handle_gen,
            None => saw_ended && self.open_epoch.load(Ordering::Acquire) == open_epoch_at_poll,
        }
    }
}

/// 进程级多会话注册表（仅存储 `sid -> Arc<SessionEntry>` 与只读三键索引，绝不在持表锁期间锁 `entry.state`）。
#[derive(Default)]
pub struct SessionRegistry {
    entries: HashMap<u64, Arc<SessionEntry>>,
    identities: HashMap<u64, SessionTargetIdentity>,
}

/// 原子查重/建槽结果（在单次 `sessions.write()` 持锁内完成去重与并发上限校验，杜绝双并发建重槽）。
pub enum ReserveSlotOutcome {
    /// 命中已存在的同设备槽位（复用并前置）。
    Existing(Arc<SessionEntry>),
    /// 已在并发上限内创建并登记新槽位。
    Created(Arc<SessionEntry>),
    /// 已达最大并发会话数上限。
    LimitReached {
        /// 允许的最大并发会话数。
        max: usize,
    },
}

impl SessionRegistry {
    /// 构造空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 `sid` 查表获取 `Arc<SessionEntry>`。
    pub fn get(&self, sid: u64) -> Option<Arc<SessionEntry>> {
        self.entries.get(&sid).cloned()
    }

    /// 克隆全部注册槽位（按 `sid` 升序稳定排序，供锁外遍历，绝不在表锁内持多个 `entry.state`）。
    pub fn all_entries(&self) -> Vec<Arc<SessionEntry>> {
        let mut out: Vec<Arc<SessionEntry>> = self.entries.values().cloned().collect();
        out.sort_by_key(|e| e.sid);
        out
    }

    /// 返回当前已注册槽位数量。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按三键等价匹配查找已注册会话槽位（仅访问注册表内索引，不触碰 `entry.state`）。
    pub fn find_by_identity(
        &self,
        raw_target: &str,
        parsed: &ConnectTarget,
        device_key: &str,
        relay_target_id: Option<&str>,
    ) -> Option<Arc<SessionEntry>> {
        let mut matched_sid: Option<u64> = None;
        for (&sid, ident) in &self.identities {
            if ident.matches(raw_target, parsed, device_key, relay_target_id) {
                matched_sid = Some(match matched_sid {
                    Some(prev) => prev.min(sid),
                    None => sid,
                });
            }
        }
        matched_sid.and_then(|sid| self.entries.get(&sid).cloned())
    }

    /// 在单次写锁内原子完成三键去重、并发上限判定与新槽位登记：
    /// - 命中既有槽位时递增 `claim_seq`，与并发回收严格串行化；
    /// - 新建槽位时在释放表锁前即置 `open_epoch = 1, connecting_epoch = 1`，防止双并发 `open_session` 同时落入 `ProceedReconnect`。
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_or_find_slot(
        &mut self,
        raw_target: &str,
        parsed: &ConnectTarget,
        device_key: &str,
        relay_target_id: Option<&str>,
        alloc_sid: impl FnOnce() -> u64,
        clipboard_broker: &Arc<ClipboardOutboundBroker>,
    ) -> ReserveSlotOutcome {
        if let Some(existing) =
            self.find_by_identity(raw_target, parsed, device_key, relay_target_id)
        {
            existing.claim_seq.fetch_add(1, Ordering::AcqRel);
            return ReserveSlotOutcome::Existing(existing);
        }
        if self.entries.len() >= MAX_CONCURRENT_SESSIONS {
            return ReserveSlotOutcome::LimitReached {
                max: MAX_CONCURRENT_SESSIONS,
            };
        }
        let sid = alloc_sid();
        let ident = SessionTargetIdentity {
            target: raw_target.trim().to_string(),
            device_key: device_key.trim().to_string(),
            relay_target_id: relay_target_id.map(str::to_string),
        };
        let entry = Arc::new(SessionEntry::new(sid, clipboard_broker, ident.clone()));
        entry.open_epoch.store(1, Ordering::Release);
        entry.connecting_epoch.store(1, Ordering::Release);
        entry.claim_seq.store(1, Ordering::Release);
        self.entries.insert(sid, Arc::clone(&entry));
        self.identities.insert(sid, ident);
        ReserveSlotOutcome::Created(entry)
    }

    /// 刷新已注册槽位的三键索引（调用方不得同时持有 `entry.state` 锁）。
    pub fn update_identity(&mut self, sid: u64, ident: SessionTargetIdentity) {
        if self.entries.contains_key(&sid) {
            self.identities.insert(sid, ident);
        }
    }

    /// 插入新会话槽位（供单测或直插使用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn insert(&mut self, entry: Arc<SessionEntry>, ident: SessionTargetIdentity) {
        let sid = entry.sid;
        self.entries.insert(sid, entry);
        self.identities.insert(sid, ident);
    }

    /// 按 `sid` 移除并返回会话槽位。
    pub fn remove(&mut self, sid: u64) -> Option<Arc<SessionEntry>> {
        self.identities.remove(&sid);
        self.entries.remove(&sid)
    }

    /// 仅当 `sid` 仍指向同一 `Arc<SessionEntry>` 且 `(open_epoch, claim_seq)` 未发生变化时原子回收，
    /// 回收前先递增 `open_epoch` 使任何并发持有者立即感知失效，彻底杜绝孤儿 Ghost Session。
    pub fn remove_if_unchanged(
        &mut self,
        sid: u64,
        entry: &Arc<SessionEntry>,
        expected_epoch: u64,
        expected_claim_seq: u64,
    ) -> Option<Arc<SessionEntry>> {
        let matches = self.entries.get(&sid).is_some_and(|cur| {
            Arc::ptr_eq(cur, entry)
                && cur.open_epoch.load(Ordering::Acquire) == expected_epoch
                && cur.claim_seq.load(Ordering::Acquire) == expected_claim_seq
        });
        if !matches {
            return None;
        }
        entry.open_epoch.fetch_add(1, Ordering::AcqRel);
        self.identities.remove(&sid);
        self.entries.remove(&sid)
    }

    /// 清空并返回全部会话槽位（供全量退出/登出/安全锁定使用）。
    pub fn drain_all(&mut self) -> Vec<Arc<SessionEntry>> {
        self.identities.clear();
        let mut out: Vec<Arc<SessionEntry>> = self.entries.drain().map(|(_, v)| v).collect();
        out.sort_by_key(|e| e.sid);
        out
    }

    /// 当且仅当表内恰有 1 条记录时返回该条（兼容无 `sid` 历史单测/只读兜底）。
    pub fn single_entry(&self) -> Option<Arc<SessionEntry>> {
        if self.entries.len() == 1 {
            self.entries.values().next().cloned()
        } else {
            None
        }
    }
}
