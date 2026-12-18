//! Phase 1B 多设备并发会话核心单元测试（独立测试文件，遵守单文件 1200 行上限）。

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rc_ui::input_bridge::UiInputEvent;
use rc_ui::model;
use rc_ui::session_bridge::{SessionHandle, SessionUpdate, UiSessionConfig};

use super::registry::{ReserveSlotOutcome, SessionTargetIdentity, MAX_CONCURRENT_SESSIONS};
use super::tests::insert_active_session_for_test;
use super::{ActiveSession, AppState};

#[test]
fn reserve_or_find_slot_dedups_by_three_keys_and_enforces_concurrent_cap() {
    let state = AppState::new_for_test();
    let parsed_lan = model::parse_connect_input("192.168.1.50:9901").unwrap();
    let parsed_did = model::parse_connect_input("604928235").unwrap();

    // 1. 首次通过 LAN IP 建槽（携带 relay_target_id = "604928235"）。
    let entry_1 = {
        let mut reg = state.sessions.write().unwrap();
        match reg.reserve_or_find_slot(
            "192.168.1.50:9901",
            &parsed_lan,
            "lan:604928235",
            Some("604928235"),
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::Created(e) => e,
            _ => panic!("expected Created for first device"),
        }
    };
    let sid_1 = entry_1.sid;

    // 2. 用 9 位设备码再次发起连接（不同 device_key / target，但 9 位码等价）-> 必须原子命中同一槽位。
    {
        let mut reg = state.sessions.write().unwrap();
        match reg.reserve_or_find_slot(
            "604 928 235",
            &parsed_did,
            "604928235",
            Some("604928235"),
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::Existing(e) => assert_eq!(e.sid, sid_1),
            _ => panic!("expected Existing via 9-digit relay_target_id dedup"),
        }
    }

    // 3. 填满至 MAX_CONCURRENT_SESSIONS（含 entry_1 共 6 路）。
    for idx in 1..MAX_CONCURRENT_SESSIONS {
        let target = format!("192.168.1.{}:9901", 60 + idx);
        let parsed = model::parse_connect_input(&target).unwrap();
        let mut reg = state.sessions.write().unwrap();
        match reg.reserve_or_find_slot(
            &target,
            &parsed,
            &target,
            None,
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::Created(e) => assert!(e.sid > sid_1),
            _ => panic!("expected Created for slot {idx}"),
        }
    }
    assert_eq!(
        state.sessions.read().unwrap().len(),
        MAX_CONCURRENT_SESSIONS
    );

    // 4. 第 7 台新设备触发硬上限拒绝。
    {
        let target7 = "192.168.1.99:9901";
        let parsed7 = model::parse_connect_input(target7).unwrap();
        let mut reg = state.sessions.write().unwrap();
        match reg.reserve_or_find_slot(
            target7,
            &parsed7,
            target7,
            None,
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::LimitReached { max } => assert_eq!(max, MAX_CONCURRENT_SESSIONS),
            _ => panic!("expected LimitReached at 7th concurrent session"),
        }
    }

    // 5. remove_if_unchanged 在并发复用（claim_seq 递增）时绝不误删活槽位；仅当 (open_epoch, claim_seq) 严格匹配才原子回收并递增 open_epoch。
    let ep1 = entry_1.open_epoch.load(Ordering::Acquire);
    let claim_after_dedup = entry_1.claim_seq.load(Ordering::Acquire);
    // 旧 claim_seq=1 必须被拒绝
    assert!(state
        .sessions
        .write()
        .unwrap()
        .remove_if_unchanged(sid_1, &entry_1, ep1, 1)
        .is_none());
    // 匹配当前 (ep1, claim_after_dedup) 才成功回收，且递增 open_epoch 使并发持有者感知失效
    assert!(state
        .sessions
        .write()
        .unwrap()
        .remove_if_unchanged(sid_1, &entry_1, ep1, claim_after_dedup)
        .is_some());
    assert_eq!(entry_1.open_epoch.load(Ordering::Acquire), ep1 + 1);
    let reopened_sid = {
        let mut reg = state.sessions.write().unwrap();
        match reg.reserve_or_find_slot(
            "192.168.1.50:9901",
            &parsed_lan,
            "lan:604928235",
            Some("604928235"),
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::Created(e) => e.sid,
            _ => panic!("expected Created after removing sid_1"),
        }
    };
    assert!(reopened_sid > sid_1);
}

