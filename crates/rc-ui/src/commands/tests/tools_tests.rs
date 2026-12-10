//! `tools_tests` 单元测试。

use std::time::Duration;

use rc_tools::PortMapRuleSnapshot;
use rc_ui::app_prefs::{self, TerminalPrefsPatch};

use crate::state::AppState;

use crate::commands::server_prefs::save_terminal_prefs_to_path;
use crate::commands::tools_file::{file_list_local_inner, file_mkdir_local_inner, session_tools};
use crate::commands::tools_portmap::{persist_portmaps_to_path, validate_portmap_add};
use crate::commands::tools_terminal::{
    decode_terminal_input_payload, load_cached_remote_font_from_dir,
    save_cached_remote_font_to_dir, terminal_font_cache_path, validate_terminal_input_len,
    validate_terminal_size, MAX_DISK_CACHED_TERMINAL_FONTS, MAX_TERMINAL_INPUT_B64_LEN,
};

#[test]
fn terminal_and_portmap_command_validators_enforce_bounds() {
    assert_eq!(
        validate_terminal_size(0, 24).unwrap_err(),
        "终端行列数必须在 1–512 之间"
    );
    assert_eq!(
        validate_terminal_size(80, 0).unwrap_err(),
        "终端行列数必须在 1–512 之间"
    );
    assert_eq!(
        validate_terminal_size(513, 24).unwrap_err(),
        "终端行列数必须在 1–512 之间"
    );
    assert_eq!(
        validate_terminal_size(80, 513).unwrap_err(),
        "终端行列数必须在 1–512 之间"
    );
    assert!(validate_terminal_size(1, 1).is_ok());
    assert!(validate_terminal_size(512, 512).is_ok());

    assert!(validate_terminal_input_len(64 * 1024).is_ok());
    assert_eq!(
        validate_terminal_input_len(64 * 1024 + 1).unwrap_err(),
        "单次终端输入不能超过 64 KiB"
    );

    // 二进制 Base64 载荷必须精确往返 0x00..=0xFF（含 0x80–0xFF 高位字节，绝不 UTF-8 膨胀损坏）。
    use base64::Engine as _;
    let raw_all: Vec<u8> = (0u8..=255u8).collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_all);
    let decoded = decode_terminal_input_payload(None, Some(b64)).expect("decode binary b64");
    assert_eq!(decoded, raw_all);

    // 普通 UTF-8 文本通道保持 100% 兼容。
    assert_eq!(
        decode_terminal_input_payload(Some("ls -la\n".to_string()), None).unwrap(),
        b"ls -la\n"
    );

    // 互斥与空参数校验。
    assert!(
        decode_terminal_input_payload(Some("a".to_string()), Some("YQ==".to_string())).is_err()
    );
    assert!(decode_terminal_input_payload(None, None).is_err());
    assert!(decode_terminal_input_payload(None, Some("!!!not_b64!!!".to_string())).is_err());

    // 64 KiB 二进制正好允许，64 KiB + 1 在解码前/后均被拒绝。
    let max_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0xFFu8; 64 * 1024]);
    assert_eq!(max_b64.len(), MAX_TERMINAL_INPUT_B64_LEN);
    assert_eq!(
        decode_terminal_input_payload(None, Some(max_b64))
            .unwrap()
            .len(),
        64 * 1024
    );
    let over_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0xFFu8; 64 * 1024 + 1]);
    assert_eq!(
        decode_terminal_input_payload(None, Some(over_b64)).unwrap_err(),
        "单次终端输入不能超过 64 KiB"
    );

    assert!(validate_portmap_add("", 8080, "127.0.0.1", 80).is_err());
    assert!(validate_portmap_add("web", 0, "127.0.0.1", 80).is_err());
    assert!(validate_portmap_add("web", 8080, "127.0.0.1", 0).is_err());
    assert!(validate_portmap_add("web", 8080, "   ", 80).is_err());
    assert!(validate_portmap_add("web", 8080, "127.0.0.1", 80).is_ok());
}

