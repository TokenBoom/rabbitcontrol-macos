use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use rand::rngs::OsRng;
use rand::RngCore;
#[cfg(unix)]
use rc_ui::service_ipc::{read_or_create_ipc_secret, IpcServer, ServiceResponse};

#[cfg(unix)]
use crate::instance_lock::{
    acquire_agent_instance_lock_or_standby, try_acquire_agent_lock, AgentLockAttempt,
    AgentLockOutcome, StandbyConfig,
};
use crate::instance_lock::{
    classify_agent_user_authorization, fatal_startup_cooldown_cancelled,
    retry_startup_op_cancelable, AgentUserAuth,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let mut b = [0u8; 4];
    OsRng.fill_bytes(&mut b);
    let dir = std::env::temp_dir().join(format!("rc-al-{tag}-{:08x}", u32::from_le_bytes(b)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn fast_standby_cfg() -> StandbyConfig {
    StandbyConfig {
        fast_handoff_window: Duration::from_millis(60),
        fast_poll_interval: Duration::from_millis(10),
        slow_poll_interval: Duration::from_millis(30),
        sleep_slice: Duration::from_millis(10),
        permission_grace_window: Duration::from_millis(50),
        non_daemon_max_wait: Duration::from_millis(80),
    }
}

#[test]
fn classify_agent_user_authorization_handles_owner_root_non_owner_and_isolated_dir() {
    // 非系统共享目录（如 RC_CONFIG_DIR 测试目录）始终放行。
    assert_eq!(
        classify_agent_user_authorization(false, Some(502), Some(501)),
        AgentUserAuth::Authorized
    );

    // 系统共享目录：root (LoginWindow) 与绑定用户放行；其他普通用户拒绝。
    assert_eq!(
        classify_agent_user_authorization(true, Some(0), Some(501)),
        AgentUserAuth::Authorized
    );
    assert_eq!(
        classify_agent_user_authorization(true, Some(501), Some(501)),
        AgentUserAuth::Authorized
    );
    assert_eq!(
        classify_agent_user_authorization(true, Some(502), Some(501)),
        AgentUserAuth::UnauthorizedNonOwner {
            euid: 502,
            owner_uid: 501,
        }
    );
    // 未知或非法 owner_uid(0) 不误杀
    assert_eq!(
        classify_agent_user_authorization(true, Some(502), None),
        AgentUserAuth::Authorized
    );
    assert_eq!(
        classify_agent_user_authorization(true, Some(502), Some(0)),
        AgentUserAuth::Authorized
    );
}

#[cfg(unix)]
#[test]
fn try_acquire_agent_lock_distinguishes_contended_from_symlink_and_dir_fatal() {
    let root = unique_temp_dir("three-way");
    let run_dir = root.join("run");
    let lock_path = run_dir.join("agent.lock");

    // 1) 首次获取成功，二次非阻塞尝试返回 Contended；释放后文件仍在（绝不 unlink）且可再次获取。
    let guard1 = match try_acquire_agent_lock(&lock_path) {
        AgentLockAttempt::Acquired(g) => g,
        _ => panic!("首次获取 agent.lock 必须成功"),
    };
    assert!(matches!(
        try_acquire_agent_lock(&lock_path),
        AgentLockAttempt::Contended
    ));
    drop(guard1);
    assert!(lock_path.is_file(), "drop 守卫绝不可删除 agent.lock");
    let guard2 = match try_acquire_agent_lock(&lock_path) {
        AgentLockAttempt::Acquired(g) => g,
        _ => panic!("释放锁后必须可重新获取"),
    };
    drop(guard2);

    // 2) 符号链接占用 lock_path 必须立即返回 Fatal（绝不可误判为 Contended 导致静默挂死）。
    let external = root.join("victim.txt");
    std::fs::write(&external, b"secret").unwrap();
    std::fs::remove_file(&lock_path).unwrap();
    std::os::unix::fs::symlink(&external, &lock_path).unwrap();
    assert!(matches!(
        try_acquire_agent_lock(&lock_path),
        AgentLockAttempt::Fatal(_)
    ));

    // 3) 目录占用 lock_path 同样必须返回 Fatal。
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::create_dir(&lock_path).unwrap();
    assert!(matches!(
        try_acquire_agent_lock(&lock_path),
        AgentLockAttempt::Fatal(_)
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn standby_hands_off_on_lock_release_and_respects_legacy_live_socket() {
    let root = unique_temp_dir("handoff");
    let run_dir = root.join("run");
    let lock_path = run_dir.join("agent.lock");
    let sock_path = run_dir.join("agent.sock");
    let manual_stop = run_dir.join("manual-stop");
    let secret_path = run_dir.join("ipc.secret");
    let stop_flag = Arc::new(AtomicBool::new(false));
    let cfg = fast_standby_cfg();

    // 1) 模拟第一实例持锁，第二实例在后台待机；第一实例释放后第二实例立刻接管。
    let guard1 = match try_acquire_agent_lock(&lock_path) {
        AgentLockAttempt::Acquired(g) => g,
        _ => panic!("primary lock must succeed"),
    };
    let lp = lock_path.clone();
    let sp = sock_path.clone();
    let mp = manual_stop.clone();
    let sf = Arc::clone(&stop_flag);
    let waiter = std::thread::spawn(move || {
        acquire_agent_instance_lock_or_standby(&lp, &sp, &mp, &sf, true, cfg)
    });
    std::thread::sleep(Duration::from_millis(35));
    assert!(!waiter.is_finished(), "持锁期间第二实例必须停留在待机状态");
    drop(guard1);

    let outcome = waiter
        .join()
        .unwrap()
        .expect("锁释放后第二实例必须成功接管");
    let guard2 = match outcome {
        AgentLockOutcome::Acquired(g) => g,
        AgentLockOutcome::StandbyExited => panic!("expected Acquired"),
    };
    drop(guard2);

    // 2) 兼容旧版无锁监听者：agent.lock 未被持有，但 agent.sock 存在存活监听者时必须等待直至其 stop()。
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();
    let mut legacy_srv =
        IpcServer::bind_exclusive(sock_path.clone(), secret, |_| ServiceResponse::Ok).unwrap();
    let lp2 = lock_path.clone();
    let sp2 = sock_path.clone();
    let mp2 = manual_stop.clone();
    let sf2 = Arc::clone(&stop_flag);
    let legacy_waiter = std::thread::spawn(move || {
        acquire_agent_instance_lock_or_standby(&lp2, &sp2, &mp2, &sf2, true, cfg)
    });
    std::thread::sleep(Duration::from_millis(45));
    assert!(
        !legacy_waiter.is_finished(),
        "旧版无锁 agent.sock 存活期间新实例绝不可抢占"
    );
    assert!(
        legacy_srv.is_socket_inode_intact(),
        "待机等待期间绝不可覆盖或删除旧版 agent.sock"
    );
    legacy_srv.stop();

    let outcome2 = legacy_waiter
        .join()
        .unwrap()
        .expect("旧版停止后新实例必须顺利接管");
    assert!(matches!(outcome2, AgentLockOutcome::Acquired(_)));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn standby_exits_cleanly_on_sigterm_or_manual_stop_and_non_daemon_times_out() {
    let root = unique_temp_dir("cancel");
    let run_dir = root.join("run");
    let lock_path = run_dir.join("agent.lock");
    let sock_path = run_dir.join("agent.sock");
    let manual_stop = run_dir.join("manual-stop");
    let cfg = fast_standby_cfg();

    let _guard = match try_acquire_agent_lock(&lock_path) {
        AgentLockAttempt::Acquired(g) => g,
        _ => panic!("primary lock must succeed"),
    };

    // 1) 非 daemon 模式遇锁冲突必须在短窗口后返回 Err 不挂死终端。
    let sf_nd = AtomicBool::new(false);
    let err = acquire_agent_instance_lock_or_standby(
        &lock_path,
        &sock_path,
        &manual_stop,
        &sf_nd,
        false,
        cfg,
    );
    assert!(err.is_err());

    // 2) daemon 模式下 stop_flag 置位必须立即返回 StandbyExited。
    let sf_sig = Arc::new(AtomicBool::new(false));
    let sf_bg = Arc::clone(&sf_sig);
    let lp = lock_path.clone();
    let sp = sock_path.clone();
    let mp = manual_stop.clone();
    let jh = std::thread::spawn(move || {
        acquire_agent_instance_lock_or_standby(&lp, &sp, &mp, &sf_bg, true, cfg)
    });
    std::thread::sleep(Duration::from_millis(25));
    let t0 = Instant::now();
    sf_sig.store(true, Ordering::Release);
    assert!(matches!(
        jh.join().unwrap().unwrap(),
        AgentLockOutcome::StandbyExited
    ));
    assert!(t0.elapsed() < Duration::from_millis(500));

    // 3) 出现 manual-stop 标记必须立即返回 StandbyExited。
    std::fs::write(&manual_stop, b"manual-stop\n").unwrap();
    let sf_ms = AtomicBool::new(false);
    assert!(matches!(
        acquire_agent_instance_lock_or_standby(
            &lock_path,
            &sock_path,
            &manual_stop,
            &sf_ms,
            true,
            cfg
        )
        .unwrap(),
        AgentLockOutcome::StandbyExited
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn retry_startup_op_and_fatal_cooldown_respect_cancellation() {
    let root = unique_temp_dir("retry-op");
    let manual_stop = root.join("manual-stop");
    let stop_flag = AtomicBool::new(false);

    // 瞬态失败 2 次后第 3 次成功
    let mut attempts = 0usize;
    let val = retry_startup_op_cancelable(
        &stop_flag,
        &manual_stop,
        &[Duration::from_millis(5), Duration::from_millis(5)],
        || {
            attempts += 1;
            if attempts < 3 {
                Err("transient".to_string())
            } else {
                Ok(42usize)
            }
        },
    )
    .unwrap();
    assert_eq!(val, Some(42));

    // 冷却期间已置 stop_flag 立即返回 true（退出码 0），非 daemon 模式返回 false（立即 exit(1)）
    assert!(!fatal_startup_cooldown_cancelled(
        false,
        &stop_flag,
        &manual_stop,
        Duration::from_secs(10)
    ));
    stop_flag.store(true, Ordering::Release);
    assert!(fatal_startup_cooldown_cancelled(
        true,
        &stop_flag,
        &manual_stop,
        Duration::from_secs(10)
    ));

    let _ = std::fs::remove_dir_all(&root);
}
