#[cfg(target_os = "macos")]
use std::time::Instant;

use super::*;
#[cfg(target_os = "macos")]
use rc_client_core::platform::ClientPlatformHooks;
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};
use rc_encode::Codec;
#[cfg(target_os = "macos")]
use rc_input::InputInjector;
use rc_pipeline::{PipelineConfig, PlatformMediaProvider};
#[cfg(target_os = "macos")]
use rc_types::Result;

#[test]
fn asymmetric_capabilities_match_platform_hardware_support() {
    let provider = MacosMediaProvider;
    let enc_caps = provider.encode_capabilities();
    let dec_caps = provider.decode_capabilities();

    // 任何平台均绝不虚报 AV1 硬件编码能力。
    assert!(
        !enc_caps.iter().any(|c| c.codec == Codec::Av1),
        "macOS encode_capabilities 不得包含 AV1，实际 {enc_caps:?}"
    );

    #[cfg(target_os = "macos")]
    {
        let hw_hevc_enc = rc_encode_vt::supports_hardware_hevc_encode();
        assert_eq!(
            provider.supports_hevc(),
            hw_hevc_enc,
            "supports_hevc() 必须与 VideoToolbox HEVC 硬编真机探针严格一致"
        );
        let enc_hevc = enc_caps.iter().find(|c| c.codec == Codec::Hevc);
        if hw_hevc_enc {
            let cap = enc_hevc.expect("本机支持 HEVC 硬编时 encode_capabilities 必须包含 HEVC");
            assert!(cap.hardware);
            assert_eq!(cap.max_pixel_rate, 750_000_000);
            assert_eq!(cap.max_width, 5120);
            assert_eq!(cap.max_height, 2880);
        } else {
            assert!(
                enc_hevc.is_none(),
                "本机不支持 HEVC 硬编时 encode_capabilities 不得虚报 HEVC"
            );
        }

        let hw_h264_enc = rc_encode_vt::supports_hardware_h264_encode();
        let enc_h264 = enc_caps.iter().find(|c| c.codec == Codec::H264);
        if hw_h264_enc {
            let cap = enc_h264.expect("本机支持 H.264 硬编时 encode_capabilities 必须包含 H.264");
            assert!(cap.hardware);
            assert_eq!(cap.max_pixel_rate, 280_000_000);
        } else {
            assert!(
                enc_h264.is_none(),
                "本机不支持 H.264 硬编时 encode_capabilities 不得虚报 H.264"
            );
        }

        let hw_hevc_dec = rc_decode_vt::supports_hardware_decode(Codec::Hevc);
        let dec_hevc = dec_caps.iter().find(|c| c.codec == Codec::Hevc);
        if hw_hevc_dec {
            let cap = dec_hevc.expect("本机支持 HEVC 硬解时 decode_capabilities 必须包含 HEVC");
            assert!(cap.hardware);
            assert_eq!(cap.max_pixel_rate, 750_000_000);
        } else {
            assert!(
                dec_hevc.is_none(),
                "本机不支持 HEVC 硬解时不得将软解冒充硬件能力上报"
            );
        }

        let hw_h264_dec = rc_decode_vt::supports_hardware_decode(Codec::H264);
        let dec_h264 = dec_caps.iter().find(|c| c.codec == Codec::H264);
        if hw_h264_dec {
            assert!(
                dec_h264.is_some_and(|c| c.hardware),
                "本机支持 H.264 硬解时 decode_capabilities 必须包含 H.264 硬解"
            );
        } else {
            assert!(
                dec_h264.is_none(),
                "本机不支持 H.264 硬解时不得将软解冒充硬件能力上报"
            );
        }

        let hw_av1 = rc_decode_vt::supports_hardware_av1_decode();
        let dec_av1 = dec_caps.iter().find(|c| c.codec == Codec::Av1);
        if hw_av1 {
            let cap = dec_av1.expect("本机支持 AV1 硬解时 decode_capabilities 必须上报 AV1");
            assert!(cap.hardware);
            assert!(cap.screen_content_tools);
            assert_eq!(cap.max_pixel_rate, 500_000_000);
        } else {
            assert!(
                dec_av1.is_none(),
                "本机不支持 AV1 硬解（如 M1/M2）时不得虚报 AV1 解码能力"
            );
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        assert!(enc_caps.is_empty());
        assert!(dec_caps.is_empty());
    }
}

#[test]
fn encoder_rejects_av1_and_decoder_follows_hardware_av1_probe() {
    let provider = MacosMediaProvider;

    let enc_av1 = provider.create_encoder(&PipelineConfig {
        codec: Codec::Av1,
        ..PipelineConfig::default()
    });
    assert!(
        matches!(enc_av1, Err(rc_types::Error::InvalidConfig(_))),
        "create_encoder(Av1) 必须明确返回 InvalidConfig 错误"
    );

    #[cfg(target_os = "macos")]
    {
        if !rc_encode_vt::supports_hardware_hevc_encode() {
            let enc_hevc = provider.create_encoder(&PipelineConfig {
                codec: Codec::Hevc,
                ..PipelineConfig::default()
            });
            assert!(
                matches!(enc_hevc, Err(rc_types::Error::Encoder(_))),
                "不支持 HEVC 硬编的设备 create_encoder(Hevc) 必须返回 Error::Encoder"
            );
            let win_hevc = provider.create_window_encoder(&PipelineConfig {
                codec: Codec::Hevc,
                ..PipelineConfig::default()
            });
            assert!(
                matches!(win_hevc, Err(rc_types::Error::Encoder(_))),
                "不支持 HEVC 硬编的设备 create_window_encoder(Hevc) 必须返回 Error::Encoder"
            );
        }

        let h264_dec = provider.create_decoder(&PipelineConfig {
            codec: Codec::H264,
            ..PipelineConfig::default()
        });
        assert!(h264_dec.is_ok());

        let hevc_dec = provider.create_decoder(&PipelineConfig {
            codec: Codec::Hevc,
            ..PipelineConfig::default()
        });
        assert!(hevc_dec.is_ok());

        let av1_dec = provider.create_decoder(&PipelineConfig {
            codec: Codec::Av1,
            ..PipelineConfig::default()
        });
        if rc_decode_vt::supports_hardware_av1_decode() {
            assert!(
                matches!(av1_dec, Ok((_, "videotoolbox"))),
                "支持 AV1 硬解的设备应成功创建 VideoToolbox AV1 解码器"
            );
        } else {
            assert!(
                matches!(av1_dec, Err(rc_types::Error::Decoder(_))),
                "不支持 AV1 硬解的设备应返回 Error::Decoder 供上游熔断降级"
            );
        }
    }
}

#[test]
fn refinement_capability_reports_wave_b2_qoi_support() {
    let provider = MacosMediaProvider;
    let cap = provider.refinement_capability();
    assert!(
        cap.supported,
        "Wave B2 已接通 macOS StillSnapshotSource + Metal RGBA8 叠加层，应声明 supported = true"
    );
    assert!(
        !cap.true_rgb_capture,
        "当前仍走 NV12/420v 零拷贝主路径，不得虚报 true_rgb_capture = true"
    );
    assert_eq!(cap.formats, vec!["qoi".to_string()]);
}

#[test]
fn parse_scutil_proxy_output_handles_socks_http_https_and_disabled() {
    let empty = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
  }
  FTPPassive : 1
}"#;
    assert_eq!(parse_scutil_proxy_output(empty), None);

    // SOCKS5 与 HTTP 同时开启时优先 SOCKS5。
    let both = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
  }
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : 7891
  SOCKSProxy : 127.0.0.1
}"#;
    assert_eq!(
        parse_scutil_proxy_output(both),
        Some(ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Socks5),
            host: "127.0.0.1".to_string(),
            port: 7891,
            username: None,
            password: None,
        })
    );

    // SOCKSEnable = 0 时应忽略 SOCKS 并回退至启用的 HTTPS / HTTP 代理。
    let https_only = r#"<dictionary> {
  SOCKSEnable : 0
  SOCKSPort : 1080
  SOCKSProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 8443
  HTTPSProxy : proxy.corp.internal
}"#;
    assert_eq!(
        parse_scutil_proxy_output(https_only),
        Some(ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Http),
            host: "proxy.corp.internal".to_string(),
            port: 8443,
            username: None,
            password: None,
        })
    );

    // IPv6 代理主机与非法端口 0 跳过逻辑。
    let ipv6_fallback = r#"<dictionary> {
  SOCKSEnable : 1
  SOCKSPort : 0
  SOCKSProxy : 127.0.0.1
  HTTPEnable : 1
  HTTPPort : 8080
  HTTPProxy : ::1
}"#;
    assert_eq!(
        parse_scutil_proxy_output(ipv6_fallback),
        Some(ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Http),
            host: "::1".to_string(),
            port: 8080,
            username: None,
            password: None,
        })
    );

    // 非法主机名（含空白或斜杠）应拒绝并返回 None。
    let invalid_host = r#"<dictionary> {
  HTTPEnable : 1
  HTTPPort : 8080
  HTTPProxy : http://bad/path
}"#;
    assert_eq!(parse_scutil_proxy_output(invalid_host), None);

    // 值内含未配对花括号（如 PAC URL 或 ExceptionsList 条目）不应破坏顶层块深度解析。
    let unpaired_brace_val = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : foo{bar
  }
  ProxyAutoConfigURLString : http://pac.local/{unclosed
  HTTPEnable : 1
  HTTPPort : 8888
  HTTPProxy : 10.0.0.2
}"#;
    assert_eq!(
        parse_scutil_proxy_output(unpaired_brace_val),
        Some(ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Http),
            host: "10.0.0.2".to_string(),
            port: 8888,
            username: None,
            password: None,
        })
    );
}