#[test]
fn local_file_commands_work_without_session_and_remote_tools_require_session() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-local-file-cmd-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let parent = dir.to_string_lossy().into_owned();

    let created = file_mkdir_local_inner(parent.clone(), "sub_folder".to_string())
        .expect("file_mkdir_local should succeed without active session");
    assert!(created.ends_with("sub_folder"));

    let listed = file_list_local_inner(Some(parent), None)
        .expect("file_list_local should succeed without active session");
    assert!(listed
        .entries
        .iter()
        .any(|e| e.name == "sub_folder" && e.is_dir));

    let state = AppState::new_for_test();
    let err = session_tools(&state, 1)
        .err()
        .expect("remote tools must fail when unauthenticated or no session is active");
    assert_eq!(err, "请先配置并连接 RabbitControl 服务器");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn active_session_tools_requires_auth_and_persists_portmaps() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-tools-persist-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let state = AppState::new_for_test();
    let err = session_tools(&state, 1)
        .err()
        .expect("unauthenticated must fail");
    assert!(err.contains("配置并连接") || err.contains("登录"));

    let rules = vec![PortMapRuleSnapshot {
        id: 1,
        name: "Web".to_string(),
        local_port: 18080,
        target_addr: "127.0.0.1".to_string(),
        target_port: 80,
        enabled: true,
        status: rc_tools::PortMapStatus::Ok,
        active_conns: 0,
        bytes_tx: 0,
        bytes_rx: 0,
        error: None,
    }];
    persist_portmaps_to_path(&state, "dev-key-1", &rules, &prefs_path);
    let reloaded = app_prefs::load_from_path(&prefs_path);
    let saved = reloaded.saved_portmaps.get("dev-key-1").unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "Web");
    assert_eq!(saved[0].local_port, 18080);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_terminal_prefs_to_path_persists_local_remote_size_and_reset() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-term-font-prefs-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).expect("create temp dir");
    let prefs_path = base.join("prefs.json");
    let state = AppState::new_for_test();

    let local_saved = save_terminal_prefs_to_path(
        &state,
        TerminalPrefsPatch {
            terminal_font_source: Some("local".to_string()),
            terminal_font_family: Some("MesloLGS NF".to_string()),
            terminal_font_id: Some("0123456789abcdef".to_string()),
            clear_font: Some(false),
            terminal_font_size: Some(16),
        },
        &prefs_path,
    )
    .expect("save local terminal font prefs");
    assert_eq!(local_saved.terminal_font_source, "local");
    assert_eq!(
        local_saved.terminal_font_family.as_deref(),
        Some("MesloLGS NF")
    );
    assert_eq!(
        local_saved.terminal_font_id.as_deref(),
        Some("0123456789abcdef")
    );
    assert_eq!(local_saved.terminal_font_size, 16);

    let reloaded_local = app_prefs::load_from_path(&prefs_path);
    assert_eq!(reloaded_local.terminal_font_source, "local");
    assert_eq!(
        reloaded_local.terminal_font_family.as_deref(),
        Some("MesloLGS NF")
    );
    assert_eq!(
        reloaded_local.terminal_font_id.as_deref(),
        Some("0123456789abcdef")
    );
    assert_eq!(reloaded_local.terminal_font_size, 16);

    let remote_saved = save_terminal_prefs_to_path(
        &state,
        TerminalPrefsPatch {
            terminal_font_source: Some("remote".to_string()),
            terminal_font_family: Some("JetBrains Mono".to_string()),
            terminal_font_id: Some("fedcba9876543210".to_string()),
            clear_font: Some(false),
            terminal_font_size: Some(15),
        },
        &prefs_path,
    )
    .expect("save remote terminal font prefs");
    assert_eq!(remote_saved.terminal_font_source, "remote");
    let reloaded_remote = app_prefs::load_from_path(&prefs_path);
    assert_eq!(reloaded_remote.terminal_font_source, "remote");
    assert_eq!(
        reloaded_remote.terminal_font_family.as_deref(),
        Some("JetBrains Mono")
    );
    assert_eq!(
        reloaded_remote.terminal_font_id.as_deref(),
        Some("fedcba9876543210")
    );
    assert_eq!(reloaded_remote.terminal_font_size, 15);

    let reset_saved = save_terminal_prefs_to_path(
        &state,
        TerminalPrefsPatch {
            terminal_font_source: Some("default".to_string()),
            terminal_font_family: Some(String::new()),
            terminal_font_id: Some(String::new()),
            clear_font: Some(true),
            terminal_font_size: Some(13),
        },
        &prefs_path,
    )
    .expect("reset terminal font prefs");
    assert_eq!(reset_saved.terminal_font_source, "default");
    assert_eq!(reset_saved.terminal_font_family, None);
    assert_eq!(reset_saved.terminal_font_id, None);
    assert_eq!(reset_saved.terminal_font_size, 13);

    let reloaded_reset = app_prefs::load_from_path(&prefs_path);
    assert_eq!(reloaded_reset.terminal_font_source, "default");
    assert_eq!(reloaded_reset.terminal_font_family, None);
    assert_eq!(reloaded_reset.terminal_font_id, None);
    assert_eq!(reloaded_reset.terminal_font_size, 13);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn terminal_font_disk_cache_roundtrip_eviction_and_rejects_traversal() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-term-font-cache-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).expect("create temp dir");

    assert!(terminal_font_cache_path(&base, "../evil").is_err());
    assert!(terminal_font_cache_path(&base, "bad/id").is_err());
    assert!(terminal_font_cache_path(&base, "").is_err());

    let total_fonts = MAX_DISK_CACHED_TERMINAL_FONTS + 4;
    for i in 0..total_fonts {
        let id = format!("font_id_{i:02}");
        let data = vec![b'A' + (i as u8); 32];
        save_cached_remote_font_to_dir(&base, &id, &data).expect("save cached font");
        std::thread::sleep(Duration::from_millis(5));
    }

    let latest_idx = total_fonts - 1;
    let latest_id = format!("font_id_{latest_idx:02}");
    let loaded_latest =
        load_cached_remote_font_from_dir(&base, &latest_id).expect("latest must exist");
    assert_eq!(loaded_latest, vec![b'A' + (latest_idx as u8); 32]);

    let cached_count = std::fs::read_dir(&base)
        .expect("read cache dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("font"))
        .count();
    assert_eq!(
        cached_count, MAX_DISK_CACHED_TERMINAL_FONTS,
        "cache must evict oldest files down to MAX_DISK_CACHED_TERMINAL_FONTS"
    );

    let _ = std::fs::remove_dir_all(&base);
}