#[test]
fn clipboard_focus_gates_enforce_single_active_consumer_and_survive_out_of_order_blur() {
    let state = AppState::new_for_test();
    let e1 = Arc::new(super::SessionEntry::new(
        1,
        &state.clipboard_broker,
        SessionTargetIdentity::default(),
    ));
    let e2 = Arc::new(super::SessionEntry::new(
        2,
        &state.clipboard_broker,
        SessionTargetIdentity::default(),
    ));
    {
        let mut reg = state.sessions.write().unwrap();
        reg.insert(Arc::clone(&e1), SessionTargetIdentity::default());
        reg.insert(Arc::clone(&e2), SessionTargetIdentity::default());
    }

    // 1. 聚焦会话 1 -> 仅会话 1 出站门控打开。
    state.set_focused_session(1);
    assert_eq!(state.focused_session_id(), 1);
    assert!(e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());

    // 2. 切焦到会话 2 -> 仅会话 2 打开，会话 1 立即关闭。
    state.set_focused_session(2);
    assert_eq!(state.focused_session_id(), 2);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(e2.clipboard_outbound_gate.is_allowed());

    // 3. 会话 1 迟到的 Focused(false) 到达 -> CAS 返回 false，绝不误伤已获焦的会话 2！
    assert!(!state.clear_focused_session_if_sid(1));
    assert_eq!(state.focused_session_id(), 2);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(e2.clipboard_outbound_gate.is_allowed());

    // 4. 会话 2 正常失焦 -> CAS 返回 true，聚焦归零，两路门控均关闭。
    assert!(state.clear_focused_session_if_sid(2));
    assert_eq!(state.focused_session_id(), 0);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());
}

#[test]
fn per_session_handle_gen_blocks_stale_reconnect_poller_and_input_cleanup_aba() {
    let state = AppState::new_for_test();
    state.client_locked.store(false, Ordering::Release);
    state.input_gate_ok.store(true, Ordering::Release);

    let h1 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let h2 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));

    let active_gen1 = ActiveSession::with_handle_gen(10, 100, h1, false);
    let entry = insert_active_session_for_test(&state, active_gen1);
    let epoch1 = entry.open_epoch.load(Ordering::Acquire);
    assert!(entry.resolve_update_emit(100, epoch1, false));
    assert!(!entry.resolve_update_emit(99, epoch1, true));

    // 同 sid=10 重连升级为 handle_gen=101。
    let active_gen2 = ActiveSession::with_handle_gen(10, 101, h2, false);
    state.set_active_input(active_gen2.input_target());
    {
        let mut slot = entry.state.lock().unwrap();
        slot.active = Some(active_gen2);
    }

    // 旧代际 handle_gen=100 即使携带 Ended 也必须被拦截。
    assert!(!entry.resolve_update_emit(100, epoch1, false));
    assert!(!entry.resolve_update_emit(100, epoch1, true));
    assert!(entry.resolve_update_emit(101, epoch1, false));

    // 即使 active==None，只要 open_epoch 已递增（新重连已开始），旧 epoch1 的 Ended 也绝不得覆盖新连接！
    {
        let mut slot = entry.state.lock().unwrap();
        slot.active = None;
    }
    entry.open_epoch.fetch_add(1, Ordering::AcqRel);
    assert!(!entry.resolve_update_emit(101, epoch1, true));

    // set_active_input 强制 handle_gen 单调递增：迟到的 gen=100 绝不能覆写 gen=101！
    let h_stale = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let stale_target = ActiveSession::with_handle_gen(10, 100, h_stale, false).input_target();
    state.set_active_input(stale_target);
    assert_eq!(
        state
            .input_targets
            .read()
            .unwrap()
            .get(&10)
            .unwrap()
            .handle_gen,
        101
    );

    // 旧代际异步清理 clear_active_input_if_gen(10, 100) 不得误删 gen=101 的输入快路径目标。
    state.clear_active_input_if_gen(10, 100);
    assert!(state.input_targets.read().unwrap().contains_key(&10));
    assert_eq!(
        state
            .input_targets
            .read()
            .unwrap()
            .get(&10)
            .unwrap()
            .handle_gen,
        101
    );

    // 正确代际清理才会摘除。
    state.clear_active_input_if_gen(10, 101);
    assert!(!state.input_targets.read().unwrap().contains_key(&10));
}

