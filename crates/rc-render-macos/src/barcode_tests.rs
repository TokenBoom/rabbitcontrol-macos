use super::*;

#[test]
fn barcode_roundtrip_nominal_and_boundaries() {
    let cases = [
        BarcodePayload::default(),
        BarcodePayload {
            frame_id: 1,
            event_seq: 42,
            cursor_x: 756,
            cursor_y: 491,
        },
        BarcodePayload {
            frame_id: u16::MAX,
            event_seq: u16::MAX,
            cursor_x: u16::MAX,
            cursor_y: u16::MAX,
        },
    ];
    for payload in cases {
        let y = encode_barcode_y(payload);
        assert_eq!(y.len(), BARCODE_WIDTH * BARCODE_HEIGHT);
        let decoded = decode_barcode_y(&y, BARCODE_WIDTH, BARCODE_WIDTH, BARCODE_HEIGHT);
        assert_eq!(decoded, Some(payload));
    }
}

#[test]
fn barcode_survives_blur_and_luma_noise() {
    let payload = BarcodePayload {
        frame_id: 1234,
        event_seq: 99,
        cursor_x: 1024,
        cursor_y: 640,
    };
    let src = encode_barcode_y(payload);
    let stride = BARCODE_WIDTH + 32;
    let mut noisy = vec![16u8; stride * (BARCODE_HEIGHT + 8)];
    for y in 0..BARCODE_HEIGHT {
        for x in 0..BARCODE_WIDTH {
            // 3×3 盒式模糊 + ±30 周期性量化噪声，模拟 H.264 NV12 压缩伪影。
            let mut acc = 0i32;
            let mut cnt = 0i32;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let nx = (x as i32 + dx).clamp(0, BARCODE_WIDTH as i32 - 1) as usize;
                    let ny = (y as i32 + dy).clamp(0, BARCODE_HEIGHT as i32 - 1) as usize;
                    acc += i32::from(src[ny * BARCODE_WIDTH + nx]);
                    cnt += 1;
                }
            }
            let jitter = if ((x + y) % 2) == 0 { 30 } else { -30 };
            let val = (acc / cnt + jitter).clamp(0, 255) as u8;
            noisy[y * stride + x] = val;
        }
    }
    let decoded = decode_barcode_y(&noisy, stride, BARCODE_WIDTH, BARCODE_HEIGHT);
    assert_eq!(decoded, Some(payload));
}

#[test]
fn barcode_rejects_corrupted_bit_via_crc8() {
    let payload = BarcodePayload {
        frame_id: 77,
        event_seq: 13,
        cursor_x: 500,
        cursor_y: 300,
    };
    let mut y = encode_barcode_y(payload);
    // 翻转第 12 格（frame_id 区域）整格颜色以模拟局部比特错误。
    let col = 12usize;
    let x0 = BARCODE_QUIET_PX + col * BARCODE_CELL_PX;
    let y0 = BARCODE_QUIET_PX;
    let flipped = if y[y0 * BARCODE_WIDTH + x0 + 3] > 126 {
        16u8
    } else {
        235u8
    };
    for dy in 0..BARCODE_CELL_PX {
        let off = (y0 + dy) * BARCODE_WIDTH + x0;
        y[off..off + BARCODE_CELL_PX].fill(flipped);
    }
    assert_eq!(
        decode_barcode_y(&y, BARCODE_WIDTH, BARCODE_WIDTH, BARCODE_HEIGHT),
        None
    );
}

#[test]
fn barcode_rejects_all_black_and_undersized_buffers() {
    let black = vec![16u8; BARCODE_WIDTH * BARCODE_HEIGHT];
    assert_eq!(
        decode_barcode_y(&black, BARCODE_WIDTH, BARCODE_WIDTH, BARCODE_HEIGHT),
        None
    );
    assert_eq!(
        decode_barcode_y(&black, BARCODE_WIDTH, BARCODE_WIDTH - 1, BARCODE_HEIGHT),
        None
    );
    assert_eq!(
        decode_barcode_y(&black[..100], BARCODE_WIDTH, BARCODE_WIDTH, BARCODE_HEIGHT),
        None
    );
}
