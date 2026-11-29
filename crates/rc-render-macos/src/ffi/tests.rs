use super::*;

#[test]
fn load_action_skips_clear_only_when_quad_covers_full_drawable() {
    assert_eq!(load_action_for_video_quad(true), MTLLoadAction::DontCare);
    assert_eq!(load_action_for_video_quad(false), MTLLoadAction::Clear);
}

#[test]
fn cametal_layer_properties_configured_for_low_latency() {
    let gpu = GpuContext::new_offscreen((128, 128), false).expect("需要可用 Metal 设备");
    assert_eq!(
        gpu.layer_low_latency_flags(),
        (3, true, false, true),
        "应配置 maximumDrawableCount=3, allowsNextDrawableTimeout=true, \
         presentsWithTransaction=false, isOpaque=true"
    );
    assert!(!gpu.display_sync_enabled());
}