pub(crate) fn ephemeral_test_mtls_bundle(
    expected_peer_device_id: &str,
) -> rc_ui::host_bridge::SessionMtlsBundle {
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use std::sync::OnceLock;

    static CACHED: OnceLock<(String, String, String)> = OnceLock::new();
    let (ca_pem, cert_pem, key_pem) = CACHED.get_or_init(|| {
        const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
        const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
        const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
        const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
        const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];

        fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(body.len() + 4);
            out.push(tag);
            if body.len() < 128 {
                out.push(body.len() as u8);
            } else if body.len() <= 0xFF {
                out.push(0x81);
                out.push(body.len() as u8);
            } else {
                out.push(0x82);
                out.push((body.len() >> 8) as u8);
                out.push((body.len() & 0xFF) as u8);
            }
            out.extend_from_slice(body);
            out
        }
        fn der_seq(body: &[u8]) -> Vec<u8> {
            der_tlv(0x30, body)
        }
        fn der_oid(oid: &[u8]) -> Vec<u8> {
            der_tlv(0x06, oid)
        }
        fn der_bits(bytes: &[u8]) -> Vec<u8> {
            let mut body = Vec::with_capacity(bytes.len() + 1);
            body.push(0x00);
            body.extend_from_slice(bytes);
            der_tlv(0x03, &body)
        }
        fn encode_pem(label: &str, der: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
            for c in der.chunks(3) {
                let b0 = u32::from(c[0]);
                let b1 = if c.len() > 1 { u32::from(c[1]) } else { 0 };
                let b2 = if c.len() > 2 { u32::from(c[2]) } else { 0 };
                let t = (b0 << 16) | (b1 << 8) | b2;
                b64.push(TABLE[((t >> 18) & 0x3F) as usize] as char);
                b64.push(TABLE[((t >> 12) & 0x3F) as usize] as char);
                b64.push(if c.len() > 1 {
                    TABLE[((t >> 6) & 0x3F) as usize] as char
                } else {
                    '='
                });
                b64.push(if c.len() > 2 {
                    TABLE[(t & 0x3F) as usize] as char
                } else {
                    '='
                });
            }
            let mut pem = format!("-----BEGIN {label}-----\n");
            for chunk in b64.as_bytes().chunks(64) {
                pem.push_str(std::str::from_utf8(chunk).unwrap());
                pem.push('\n');
            }
            pem.push_str(&format!("-----END {label}-----\n"));
            pem
        }
        fn spki(pub_key: &[u8]) -> Vec<u8> {
            der_seq(
                &[
                    der_seq(&[der_oid(OID_EC_PUBLIC_KEY), der_oid(OID_PRIME256V1)].concat()),
                    der_bits(pub_key),
                ]
                .concat(),
            )
        }
        fn cn_dn(cn: &str) -> Vec<u8> {
            der_seq(&der_tlv(
                0x31,
                &der_seq(&[der_oid(OID_COMMON_NAME), der_tlv(0x0C, cn.as_bytes())].concat()),
            ))
        }

        let rng = SystemRandom::new();
        let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let ca_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng)
                .unwrap();
        let ca_dn = cn_dn("rc-ui-test-ca");
        let ca_bc = der_seq(
            &[
                der_oid(OID_BASIC_CONSTRAINTS),
                vec![0x01, 0x01, 0xFF],
                der_tlv(0x04, &der_seq(&[0x01, 0x01, 0xFF])),
            ]
            .concat(),
        );
        let sign = |serial: u8, sub: &[u8], pub_spki: &[u8], exts: &[u8]| -> Vec<u8> {
            let sig_alg = der_seq(&der_oid(OID_ECDSA_WITH_SHA256));
            let val = der_seq(
                &[
                    der_tlv(0x17, b"250101000000Z"),
                    der_tlv(0x17, b"350101000000Z"),
                ]
                .concat(),
            );
            let tbs = der_seq(
                &[
                    der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                    der_tlv(0x02, &[serial]),
                    sig_alg.clone(),
                    ca_dn.clone(),
                    val,
                    sub.to_vec(),
                    pub_spki.to_vec(),
                    exts.to_vec(),
                ]
                .concat(),
            );
            let sig = ca_kp.sign(&rng, &tbs).unwrap();
            der_seq(&[tbs, sig_alg, der_bits(sig.as_ref())].concat())
        };
        let ca_der = sign(
            1,
            &ca_dn,
            &spki(ca_kp.public_key().as_ref()),
            &der_tlv(0xA3, &der_seq(&ca_bc)),
        );
        let leaf_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let leaf_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
                .unwrap();
        let leaf_bc = der_seq(
            &[
                der_oid(OID_BASIC_CONSTRAINTS),
                vec![0x01, 0x01, 0xFF],
                der_tlv(0x04, &der_seq(&[])),
            ]
            .concat(),
        );
        let leaf_der = sign(
            2,
            &cn_dn("rc-ui-test-client"),
            &spki(leaf_kp.public_key().as_ref()),
            &der_tlv(0xA3, &der_seq(&leaf_bc)),
        );
        (
            encode_pem("CERTIFICATE", &ca_der),
            encode_pem("CERTIFICATE", &leaf_der),
            encode_pem("PRIVATE KEY", leaf_pkcs8.as_ref()),
        )
    });

    rc_ui::host_bridge::SessionMtlsBundle {
        ca_cert_pem: ca_pem.clone(),
        cert_pem: cert_pem.clone(),
        key_pem: key_pem.clone(),
        local_user_id: "usr-test-macos".to_string(),
        expected_peer_device_id: Some(expected_peer_device_id.to_string()),
        expected_peer_user_id: None,
    }
}

