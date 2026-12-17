//! macOS 真机基准运行器（仅 `bench-metrics` 启用，零 `unsafe`）。
//!
//! 在主线程建立右下角小号真 `NSWindow` + `CAMetalLayer`（透传鼠标事件、不抢焦点）
//! 以获取真实 `MTLDrawable.presentedTime()`；工作线程按 `BENCHMARK_MACOS.md` S1–S6
//! 拉起全屏 `bench_target` 探针窗并驱动 `SckBackend -> VtEncoder -> VtDecoder -> MetalRenderer`。

mod codec_and_render;
mod report_helpers;
mod telemetry;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_capture_macos::{
    main_display_logical_resolution, promote_current_thread_qos, LatencyCriticalActivity,
};
use rc_render_macos::barcode::BarcodePayload;
use rc_render_macos::{window_bench, MetalRenderer, MetalRendererConfig};
use rc_types::Resolution;

use super::stats::{merge_scenario_runs, BenchReport};
use codec_and_render::run_single_scenario;
#[cfg(test)]
use report_helpers::compute_s6_wakeup_breakdown;
use report_helpers::print_scenario_summary;
pub(super) use report_helpers::{collect_env_snapshot, interpolate_track};

/// 支持运行的基准场景集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchSuite {
    All,
    Core,
    Mouse,
    Keyboard,
    System,
    S1StaticIdle,
    S2Motion60,
    S3Motion120,
    S4StepI2p,
    S5DragTrack,
    S6IdleWakeup,
    S7MouseClickDrag,
    S8MouseWheel,
    S9MouseQuicE2e,
    S10MousePolling1khz,
    S11MouseCursorSync,
    S12KeyTypingQuic,
    S13KeyChordsHold,
    S14AudioPipeline,
    S15ClipboardSync,
    S16MixedWorkflowTtff,
}

impl BenchSuite {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "all" => Ok(Self::All),
            "core" => Ok(Self::Core),
            "mouse" => Ok(Self::Mouse),
            "keyboard" | "kb" => Ok(Self::Keyboard),
            "system" | "sys" => Ok(Self::System),
            "s1" | "S1" | "static-idle" => Ok(Self::S1StaticIdle),
            "s2" | "S2" | "motion-60" => Ok(Self::S2Motion60),
            "s3" | "S3" | "motion-120" => Ok(Self::S3Motion120),
            "s4" | "S4" | "step-i2p" => Ok(Self::S4StepI2p),
            "s5" | "S5" | "drag-track" => Ok(Self::S5DragTrack),
            "s6" | "S6" | "idle-wakeup" => Ok(Self::S6IdleWakeup),
            "s7" | "S7" | "mouse-click-drag" => Ok(Self::S7MouseClickDrag),
            "s8" | "S8" | "mouse-wheel" => Ok(Self::S8MouseWheel),
            "s9" | "S9" | "mouse-quic-e2e" => Ok(Self::S9MouseQuicE2e),
            "s10" | "S10" | "mouse-polling-1khz" => Ok(Self::S10MousePolling1khz),
            "s11" | "S11" | "mouse-cursor-sync" => Ok(Self::S11MouseCursorSync),
            "s12" | "S12" | "key-typing-quic" => Ok(Self::S12KeyTypingQuic),
            "s13" | "S13" | "key-chords-hold" => Ok(Self::S13KeyChordsHold),
            "s14" | "S14" | "audio-pipeline" => Ok(Self::S14AudioPipeline),
            "s15" | "S15" | "clipboard-sync" => Ok(Self::S15ClipboardSync),
            "s16" | "S16" | "mixed-workflow-ttff" => Ok(Self::S16MixedWorkflowTtff),
            other => Err(format!(
                "无效的 --suite {other:?}：应为 all / core / mouse / keyboard / system / s1..s16"
            )),
        }
    }

    fn expand(self) -> Vec<Self> {
        match self {
            Self::All => vec![
                Self::S1StaticIdle,
                Self::S2Motion60,
                Self::S3Motion120,
                Self::S4StepI2p,
                Self::S5DragTrack,
                Self::S6IdleWakeup,
                Self::S7MouseClickDrag,
                Self::S8MouseWheel,
                Self::S9MouseQuicE2e,
                Self::S10MousePolling1khz,
                Self::S11MouseCursorSync,
                Self::S12KeyTypingQuic,
                Self::S13KeyChordsHold,
                Self::S14AudioPipeline,
                Self::S15ClipboardSync,
                Self::S16MixedWorkflowTtff,
            ],
            Self::Core => vec![
                Self::S1StaticIdle,
                Self::S2Motion60,
                Self::S3Motion120,
                Self::S4StepI2p,
                Self::S5DragTrack,
                Self::S6IdleWakeup,
            ],
            Self::Mouse => vec![
                Self::S4StepI2p,
                Self::S5DragTrack,
                Self::S6IdleWakeup,
                Self::S7MouseClickDrag,
                Self::S8MouseWheel,
                Self::S9MouseQuicE2e,
                Self::S10MousePolling1khz,
                Self::S11MouseCursorSync,
            ],
            Self::Keyboard => vec![Self::S12KeyTypingQuic, Self::S13KeyChordsHold],
            Self::System => vec![
                Self::S14AudioPipeline,
                Self::S15ClipboardSync,
                Self::S16MixedWorkflowTtff,
            ],
            single => vec![single],
        }
    }
}

