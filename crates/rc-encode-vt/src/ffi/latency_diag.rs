use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// 一段诊断记录（四个同长数组，下标即帧号）。
#[derive(Default)]
pub(crate) struct Marks {
    /// `VTCompressionSessionEncodeFrame` 返回（提交完成）时刻。
    pub submitted: Vec<Instant>,
    /// 压缩输出回调入口时刻。
    pub callback: Vec<Instant>,
    /// 等待线程在邮箱里看到 Ready（唤醒）时刻。
    pub woken: Vec<Instant>,
    /// extract 完成、encode 即将返回时刻。
    pub returned: Vec<Instant>,
}

/// 全局记录表（一次测试进程一份）。
fn marks() -> &'static Mutex<Marks> {
    static MARKS: OnceLock<Mutex<Marks>> = OnceLock::new();
    MARKS.get_or_init(Mutex::default)
}

fn push(slot: fn(&mut Marks) -> &mut Vec<Instant>) {
    // 回调线程绝不能 panic：中毒取内部数据继续。
    let mut guard = marks().lock().unwrap_or_else(|e| e.into_inner());
    slot(&mut guard).push(Instant::now());
}

/// 记录提交完成（EncodeFrame 返回）。
pub(crate) fn mark_submitted() {
    push(|m| &mut m.submitted);
}

/// 记录压缩输出回调入口。
pub(crate) fn mark_callback() {
    push(|m| &mut m.callback);
}

/// 记录等待线程唤醒（看到 Ready）。
pub(crate) fn mark_woken() {
    push(|m| &mut m.woken);
}

/// 记录提取完成（encode 即将返回）。
pub(crate) fn mark_returned() {
    push(|m| &mut m.returned);
}

/// 取走全部记录（测试侧消费一次；之后记录表为空）。
pub(crate) fn take() -> Marks {
    std::mem::take(&mut *marks().lock().unwrap_or_else(|e| e.into_inner()))
}