#[test]
fn multi_session_input_targets_and_release_session_inputs_are_isolated() {
    let state = AppState::new_for_test();
    state.client_locked.store(false, Ordering::Release);
    state.input_gate_ok.store(true, Ordering::Release);

    // 使用黑洞地址 + 临时 mTLS 证书束，避免无证 10µs fail-closed 导致发送输入竞态失败。
    let h1 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9901)),
        tools_only: true,
        mtls_config: Some(ephemeral_test_mtls_bundle("100000001")),
        ..Default::default()
    }));
    let h2 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9901)),
        tools_only: true,
        mtls_config: Some(ephemeral_test_mtls_bundle("100000002")),
        ..Default::default()
    }));
    insert_active_session_for_test(&state, ActiveSession::new(1, h1, false));
    insert_active_session_for_test(&state, ActiveSession::new(2, h2, false));

    let key_down = UiInputEvent::Key {
        code: "KeyA".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    };
    state.send_input_fast(1, &key_down).expect("send to sid 1");
    state.send_input_fast(2, &key_down).expect("send to sid 2");

    // 仅释放 sid=1 的按住键 -> sid=2 持有的按键不受影响。
    state.release_session_inputs(1);
    let remaining_sid1 = state
        .input_targets
        .read()
        .unwrap()
        .get(&1)
        .unwrap()
        .held
        .lock()
        .unwrap()
        .drain_release_events();
    let remaining_sid2 = state
        .input_targets
        .read()
        .unwrap()
        .get(&2)
        .unwrap()
        .held
        .lock()
        .unwrap()
        .drain_release_events();
    assert!(remaining_sid1.is_empty());
    assert_eq!(remaining_sid2.len(), 1);
}

#[test]
fn emit_router_injects_session_id_into_session_update_json() {
    let upd = SessionUpdate::MediaState { paused: true };
    let val = crate::main_app::emit_router::serialize_scoped_session_update(&upd, 42, None);
    assert_eq!(val.get("sessionId"), Some(&serde_json::json!(42)));
    assert_eq!(val.get("kind"), Some(&serde_json::json!("media_state")));
}