/// `bench run` 参数。
#[derive(Debug, Clone)]
pub struct BenchRunConfig {
    pub suite: BenchSuite,
    pub runs: u32,
    pub duration_override: Option<Duration>,
    pub bench_target_bin: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TargetKeyEvent {
    pub keycode: u16,
    pub mods: u8,
    pub down: bool,
    pub recv_us: u64,
}

#[derive(Clone, Copy)]
pub(super) struct PendingPresentMeta {
    pub barcode: Option<BarcodePayload>,
    pub src_presented_us: Option<u64>,
    pub event_recv_us: Option<u64>,
    pub sck_cb_us: u64,
    pub encode_done_us: u64,
    pub decode_done_us: u64,
    pub click_down_seq: u32,
    pub click_count: u16,
    pub scroll_seq: u32,
    pub key_down_seq: u32,
    pub key_up_seq: u32,
    pub last_key_mods: u8,
    pub key_is_down: bool,
    pub key_recv_us: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct PresentedObservation {
    pub presented_us: u64,
    pub meta: PendingPresentMeta,
}

#[derive(Clone, Copy)]
pub(super) struct StepEvent {
    pub emit_us: u64,
    pub target_x: u16,
    pub target_y: u16,
}

/// 定位 `bench_target` 测试可执行文件（优先显式路径，其次自动检索 `target/release/deps` 与 `target/debug/deps`）。
fn resolve_bench_target_bin(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("找不到指定的 --bench-target: {}", p.display()));
    }
    let mut search_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            search_dirs.push(dir.to_path_buf());
            search_dirs.push(dir.join("deps"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        search_dirs.push(cwd.join("target/release/deps"));
        search_dirs.push(cwd.join("target/debug/deps"));
    }

    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for dir in search_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("bench_target-") && !name.ends_with(".d") && path.is_file() {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                if newest.as_ref().is_none_or(|(t, _)| mtime > *t) {
                    newest = Some((mtime, path));
                }
            }
        }
    }
    newest.map(|(_, p)| p).ok_or_else(|| {
        "未找到 bench_target 二进制；请先编译：`cargo test -p rc-render-macos --features \"window-bench bench-metrics\" --test bench_target --release --no-run` 或传入 --bench-target <path>"
            .to_string()
    })
}