struct EngineRestoreAdapter(std::sync::Mutex<rc_tools::PortMapClientEngine>);

impl crate::commands::tools_portmap::PortMapRestoreOps for EngineRestoreAdapter {
    fn list_rules(&self) -> Vec<rc_tools::PortMapRuleSnapshot> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list_rules()
    }

    fn add_rule_with_enabled(
        &self,
        name: String,
        local_port: u16,
        target_addr: String,
        target_port: u16,
        enabled: bool,
    ) -> Result<
        (
            rc_tools::PortMapRuleSnapshot,
            Vec<rc_tools::PortMapRuleSnapshot>,
        ),
        String,
    > {
        let mut engine = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let added =
            engine.add_rule_with_enabled(name, local_port, target_addr, target_port, enabled)?;
        let all = engine.list_rules();
        Ok((added, all))
    }

    fn toggle_rule(
        &self,
        id: u64,
        enabled: bool,
    ) -> Result<
        (
            rc_tools::PortMapRuleSnapshot,
            Vec<rc_tools::PortMapRuleSnapshot>,
        ),
        String,
    > {
        let mut engine = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let updated = engine.set_rule_enabled(id, enabled)?;
        let all = engine.list_rules();
        Ok((updated, all))
    }
}

#[test]
fn restore_saved_portmaps_auto_pauses_conflicting_local_port() {
    // 模拟设备 A 已占用本地端口，设备 B 协商恢复同端口已启用规则时应自动暂停并上报冲突。
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupied listener");
    let conflict_port = occupied.local_addr().expect("occupied addr").port();

    let free_probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free probe");
    let free_port = free_probe.local_addr().expect("free addr").port();
    drop(free_probe);

    let adapter = EngineRestoreAdapter(std::sync::Mutex::new(rc_tools::PortMapClientEngine::new()));
    let saved = vec![
        app_prefs::SavedPortMapRule {
            name: "冲突规则".to_string(),
            local_port: conflict_port,
            target_addr: "127.0.0.1".to_string(),
            target_port: 8080,
            enabled: true,
        },
        app_prefs::SavedPortMapRule {
            name: "正常规则".to_string(),
            local_port: free_port,
            target_addr: "127.0.0.1".to_string(),
            target_port: 9090,
            enabled: true,
        },
    ];

    let conflicts =
        crate::commands::tools_portmap::restore_saved_portmaps_into_tools(&adapter, saved);
    assert_eq!(conflicts.len(), 1, "expected exactly 1 port conflict");
    assert_eq!(conflicts[0].0, conflict_port);
    assert_eq!(conflicts[0].1, "冲突规则");
    assert!(!conflicts[0].2.is_empty());

    let rules = crate::commands::tools_portmap::PortMapRestoreOps::list_rules(&adapter);
    assert_eq!(rules.len(), 2);
    let conflict_rule = rules
        .iter()
        .find(|r| r.name == "冲突规则")
        .expect("conflict rule preserved");
    assert!(
        !conflict_rule.enabled,
        "conflicting rule must be auto-paused rather than left failing"
    );
    let ok_rule = rules
        .iter()
        .find(|r| r.name == "正常规则")
        .expect("non-conflicting rule preserved");
    assert!(ok_rule.enabled, "non-conflicting rule must stay enabled");

    drop(occupied);
}