#[test]
fn clipboard_focus_owner_serializes_s1_dock_proxy_multi_window_and_lock() {
    let state = AppState::new_for_test();
    let e1 = Arc::new(super::SessionEntry::new(
        1,
        &state.clipboard_broker,
        SessionTargetIdentity::default(),
    ));
    let e2 = Arc::new(super::SessionEntry::new(
        2,
        &state.clipboard_broker,
        SessionTargetIdentity::default(),
    ));
    {
        let mut reg = state.sessions.write().unwrap();
        reg.insert(Arc::clone(&e1), SessionTargetIdentity::default());
        reg.insert(Arc::clone(&e2), SessionTargetIdentity::default());
    }

    // 1. S1(1) 获焦，随后 DockProxy(2, win=10) 抢焦，S1(1) 迟到的 Blur 绝不误清 DockProxy(2)。
    state.set_focused_session(1);
    assert!(e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());

    state.set_proxy_clipboard_focus(2, Some(10));
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(e2.clipboard_outbound_gate.is_allowed());

    assert!(state.clear_focused_session_if_sid(1));
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(e2.clipboard_outbound_gate.is_allowed());

    // 2. 同会话 DockProxy(2) 的另一窗口 win=11 获焦后，win=10 迟到的 Blur 绝不误清 win=11。
    state.set_proxy_clipboard_focus(2, Some(11));
    state.set_proxy_clipboard_focus(2, None); // BeforePasteShortcut 保留 win=11 归属
    state.clear_proxy_clipboard_focus_if_match(2, Some(10));
    assert!(e2.clipboard_outbound_gate.is_allowed());

    // 3. win=11 正常失焦（切回本机应用）-> 门控归零，杜绝粘滞泄漏！
    state.clear_proxy_clipboard_focus_if_match(2, Some(11));
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());

    // 4. 新会话激活前若 DockProxy(1, win=20) 已获焦，sync_new_entry_clipboard_gate 精确放行。
    state.set_proxy_clipboard_focus(1, Some(20));
    e1.clipboard_outbound_gate.set_allowed(false);
    state.sync_new_entry_clipboard_gate(&e1);
    assert!(e1.clipboard_outbound_gate.is_allowed());

    // 5. OS 锁屏 -> 清空焦点归属并关闭全部出站剪贴板门控。
    state.set_os_screen_locked(true);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());
}

