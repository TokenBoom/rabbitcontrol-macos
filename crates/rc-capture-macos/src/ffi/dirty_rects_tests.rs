//! `dirty_rects` 调试格式化外置单测（仅 `bench-metrics`）。

use super::*;

#[test]
fn format_dirty_rects_debug_converts_endpoints_to_width_and_height() {
    let mut raw_rects = [(0.0, 0.0, 0.0, 0.0); MAX_DIRTY_RECTS];
    raw_rects[0] = (1502.0, 972.0, 1512.0, 982.0);
    let stats = DirtyRectStats {
        has_change: true,
        total_area: Some(100.0),
        max_extent: (1512.0, 982.0),
        union_bbox: Some((1502.0, 972.0, 1512.0, 982.0)),
        raw_rects,
        raw_rect_count: 1,
        overflowed: false,
    };
    let line = format_dirty_rects_debug_line(
        Some(&stats),
        Resolution::new(1512, 982),
        Resolution::new(3024, 1964),
    );
    assert!(
        line.contains("rects=[(1502.0,972.0,10.0x10.0)]"),
        "line={line}"
    );
    assert!(!line.contains("1512.0x982.0"), "line={line}");
}
