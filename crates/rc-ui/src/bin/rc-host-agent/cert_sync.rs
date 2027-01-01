//! `rc-host-agent` 运行态磁盘设备证书序列号漂移自愈（低频 30s 后台单飞核对）。
//!
//! 严格遵守 `host_lifecycle.rs` DAG 锁序与 `< 1ms` 叶子锁约束：
//! - 仅由独立后台线程持 `config_io_lock`；
//! - Phase 1：短持 `agent` 锁拍快照后立即释放（零磁盘 I/O）；
//! - Phase 2：在 `agent` 锁外读取 `device_cert_meta.json` / `device_cert.pem` / `device_tls_key.pem` 并组装 `SessionMtlsBundle`；
//! - Phase 3：再短持 `agent` 锁复核 `!stopping && auth_epoch 未变 && is_authenticated() && host.is_some()` 后热刷 `host.set_mtls_config(Some(bundle), true)` 并更新 `loaded_cert_serial`（0 断连、0 重启信令）。

#![deny(unsafe_code)]

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use rc_ui::relay_transport::SessionMtlsBundle;

use crate::host_lifecycle::AgentCoordinator;

struct ResetCertSyncFlag<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for ResetCertSyncFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct CertSyncSnapshot {
    cert_mgr: Arc<rc_ui::cert_manager::CertManager>,
    ca_cert_pem: String,
    user_id: String,
    device_id: Option<String>,
    loaded_cert_serial: Option<String>,
}

impl AgentCoordinator {
    /// 异步单飞触发一次运行态磁盘证书序列号漂移核对（不阻塞 AppKit 主线程与 IPC）。
    pub(crate) fn trigger_cert_sync_check_async(self: &Arc<Self>, observed_auth_epoch: u64) {
        if self.is_stopping() {
            return;
        }
        if self
            .cert_sync_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let coord = Arc::clone(self);
        if thread::Builder::new()
            .name("rc-agent-cert-sync".to_string())
            .spawn(move || {
                let _reset = ResetCertSyncFlag(&coord.cert_sync_in_flight);
                let _ = coord.run_cert_sync_check_once(observed_auth_epoch);
            })
            .is_err()
        {
            self.cert_sync_in_flight.store(false, Ordering::Release);
        }
    }

    /// 同步执行单次三段式磁盘证书漂移核对与热刷；返回 `true` 表示确实热刷了新证书。
    pub(crate) fn run_cert_sync_check_once(&self, observed_auth_epoch: u64) -> bool {
        if self.is_stopping() {
            return false;
        }
        let _io = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Phase 1：短持 `agent` 锁拍快照后立即释放（零磁盘 I/O）
        let snap = {
            let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping()
                || !guard.is_authenticated()
                || guard.host.is_none()
                || guard.auth_epoch != observed_auth_epoch
            {
                return false;
            }
            let auth = guard.current_auth();
            let Some(ca_cert_pem) = guard
                .server_cfg
                .ca_cert_pem
                .clone()
                .or_else(|| auth.server_config().ca_cert_pem)
            else {
                return false;
            };
            let Some(sess) = auth.current_session() else {
                return false;
            };
            CertSyncSnapshot {
                cert_mgr: auth.cert_manager(),
                ca_cert_pem,
                user_id: sess.user_id,
                device_id: guard.device_id.clone(),
                loaded_cert_serial: guard.loaded_cert_serial.clone(),
            }
        };

        // Phase 2：完全在 `agent` 锁外读取磁盘证书并构造 `SessionMtlsBundle`
        let Some(disk_meta) = snap.cert_mgr.load_device_cert_metadata() else {
            return false;
        };
        if !disk_meta.user_id.eq_ignore_ascii_case(snap.user_id.trim()) {
            return false;
        }
        if let Some(ref did) = snap.device_id {
            if disk_meta.device_id != *did {
                return false;
            }
        }
        if snap.loaded_cert_serial.as_deref() == Some(disk_meta.serial_hex.as_str()) {
            return false;
        }

        let Some((cert_pem, full_meta)) = snap.cert_mgr.load_device_cert() else {
            return false;
        };
        if !full_meta.user_id.eq_ignore_ascii_case(snap.user_id.trim()) {
            return false;
        }
        if let Some(ref did) = snap.device_id {
            if full_meta.device_id != *did {
                return false;
            }
        }
        if snap.loaded_cert_serial.as_deref() == Some(full_meta.serial_hex.as_str()) {
            return false;
        }
        let Ok(key_pem) = snap.cert_mgr.tls_key_pem() else {
            return false;
        };
        let new_serial = full_meta.serial_hex.clone();
        let bundle = SessionMtlsBundle {
            ca_cert_pem: snap.ca_cert_pem,
            cert_pem,
            key_pem,
            local_user_id: full_meta.user_id,
            expected_peer_device_id: None,
            expected_peer_user_id: None,
        };

        // Phase 3：短持 `agent` 锁复核状态与代次后热刷 `HostHandle::set_mtls_config`
        let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_stopping()
            || !guard.is_authenticated()
            || guard.auth_epoch != observed_auth_epoch
        {
            return false;
        }
        let current_uid = guard.current_auth().current_session().map(|s| s.user_id);
        if !current_uid
            .as_deref()
            .is_some_and(|u| u.eq_ignore_ascii_case(snap.user_id.trim()))
        {
            return false;
        }
        if guard.device_id != snap.device_id {
            return false;
        }
        let Some(ref host) = guard.host else {
            return false;
        };
        host.set_mtls_config(Some(bundle), true);
        guard.loaded_cert_serial = Some(new_serial);
        #[cfg(test)]
        {
            guard.mtls_build_count = guard.mtls_build_count.saturating_add(1);
        }
        true
    }
}

#[cfg(test)]
#[path = "cert_sync_tests.rs"]
mod tests;