#[test]
fn parse_default_route_and_ifconfig_mac_normalizes_and_validates() {
    let route_out = r#"   route to: default
destination: default
       mask: default
    gateway: 192.168.50.254
  interface: en0
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>"#;
    assert_eq!(
        parse_default_route_interface(route_out).as_deref(),
        Some("en0")
    );
    assert_eq!(parse_default_route_interface("interface: -rf\n"), None);
    assert_eq!(parse_default_route_interface("no route"), None);

    let ifcfg_en0 = r#"en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	ether AA:BB:CC:DD:EE:FF
	inet 192.168.50.23 netmask 0xffffff00 broadcast 192.168.50.255
	status: active"#;
    assert_eq!(
        parse_ifconfig_mac(ifcfg_en0).as_deref(),
        Some("aa:bb:cc:dd:ee:ff")
    );

    // 多播 / 全零 / 全 F 广播 MAC 以及 macOS 26/27 隐私打码占位 MAC 必须拒绝。
    assert_eq!(parse_ifconfig_mac("\tether 01:00:5e:00:00:01\n"), None);
    assert_eq!(parse_ifconfig_mac("\tether ff:ff:ff:ff:ff:ff\n"), None);
    assert_eq!(parse_ifconfig_mac("\tether 00:00:00:00:00:00\n"), None);
    assert_eq!(parse_ifconfig_mac("\tether 02:00:00:00:00:00\n"), None);
    assert!(is_placeholder_mac("02:00:00:00:00:00"));
    assert!(is_placeholder_mac("02-00-00-00-00-00"));
    assert!(!is_placeholder_mac("02:11:22:33:44:55"));
    assert_eq!(
        parse_ifconfig_mac("\tether 02:11:22:33:44:55\n").as_deref(),
        Some("02:11:22:33:44:55")
    );

    // 默认路由走 VPN utun3（无 ether）时，应回退至 status: active 的 en* 网卡。
    let ifcfg_all = r#"lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
	inet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	ether 02:11:22:33:44:55
	status: inactive
en1: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	ether 02:AA:BB:CC:DD:EE
	status: active
utun3: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1380
	inet 10.8.0.2 --> 10.8.0.1 netmask 0xffffffff
awdl0: flags=8843<UP,BROADCAST,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	ether 02:99:99:99:99:99
	status: active"#;
    assert_eq!(
        parse_ifconfig_all_primary_mac(ifcfg_all, Some("utun3")).as_deref(),
        Some("02:aa:bb:cc:dd:ee")
    );
    // 默认路由指向 en0 时优先返回 en0。
    assert_eq!(
        parse_ifconfig_all_primary_mac(ifcfg_all, Some("en0")).as_deref(),
        Some("02:11:22:33:44:55")
    );
}