#[test]
fn file_tool_error_preserves_conflict_message_and_respects_forbidden_precedence() {
    let conflict_raw = format!(
        "{}: 目标文件已存在: report.pdf",
        rc_tools::FILE_CONFLICT_ERROR_PREFIX
    );
    let err = crate::commands::error::UiCommandError::from_file_tool_error_with_policy(
        conflict_raw.clone(),
        true,
    );
    assert_eq!(err.message, conflict_raw);
    assert_eq!(
        err.ui_error.code,
        rc_client_core::ui_error::codes::TOOL_FILE_TRANSFER_FAILED
    );
    assert_eq!(err.ui_error.message, "目标文件已存在: report.pdf");
    assert_eq!(err.ui_error.detail.as_deref(), Some(conflict_raw.as_str()));

    let bare_conflict = crate::commands::error::UiCommandError::from_file_tool_error_with_policy(
        rc_tools::FILE_CONFLICT_ERROR_PREFIX,
        true,
    );
    assert_eq!(bare_conflict.ui_error.message, "目标文件已存在");

    // 路径中间碰巧含 file.already_exists 的普通错误不得被误判或截断为冲突错误。
    let unrelated_path_err =
        crate::commands::error::UiCommandError::from_file_tool_error_with_policy(
            "failed to resolve local file '/tmp/file.already_exists.txt': No such file or directory",
            true,
        );
    assert_eq!(
        unrelated_path_err.ui_error.code,
        rc_client_core::ui_error::codes::TOOL_FILE_TRANSFER_FAILED
    );
    assert_ne!(
        unrelated_path_err.ui_error.message,
        ".txt': No such file or directory"
    );
    assert_ne!(unrelated_path_err.ui_error.message, "目标文件已存在");

    // 允许文件传输时，冲突文件名含敏感词（如 已禁用工具.txt）不得误判为 tool.forbidden。
    let keyword_filename_conflict = format!(
        "{}: 目标文件已存在: 已禁用工具.txt",
        rc_tools::FILE_CONFLICT_ERROR_PREFIX
    );
    let keyword_err = crate::commands::error::UiCommandError::from_file_tool_error_with_policy(
        keyword_filename_conflict.clone(),
        true,
    );
    assert_eq!(
        keyword_err.ui_error.code,
        rc_client_core::ui_error::codes::TOOL_FILE_TRANSFER_FAILED
    );
    assert_eq!(
        keyword_err.ui_error.message,
        "目标文件已存在: 已禁用工具.txt"
    );

    // 当被控端已禁止文件传输时，tool.forbidden 仍必须优先，不能被冲突文案覆盖。
    let forbidden = crate::commands::error::UiCommandError::from_file_tool_error_with_policy(
        keyword_filename_conflict,
        false,
    );
    assert_eq!(
        forbidden.ui_error.code,
        rc_client_core::ui_error::codes::TOOL_FORBIDDEN
    );
}