/// 入口：主线程挂载右下角小号真实 `NSWindow`（透传鼠标、不抢焦点）并运行 `NSApp.run()`，
/// 后台工作线程跑完全部基准场景后落盘并结束进程。
pub fn execute_bench_run(cfg: BenchRunConfig) -> Result<(), String> {
    let target_bin = resolve_bench_target_bin(cfg.bench_target_bin.as_deref())?;
    let res = main_display_logical_resolution().unwrap_or(Resolution::new(1512, 982));

    let mtm = objc2::MainThreadMarker::new()
        .ok_or_else(|| "rc-cli bench run 必须在 macOS 主线程调用".to_string())?;
    // 右下角 320×200 小窗（避开屏幕中央 S4/S5/S6 注入区并透传鼠标），用于拿到真实 MTLDrawable.presentedTime。
    let win_w = 320u32;
    let win_h = 200u32;
    let origin_x = f64::from(res.width.saturating_sub(win_w + 16));
    let origin_y = 16.0;
    let win = window_bench::window_with_metal_layer_at(mtm, (origin_x, origin_y), (win_w, win_h))?;
    // 高于全屏 bench_target (level=25)，确保小号接收窗不被遮挡，从而能获得真实 MTLDrawable.presentedTime。
    win.set_level(26);
    win.set_ignores_mouse_events(true);

    let layer_ptr = win.layer_ptr() as usize;
    let target_clone = target_bin.clone();
    let cfg_clone = cfg.clone();

    std::thread::Builder::new()
        .name("rc-bench-orchestrator".into())
        .spawn(move || {
            let outcome =
                run_all_scenarios(layer_ptr, (win_w, win_h), res, &target_clone, &cfg_clone);
            match outcome {
                Ok(report) => {
                    let json = serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"));
                    match cfg_clone.report_path.as_deref() {
                        Some(path) if path != Path::new("-") => {
                            if let Err(e) = fs::write(path, format!("{json}\n")) {
                                eprintln!("错误：写基准报告 {} 失败：{e}", path.display());
                                std::process::exit(1);
                            }
                            eprintln!("基准报告已写入：{}", path.display());
                        }
                        _ => {
                            println!("{json}");
                        }
                    }
                    std::process::exit(0);
                }
                Err(err) => {
                    eprintln!("错误：基准执行失败：{err}");
                    std::process::exit(1);
                }
            }
        })
        .map_err(|e| format!("启动基准协调线程失败：{e}"))?;

    // 保留窗口直到进程退出（由工作线程 `std::process::exit` 回收）。
    win.leak();
    {
        use objc2_app_kit::NSApplication;
        NSApplication::sharedApplication(mtm).run();
    }
    Ok(())
}

fn run_all_scenarios(
    layer_ptr: usize,
    presenter_size: (u32, u32),
    display_res: Resolution,
    target_bin: &Path,
    cfg: &BenchRunConfig,
) -> Result<BenchReport, String> {
    promote_current_thread_qos();
    let _activity = LatencyCriticalActivity::begin("RabbitControl MacOS Benchmark", true);

    let mut renderer = MetalRenderer::from_raw_layer(
        layer_ptr as *mut _,
        MetalRendererConfig {
            size: presenter_size,
            async_present: true,
            ..MetalRendererConfig::default()
        },
    )
    .map_err(|e| format!("初始化基准 MetalRenderer 失败：{e}"))?;

    // 等待主线程 NSApp.run() 完成接收窗上屏注册，确保 SckBackend 能精确识别并排除本进程窗口。
    std::thread::sleep(Duration::from_millis(150));

    let suites = cfg.suite.expand();
    let runs = cfg.runs.max(1);
    let mut scenarios = Vec::with_capacity(suites.len());

    for suite in suites {
        let mut per_run = Vec::with_capacity(runs as usize);
        for run_idx in 0..runs {
            eprintln!(
                "==> 运行场景 {:?}（第 {}/{} 轮）…",
                suite,
                run_idx + 1,
                runs
            );
            let s = run_single_scenario(
                suite,
                display_res,
                target_bin,
                &mut renderer,
                cfg.duration_override,
            )?;
            print_scenario_summary(&s);
            per_run.push(s);
        }
        if let Some(merged) = merge_scenario_runs(&per_run) {
            scenarios.push(merged);
        }
    }

    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    Ok(BenchReport {
        schema_version: 1,
        generated_at_unix_s: now_s,
        env: collect_env_snapshot(display_res, runs),
        scenarios,
    })
}