#[test]
fn parse_networksetup_mac_and_hardware_ports_filter_placeholder_and_prefer_en() {
    assert_eq!(
        parse_networksetup_mac_output("Ethernet Address: F8:4D:89:81:29:C0 (Device: en0)\n")
            .as_deref(),
        Some("f8:4d:89:81:29:c0")
    );
    assert_eq!(
        parse_networksetup_mac_output("Ethernet Address: 02:11:22:33:44:55 (Device: en0)\n")
            .as_deref(),
        Some("02:11:22:33:44:55")
    );
    assert_eq!(
        parse_networksetup_mac_output("Ethernet Address: 02:00:00:00:00:00 (Device: en0)\n"),
        None
    );
    assert_eq!(
        parse_networksetup_mac_output("Ethernet Address: (null) (Device: en0)\n"),
        None
    );

    let ports = r#"
Hardware Port: Ethernet Adapter (en4)
Device: en4
Ethernet Address: EE:29:25:84:8E:6E

Hardware Port: Thunderbolt Bridge
Device: bridge0
Ethernet Address: 36:f6:53:76:2f:c0

Hardware Port: Wi-Fi
Device: en0
Ethernet Address: F8:4D:89:81:29:C0

Hardware Port: Thunderbolt 1
Device: en1
Ethernet Address: 02:11:22:33:44:55

VLAN Configurations
===================
"#;
    // 指定 preferred_if 时优先命中对应接口（即使非最小 en 序号）。
    assert_eq!(
        parse_networksetup_hardware_ports_mac(ports, Some("en4")).as_deref(),
        Some("ee:29:25:84:8e:6e")
    );
    assert_eq!(
        parse_networksetup_hardware_ports_mac(ports, Some("en1")).as_deref(),
        Some("02:11:22:33:44:55")
    );
    // 默认路由为 utun 或 None 时，按最小 en<N> 序号返回 en0（忽略 bridge0 与顺序靠前的 en4）。
    assert_eq!(
        parse_networksetup_hardware_ports_mac(ports, Some("utun3")).as_deref(),
        Some("f8:4d:89:81:29:c0")
    );
    assert_eq!(
        parse_networksetup_hardware_ports_mac(ports, None).as_deref(),
        Some("f8:4d:89:81:29:c0")
    );

    // 若 en0 是占位假 MAC，则跳过 en0 回退至最小合法 en<N>（en1）。
    let masked_en0 = r#"
Hardware Port: Wi-Fi
Device: en0
Ethernet Address: 02:00:00:00:00:00

Hardware Port: Thunderbolt 1
Device: en1
Ethernet Address: 02:11:22:33:44:55
"#;
    assert_eq!(
        parse_networksetup_hardware_ports_mac(masked_en0, Some("en0")).as_deref(),
        Some("02:11:22:33:44:55")
    );
}