#[test]
fn coalesce_file_events_merges_active_progress_and_preserves_terminals_and_order() {
    use rc_tools::{FileEvent, TransferDirection, TransferItem, TransferStatus};

    let mk_item = |id: u64, done: u64, status: TransferStatus| TransferItem {
        id,
        direction: TransferDirection::Download,
        name: format!("f{id}.bin"),
        from_path: format!("/remote/f{id}.bin"),
        to_path: format!("/local/f{id}.bin"),
        total_bytes: 1000,
        done_bytes: done,
        status,
        error: None,
    };

    let events = vec![
        FileEvent::TransferUpdated(mk_item(1, 100, TransferStatus::Active)),
        FileEvent::TransferUpdated(mk_item(2, 50, TransferStatus::Active)),
        FileEvent::TransferUpdated(mk_item(1, 300, TransferStatus::Active)),
        FileEvent::MkdirResult {
            path: "/remote/new".to_string(),
            ok: true,
            error: None,
        },
        FileEvent::TransferUpdated(mk_item(1, 700, TransferStatus::Active)),
        FileEvent::TransferUpdated(mk_item(1, 1000, TransferStatus::Done)),
        FileEvent::TransferUpdated(mk_item(2, 900, TransferStatus::Active)),
        FileEvent::DeleteResult {
            path: "/remote/old".to_string(),
            ok: true,
            error: None,
        },
        FileEvent::TransferUpdated(mk_item(2, 900, TransferStatus::Failed)),
    ];

    let coalesced = crate::main_app::session_poller::coalesce_file_events(events);
    assert_eq!(coalesced.len(), 6);

    // 1) id=1 的 3 条 Active 合并为 1 条最新快照 (700)，位置保持首次出现处。
    match &coalesced[0] {
        FileEvent::TransferUpdated(it) => {
            assert_eq!(it.id, 1);
            assert_eq!(it.status, TransferStatus::Active);
            assert_eq!(it.done_bytes, 700);
        }
        other => panic!("unexpected event[0]: {other:?}"),
    }
    // 2) id=2 的 2 条 Active 合并为 1 条最新快照 (900)。
    match &coalesced[1] {
        FileEvent::TransferUpdated(it) => {
            assert_eq!(it.id, 2);
            assert_eq!(it.status, TransferStatus::Active);
            assert_eq!(it.done_bytes, 900);
        }
        other => panic!("unexpected event[1]: {other:?}"),
    }
    // 3) 非传输事件 MkdirResult 严格保留相对顺序。
    assert!(matches!(
        &coalesced[2],
        FileEvent::MkdirResult { ok: true, .. }
    ));
    // 4) id=1 的终态 Done 保留在 MkdirResult 之后。
    match &coalesced[3] {
        FileEvent::TransferUpdated(it) => {
            assert_eq!(it.id, 1);
            assert_eq!(it.status, TransferStatus::Done);
            assert_eq!(it.done_bytes, 1000);
        }
        other => panic!("unexpected event[3]: {other:?}"),
    }
    // 5) 非传输事件 DeleteResult 严格保序。
    assert!(matches!(
        &coalesced[4],
        FileEvent::DeleteResult { ok: true, .. }
    ));
    // 6) id=2 的终态 Failed 保留在 DeleteResult 之后。
    match &coalesced[5] {
        FileEvent::TransferUpdated(it) => {
            assert_eq!(it.id, 2);
            assert_eq!(it.status, TransferStatus::Failed);
        }
        other => panic!("unexpected event[5]: {other:?}"),
    }
}
