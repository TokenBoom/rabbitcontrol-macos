use super::*;
use std::collections::HashMap;

struct MemoryKeychain {
    store: HashMap<String, String>,
}

impl KeychainOps for MemoryKeychain {
    fn has_password(&mut self, device_key: &str) -> bool {
        self.store.contains_key(device_key)
    }

    fn load_password(&mut self, device_key: &str) -> Result<Option<Zeroizing<String>>, String> {
        Ok(self.store.get(device_key).cloned().map(Zeroizing::new))
    }

    fn save_password(&mut self, device_key: &str, password: &str) -> Result<(), String> {
        self.store
            .insert(device_key.to_string(), password.to_string());
        Ok(())
    }

    fn delete_password(&mut self, device_key: &str) -> Result<(), String> {
        self.store.remove(device_key);
        Ok(())
    }

    fn delete_all_passwords(&mut self) -> Result<(), String> {
        self.store.clear();
        Ok(())
    }
}

#[test]
fn keychain_sync_op_set_latest_keeps_last_operation_and_worker_is_fifo() {
    let mut slot: Option<KeychainSyncOp> = None;
    KeychainSyncOp::set_latest(&mut slot, KeychainSyncOp::Delete("dev1".to_string()));
    KeychainSyncOp::set_latest(
        &mut slot,
        KeychainSyncOp::Save("dev1".to_string(), Zeroizing::new("pw-final".to_string())),
    );
    assert!(matches!(slot, Some(KeychainSyncOp::Save(ref dk, _)) if dk == "dev1"));

    let worker = KeychainWorker::with_ops(MemoryKeychain {
        store: HashMap::new(),
    });
    // 先删后写同轮入队，随后立即查询必须能读到最新写入结果（严格 FIFO）。
    worker.enqueue_sync(KeychainSyncOp::Delete("dev1".to_string()));
    worker.enqueue_sync(slot.take().unwrap());
    assert!(worker.has_password("dev1".to_string()));
    assert_eq!(
        worker
            .load_password("dev1".to_string())
            .unwrap()
            .as_deref()
            .map(String::as_str),
        Some("pw-final")
    );

    // 先写后删，则最终必须为已删除。
    worker.enqueue_sync(KeychainSyncOp::Save(
        "dev1".to_string(),
        Zeroizing::new("pw-temp".to_string()),
    ));
    worker.enqueue_sync(KeychainSyncOp::Delete("dev1".to_string()));
    assert!(!worker.has_password("dev1".to_string()));
    assert!(worker.load_password("dev1".to_string()).unwrap().is_none());

    worker
        .delete_password("dev1".to_string())
        .expect("delete idempotent");

    // 批量清空与规范键/历史兼容键回查
    worker
        .save_password(
            "legacy-lan".to_string(),
            Zeroizing::new("pw-lan".to_string()),
        )
        .unwrap();
    assert!(worker.has_password_with_fallback("604928235", Some("legacy-lan")));
    assert_eq!(
        worker
            .load_password_with_fallback("604928235", Some("legacy-lan"))
            .unwrap()
            .as_deref()
            .map(String::as_str),
        Some("pw-lan")
    );
    worker.delete_all_passwords().unwrap();
    assert!(!worker.has_password_with_fallback("604928235", Some("legacy-lan")));
}