#[test]
fn os_unlock_and_fallback_focus_claim_restore_outbound_clipboard_gate() {
    let state = AppState::new_for_test();
    state.client_locked.store(false, Ordering::Release);
    state.input_gate_ok.store(true, Ordering::Release);
    let h1 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9901)),
        tools_only: true,
        mtls_config: Some(ephemeral_test_mtls_bundle("100000011")),
        ..Default::default()
    }));
    let h2 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9901)),
        tools_only: true,
        mtls_config: Some(ephemeral_test_mtls_bundle("100000012")),
        ..Default::default()
    }));
    let e1 = insert_active_session_for_test(&state, ActiveSession::new(1, h1, false));
    let e2 = insert_active_session_for_test(&state, ActiveSession::new(2, h2, false));

    // 1. 建窗/复用漏掉 WindowEvent::Focused(true) 时：fallback 兜底回填必须同时放行剪贴板出站门控。
    assert_eq!(state.focused_session_id(), 0);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    let epoch_before = state.focus_epoch.load(Ordering::Acquire);
    assert!(state.claim_fallback_focused_session(1, epoch_before));
    assert_eq!(state.focused_session_id(), 1);
    assert!(e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());

    // 2. 陈旧 focus_epoch 快照（blur 后才落回的 is_focused()）必须被拒绝，不误开剪贴板门控。
    assert!(state.clear_focused_session_if_sid(1));
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(!state.claim_fallback_focused_session(1, epoch_before));
    assert!(!e1.clipboard_outbound_gate.is_allowed());

    // 3. OS 锁屏清零出站剪贴板门控，但保留 focused_session_id；解锁后必须自动恢复对应 S1 剪贴板出站门控。
    state.set_focused_session(1);
    assert!(e1.clipboard_outbound_gate.is_allowed());
    state.set_os_screen_locked(true);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    state.set_os_screen_locked(false);
    assert!(
        e1.clipboard_outbound_gate.is_allowed(),
        "OS 解锁后已获焦可控 S1 会话必须恢复出站剪贴板门控"
    );
    assert!(!e2.clipboard_outbound_gate.is_allowed());

    // 4. 应用级安全锁：锁定立即清零出站剪贴板门控，锁定期 stray Focused(true) 不得误开门控；
    //    若应用锁未解，OS 解锁绝不提前恢复；应用锁解除后自动恢复已获焦可控 S1 门控。
    state.set_os_screen_locked(true);
    state.set_app_client_locked(true);
    state.set_focused_session(1);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    state.set_os_screen_locked(false);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    state.set_app_client_locked(false);
    assert!(
        e1.clipboard_outbound_gate.is_allowed(),
        "应用锁与系统锁均解除后必须自动恢复已获焦可控 S1 出站剪贴板门控"
    );

    // 4b. 单独应用级锁定/解锁闭环。
    state.set_app_client_locked(true);
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    state.set_app_client_locked(false);
    assert!(e1.clipboard_outbound_gate.is_allowed());

    // 5. 若单应用 Dock 代理已持有焦点，restore_session_window_clipboard_focus_if_unowned 绝不抢占。
    state.set_proxy_clipboard_focus(2, Some(99));
    assert!(!state.restore_session_window_clipboard_focus_if_unowned(1));
    assert!(!e1.clipboard_outbound_gate.is_allowed());
    assert!(e2.clipboard_outbound_gate.is_allowed());

    // 6. restore_session_window_clipboard_focus_if_unowned 必须拒绝未获焦或 watch_only 会话。
    state.clear_proxy_clipboard_focus_if_sid(2);
    assert!(!e2.clipboard_outbound_gate.is_allowed());
    assert!(
        !state.restore_session_window_clipboard_focus_if_unowned(2),
        "未获焦会话 sid=2 不得被恢复出站剪贴板门控"
    );
    assert!(!e2.clipboard_outbound_gate.is_allowed());
    state.set_active_input_watch_only(1, true);
    assert!(
        !state.restore_session_window_clipboard_focus_if_unowned(1),
        "只读会话 sid=1 不得被恢复出站剪贴板门控"
    );
    assert!(!e1.clipboard_outbound_gate.is_allowed());

    // 7. S1 窗口已获焦（win.is_focused()==true）但独立 Dock 代理子进程的 UDS Blur 尚未到达时：
    //    claim_fallback_focused_session 必须接管并覆盖过期 DockProxy 归属，且随后迟到的 UDS Blur 不得误清 S1 门控。
    state.set_active_input_watch_only(1, false);
    assert!(state.clear_focused_session_if_sid(1));
    state.set_proxy_clipboard_focus(2, Some(88));
    assert!(e2.clipboard_outbound_gate.is_allowed());
    let epoch_before_claim = state.focus_epoch.load(Ordering::Acquire);
    assert!(state.claim_fallback_focused_session(1, epoch_before_claim));
    assert_eq!(state.focused_session_id(), 1);
    assert!(e1.clipboard_outbound_gate.is_allowed());
    assert!(!e2.clipboard_outbound_gate.is_allowed());
    // 迟到的 DockProxy(2, win=88) UDS Blur 绝不能关闭 S1(1) 出站剪贴板门控
    state.clear_proxy_clipboard_focus_if_match(2, Some(88));
    assert!(e1.clipboard_outbound_gate.is_allowed());
}

#[test]
fn upgrade_headless_to_desktop_restores_remote_update_clipboard_but_respects_user_opt_out() {
    // 1. 远程更新无头会话（默认 clipboard_enabled=false, clipboard_user_disabled=false）升级桌面 -> 恢复开启
    let mut remote_update_meta = super::ActiveSessionMeta {
        tools_only: true,
        media_active: false,
        picker_owned: true,
        clipboard_enabled: false,
        clipboard_user_disabled: false,
        ..Default::default()
    };
    assert!(remote_update_meta.upgrade_headless_to_desktop(true));
    assert!(!remote_update_meta.tools_only);
    assert!(remote_update_meta.media_active);
    assert!(!remote_update_meta.picker_owned);
    assert!(remote_update_meta.clipboard_enabled);

    // 2. 用户显式关闭剪贴板（clipboard_user_disabled=true）后关窗降级无头再重开桌面 -> 严守关闭意愿
    let mut user_opt_out_meta = super::ActiveSessionMeta {
        tools_only: true,
        media_active: false,
        picker_owned: true,
        clipboard_enabled: false,
        clipboard_user_disabled: true,
        ..Default::default()
    };
    assert!(!user_opt_out_meta.upgrade_headless_to_desktop(true));
    assert!(!user_opt_out_meta.tools_only);
    assert!(user_opt_out_meta.media_active);
    assert!(!user_opt_out_meta.picker_owned);
    assert!(!user_opt_out_meta.clipboard_enabled);

    // 3. 已处于桌面态重连（tools_only=false）即便 clipboard_user_disabled=false 也不覆写既有 clipboard_enabled=false
    let mut desktop_disabled = super::ActiveSessionMeta {
        tools_only: false,
        media_active: true,
        clipboard_enabled: false,
        clipboard_user_disabled: false,
        ..Default::default()
    };
    assert!(!desktop_disabled.upgrade_headless_to_desktop(true));
    assert!(!desktop_disabled.clipboard_enabled);
}