#[test]
fn device_hardware_info_parsers_and_gpu_fallback_work() {
    assert_eq!(
        parse_sysctl_cpu_brand("  Apple M4 Pro\n\0 "),
        "Apple M4 Pro"
    );
    assert_eq!(parse_sysctl_cpu_brand("\n  \t"), "");

    assert_eq!(parse_sysctl_memsize_mb("17179869184\n"), 16384);
    assert_eq!(parse_sysctl_memsize_mb("34359738368"), 32768);
    assert_eq!(parse_sysctl_memsize_mb("not-a-number"), 0);

    assert_eq!(parse_sw_vers_product_version("27.2\n"), "27.2");
    assert_eq!(parse_sw_vers_product_version(" 15.3 \r\n"), "15.3");

    let apple_profiler = r#"{
          "SPDisplaysDataType": [
            {
              "_name": "Apple M1 Pro",
              "sppci_device_type": "spdisplays_gpu",
              "sppci_model": "Apple M1 Pro"
            }
          ]
        }"#;
    assert_eq!(
        parse_system_profiler_gpu_model(apple_profiler).as_deref(),
        Some("Apple M1 Pro")
    );
    assert_eq!(
        resolve_macos_gpu_model(Some(apple_profiler), "Apple M1 Pro"),
        "Apple M1 Pro"
    );

    let dual_gpu_profiler = r#"{
          "SPDisplaysDataType": [
            {
              "_name": "Intel UHD Graphics 630",
              "sppci_device_type": "spdisplays_gpu",
              "sppci_model": "Intel UHD Graphics 630"
            },
            {
              "_name": "Radeon Pro 5500M",
              "sppci_device_type": "spdisplays_gpu",
              "sppci_model": "AMD Radeon Pro 5500M"
            },
            {
              "_name": "Non-GPU",
              "sppci_device_type": "spdisplays_other",
              "sppci_model": "Ignored"
            }
          ]
        }"#;
    assert_eq!(
        parse_system_profiler_gpu_model(dual_gpu_profiler).as_deref(),
        Some("Intel UHD Graphics 630 / AMD Radeon Pro 5500M")
    );

    assert_eq!(parse_system_profiler_gpu_model("{invalid json"), None);
    assert_eq!(
        parse_system_profiler_gpu_model(r#"{"SPDisplaysDataType": []}"#),
        None
    );

    // system_profiler 失败时：Apple Silicon 回落 cpu_model，Intel 回落空串。
    assert_eq!(
        resolve_macos_gpu_model(None, "Apple M4 Pro"),
        "Apple M4 Pro"
    );
    assert_eq!(
        resolve_macos_gpu_model(Some("bad"), "Intel(R) Core(TM) i9-9980HK CPU @ 2.40GHz"),
        ""
    );

    #[cfg(target_os = "macos")]
    {
        let hooks = MacosClientPlatformHooks;
        let first = hooks.device_hardware_info();
        let second = hooks.device_hardware_info();
        assert_eq!(first, second);
        assert!(
            !first.cpu_model.is_empty(),
            "macOS 真机 cpu_model 不应为空: {first:?}"
        );
        assert!(
            first.total_memory_mb > 0,
            "macOS 真机 total_memory_mb 应大于 0: {first:?}"
        );
        assert!(
            !first.os_version.is_empty(),
            "macOS 真机 os_version 不应为空: {first:?}"
        );
        assert!(
            !first.gpu_model.is_empty(),
            "macOS 真机 gpu_model 不应为空: {first:?}"
        );
        if !first.mac_address.is_empty() {
            assert!(
                rc_client_core::wol::normalize_mac_addr(&first.mac_address).as_deref()
                    == Some(first.mac_address.as_str()),
                "mac_address 应为规范小写冒号格式: {}",
                first.mac_address
            );
            assert!(
                !is_placeholder_mac(&first.mac_address),
                "mac_address 不应为 macOS 隐私打码占位 MAC: {}",
                first.mac_address
            );
        }

        if let Some(snap) = hooks.poll_host_cursor_shape() {
            if snap.visible {
                assert_ne!(snap.shape_id, 0);
                assert_eq!(
                    snap.bgra.len(),
                    (snap.width as usize) * (snap.height as usize) * 4
                );
            } else {
                assert_eq!(snap.shape_id, 0);
                assert!(snap.bgra.is_empty());
            }
        }

        assert_eq!(hooks.display_native_resolution(Some(0)), None);
        if let Some(nat) = hooks.display_native_resolution(None) {
            assert!(nat.width >= 2 && nat.height >= 2 && nat.is_even());
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn async_input_activity_injector_is_nonblocking_coalesces_moves_and_preserves_order() {
    use rc_input::{InputEvent, MouseButton};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct SlowFakeInjector {
        log: Arc<Mutex<Vec<String>>>,
        delay: Duration,
    }

    impl InputInjector for SlowFakeInjector {
        fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let mut g = self.log.lock().unwrap();
            for ev in events {
                g.push(format!("{ev:?}"));
            }
            Ok(())
        }

        fn set_screen_size(&mut self, w: u32, h: u32) {
            self.log.lock().unwrap().push(format!("size:{w}x{h}"));
        }

        fn set_screen_bounds(&mut self, ox: f64, oy: f64, w: u32, h: u32) {
            self.log
                .lock()
                .unwrap()
                .push(format!("bounds:{ox},{oy},{w}x{h}"));
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let mut inj = InputActivityInjector::new(SlowFakeInjector {
        log: Arc::clone(&log),
        delay: Duration::from_millis(25),
    });

    let t0 = Instant::now();
    // 连续投递 Down -> 5 次 Move -> Up -> SetScreenSize，调用方必须亚毫秒返回，且 Drop 后全部按序冲刷完毕。
    inj.inject(&[
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::MouseMove { x: 10, y: 10 },
        InputEvent::MouseMove { x: 20, y: 20 },
        InputEvent::MouseMove { x: 30, y: 30 },
        InputEvent::MouseMove { x: 40, y: 40 },
        InputEvent::MouseMove { x: 50, y: 50 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        },
    ])
    .expect("inject ok");
    inj.set_screen_size(1920, 1080);
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(15),
        "async injector must not block caller on slow CGEventPost, elapsed={elapsed:?}"
    );
    drop(inj);

    let entries = log.lock().unwrap().clone();
    assert_eq!(
        entries.len(),
        4,
        "5 consecutive moves must coalesce into 1: {entries:?}"
    );
    assert!(entries[0].contains("pressed: true"));
    assert!(entries[1].contains("x: 50, y: 50"));
    assert!(entries[2].contains("pressed: false"));
    assert_eq!(entries[3], "size:1920x1080");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_mdns_provider_registers_and_discovers_via_system_bonjour() {
    use rc_client_core::lan_discovery::{
        detect_local_lan_ipv4, LanDiscoveryConfig, LanDiscoveryHandle,
    };
    use std::time::Duration;

    register_all();

    let mdns_only = LanDiscoveryConfig {
        enable_legacy_multicast: false,
        enable_mdns: true,
        enable_active_probe: false,
    };
    let host_iid = 0x51a0_0000_0000_0001u64 ^ u64::from(std::process::id());
    let client_iid = host_iid.wrapping_add(1);
    let test_did = "987654321";

    let mut host =
        LanDiscoveryHandle::spawn_with_config(host_iid, "Bonjour Mac Host".to_string(), mdns_only);
    let mut client = LanDiscoveryHandle::spawn_with_config(
        client_iid,
        "Bonjour Mac Client".to_string(),
        mdns_only,
    );

    host.set_local_device_id(Some(test_did.to_string()));
    host.set_advertising(Some((19905, true)));

    // 若本机具备有效私有局域网 IPv4，验证真实 mDNSResponder 可完成注册 -> 发现 -> 解析 -> TXT 更新 -> 注销。
    if detect_local_lan_ipv4().is_some_and(|ip| ip.is_private()) {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut found = Vec::new();
        while Instant::now() < deadline {
            found = client.lookup_lan_addrs(test_did);
            if !found.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !found.is_empty(),
            "系统 mDNSResponder 应在 4s 内通过 Bonjour 发现本机注册的 _rabbitcontrol._udp 服务"
        );
        assert!(
            found.iter().any(|a| a.port() == 19905),
            "解析端口应匹配注册端口 19905，实际 {found:?}"
        );

        // 原地更新密码标志（触发 DNSServiceUpdateRecord）不应崩溃或掉线。
        host.set_advertising(Some((19905, false)));
        // 停止广播触发 Goodbye (TTL=0)，客户端应在短时间内摘除。
        host.set_advertising(None);
        let rm_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < rm_deadline && !client.lookup_lan_addrs(test_did).is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            client.lookup_lan_addrs(test_did).is_empty(),
            "停止广播后 Bonjour Goodbye 应使客户端移除该节点"
        );
    }

    client.clear_and_refresh();
    client.stop();
    host.stop();
}

#[cfg(target_os = "macos")]
#[test]
fn mdns_worker_same_batch_remove_refresh_add_never_replays_stale_peers_or_double_browses() {
    use std::net::SocketAddr;
    use std::sync::{mpsc, Mutex};

    use mdns_macos::{WorkerCmd, WorkerState};
    use rc_client_core::lan_discovery::MdnsEvent;

    let make_cb = || -> (
        Arc<Mutex<Vec<MdnsEvent>>>,
        rc_client_core::lan_discovery::MdnsEventCallback,
    ) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_clone = Arc::clone(&log);
        let cb = Arc::new(move |ev: MdnsEvent| {
            log_clone.lock().unwrap().push(ev);
        });
        (log, cb)
    };

    let make_upsert = |instance_id: u64, ip: &str, did: &str| MdnsEvent::Upsert {
        instance_id,
        name: format!("Peer-{instance_id:x}"),
        addrs: vec![ip.parse::<SocketAddr>().unwrap()],
        requires_password: true,
        device_id: Some(did.to_string()),
    };

    // 1. 多订阅者场景：sub 1 持续存活，sub 2 在同批依次入队 RemoveSubscriber -> Refresh -> AddSubscriber(sub 3)。
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let mut state = WorkerState::new_for_test(cmd_rx);

    let (keep_log, keep_cb) = make_cb();
    let (old_log, old_cb) = make_cb();
    cmd_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 1,
            cb: keep_cb,
        })
        .unwrap();
    cmd_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 2,
            cb: old_cb,
        })
        .unwrap();
    assert!(state.handle_commands());
    assert_eq!(state.subscribers.len(), 2);
    assert_eq!(
        state.browse_start_attempts, 1,
        "同批注册多个初始订阅者应仅建立一次 DNSServiceBrowse"
    );

    let old_peer = make_upsert(0x1111, "192.168.10.11:9901", "100000001");
    state.emit_event(old_peer.clone());
    assert_eq!(
        keep_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&old_peer)
    );
    assert_eq!(
        old_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&old_peer)
    );
    assert_eq!(state.known_peers.len(), 1);
    keep_log.lock().unwrap().clear();
    old_log.lock().unwrap().clear();

    let epoch_before = state.browse_epoch;
    let attempts_before = state.browse_start_attempts;
    let (new_log, new_cb) = make_cb();
    cmd_tx
        .send(WorkerCmd::RemoveSubscriber { sub_id: 2 })
        .unwrap();
    cmd_tx.send(WorkerCmd::Refresh).unwrap();
    cmd_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 3,
            cb: new_cb,
        })
        .unwrap();
    assert!(state.handle_commands());

    assert!(
        new_log.lock().unwrap().is_empty(),
        "多订阅者同批 RemoveSubscriber -> Refresh -> AddSubscriber 时新订阅者绝不得收到刷新前旧 known_peers 回放"
    );
    assert!(
        state.known_peers.is_empty(),
        "Refresh 后 known_peers 必须保持已清空状态"
    );
    assert!(
        state.browse_epoch > epoch_before,
        "Refresh 必须推进 browse_epoch（before={epoch_before}, after={}）",
        state.browse_epoch
    );
    assert_eq!(
        state.browse_start_attempts - attempts_before,
        1,
        "同批 Refresh + AddSubscriber 应仅重建一次 DNSServiceBrowse"
    );
    assert!(state.subscribers.contains_key(&1));
    assert!(!state.subscribers.contains_key(&2));
    assert!(state.subscribers.contains_key(&3));

    // 刷新后新发现的节点应正常投递给存活订阅者（sub 1 与 sub 3），已移除的 sub 2 不再收到事件。
    let new_peer = make_upsert(0x2222, "192.168.20.22:9901", "200000002");
    state.emit_event(new_peer.clone());
    assert_eq!(
        new_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&new_peer)
    );
    assert_eq!(
        keep_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&new_peer)
    );
    assert!(old_log.lock().unwrap().is_empty());
    assert_eq!(state.known_peers.len(), 1);
    assert!(state.known_peers.contains_key(&0x2222));

    // 未伴随 Refresh 的常规新订阅者仍应收到当前有效缓存回放。
    let (warm_log, warm_cb) = make_cb();
    cmd_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 4,
            cb: warm_cb,
        })
        .unwrap();
    assert!(state.handle_commands());
    assert_eq!(warm_log.lock().unwrap().as_slice(), &[new_peer]);

    // 2. 单订阅者同批 RemoveSubscriber -> Refresh -> AddSubscriber 与连续 Refresh 合并：
    // 绝不出现先由 AddSubscriber 建浏览又在循环末因 do_refresh 销毁重建的双倍抖动。
    let (single_tx, single_rx) = mpsc::channel();
    let mut single_state = WorkerState::new_for_test(single_rx);
    let (_s1_log, s1_cb) = make_cb();
    single_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 10,
            cb: s1_cb,
        })
        .unwrap();
    assert!(single_state.handle_commands());
    single_state.emit_event(make_upsert(0x3333, "10.0.0.3:9901", "300000003"));

    let single_attempts_before = single_state.browse_start_attempts;
    let (s2_log, s2_cb) = make_cb();
    single_tx
        .send(WorkerCmd::RemoveSubscriber { sub_id: 10 })
        .unwrap();
    single_tx.send(WorkerCmd::Refresh).unwrap();
    single_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 11,
            cb: s2_cb,
        })
        .unwrap();
    assert!(single_state.handle_commands());
    assert!(s2_log.lock().unwrap().is_empty());
    assert_eq!(
        single_state.browse_start_attempts - single_attempts_before,
        1,
        "单订阅者同批 Remove -> Refresh -> Add 不得双次重建 DNSServiceBrowse"
    );

    // 连续多次 Refresh 紧跟 AddSubscriber 同样应合并为单次重建且不回放旧节点。
    single_state.emit_event(make_upsert(0x4444, "10.0.0.4:9901", "400000004"));
    s2_log.lock().unwrap().clear();
    let coal_attempts_before = single_state.browse_start_attempts;
    let (s3_log, s3_cb) = make_cb();
    single_tx.send(WorkerCmd::Refresh).unwrap();
    single_tx.send(WorkerCmd::Refresh).unwrap();
    single_tx
        .send(WorkerCmd::AddSubscriber {
            sub_id: 12,
            cb: s3_cb,
        })
        .unwrap();
    assert!(single_state.handle_commands());
    assert!(s3_log.lock().unwrap().is_empty());
    assert_eq!(
        single_state.browse_start_attempts - coal_attempts_before,
        1,
        "同批连续 Refresh 应合并为单次 DNSServiceBrowse 重建"
    );

    let fresh_peer = make_upsert(0x5555, "10.0.0.5:9901", "500000005");
    single_state.emit_event(fresh_peer.clone());
    assert_eq!(
        s2_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&fresh_peer)
    );
    assert_eq!(
        s3_log.lock().unwrap().as_slice(),
        std::slice::from_ref(&fresh_peer)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn unix_stream_peer_uid_matches_current_effective_uid() {
    use std::os::unix::net::UnixStream;

    let my_uid = current_effective_uid().expect("macOS must return effective UID");
    let _my_gid = current_effective_gid().expect("macOS must return effective GID");
    let (a, b) = UnixStream::pair().expect("UnixStream::pair must succeed");
    assert_eq!(unix_stream_peer_uid(&a).unwrap(), my_uid);
    assert_eq!(unix_stream_peer_uid(&b).unwrap(), my_uid);
}

#[cfg(target_os = "macos")]
#[test]
fn sck_cache_owned_cg_image_releases_on_closed_channel_and_locks_are_split() {
    window_mode::sck_cache::verify_owned_cg_image_drop_and_lock_split()
        .expect("P1-9: OwnedCgImage 超时后发送失败必须立即 CGImageRelease 且截屏锁不得阻塞缓存锁");
}

#[test]
fn sck_cache_policy_epoch_rejects_stale_writeback_and_invalidate_is_nonblocking_during_xpc() {
    use window_mode::sck_cache::SckCachePolicy;

    let mut policy = SckCachePolicy::new();
    let e0 = policy.epoch();
    let t0 = Instant::now();
    assert!(policy.store_if_epoch(e0, t0, false, Vec::new()));
    assert!(policy.try_get(t0, false, false).is_some());

    // 模拟在途 XPC 读取 e0 后，另一线程在窗口迁移/救回时调用 invalidate()
    policy.invalidate();
    let e1 = policy.epoch();
    assert_ne!(e0, e1);
    assert!(policy.try_get(t0, false, false).is_none());

    // 迟到的旧 XPC 快照携带 e0 回填必须被拒绝
    assert!(!policy.store_if_epoch(e0, Instant::now(), false, Vec::new()));
    assert!(policy.try_get(Instant::now(), false, false).is_none());

    // 携带最新 e1 的新 XPC 快照可以正常回填
    assert!(policy.store_if_epoch(e1, Instant::now(), false, Vec::new()));
    assert!(policy.try_get(Instant::now(), false, false).is_some());

    #[cfg(target_os = "macos")]
    window_mode::sck_cache::verify_invalidate_nonblocking_during_xpc_fetch().expect(
        "P1-1: FETCH_SERIAL_LOCK 持锁（在途 2.5s XPC）期间 invalidate 必须无阻塞且递增代次",
    );
}

#[cfg(target_os = "macos")]
#[test]
fn input_activity_injector_sync_lock_state_preserves_fifo_order_and_returns_lock_state() {
    use crate::input_activity::InputActivityInjector;
    use rc_input::{InputEvent, InputInjector, KeyboardLockState};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Op {
        Key(u16, bool),
        Sync(Option<bool>, Option<bool>, Option<bool>),
    }

    struct RecordingInjector {
        ops: Arc<Mutex<Vec<Op>>>,
    }

    impl InputInjector for RecordingInjector {
        fn inject(&mut self, events: &[InputEvent]) -> rc_types::Result<()> {
            let mut g = self.ops.lock().unwrap();
            for ev in events {
                if let InputEvent::Key {
                    scancode, pressed, ..
                } = *ev
                {
                    g.push(Op::Key(scancode, pressed));
                }
            }
            Ok(())
        }

        fn set_screen_size(&mut self, _w: u32, _h: u32) {}

        fn sync_lock_state(
            &mut self,
            caps_lock: Option<bool>,
            num_lock: Option<bool>,
            scroll_lock: Option<bool>,
        ) -> rc_types::Result<Option<KeyboardLockState>> {
            self.ops
                .lock()
                .unwrap()
                .push(Op::Sync(caps_lock, num_lock, scroll_lock));
            Ok(Some(KeyboardLockState {
                caps_lock: caps_lock.unwrap_or(false),
                num_lock: num_lock.unwrap_or(false),
                scroll_lock: scroll_lock.unwrap_or(false),
            }))
        }
    }

    let ops = Arc::new(Mutex::new(Vec::new()));
    let mut inj = InputActivityInjector::new(RecordingInjector {
        ops: Arc::clone(&ops),
    });

    inj.inject(&[InputEvent::Key {
        scancode: 0x1E,
        pressed: true,
        modifiers: 0,
    }])
    .unwrap();
    let lock = inj.sync_lock_state(Some(true), None, None).unwrap();
    assert_eq!(
        lock,
        Some(KeyboardLockState {
            caps_lock: true,
            num_lock: false,
            scroll_lock: false,
        })
    );
    // 紧随其后的仅 NumLock 同步不得把尚未落位的 CapsLock=true 覆盖为旧 OS 状态
    let lock_after_num = inj.sync_lock_state(None, Some(true), None).unwrap();
    assert_eq!(
        lock_after_num,
        Some(KeyboardLockState {
            caps_lock: true,
            num_lock: false,
            scroll_lock: false,
        })
    );
    inj.inject(&[InputEvent::Key {
        scancode: 0x1E,
        pressed: false,
        modifiers: 0,
    }])
    .unwrap();

    // Drop 优雅排空后台线程队列
    drop(inj);

    let recorded = ops.lock().unwrap().clone();
    assert_eq!(recorded.first(), Some(&Op::Key(0x1E, true)));
    assert_eq!(recorded.last(), Some(&Op::Key(0x1E, false)));
    assert!(
        recorded.contains(&Op::Sync(Some(true), Some(true), None))
            || (recorded.contains(&Op::Sync(Some(true), None, None))
                && recorded.contains(&Op::Sync(None, Some(true), None))),
        "recorded ops must preserve both caps_lock=true and num_lock=true in FIFO order: {recorded:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn poll_two_fds_readable_handles_timeout_ready_wake_and_priority() {
    use std::io::{Read, Write};
    use std::os::unix::io::AsFd;
    use std::os::unix::net::UnixStream;

    let (mut l_rx, mut l_tx) = UnixStream::pair().expect("listener pair");
    let (mut w_rx, mut w_tx) = UnixStream::pair().expect("wake pair");
    l_rx.set_nonblocking(true).unwrap();
    w_rx.set_nonblocking(true).unwrap();

    // 1) 双方均无事件：短超时返回 Timeout
    assert_eq!(
        poll_two_fds_readable(l_rx.as_fd(), w_rx.as_fd(), 5).unwrap(),
        PollAcceptEvent::Timeout
    );

    // 2) 监听侧可读：返回 Ready
    l_tx.write_all(&[1]).unwrap();
    assert_eq!(
        poll_two_fds_readable(l_rx.as_fd(), w_rx.as_fd(), 50).unwrap(),
        PollAcceptEvent::Ready
    );

    // 3) 双方同时可读时，wake_fd 必须优先返回 Woken（保障停机响应不被连接洪峰饿死）
    w_tx.write_all(&[1]).unwrap();
    assert_eq!(
        poll_two_fds_readable(l_rx.as_fd(), w_rx.as_fd(), 50).unwrap(),
        PollAcceptEvent::Woken
    );

    // 排空后再次返回 Timeout
    let mut buf = [0u8; 8];
    let _ = l_rx.read(&mut buf);
    let _ = w_rx.read(&mut buf);
    assert_eq!(
        poll_two_fds_readable(l_rx.as_fd(), w_rx.as_fd(), 5).unwrap(),
        PollAcceptEvent::Timeout
    );

    // 4) 关闭 wake 写端触发 POLLHUP：必须返回 Woken
    drop(w_tx);
    assert_eq!(
        poll_two_fds_readable(l_rx.as_fd(), w_rx.as_fd(), 50).unwrap(),
        PollAcceptEvent::Woken
    );
}

#[test]
fn macos_media_provider_reports_clock_wrap_support() {
    use crate::media_provider::MacosMediaProvider;
    use rc_pipeline::PlatformMediaProvider;
    let provider = MacosMediaProvider;
    assert_eq!(
        provider.supports_host_clock_wrap(),
        cfg!(target_os = "macos")
    );
    assert_eq!(
        provider.supports_client_clock_wrap(),
        cfg!(target_os = "macos")
    );
}
