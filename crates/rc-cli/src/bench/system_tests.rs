use super::*;

#[test]
fn audio_packet_seq_filtering_rejects_stale_and_matches_current() {
    let stale = build_audio_bench_packet(4, 1_000_000, &[1, 2, 3]);
    let current = build_audio_bench_packet(5, 1_020_000, &[4, 5, 6, 7]);
    assert!(parse_audio_bench_packet(&stale, 5).is_none());
    assert!(parse_audio_bench_packet(&[0u8; 16], 5).is_none());
    assert!(parse_audio_bench_packet(b"AUD0", 5).is_none());
    let (ts, payload) = parse_audio_bench_packet(&current, 5).expect("matching seq");
    assert_eq!(ts, 1_020_000);
    assert_eq!(payload, &[4, 5, 6, 7]);
}
