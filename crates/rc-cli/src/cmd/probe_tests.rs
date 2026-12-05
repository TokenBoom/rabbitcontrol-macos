use super::*;

/// 轻量递归下降 JSON 语法校验器（无 serde 依赖，严格检查尾逗号、引号转义与结构闭合）。
struct JsonValidator<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonValidator<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn validate_all(mut self) -> Result<(), String> {
        self.skip_ws();
        self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing bytes at offset {}", self.pos));
        }
        Ok(())
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            other => Err(format!(
                "expected {:?} at offset {}, got {:?}",
                expected as char, self.pos, other
            )),
        }
    }

    fn parse_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string(),
            Some(b't') => self.parse_literal(b"true"),
            Some(b'f') => self.parse_literal(b"false"),
            Some(b'n') => self.parse_literal(b"null"),
            Some(b'0'..=b'9') => self.parse_uint(),
            other => Err(format!(
                "unexpected token {:?} at offset {}",
                other, self.pos
            )),
        }
    }

    fn parse_uint(&mut self) -> Result<(), String> {
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(format!("leading zero in number at offset {}", self.pos));
                }
                Ok(())
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                Ok(())
            }
            other => Err(format!(
                "expected digit at offset {}, got {:?}",
                self.pos, other
            )),
        }
    }

    fn parse_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<(), String> {
        self.expect_byte(b'"')?;
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return Ok(()),
                b'\\' => {
                    let esc = self
                        .peek()
                        .ok_or_else(|| "unterminated escape sequence".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            for _ in 0..4 {
                                let h =
                                    self.peek().ok_or_else(|| "short \\u escape".to_string())?;
                                if !h.is_ascii_hexdigit() {
                                    return Err(format!("invalid hex digit at {}", self.pos));
                                }
                                self.pos += 1;
                            }
                        }
                        other => return Err(format!("invalid escape \\{}", other as char)),
                    }
                }
                b if b < 0x20 => {
                    return Err(format!("unescaped control byte 0x{b:02x} at {}", self.pos));
                }
                _ => {}
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_object(&mut self) -> Result<(), String> {
        self.expect_byte(b'{')?;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.skip_ws();
            self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            self.parse_value()?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err(format!("trailing comma in object at {}", self.pos));
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                other => {
                    return Err(format!(
                        "expected ',' or '}}' in object at {}, got {:?}",
                        self.pos, other
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<(), String> {
        self.expect_byte(b'[')?;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.parse_value()?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        return Err(format!("trailing comma in array at {}", self.pos));
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                other => {
                    return Err(format!(
                        "expected ',' or ']' in array at {}, got {:?}",
                        self.pos, other
                    ));
                }
            }
        }
    }
}

fn sample_macos_report(screen_recording: bool, vt_enc: bool, vt_dec: bool) -> ProbeReport {
    ProbeReport {
        capture: CaptureProbe {
            available: screen_recording,
            backend: "sck".to_string(),
            reason: (!screen_recording)
                .then(|| "screen recording permission not granted".to_string()),
            permissions: Some(CapturePermissions {
                screen_recording,
                accessibility: true,
                input_monitoring: false,
            }),
        },
        encoders: vec![
            CodecProbe {
                codec: "h264".to_string(),
                hardware: true,
                backend: "videotoolbox".to_string(),
                available: vt_enc,
            },
            CodecProbe {
                codec: "h264".to_string(),
                hardware: false,
                backend: "fake-loopback".to_string(),
                available: true,
            },
        ],
        decoders: vec![
            CodecProbe {
                codec: "h264".to_string(),
                hardware: true,
                backend: "videotoolbox".to_string(),
                available: vt_dec,
            },
            CodecProbe {
                codec: "h264".to_string(),
                hardware: false,
                backend: "fake-loopback".to_string(),
                available: true,
            },
        ],
        platform: "macos",
        arch: "aarch64",
        core_build_info: rc_client_core::version::core_build_info(),
    }
}

#[test]
fn render_json_macos_report_is_valid_json_with_expected_fields() {
    let report = sample_macos_report(false, true, true);
    let json = render_json(&report);
    JsonValidator::new(&json)
        .validate_all()
        .unwrap_or_else(|e| panic!("生成的 JSON 非法：{e}\n{json}"));

    assert!(json.contains("\"backend\": \"sck\""));
    assert!(json.contains("\"available\": false"));
    assert!(json.contains("\"reason\": \"screen recording permission not granted\""));
    assert!(json.contains("\"permissions\": { \"screen_recording\": false, \"accessibility\": true, \"input_monitoring\": false }"));
    assert!(json.contains("\"backend\": \"videotoolbox\", \"available\": true"));
    assert!(json.contains("\"backend\": \"fake-loopback\", \"available\": true"));
    assert!(json.contains("\"platform\": \"macos\""));
    assert!(json.contains("\"arch\": \"aarch64\""));
    assert!(json.contains("\"core_build_info\":"));
    assert!(json.contains("\"coreVersion\":"));
    assert!(json.contains("\"gitCommit\":"));
    assert!(json.contains("\"buildTimestamp\":"));
    assert!(json.contains("\"sessionProtocolVersion\":"));
    assert!(json.contains("\"punchVersion\":"));
    assert!(json.contains("\"beaconVersion\":"));
    assert!(json.contains("\"abiVersion\":"));
}

#[test]
fn render_json_macos_granted_omits_reason_and_handles_vt_unavailable() {
    let report = sample_macos_report(true, false, false);
    let json = render_json(&report);
    JsonValidator::new(&json)
        .validate_all()
        .unwrap_or_else(|e| panic!("生成的 JSON 非法：{e}\n{json}"));

    assert!(!json.contains("\"reason\""));
    assert!(json.contains("\"available\": true, \"backend\": \"sck\""));
    assert!(json.contains("\"backend\": \"videotoolbox\", \"available\": false"));
    assert!(json.contains("\"backend\": \"fake-loopback\", \"available\": true"));
}

#[test]
fn render_json_fallback_matches_cross_platform_schema() {
    let report = ProbeReport {
        capture: CaptureProbe {
            available: true,
            backend: "fake-loopback".to_string(),
            reason: None,
            permissions: None,
        },
        encoders: vec![CodecProbe {
            codec: "h264".to_string(),
            hardware: false,
            backend: "fake-loopback".to_string(),
            available: true,
        }],
        decoders: vec![CodecProbe {
            codec: "h264".to_string(),
            hardware: false,
            backend: "fake-loopback".to_string(),
            available: true,
        }],
        platform: "linux",
        arch: "x86_64",
        core_build_info: rc_client_core::version::core_build_info(),
    };
    let json = render_json(&report);
    JsonValidator::new(&json)
        .validate_all()
        .unwrap_or_else(|e| panic!("生成的 JSON 非法：{e}\n{json}"));

    assert!(!json.contains("\"permissions\""));
    assert!(!json.contains("\"reason\""));
    assert!(json.contains("\"backend\": \"fake-loopback\""));
    assert!(json.contains("\"platform\": \"linux\""));
    assert!(json.contains("\"arch\": \"x86_64\""));
    assert!(json.contains("\"core_build_info\":"));
}

#[test]
fn render_json_escapes_special_characters_safely() {
    let report = ProbeReport {
        capture: CaptureProbe {
            available: false,
            backend: "sck".to_string(),
            reason: Some("quote\"slash\\line\nctrl\x07".to_string()),
            permissions: None,
        },
        encoders: vec![],
        decoders: vec![],
        platform: "macos",
        arch: "aarch64",
        core_build_info: rc_client_core::version::core_build_info(),
    };
    let json = render_json(&report);
    JsonValidator::new(&json)
        .validate_all()
        .unwrap_or_else(|e| panic!("含转义字符的 JSON 非法：{e}\n{json}"));

    assert!(json.contains("quote\\\"slash\\\\line\\nctrl\\u0007"));
    assert!(json.contains("\"encoders\": []"));
    assert!(json.contains("\"decoders\": []"));
}

#[test]
fn render_human_displays_permissions_and_all_backends() {
    let report = sample_macos_report(false, true, false);
    let text = render_human(&report);

    assert!(text.contains("platform : macos (aarch64)"));
    assert!(text.contains(&format!(
        "core     : {}",
        report.core_build_info.core_version
    )));
    assert!(text.contains(
        "capture  : available=no  backend=sck  reason=screen recording permission not granted"
    ));
    assert!(
        text.contains("permissions: screen_recording=no  accessibility=yes  input_monitoring=no")
    );
    assert!(text.contains("codec=h264  hardware=yes  backend=videotoolbox  available=yes"));
    assert!(text.contains("codec=h264  hardware=yes  backend=videotoolbox  available=no"));
    assert!(text.contains("codec=h264  hardware=no  backend=fake-loopback  available=yes"));
}

#[test]
fn live_probe_backends_renders_valid_json_and_keeps_fake_fallback() {
    let report = probe_backends();
    let json = render_json(&report);
    JsonValidator::new(&json)
        .validate_all()
        .unwrap_or_else(|e| panic!("真实探测生成的 JSON 非法：{e}\n{json}"));
    assert!(json.contains("\"backend\": \"fake-loopback\", \"available\": true"));
    assert!(json.contains(&format!(
        "\"coreVersion\": \"{}\"",
        rc_client_core::version::core_version()
    )));
}