#[test]
fn held_input_tracker_is_key_pressed_distinguishes_initial_paste_from_repeat() {
    use rc_ui::input_bridge::UiInputEvent;

    let mut tracker = super::HeldInputTracker::default();
    assert!(!tracker.is_key_pressed("KeyV"));

    // 首次按下 Cmd+V：调用前 is_key_pressed == false，记录后变为 true（后续连发可被去重）
    let cmd_v_down = UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: true,
    };
    tracker.record_ui_input(&cmd_v_down);
    assert!(tracker.is_key_pressed("KeyV"));

    // 重复按下保持单条记录，抬起后清零，允许下次粘贴再次触发
    tracker.record_ui_input(&cmd_v_down);
    assert!(tracker.is_key_pressed("KeyV"));
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: false,
        ctrl: false,
        shift: false,
        alt: false,
        meta: true,
    });
    assert!(!tracker.is_key_pressed("KeyV"));

    // 失焦/断连 drain_release_events 后同样清零
    tracker.record_ui_input(&UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: true,
        ctrl: true,
        shift: false,
        alt: false,
        meta: false,
    });
    assert!(tracker.is_key_pressed("KeyV"));
    let released = tracker.drain_release_events();
    assert!(!released.is_empty());
    assert!(!tracker.is_key_pressed("KeyV"));
}

#[test]
fn active_input_target_send_ui_input_tracked_gates_paste_sync_and_dedups_repeat() {
    use std::sync::atomic::AtomicUsize;

    use rc_ui::input_bridge::UiInputEvent;

    let h = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9903)),
        tools_only: true,
        mtls_config: Some(ephemeral_test_mtls_bundle("100000013")),
        ..Default::default()
    }));
    let target = ActiveSession::new(1, Arc::clone(&h), false).input_target();
    let hits = AtomicUsize::new(0);
    let fire = |ev: &UiInputEvent| {
        assert!(!target.send_ui_input_tracked_with_paste_hook(ev, || {
            hits.fetch_add(1, Ordering::AcqRel);
        }));
    };

    let cmd_v_down = UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: true,
    };
    let cmd_v_up = UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: false,
        ctrl: false,
        shift: false,
        alt: false,
        meta: true,
    };
    let ctrl_v_down = UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: true,
        ctrl: true,
        shift: false,
        alt: false,
        meta: false,
    };

    // 1) 首次 Cmd+V 触发 1 次；长按连发与抬起均不重复触发
    fire(&cmd_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 1);
    fire(&cmd_v_down);
    fire(&cmd_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 1);
    fire(&cmd_v_up);
    assert_eq!(hits.load(Ordering::Acquire), 1);

    // 2) 抬起后按 Ctrl+V（macOS->Windows 粘贴）触发 1 次；经 release_all_held 释放后可再次触发
    fire(&ctrl_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 2);
    fire(&ctrl_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 2);
    target.release_all_held();
    fire(&cmd_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 3);
    fire(&cmd_v_up);

    // 3) 普通 V、Cmd+C、MouseMove 均不触发
    fire(&UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    });
    fire(&UiInputEvent::Key {
        code: "KeyV".to_string(),
        pressed: false,
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    });
    fire(&UiInputEvent::Key {
        code: "KeyC".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: true,
    });
    fire(&UiInputEvent::MouseMove {
        x: 100.0,
        y: 100.0,
        stage_w: 1920.0,
        stage_h: 1080.0,
    });
    assert_eq!(hits.load(Ordering::Acquire), 3);

    // 4) watch_only 态严禁触发且不污染 held；退出 watch_only 后首次 Cmd+V 正常触发
    target.set_watch_only(true);
    fire(&cmd_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 3);
    assert!(!target.held.lock().unwrap().is_key_pressed("KeyV"));
    target.set_watch_only(false);
    fire(&cmd_v_down);
    assert_eq!(hits.load(Ordering::Acquire), 4);
}
