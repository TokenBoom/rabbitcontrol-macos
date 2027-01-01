# RabbitControl macOS 客户端全量能力清单与跨端功能对齐基线

> **文档用途**：作为 **Windows（`rabbitcontrol-win`）**、**iOS（`rabbitcontrol-ios`）** 与 **Android（`rabbitcontrol-android`）** 的单一权威功能参考清单，确保各端在功能范围、交互语义、协议契约、安全红线与错误体验上与 macOS 参考实现保持一致。

---

## 基线版本与上游契约

> 2027-01-01 更新。macOS `v0.2.93` 升级锁定 Core `v0.2.105`（同步 `spec v1.0.4`）与 Apple Media `v0.2.95`，完成 mTLS 设备证书过期误报归因修正与后台证书热同步自愈：① **精确区分对端/本机/服务端设备证书过期与 TLS 1.3 Alert 保真（Spec `v1.0.4` + Core `v0.2.105`）**：引入 `pki.peer_cert_expired`（线协议别名 `peer_cert_expired`），按 `PeerMtls`/`ServerTls` 作用域严格区分对端设备证书过期、本机证书被拒（TLS alert 45 / QUIC `aborted by peer + error 45`）、外层中继/控制面服务端证书过期与 CRL 过期，并在 E2EE 中继握手失败前尽力冲刷 `CertificateExpired` 警报避免对端仅见裸 EOF；② **`rc-daemon` 证书续签异步重试通知（`rc-daemon`）**：将续签后通知 `rc-host-agent` 的 `RefreshAuthAndCerts` 升级为后台线程 3 次可打断退避重试（`200ms`/`600ms`，受 `stop_flag` 与每代 `maintainer_cancel` 门控），消除单次吞错丢通知且零阻塞 `AuthMaintainer`；③ **`rc-host-agent` 运行态磁盘证书序列号漂移自愈（`cert_sync.rs`）**：新增 `#![deny(unsafe_code)]` 三段式无锁 DAG 后台盘检（30s 低频单飞核对 `device_cert_meta.json` 序列号漂移，锁外构建 `SessionMtlsBundle` 并原地 `HostHandle::set_mtls_config` 热刷，0 断连、0 重启信令）；完整继承 `v0.2.92`–`v0.2.66` 全部能力。

| 组件 / 仓库 | 参考基线版本 / Commit | 关键依赖与说明 |
|---|---|---|
| `rabbitcontrol-macos` | Tag `v0.2.93`（锁定 `core v0.2.105` 与 `apple-media v0.2.95`；`rc-daemon` 证书续签 3 次异步可打断退避重试通知、`rc-host-agent` `cert_sync.rs` 30s 三段式无锁磁盘证书序列号漂移自愈热刷；完整继承 `v0.2.92`–`v0.2.66` 全部能力） | Tauri GUI（`rc-ui` + `--dock-proxy` 独立子进程）+ 系统守护双进程（`rc-daemon` / `rc-host-agent`，`agent.lock` 单实例交接 + `poll(2)` 事件驱动 IPC + DAG 无锁主机生命周期 + `cert_sync.rs` 30s 证书漂移热刷自愈 + `5s` 9901 自动重试 + plist FD 上限 `4096/8192` 与 `ThrottleInterval = 10` + 跨进程 UDP 端口租约 IPC + `status_bar.rs` 500ms 事件驱动主循环与托盘控制端管理 + `network_monitor.rs` 4s/6-socket 路由指纹监测 + `mdns_macos.rs` `poll(-1)` 空闲零唤醒 + `gui.sock` 联动整体退出）+ 原生硬件/OS 后端（`rc-render-macos` 无锁异步邮箱）+ Agent 远控 CLI（`rcctl`）+ 诊断 CLI（`rc-cli`） |
| `rabbitcontrol-core` | Tag `v0.2.105`（`v0.2.105`：同步 `spec v1.0.4` `pki.peer_cert_expired`，`ui_error` 按 `PeerMtls`/`ServerTls` 精确区分对端/本机/服务端证书过期与 CRL 过期，`relay_transport` 握手失败前尽力冲刷 TLS 1.3 `CertificateExpired` 警报；完整继承 `v0.2.104`–`v0.2.80` 全部能力） | 19 个纯跨平台 Rust crate（协议、单应用多流窗口模式引擎、像素级滚轮、`DeviceHardwareInfo`、`ActiveControllerSummary` / `BusyLanRejectWorker`、`SwitchableTransport`、QUIC BBR/Pacer 低延迟、HiDPI 1:1 物理采集与超采样原生软封顶、双分辨率 HUD、Compute BWE、工具引擎、`rc-client-core`、`rc-ctl-core`） |
| `rabbitcontrol-server` | Tag `v0.1.17`（`core#55` 4 级 WoL 路由含向后兼容 `self_lan`、权威 `evaluate_wol_reachability` + `X-RC-Device-Id` fail-closed 属主校验、`signal/power.rs` 远程电源 4 重安全门禁/有界路由表/审计日志与 `power_control_capable` 运行时广播；完整继承 `v0.1.16`） | 独立服务端（`server#2` `active_controllers` 离线宽限交叉验活与显式踢出即时清理、`ConnectRequest.connection_mode` `p2p_only` 零中继分配、`ConnectCancel` 取消中继等待并透传被控端、mTLS 等待槽位取消安全 `close_notify` 预读探测与 `kick_session` 覆盖 `pending` 槽位） |
| `rabbitcontrol-apple-media` | Tag `v0.2.95` | 升级锁定 `core v0.2.105`；完整继承 `v0.2.94`–`v0.2.72` 全部能力 |
| `rabbitcontrol-spec` | Tag `v1.0.4` | 统一错误目录（**127 个规范错误码、140 个线协议别名**，新增 `pki.peer_cert_expired` 对端设备证书过期错误码，18 个域、4 端平台覆写）与多语言代码生成 |

---

## 一、客户端总体架构、进程与窗口拓扑

### 1.1 四大控制反转（IoC）平台注册入口

所有跨平台客户端均禁止在 `rabbitcontrol-core` 内引入 OS/UI 依赖，必须通过以下 4 个入口由宿主平台注入原生能力（macOS 集中在 `crates/rc-platform-macos/src/lib.rs::register_all()`）：

1. `rc_pipeline::register_platform_provider(...)`（`PlatformMediaProvider`）：采集、编码、解码、硬件渲染器、主机单调时钟、线程 QoS、编解码与静帧细化能力上报，以及单应用无缝窗口模式专用的 `create_window_capture`（单窗 `ScreenCaptureKit`）与显式隔离的 `create_window_encoder`（动态单窗 `VideoToolbox`，绝不触碰全屏 `VtEncoder::new` 热路径）；
2. `rc_audio::register_audio_provider(...)`（`AudioBackendProvider`）：系统音频采集、单应用音频采集（CoreAudio Process Tap + SCK 双后端）与静音播控；
3. `rc_session::register_clipboard_provider(...)`：剪贴板读写与变更监听；
4. `rc_client_core::platform::register_platform_hooks(...)`（`ClientPlatformHooks`）：显示分辨率枚举/切换/恢复、面板原生像素分辨率查询（`display_native_resolution(display_id: Option<u32>)`，macOS 基于 `CGDisplayModeGetIOFlags & kDisplayModeNativeFlag` 同步零 AppKit/零 TCC 尽力判定并显式拦截 `display_id==0`、离线屏与 `CGDisplayIsInMirrorSet` 镜像组，90°/270° 竖屏按 `CGDisplayRotation` 对齐朝向，用于区分真 Retina 与 2K/4K 超采样帧缓冲；离线/镜像/虚拟屏/EDID 覆写下回退 `None`）、物理显示器真实最大刷新率查询（`display_max_refresh_hz`，macOS 5 级同步零 AppKit/零 TCC 回退链：`CGDisplayCopyDisplayMode` → `HeldVirtualDisplay` → `CVDisplayLink` → `CGDisplayCopyAllDisplayModes` → `Some(60)`，显式拦截 `display_id==0` 与离线屏 CoreVideo 静默回退主屏）、屏保壁纸抓图、锁屏/熄屏检测与唤醒、系统账号口令校验、防窥幕布、被控静音快照/恢复、多屏/虚拟屏、被控端光标可见性与形状探测（`poll_host_cursor_shape`，优先读取 `NSCursor.currentSystemCursor` 提取 BGRA8 与 `shape_id`，避免已弃用 `CGCursorIsVisible()` 误报导致有效非透明光标被隐藏）、系统代理检测（`resolve_system_proxy`）、主网卡 MAC 获取（`primary_mac_address`）、设备静态硬件与系统版本采集（`device_hardware_info`，进程内 `OnceLock` 缓存 `cpu_model` / `mac_address` / `total_memory_mb` / `os_version` / `gpu_model`）、QoS 活动声明等；
   另支持三个独立可选平台钩子：`rc_client_core::platform::register_interface_discoverer(...)`（macOS 已在 `rc-platform-macos/src/net_iface_macos.rs` 通过原生 POSIX `getifaddrs` + `if_nametoindex` + `SIOCGIFAFLAG_IN6` 零子进程适配，接纳 GUA + ULA `fc00::/7`、跳过 `TENTATIVE|DUPLICATED|DETACHED|DEPRECATED|CLAT46` 并按稳定地址 < `TEMPORARY` < `OPTIMISTIC` 排序）、`rc_client_core::platform::register_outbound_interface_binder(...)` 与单应用窗口模式专用 `rc_client_core::window_mode::register_window_platform_hooks(...)`（`WindowPlatformHooks`，承载应用枚举、AX 窗口拓扑与操作、单应用输入路由、虚拟屏隔离迁移、实时图标、红点/通知轮询及双向文件投递）。

### 1.2 进程与可执行文件角色（前后台分离 + 独立被控托盘 + 诊断 CLI）

| 组件 | 形态与职责 | 跨端借鉴重点 |
|---|---|---|
| `rc-ui`（前台 GUI + `--dock-proxy` 独立代理进程） | 按需开合的桌面主界面、远控渲染窗与工具窗；启动首行拦截 `--dock-proxy` 进入 `rc-dock-proxy-macos` 独立原生 AppKit 单应用代理进程（独立 Dock 图标、`Cmd+Tab` 切换、原生 `NSTextInputClient` 中文 IME、独立 VideoToolbox 硬解与 Metal 帧呈现、5 字节 UDS 视频快路径与 `kqueue` 父进程存活守卫）；代理模式下在 GUI 启动入口注册 `ExternalUdpPortHoldHook`（`AcquireP2pUdpPort` / `RenewP2pUdpPort` / `ReleaseP2pUdpPort`）向 `rc-host-agent` 协调复用 `local_udp_port`；未安装系统服务时平滑回退为**单进程嵌入式托管模式** | Windows 对标 Electron/WinUI/Tauri 主进程 + Windows Service IPC + 无边框独立应用窗口；移动端走单进程嵌入式 |
| `rc-daemon`（系统级守护） | 随系统开机常驻：**单点串行刷新 Refresh Token**（防止多进程/多开重放吊销整族会话）、设备证书自动续签、独立复核升级包 SHA-256 与签名后原子替换 `.app`、`boot-marker` 与 `manual-stop` 防误重启标记；启动入口强制执行 CLI 参数拦截（`--version`/`--help`/未知参数即退）与系统共享目录身份护栏（仅允许 `RC_DAEMON_MODE=1` 且 macOS `euid == 0` 接管生产目录）、通过 `IpcServer::bind_exclusive` 非抢占绑定 `daemon.sock`（拒绝覆盖存活监听者，允许接管残留死 socket）并在主循环每 `5s` 巡检 `daemon.sock` `(dev, ino)` 完整性以自动原地重绑自愈或向新实例优雅退场；共享配置目录 `/Library/Application Support/RabbitControl` 严格按单绑定用户 `U:wheel` + `0700/0600` 隔离（root 写盘前 `lchown(U, 0)` 归属同步，零 `staff`/零 `2770/660`），启动期自动无 symlink 递归自愈旧宽松权限（冷启动按需轮换 `ipc.secret`）；`LaunchDaemon` plist 注入 `RC_SERVICE_OWNER_UID`、配置 `SoftResourceLimits.NumberOfFiles = 4096` / `HardResourceLimits.NumberOfFiles = 8192`，stdout/stderr 日志独立隔离至 `root:wheel 0700` 的 `/Library/Logs/RabbitControl/` 并内置 `8 MiB` `O_NOFOLLOW` 启动/周期截断轮转 | Windows 对应 System Windows Service 负责开机在线与提权升级；移动端无独立 daemon |
| `rc-host-agent`（双会话被控代理） | 同时覆盖 `LoginWindow`（重启未输密码登录界面，只放行同账号 `OwnerTicket` Ed25519 自控或固定自定义密码，严禁无密码与随机临时码）与 `Aqua`（登录后桌面上下文，经 `ByeReason::SessionSwitching` 无缝交接并接管顶部状态栏）；启动入口严格校验 `validate_agent_launch_guard` 与 `AgentUserAuth`（支持旧版 plist `resolve_service_owner_uid()` 回退，非绑定桌面用户会话静默待机防 launchd 重启风暴），并通过永不 `unlink` 的共享目录 `agent.lock`（`O_NOFOLLOW | O_NONBLOCK` + POSIX `flock` + 兼容旧无锁 `agent.sock` 探测）实现快速用户切换/双会话交接期间的单实例严格互斥（前 `5s` 每 `100ms` 快速交接、后续 `1s` 分片可取消待机）；`IpcServer` 改用 macOS `poll(2)` + `UnixStream::pair()` 唤醒管道实现事件驱动监听（空闲唤醒由 `250Hz` 降至 `0.2Hz`，响应与停机唤醒 `< 0.1ms`），配合后台 `5s` `Condvar` `agent.sock` `(dev, ino)` 完整性巡检自愈；生命周期状态机采用 2 层 DAG 锁架构（`AgentCoordinator`，`agent` 为 `< 1ms` 叶子锁，彻底移出 `caffeinate`/`scutil`/文件锁/磁盘 I/O/`HostHandle::spawn_cancelable` 与后台退休 `stop()`），先发 `start_lan`/`start_signal` 与绑定 `agent.sock` 再异步 `HostHandle::spawn_cancelable`（内含 `25×100ms` 9901 重试），绑定失败/异常停止/降级权限态下每 `5s` 自动节流重试恢复、`reject_mtls` 惰性构建、被踢凭据擦除异步卸出（与离线盘检经 `revoked_wipe_pending` 严格互斥），停机严格执行 9 步有序退出最后释放 `agent.lock`；`Aqua` 状态栏（`status_bar.rs`）实时展示当前活跃控制端数量与摘要（`format_controller_menu_label`）并提供**「断开所有远控」**（`StatusBarAction::DisconnectAllControllers`）；IPC 同时执行 **256-bit `ipc.secret` 常量时间校验 + macOS `getpeereid` 内核级对端 UID 鉴权**（系统态仅放行 `root` 与绑定用户 `U`）及原子 `0600` Socket 发布；`LaunchAgent` plist 注入 `RC_SERVICE_OWNER_UID`、显式 `ThrottleInterval = 10` 与 FD 上限 `4096/8192` 且不再将双会话 stdout/stderr 指向共享可写目录；通过 `UiHostConfig` / `HostHandle::set_signal_client` 实时同步最新 `SignalClientHandle`，并在 IPC 层管理跨进程 P2P UDP 端口租约（上限 `16`、TTL `5s..=60s`、`pump_events` 与停机自动回收） | Windows 对应 Session 0 / Winlogon 桌面前置接管，保证重启/锁屏/UAC 界面均可控 |
| `rc-host-macos`（托盘与审批弹窗） | 状态栏（`NSStatusItem`）：展示当前状态、**「断开当前会话」**（仅会话中启用）、**「退出」**；非阻塞模态连接审批弹窗（支持拒绝/放行与超时自动撤窗） | Windows 托盘与来电审批气泡/弹窗须提供对等控制权 |
| `rc-cli`（诊断 CLI） | 提供 `probe`（权限与后端 JSON 探测）、`version`、`host`、`client`、`loopback`、`bench` 等命令行能力，便于自动化回归与排障 | 桌面端建议保留轻量无头诊断子命令 |
| `rc-ctl`（`rcctl`，Agent 远控 CLI + Skill） | 面向 AI Agent 的轻量原生单二进制工具（零 MCP / 零 Node.js）：薄 CLI + 自动拉起的每用户本地会话守护进程（Unix Domain Socket `0600` + `getpeereid` 同 UID + 256-bit `ipc.secret` 鉴权）+ 同机复用 `rc-daemon` / `rc-host-agent` 凭证/设备证书/信令/LAN/P2P UDP 租约 + `HeadlessSinkRenderer`（`CVPixelBuffer` 同步 `CFRetain` 零拷贝留存 + `32BGRA`/BT.709 NV12 按需 PNG 截图）+ 内嵌 `127.0.0.1` WebCodecs 实时监看与人工接管（`ControlArbiter` `AgentControl` / `HumanTakeover` 互斥仲裁）+ 多会话/剪贴板主动拉写/文件传输/屏幕切换/锁屏解锁请求 + `rcctl skill install` 一键输出权威 `SKILL.md` | Windows 同步落地对等 `rcctl.exe`（`rabbitcontrol-win/crates/rc-ctl`，Named Pipe 当前用户 SID 显式 SDDL `D:P(A;;GA;;;{my_sid})` + 读帧后模拟同 SID 鉴权、D3D11 离屏 `CopySubresourceRegion` 留存与 staging readback、Windows DPAPI `CRYPTPROTECT_UI_FORBIDDEN` + 最小权限 `rc-daemon`/`rc-host-win` 白名单）；移动端平台不适用 |

### 1.3 六大 UI 窗口与前端 IPC 契约

macOS 桌面端（`crates/rc-ui`）共暴露 **154 个 IPC 命令**（`#[tauri::command]`，新增 `request_device_power_action` / `cancel_device_power_action` / `get_local_power_capability` 支撑远程重启/关机与能力查询，并保留 `list_active_sessions` 支持 1-to-N 并发会话全量查询，所有会话/工具/窗口模式命令均支持显式 `sessionId` 参数与动态窗口 label 自动解析，其中 15 个 `window_mode_*` 命令涵盖窗口列表/图标/开关/聚焦/音频/虚拟屏/救窗/全关/选择器状态及 4 个安全与桌面解锁命令，首行强制 `require_unlocked()` + `require_authenticated()`，写控制与解锁命令额外强检 `!watch_only` 及本人自控权限）与 **33 个实时推送事件**（会话/工具事件按 `sessionId` 定向路由至 `session-{sid}` / `terminal-{sid}` / `transfer-{sid}` / `portmap-{sid}`，全量快照携带 `sessions[]` 数组并前向兼容顶层字段），支撑 6 个独立 HTML 视图、最多 **6 路并发 S1/W2/W3/W4 多设备会话窗口** 与 **16 槽位** 原生 `--dock-proxy` 单应用代理窗：

| 窗口 / 视图 | 文件路径 | 核心用途 |
|---|---|---|
| 主窗口（P1 / P2 / P3） | `index.html` | 左侧导航「我的设备 / 远程协助 / 全部设备」，含启动门禁（服务器配置 / 登录 / 注册 / 改密）、客户端本地锁屏遮罩、系统权限引导条，以及合入主窗口顶部的全局可折叠**「本机被控中」状态横幅与详情抽屉（`#localControlledBanner`）** |
| 远控会话窗口（S1） | `session.html` | 硬件渲染舞台（`CAMetalLayer`）、顶部控制条（屏幕 Tab、计时器、安全盾、新建虚拟屏、远程更新提示、控制中心按钮）、多级悬浮控制中心菜单、连接模式/自动重连/失败常驻浮层、实时网络状态 HUD |
| 文件传输窗口（W2） | `transfer.html` | 双栏（本机 ↔ 远端）文件管理与传输队列进度控制 |
| 远程终端窗口（W3） | `terminal.html` | 浅色会话列表首屏 + `xterm.js` 多会话终端、字体设置、锁屏系统口令验证弹窗 |
| 端口映射窗口（W4） | `portmap.html` | 本地 TCP 端口转发规则列表与启停/增删弹窗 |
| 设置窗口（W1） | `settings.html` | 「常规 / 安全 / 键盘 / 网络」四栏配置中心 |

**33 个核心实时事件通道**：
- 门禁与设备：`gate://status`、`server://status`、`service://status`、`client://lock-changed`、`device://status-changed`、`device://snapshots`、`device://wol-changed`、`device://power-changed`、`power://status`、`signal://device-control-state`、`tray://open-permissions`
- 会话与被控：`session://active-state`、`session://update`、`session://lock-on-exit-pref`、`host://update`、`host://controllers-changed`
- 工具与更新：`file://event`、`terminal://event`、`portmap://update`、`updater://progress`、`app://update-restart-required`
- 单应用无缝窗口模式（12 通道）：`window-mode://state`、`window-mode://capabilities`、`window-mode://apps-list`、`window-mode://app-icons`、`window-mode://live-icon`、`window-mode://open-result`、`window-mode://error`、`window-mode://topology`、`window-mode://notification`、`window-mode://badge`、`window-mode://drop-event`、`window-mode://active-apps`

---

## 二、启动门禁、账号体系、PKI 与客户端锁定

1. **服务器探测与配置（Gate 阶段 1）**
   - `test_server_connection` / `probe_and_save_server`：支持域/IP、强制 HTTPS (TLS 1.3) 与自签证书**两步显式 TOFU Root CA 指纹确认**（首次点击仅执行 `save: false` 探测并展示 Root CA SHA-256 指纹，表单编辑或切换服务器自动失效，需用户核对后二次显式确认携带 `expectedCaFingerprintSha256` 才允许落盘；后端对缺失/空白/不匹配 Root CA 指纹严格 fail-closed 拒绝，绝不拿 TLS 叶子指纹冒充 Root CA 指纹）、自定义 REST API（默认 `:21118`）、信令（`:21116`）与中继（`:21117`）端口；连通后实时回显服务器状态。
   - **配置写盘锁与内存/IPC 凭据脱敏**：全部跨进程配置读写（`prefs.json` / `server.json` / `auth.json`）统一走 `file_lock::acquire_file_lock_or_err`（拿不到锁即显式报错，绝不静默降级无锁写盘）；全部 13 个含密 Rust 类型实现脱敏 `fmt::Debug`（输出 `"[REDACTED]"`）；`sanitize_app_prefs_for_ui` 对全部返回 `AppPrefs` 的 IPC 剥离 `proxy.password`、`custom_host_password`、`client_lock_salt_hex` 与 `client_lock_hash_hex`（跨平台磁盘静态加密由 `core#56` 统一设计）。
2. **账号认证体系（Gate 阶段 2）**
   - `fetch_auth_config` 动态读取服务端 `allow_registration` 开关（决定是否允许注册新账号）；
   - `auth_register`、`auth_login`、`auth_change_password`、`auth_logout`；
   - **首次登录强制改密**：服务端返回 `must_change_password = true` 时进入改密拦截页，改密完成前阻塞进入主界面；
   - **单一 Refresh Token 轮换保活**：多组件并发刷新互斥，避免单次令牌重放吊销整族会话。
3. **全链 ECC PKI 与同账号免密自控（`OwnerTicket`）**
   - 登录后自动申请并持久化 7 天有效期 **ECDSA P-256** 设备证书（URI SAN `urn:rabbitcontrol:user:{uid}:device:{did}`），支持手动/后台**原子覆盖续签**（`renew_device_cert`，先签发新证再原子落盘覆盖，失败时旧证书完好保留且续签全程走 `rc-daemon` 单点令牌轮换并复检登出/切号状态）；
   - 同账号设备间发起控制默认采用 **Ed25519 PoP `OwnerTicket`** 免输入对方临时验证码直接认证通过（仍受被控端 `allow_remote_control` 总开关策略约束）。
4. **客户端本地应用锁**
   - `get_client_lock_status` / `lock_client` / `unlock_client` / `change_client_lock_password`；
   - 锁定状态下后台核心安全边界（`state.require_unlocked()`）阻断一切出站连接、工具操作与敏感设置读取。
5. **系统权限预检与非阻塞引导（macOS 特色，移动端对应系统授权）**
   - `check_permissions` / `request_screen_recording_permission` / `open_permission_settings`：分别检查 **屏幕录制**、**辅助功能**、**输入监控**；
   - 启动时弹出权限检查条/引导，但**始终保留「跳过，直接进入主界面」**（确保主控其他设备不受本机被控权限阻塞）；仅在 P2「开始协助 / 远程协助」页面顶部展示非阻断权限横幅（提示「本机 macOS 缺少……权限，作为被控端暂无法共享本机画面或接收键鼠输入」，P1「我的设备」与 P3「全部设备」隐藏以避免与远端选中设备混淆）；若授权后较进程启动期变化则给出重启生效提示；缺失权限映射为规范 `platform.<os>.*` `UiError`（如 Android 的 `MediaProjection` / `AccessibilityService` 对应映射）。

---

## 三、主界面三视图（P1 / P2 / P3）与设备管理

### 3.1 P1「我的设备」
- **侧栏过滤与排序红线**：
  - 通过 `canShowInSidebar` 严格过滤仅展示 **`allow_remote_control == true`** 的同账号设备（未开启被控的设备如手机端默认隐藏在 P3）；
  - **在线优先稳定排序**：在线设备置顶、离线设备沉底，组内按 `last_seen_at DESC, device_id ASC` 排序；收到 `device://status-changed` 实时重排，设备离线时自动清除 `inSession` 占位状态；信令恢复连接/设备 ID 变更（`applyServerStatus`）自动触发防抖去重刷新（`refreshMyDevices`），主窗口回到前台（`focus` / `visibilitychange`）按 `30s` 冷却节流刷新设备列表与版本信息。
- **右侧双态详情页**：
  - 展示设备最近会话抓取并缓存的**桌面壁纸快照**（`get_device_snapshots` / `device://snapshots`）；
  - **纯工具在途态**（仅打开 W2/W3/W4 未开桌面）：保留壁纸预览 + 侧栏 `[1]` 活跃角标 + 顶部蓝色连接横幅，主按钮为**「进入桌面 →」**（支持原地热升级出画面）；
  - **桌面控制态**：叠加磨砂半透明遮罩与「本机正在控制此电脑」，主按钮为**「显示远控窗口」**与**「断开远控」**；
  - **快捷工具栏**：在设备页即可秒开「**应用窗口（单应用无缝模式）** / 文件传输 / 观看模式 / 终端 / 端口映射」，无需先开桌面视频窗口；`.p1__card` 在 `.p1__stack` 内平滑压缩（`flex: 1 1 auto; min-height: 180px`）保障多横幅场景下底部工具条始终完整显示不被裁切；点击「应用窗口」弹出独立顶层居中模态应用选择器（`#p1AppPicker`、`app-window-picker.js` / `app-window-picker.css`，100% 复用主题 token、零禁用 DOM 注入、点击遮罩/`Escape`/关闭退出、搜索框局部刷新保焦点与 IME、未收到 `capabilitiesReceived` 前保持加载态且能力就绪自动补发 `WindowListAppsReq`、切设备连接期忽略瞬态 `!s.active` 防误关、切设备/锁屏/登出/被踢/断连全路径自动 `resetAppWindowPicker` 清理）；
  - **离线远程开机（#7 WoL）**：设备离线且 `wol_capable == true`（由信令快照 + `MyDeviceInfo` REST 兜底实时同步 `device://wol-changed`）时展示**「远程开机」**按钮。
- **多控制端「被控中」全端同步、远程断开与弹窗接管（`#8`）**：
  - **全端实时同步**：`MyDeviceEntry.activeControllers`（映射自 `MyDeviceInfo.active_controllers`）与独立/代理双模式实时事件 `signal://device-control-state`（轮询排空 `signal_client.drain_control_state_events()`，代理模式下经 `ServiceRequest::DrainControlStateEvents` 转发）共同驱动主界面状态更新；在线且 `activeControllers.length > 0` 的设备在侧栏行最右侧展示淡蓝描边胶囊徽标 `[📺 N]`（离线自动清零隐藏）；
  - **P1「被控中」横幅与远程断开**：选中设备 `activeControllers.length > 0` 时，在 P1 预览图上方渲染淡蓝渐变「被控中」横幅（汇总本账号/访客控制端数量）+ 白色描边按钮**「断开所有远控」** + 展开箭头 `v`；展开下拉面板列出每个控制端设备名、操作系统、模式（远程控制 / 观看模式 / 工具连接）与单条**「断开」**按钮，分别调用 `force_disconnect_remote_device(deviceId, controllerDeviceId, sessionId)` / `force_disconnect_remote_device(deviceId, null, null)`（代理模式下经 `ServiceRequest::ForceDisconnectRemoteDevice` 下发信令 `force_disconnect_request`）；
  - **弹窗确认接管与异步忙拒收（`takeover` & `5.1b` 终审闭环）**：从设备主页或工具栏发起连接（进入桌面 / 文件传输 / 远程终端 / 端口映射 / 观看模式）时，若已知 `activeControllers.length > 0` 或信令/握手返回 `signal.target_in_session` / `HostBusyControlled`，弹出居中圆角**「接管当前设备」**确认框（蓝色 `!` 图标 +「当前设备正在被控中，接管设备后可进行远控。」+「取消 / 接管设备」），确认后以 `open_session { takeover: true }`（透传 `request_connect_with_takeover(..., true)`）抢占进入桌面；被控端 `host_bridge` 将忙时 LAN 拒收异步卸出至 `BusyLanRejectWorker` 防止阻塞媒体主循环，并对 `same_active_peer || pending_takeover_or_same` 显式回发 `Bye(Refresh)`、`HostSession::stop_with` 通过 `send_bye_and_drain`（`50ms` 排空）消除快速切连竞争；
  - **被接管方（`session.preempted`）禁自动重连**：被其他设备接管断开时（统一经 `rabbitcontrol-spec v1.0.1` 的 `session.preempted` 解析），后端 `main.rs` 轮询器与前端 `session.js` 立即停止并禁止一切自动重连，在 S1 控制端窗口常驻展示**「当前远控连接已被其他设备接管」**及**「返回主页 / 重新接管」**（点击「重新接管」调用 `trigger_reconnect_now(true)` / `reconnect_last_session(true)`）。

### 3.2 P2「远程协助」
- **本机被控身份与策略**：展示永久 9 位设备码（`9ZGQ30ES` 样式，支持重置 `refresh_device_id`）与一键「复制并分享」；
- **协助开关与验证方式**：`允许他人远程协助`（`set_host_enabled`，独立于同账号自控策略）；访问验证支持 **8 位临时验证码定时/手动轮换**、**固定自定义密码（前后端同序强校验 `8..=64` 位可打印非空白 ASCII、4 处写路径全拦截、3 处历史磁盘加载 fail-closed 回退随机 8 位临时码、前端弹窗内联报错与提交期防误关/防审批弹窗抢占误杀，叠加 `core` 全传输 `AuthRateLimiter` 指数退避防暴力破解）**、**仅机主弹窗审批（显式留空）** 三种模式（`set_host_password`）；
- **主动连接伙伴**：输入 9 位设备码或直连 `ip:port`（`parse_connect_target` + 验证码），可选「开始协助」桌面连接或快速工具入口；
- **来电审批弹窗 & 踢出**：`HostApprovalPrompt`（带代次校验防旧弹出确认，超时/断连自动撤销），已连入可显示对端描述并一键「断开客户端」（`disconnect_host_client`）。
- **主窗口内嵌「本机被控中」全局横幅与托盘直断（`#7` 演进重构）**：
  - 保留 `get_active_controllers` / `disconnect_active_controllers(session_id)`、`host://controllers-changed` 实时事件、`AgentSnapshot.active_controllers` 与 `ServiceRequest::DisconnectControllers`（`ServiceRequest::ShowControlledPanel` 在 `!is_quitting` 时保留为兼容无害 `ServiceResponse::Ok` no-op，删除原独立悬浮窗 `controlled.html`、`--controlled-panel` 启动分支及 `set_controlled_panel_collapsed`）；
  - 主窗口 `index.html` 顶部集成全局可折叠横幅 `#localControlledBanner` + 详情抽屉 `#localControlledDrawer`（`local-controlled.js` / `local-controlled.css`，纯 DOM 零 `.innerHTML` / 零裸色值），P1/P2/P3 任意页面均可见：默认折叠为单行提醒条（总计时 `HH:MM:SS` + 当前连接数 + `详情` 切换 + `断开所有远控`），展开后按「本账号设备 / 远程协助设备」分组展示系统图标、设备名、模式（远程控制 / 观看模式 / 工具连接）、单条 `HH:MM:SS` 计时与单条 `断开远控` 按钮；登出、应用锁屏或全部断开后立即清空隐藏并折叠抽屉；
  - 前台主窗口关闭至后台后，由 macOS 菜单栏 `NSStatusItem`（`status_bar.rs`，独立与 `Aqua` 代理模式一致）接管展示当前活跃控制端数量/名称标签（`format_controller_menu_label`）及**「断开所有远控」**（`StatusBarAction::DisconnectAllControllers`），不额外弹出独立悬浮窗也不抢占焦点。

### 3.3 P3「全部设备」（#6 重做）
- 展示同账号下**全部设备**，按设备类型分组为 **`电脑 N`**（macOS / Windows / Linux）与 **`手机/平板 M`**（iOS / Android）；
- **极简列表行**：左侧蓝色圆角设备图标（macOS 苹果标 / Windows 窗格标 / Android / iOS 手机平板标）+ 在线状态点 + 设备名称 + 本机 `本机` 蓝底标签（仅非本机的桌面端设备在 `allowRemoteControl === false` 时显示 `未开启远控` 标签，移动端未开启远控时保持整洁无警告徽标，开启远控的移动设备如 Android 不再标记不可控）；行内不再堆砌设备码、版本号、「连接桌面」、铅笔或垃圾桶图标；
- **右侧操作与防误跳转红线**：
  - 非本机且已开启远控的设备（含桌面端与开启 `allowRemoteControl === true` 的 Android 等移动设备）行右侧显示 `(i)` 信息按钮与 `>` 进入详情箭头；点击整行、`>` 或右键菜单可进入 P1 控制详情页并使用桌面/文件/终端/端口映射/观看入口（`guardRemoteControlTarget` 同步保护并兼容 `device://status-changed` 动态切换 `allowRemoteControl` 实时加入/移出侧栏）；点击 `(i)` 弹出设备信息弹窗（`stopPropagation`）；
  - **本机设备（`isLocal`）与未开启远控设备（`allowRemoteControl === false`）**统一由 `canEnterDeviceControlPage` / `isRemoteControlDisabled` 收口：右侧仅显示 `(i)` 按钮且绝不显示 `>` 箭头、不收录至侧栏「我的设备」、右键菜单不展示远控项且拦截 `openSession`/`openTool`；点击 `(i)`、点击整行或按回车均仅打开设备信息弹窗，绝不跳转至 P1 控制界面；
- **设备信息弹窗（`openDeviceInfoModal`）**：
  - 上半白底分组卡片展示 `名称` 与右对齐灰底圆角 `重命名` 按钮（`rename_my_device`）；
  - 下半白底分组卡片展示 `处理器`（`cpuModel`）、`网卡`（`macAddress`）、`总内存`（`<totalMemoryMb> MB`）、`系统版本`（`osVersion`）与 `显卡`（`gpuModel`），缺失或为 `0` 时统一展示 `—`；由 `rc-platform-macos` `OnceLock` 采集并通过 `Register` / `UpdateAssistState` 上报服务端落库（本机缺少服务端回填字段时由 `rc_client_core::platform::device_hardware_info()` 自动兜底补齐）；
  - 底部右下角为蓝色主按钮 `完成`（点击或 `ESC` 关闭），非本机设备在左下角保留低干扰 `移除设备` 次要按钮（`remove_my_device`）。

---

## 四、网络路由、断网自愈、代理与 Wake-on-LAN

1. **四层路由（Route C）、P2P v2.1 / Tier 2b TCP P2P 与双端 `Relay-first` 无损热切（含 #4 握手修复 & 跨进程租约）**
   - 路由优先级：**静默局域网发现（Bonjour/mDNS `_rabbitcontrol._udp` 系统 `dns_sd.h` 含 150ms AAAA 对称宽限窗 + 内置 mDNS `[ff02::fb]:5353` 双栈 + 全物理网卡 `RCBC v1` / `RCBQ v1` 主动探测 + IPv6 `/64` 同网段与信令同公网跨 `/24` 私网兜底，GUA/ULA/IPv4 多地址 Happy Eyeballs 并发，保留 IPv6 `scope_id`）→ P2P v2.1 双栈 UDP 打洞（`UdpAddressFamilies` 双族独立探测 + 8+8 均衡候选 + `self_public_udp_addrs` 同站判断）→ Tier 2b 双栈 TCP Simultaneous Open P2P（Scheme A 同源口双栈 `TcpProbe` + 强制 ECC TLS 1.3 mTLS）→ 强制 TLS 1.3 mTLS TCP 中继（`:21117`，RFC 8305 Happy Eyeballs 双栈拨号）**；被控端默认通过 `host_bridge::default_host_listen_addr()` 绑定 `[::]:9901` 双栈监听并在纯 IPv4 环境自动回退 `0.0.0.0:9901`，展示地址与静态 `lan_addrs` 统一委托核心双栈模块，Gate/代理 UI 对裸 IPv6 主机自动加方括号展示；局域网设备仅在连接路由决策时静默使用，**默认不在设备列表暴露**；
   - **Tier 2b TCP Simultaneous Open P2P（强制 ECC TLS 1.3 mTLS）**：当本端/对端 UDP 被防火墙阻断（`UdpBlocked`）或 UDP 打洞未命中时，自动经 `:21116` TLS 信令完成 `TcpProbe` 外网端口探测与 `tcp_punch_offer` / `tcp_punch_coord` 协调，执行 `SO_REUSEADDR`/`SO_REUSEPORT` TCP 同时打开与 48 字节 `RCPT` HMAC-SHA256 预握手（Client 单边胜出仲裁，唯一胜出套接字经 `E2eeRelayTransport::from_direct_tcp_stream` 升级为强制 ECC TLS 1.3 双向 mTLS 直连，证书校验失败严禁静默降级）；运行期支持 `Relay -> TCP P2P` 升迁、`TCP P2P -> UDP P2P` 慢周期升迁复探（`180s -> 360s -> 600s`）及异常时向 Relay 无损降级；
   - **4 级 `net_iface` 网卡过滤、TUN 源头物理旁路与双端对称双轨（`core v0.2.37`）**：对本机网卡执行 4 级分类过滤（排除虚拟/容器/回环/隧道杂项接口，优先真实物理出口），并在检测到活跃 VPN/TUN（含 `198.18.0.0/15` Fake-IP）劫持默认路由时从源头直接按物理出口解析与绑定 `PersistentUdpProbe` / `UdpProbeSlot`（Darwin IPv4/IPv6 双栈修复与原子化 `local_udp_outbound_interface` 同步），同时在 Host 与 Client 两侧对称运行双轨 UDP 探测/打洞（保留 `parked_socket` 端口复用）及 Host 侧 TCP P2P 物理网卡优先选择；针对双端 `ApdmRandom` 执行极速直连快退（`<= 1.4s` 直接转入 Relay 或仅试直连）与结构化 `COORD` 诊断日志；
   - **防风暴硬预算（`PunchRateBudget`）与 `should_punch` 退避收敛**：严格约束打洞发包上限——标准 UDP 打洞 `<= 600 pkts` / `<= 48` 辅助 socket / `<= 180 pps`，运行期轻量复探 `<= 30 pps` / `<= 80 pkts`，TCP P2P 出向 `SYN <= 12`；配合 `should_punch` 按 NAT 组合与连续失败次数执行指数退避，防止在双对称/受限网络中反复风暴探测；
   - **100% 纯私有 STUN 4 样本 NAT 画像、过滤行为探测与自愈（零第三方公共 STUN，`core#9` R1–R5）**：仅使用自有 `rc-server` 的 `RCSP`/`RCSA` 双端口（含可选第二公网 IP `udp_probe_alt_ip_addr` 与副端口 `:21119` 40s 周期保活留存多出口公网 IPv4 候选及按 IP 去重交错配额）4 样本探测，精准细分 `Public` / `ConeVerified` / `ConeUnverified` / `AdmSeq` / `AdmRandom` / `ApdmSeq` / `ApdmRandom` / `UdpBlocked`，并经独立后台线程 `RCSP v3` 前置鉴权两步法异步分离探测 NAT 入站过滤行为（`EndpointIndependent` / `PortIndependent` / `AddressPortDependent` / `Unknown`）全链透传；双端随机对称 NAT 改为受限 Phase 1 直探（`DirectOnly` / `<= 25 pkts` / `0 aux` / `350ms`–`700ms` 分级短窗）并启用 Client/Host 严格对称自适应 `Relay-first` 延迟（跨站双随机对称或 `UdpBlocked` 自动收口至 `<= 100ms`，常规保持 `400ms`）；收到任意合法 `RCSA` 响应立即清除 `UdpBlocked` 降级 `ConeUnverified` 并触发异步全量重探自愈；
   - **`RCP2 v2` 双向能力协商、单向内网成对更新与跨出口兜底**：`Register` 上报 `rcp2_v2: true`，服务端仅在双端均支持时下发 `PunchCoord.punch_secret`（48 字节 `RCP2 v2` HMAC-SHA256 报文，恒定时间验签 + 1.0x 等长 Ack 防放大），旧端或混连平滑回退 `RCP2 v1` 29 字节；`p2p.rs` 收到来自新源端口的合法打洞请求时**成对更新 `(confirmed_peer, peer_sender_nonce)`** 并按 `SocketAddr` 粒度限频，避免单向内网/对称出口错配；`filter_cross_site_lan_addrs` 在跨公网出口场景保留最多 `4` 条低优先级合法私网 LAN 地址兜底，并由 `format_punch_timeout_error` 输出详尽超时诊断；配合 `start_after_ms`（快侧 `0..=500ms`）与超时梯度（`P2pOnly = 8s`、`Auto = 2.4s`）按 6 类 NAT 组合执行策略矩阵（受 `PunchRateBudget` 与 `EMFILE`/`ENFILE` 守卫约束）；
   - **跨进程 P2P UDP 端口租约（`rc-ui` ↔ `rc-host-agent`）**：系统后台服务代理模式下，`rc-ui` GUI 主进程通过 `ExternalUdpPortHoldHook` 经 `agent.sock` 调用 `AcquireP2pUdpPort`（`30s` TTL、`10s` `Condvar` 后台续期、`Drop` 时 `500ms` 超时 `ReleaseP2pUdpPort`）暂停并复用 `rc-host-agent` 持有的 `UdpProbeSlot` 本地 UDP 端口（`MAX_EXTERNAL_P2P_PORT_LEASES = 16`，异常失联由 `pump_events` 到期自动清理恢复）；
   - **双端 `Relay-first 400ms` + `SwitchableTransport` 无损热切**：`Auto` 模式下首包 `relay_fallback_after_ms`（默认 `400ms`）后并行拨号 `:21117` mTLS 中继秒通保底，UDP P2P 或 Tier 2b TCP P2P 直连就绪及运行期复探成功后通过 `SwitchableTransport` 无损平滑热切至直连（`rc-host-agent` 与独立模式主进程均通过 `UiHostConfig` / `HostHandle::set_signal_client` / `UiSessionConfig` 实时同步 `signal_client` 与 `target_device_id` 支撑运行期刷新打洞与按需 `request_relay`）；
   - **#4 握手稳定性**：解耦 QUIC Accept 短分片与 TLS 握手超时，`Welcome` 收到前遇到底层超时/断连自动回退下一级链路；**严守红线**：一旦对方拒绝 mTLS/鉴权、处于 `AuthChallenge` 审批等待期或模式为 `P2pOnly`，绝不误降级。
2. **三档持久化「连接模式」（热切换不断流恢复）**
   - `AppPrefs.connection_mode`（`Auto` 自动 / `P2pOnly` 仅 P2P / `TcpRelay` TCP 中继），持久化在 `prefs.json`；
   - 在 S1 会话窗口内、重连浮层与失败页面均可点击分段切换（`set_session_connection_mode`），切换后等待旧连接发完 `Bye` 即立刻按新模式重建（`TcpRelay` 走专用 `RelayAlloc → RelayReady`；`P2pOnly` 禁止回退中继）。
3. **断网/切网快检与全路径自动重连**
   - `network_monitor.rs`（系统网络路由/网卡/VPN 变更监听，无条件执行 IPv4 + IPv6 双栈默认路由探测并将 IPv6 指纹按 `/64` 前缀归一化以抑制 RFC 4941 隐私地址轮换风暴，严格过滤 `fe80::/10` 与 NAT64，且孤立无网兜底严格限定 `InterfaceKind::Physical` 防止 Tailscale/WireGuard `OverlayVpn` 掩盖真实断网；切网 1–2s 内刷新信令、清空重探 LAN、续刷 UPnP，并经 `handle_network_route_changed` 对未断开的活动会话同步调用 **`SessionHandle::notify_network_changed()`**（无锁原子复位 `RuntimePathMonitor` 连续失败退避并触发切网快速直连复探）与 **`SessionCommand::ProbeNow`**，同时唤醒自动重连 500ms 快试）；
   - `ClientSession` 6s / `HostSession` 8s 双向活性看门狗、QUIC `10s` 空闲超时、Relay `10s/3s` 保活、信令 `10s/25s` 心跳；
   - 被控端支持同对端/失活会话入站即时抢占（消灭占线黑屏）；
   - 控制端 `AutoReconnectTask` 支持 8 次指数退避重连 + `trigger_reconnect_now` / `reconnect_last_session` 手动秒重试；**S1 会话窗口遇到错误时常驻展示失败原因与「重新连接 / 关闭窗口」，绝不自动关闭弹窗**。
4. **UPnP IGD v1/v2 + NAT-PMP + PCP v2（RFC 6887）自动端口映射**
   - `rc_client_core::upnp`：纯安全 Rust 实现，启动与切网时自动按 **PCP v2（RFC 6887）→ NAT-PMP → UPnP IGD v1/v2** 优先级将本地 QUIC UDP 端口映射至网关公网端口、半租期自动续租、退网/退出发送退租删除映射；严格内置 **SSRF 拦截**（只允许私有 LAN IPv4 + 禁止 HTTP 3xx 跳转）与 **CGNAT（`100.64.0.0/10`）过滤**；可在 W1 设置「网络」实时查看映射协议/公网端口/状态。
5. **出站网络代理（#5）**
   - 支持 **`none`（不使用） / `system`（跟随系统） / `manual`（手动 SOCKS5 或 HTTP CONNECT + 可选认证）**；
   - 覆盖全部出站 TCP 链路：REST（`:21118`）、信令（`:21116`）、TCP 中继（`:21117`）与自更新下载器；
   - **安全与路由约定**：已保存密码绝不在接口响应或日志中明文回显；代理激活时自动跳过 UDP 探测/UPnP/P2P 打洞直接走 `:21117` mTLS 中继（与 `P2pOnly` 冲突时明确返回 `proxy.config_conflict`）。
6. **Wake-on-LAN 远程开机（#7 & `core#55`）与远程重启 / 关机（`core#55`）**
   - **WoL 4 级路由与可达性**：被控端仅在用户打开「允许通过远程开机启动（`allow_wol`）」时采集主网卡 MAC 并上报，关闭时不采集也不上报；`GET /api/v1/me/devices` 携带 `X-RC-Device-Id` 返回服务端权威 `wol_reachable` / `wol_reachability_reason` / 脱敏 `last_lan_addrs`（旧服务端缺失字段时本地 `/24` 兜底，绝不覆盖服务端 `Some(false)`），P1/P3/O1 据此精确置灰不可达设备并展示中文原因 Tooltip；控制端调用 `request_device_wol` 自动经服务端协调 4 级唤醒：`already_online` → 同账号同网段在线节点 `lan_peer` 代发 → 发起方同网段直发 `self_lan`（向后兼容旧端，由 Core 调用线程发 102B Magic Packet 并立即剥离清零 `mac_addr`）→ 可选服务端 `server` 直发兜底；结果以 `WolAckResult` 或结构化 `UiError` 返回。
   - **远程重启 / 关机（`reboot` / `shutdown`）**：信令直达免建媒体会话（仅本人同账号可用，协助访客不可触发）；`rc-ui` 通过 `register_power_hooks` 注入 `MacosPowerHooks`（探测 `daemon.sock` 返回 `Supported` / `RequiresService`），由 `rc-daemon` 强校 `peer_uid == 0 || service_owner_uid`、单飞 `AtomicBool` 与无符号链接复读系统共享 `app_prefs::default_prefs_path()` 的 `allow_remote_power` 后先回 `Ok` 再延时 ~150ms 执行固定 argv `/sbin/shutdown -r|-h now`；`rc-host-agent` 接入 Core `HostPowerCoordinator`（锁屏/`LoginWindow` 跳过弹窗，活跃桌面由 `rc-platform-macos/src/power_prompt.rs` 弹出原生 AppKit 置顶倒计时确认窗，提交前复检开关并先刷出 `power_action_status(executing)` 与 `ByeReason::SessionSwitching`/`Normal`）；前端在 P1「更多工具 (O1)」与设备右键菜单提供「重启设备 / 关机」二次确认模态框与顶部可一键取消的倒计时横幅，设置 → 常规提供「允许远程重启 / 关机本机」与「活跃桌面收到远程重启 / 关机前弹出确认」开关及系统后台服务引导提示。

---

## 五、远控桌面（S1）与低延迟媒体/显示/音频/剪贴板

**v0.2.68 画面恢复与静帧细化**（`macos#24`）。关键帧造成背压时，主机在原有 22 / 45 ms 帧龄预算内保留最新画面，断线时取消旧连接的留存。桌面细化以本地传输完整受理的桌面批次帧号为准，窗口发包不会推进桌面帧号。新提交或新批次会使旧快照失效，在途编码尚未完成时暂停取样。同步解码确认连续画面已恢复时，可撤回满足条件且从未发出的首次看门狗请求。V1 已经发出的请求在对应场景仍可能多触发一次关键帧。

1. **零拷贝硬件媒体管线与色彩/画质/帧节拍调优（含 `#4` 流畅度专项、`v0.2.5` 平滑升级）**
   - 零拷贝链路：`ScreenCaptureKit` → `VideoToolbox`（`<= 119fps` 严格 2-deep / `120..=240fps` 3-deep / `> 240fps` 4-deep 流水线编码，2-deep 解码；`rc-pipeline` `HostPipeline` 与 `rc-encode-vt::pipelined_in_flight_limit` 双端对齐使 `120Hz` 场景稳定跑满 `120fps`；在途编码期间门控 `VTSessionSetProperty` 向下衰减并在 `>= 90fps` 或 `in_flight > 0` 禁用动态 QP 写属性以消除 `3–5.5ms` 硬编同步卡顿；`!low_latency_rc` 分支按 `99_999 → 50_000 → 10_000 → 1_000` 阶梯写入 `ExpectedFrameRate` 并配空闲边界无感会话刷新，消除 Apple AVE `3 × ExpectedFrameRate` 降频悬崖使 3K60/3K120 编码稳态保持 `~7.6ms`）→ `Metal`（`CAMetalLayer`，`vsync: false` / 保持 `maximumDrawableCount = 3` 防 macOS ProMotion 120Hz 双缓冲滑拍 / 生产默认启用 `async_present: true` 独立 P 核 QoS `rc-metal-present` 1-slot 最新帧异步呈现线程独占 `CAMetalLayer` 操作，彻底解耦 `rc-ctrl-decode` 与 `nextDrawable()`/VSync 且默认关闭 `AntiBurstPacer` 同步休眠；移除空转 `120Hz CADisplayLink` 与 `.sn-hud`/遮罩永久 `backdrop-filter: blur`，并将 `StageRect`/`drawableSize` 上限钳制到远端视频源分辨率，避免 Retina 屏按 2x 放大低清远端画面造成 4x GPU 填充开销）；
   - **sRGB + BT.709 全链路色彩对齐**（全屏与单窗 `SCStreamConfiguration` 统一显式绑定 `kCGColorSpaceSRGB` + `kCGDisplayStreamYCbCrMatrix_ITU_R_709_2`，与 `VideoToolbox` BT.709 VUI、`Metal` `CAMetalLayer(kCGColorSpaceSRGB)` 及静帧 QOI 补帧同源，并由 `rc-platform-macos/tests/color_contract.rs` CI 强校验） + H.264 **High Profile** + 内容自适应码率控制（静态零编码 + 局域变化降码率：`sck.rs` 区分 `dirty_ratio <= 0.0` 返回 `Some(Rect(0,0,0,0))` 与未知/全屏 `None`；`ContentAdaptiveRateController` 平滑为 `600ms` 保持 / `500ms` 冷却 / `0.55×`·`0.25×`·`0.20×` 稀疏下限 / `>= 20%` 脏区即时恢复 / `12%` 步进，并在 `in_flight > 0` 满载流水线期间仅门控向下衰减而始终保留 1 帧即时回拉与低变动连击清零，消除 `VTSessionSetProperty` 同步停顿与 `2.5M↔30M` QP 抽风，`SCStreamFrameInfoDirtyRects` 使用栈定容 `DirtyRectBuf` 实现零堆分配）+ 编码超时截止监控（队首超预算主动淘汰并请求 IDR 重建参考链）；
   - **VT `1.35× DataRateLimits`、感知 QP 底线（`MinAllowedFrameQP`）、在途码率延迟落盘、动态运动升 QP / 稀疏 120Hz VFR 节拍与单调 VFR PTS（`rc-encode-vt` + `rc-capture-macos`）**：将 `data_rate_limits_bytes_per_sec` 收紧为 **`1.35×` ceiling_bps**（`27 * bps / 160`，下限 `32_768 B/s`，低于核心 `Pacer 1.5×` 排空速率，并前置 best-effort `kVTCompressionPropertyKey_Quality = 0.70`），通过 `dlsym(RTLD_DEFAULT, ...)` 运行期安全注入 `kVTCompressionPropertyKey_MinAllowedFrameQP` 5 档阶梯（`<=5M: 30` / `<=10M: 27` / `<=24M: 24` / `<=40M: 21` / `>40M: 16`）并在 `!low_latency_rc` 高分高刷流关闭 macOS 15+ `SpatialAdaptiveQPLevel`；`VtEncoder::set_bitrate` 在 `in_flight > 0` 期间暂存延迟写属性并于 `in_flight == 0` 间隙或有界上限（`<=4` 帧 / `35ms`）落盘，消除 `30M↔24M` 跨档写属性引发的高达 `17.8ms` AVE 管线排空停顿；低刷新高码率流（`fps < 90` 且 `target_bps > 14M`）持续大面积运动（`dirty >= 30%` 连续多帧）支持在 `in_flight == 0` 时动态步升 QP 并于 IDR/冷静帧即时 1 帧回落（`fps >= 90` 高刷流禁用运行期动态 QP 写属性防同步停顿）；针对 `>= 90fps` 持续 `>=1.5s` 且 `>=2.0s` 无输入的极稀疏 `<1.5%` 背景指示器（如光标闪烁/状态灯）启用 clamped `60fps`（`14.5ms` 步长）平滑节拍保持（严格保留 `MonotonicVfrPts` `8_333µs` PTS 步进防 AVE DVFS 降频卡顿，任何输入事件、`dirty >= 1.5%` 或 IDR 请求即时零延迟旁路）；
   - **Relay/UDP BWE、IDR 感知自适应 XOR FEC、Pacer `1.5×` 稳态 25ms 上限与编码前队列背压（`core` + `#4`）**：默认码率基线统一为 **`14 Mbps`**（`DEFAULT_BITRATE_BPS`，`"auto"` 预设建连不继承旧版存量高额 `prefs.bitrate_bps`）；`rc-fec` 支持 IDR 感知丢包自适应 XOR FEC（`0%` 丢包零冗余包头开销，检测到丢包 `>= 1%` 自动启用 IDR `6/5/4` 与 P 帧 `8/6/4` 分组冗余纠错恢复并在链路转优后回落零开销）；`Pacer` 收敛至 **`1.5×` 排空速率（底限 `24 Mbps`，杜绝 `30M→90M` Wi-Fi AP 尾丢）+ 稳态 `25ms`（`64–288 KiB`）字节上限 + 动态 IDR 余量（`3/4` IDR、`64–192 KiB` 含同帧 FEC 冗余包保护，硬封顶 `512 KiB`）+ 重试 IDR 绝不自毁**；QUIC 直连启用 `15ms`（`48–128 KiB`）编码前队列背压（仅跳过非 IDR 帧，保参考链 100% 完整且不影响 TCP Relay 256 KiB AIMD 降速），`quinn` 内部数据报背压高水位为 `48 KiB`（`250µs` 等待）；UDP 直连采用基于增量丢包的 `DirectBweController`，`ControllerPipeline` 与 `HostPipeline` 配合防乱序误判、IDR 去重与 `ASYNC_DECODE_TOTAL_CAP=4`（排队仍 `<=2`），QUIC 保持 `512 KiB` 发送缓冲并启用无 `ProbeRTT` 断崖的 `RealtimeCc`；
   - **静止画面无损文字锐化（`StillRefine` 全链路：SCK 快照 + Metal 脏矩形叠加层 + 丢包/IDR 退避 + 开关接入）**：零动态损耗门控（活跃推流/输入期间零 NV12→RGBA8 转换），画面与输入静止 ~`500ms` 后由 `HostStillRefineController` 经 `ScreenCaptureKit` 提取脏 Tile QOI 无损分片，通过 `DisplayControlMsg`（`192 KiB/s` 硬上限 + 单片突发上限，接入真实 `transport_tx_loss_rate().max(fec_smoothed_loss())` 丢包门控与 500ms 真实 IDR 退避）发往控制端 `StillRefineReceiver`（每拍 `<=2` 片 / `<=1.5ms` 预算，并在等待关键帧恢复期自动旁路，校验 `stream_epoch` 防倒退），并在 `MetalRenderer` 独立 RGBA8 纹理叠加层无损锐化显示；叠加层采用脏矩形精准追踪（上限 64，溢出退回 256 KiB 带状清零）+ 复用 `zero_buf`/`swizzle_buf`，将 `clear_still_tiles()→apply_still_tile()` 耗时从 `2.54–5.81ms` 降至 `0.01ms` 且零 23.75 MiB 整屏分配；控制端在 S3 画质菜单与 W1 设置中心「常规」均提供 **「静止画面无损文字锐化」** 开关（`AppPrefs.still_refinement_enabled` 按码率阈值默认：目标码率 `< 30 Mbps` 默认开启、`>= 30 Mbps` 默认关闭，用户显式切换写入 `still_refinement_user_override = true` 后不再被码率切换覆盖；支持会中热切换 `SessionHandle::set_still_refinement_enabled` 并在对端不支持时明确提示且不阻断本地偏好保存）；
   - **静屏 IDR 风暴抑制与快速丢包恢复**：距上次发帧 `>= 450ms` 且无发送丢弃增量时抑制 `IdrRequest(WatchdogStall)` 并回发最新已发帧序号的 `IdrAck`，控制端核验无在途残帧、未等关键帧且最新已收尾帧一致时立即闭环 `IdrController`（消除静屏期每 150ms 重试风暴与恢复运动瞬间的多张无谓 IDR，且不触发被控端 Still Refine 误暂停）；`IdrController` `AwaitFrame` 基础等待维持 `120ms -> 300ms -> 600ms` 指数退避，单次丢 IDR 在 ~170ms 内快速自愈；
   - **无阻塞 `StageRect` 缩放、跨 DPI 自适应与主线程零内联渲染析构（`#13`）**：控制端窗口尺寸变更通过 `pending_resize: AtomicU64` 与 `pending_cursor: try_lock()` 消除解码线程持渲染锁造成的会话线程阻塞；`WindowEvent::Resized` 按 `sid` 叶子锁去重 `session://fullscreen-changed`（窗口销毁时清理），`WindowEvent::ScaleFactorChanged` 独立读取实时 `win.scale_factor()` 同步 `drawableSize` 与 `CAMetalLayer.contentsScale` 并派发 `session://scale-factor-changed` 触发前端防抖自愈；全部主线程 `run_on_main_thread` 闭包通过前置 `MainThreadLeaseGuard` 将 `LayerLease` 析构统一卸载至常驻 `"rc-lease-dropper"` 后台线程（macOS 包裹安全 `autoreleasepool`），杜绝 `AsyncPresentWorker::drop` `join()` 阻塞 AppKit RunLoop；独立 `rc-ui-status-sync` 线程承接 500ms UDS IPC / TCC 权限标记轮询与状态栏同步，从可刷新能力存储读取 AV1 硬解探测结果（移除旧版 `OnceLock` 永久锁死），保证 20ms `rc-ui-poller` 永不阻塞；被控端 `rc-client-core` 通过独立 `HostSystemProbeWorker`（`rc-host-sys-probe` 线程）将 `40ms` 光标形状探测（`poll_host_cursor_shape`）与 `250ms` 锁屏/熄屏探测（`is_screen_locked` / `is_display_asleep`）彻底移出视频推流热线程，热线程仅原子读 + `try_lock` 非阻塞消费；
   - **高分 HiDPI `LLRC_MAX_PIXELS` 与主机高分 Deadline 守卫（`rc-encode-vt` + `rc-pipeline`）**：仅对 `fps < 90 && width × height <= 2_600_000`（如 `1080p`/`1920×1200`）开启 `EnableLowLatencyRateControl`；高于 `2.6M px` 的 Retina/3K/4K 流保持 `RealTime = true` / `AllowFrameReordering = false` / `MaxFrameDelayCount = 0` / 无限 GOP 但关闭 `LLRC` 并禁用 `SpatialAdaptiveQPLevel`，同时 `HostPipeline` 对 `> 2.6M px` 通过 `effective_host_target_latency_us` 将单帧编码超时预算由 `22ms` 适度放宽至 `45ms` 防 P95 假超时诱发 IDR 风暴（`<= 2.6M px` 严格维持 `22ms` 红线）。
   - 核心指标遵循 Q1–Q6（默认均衡起始 `60fps`、`auto` 动态码率按分辨率×帧率自适应 `10–36 Mbps` 上限并结合 `MinAllowedFrameQP` 收敛实耗，不对称降升收敛，接收端极小队列避免帧积压）。
2. **非对称编解码协商与画质/帧率实时调控（`codec_choice_v1`）**
   - 能力真实上报与可刷新探针：`rc_encode_vt::supports_hardware_hevc_encode()` 改用可刷新原子快照（支持 `prepare_forced_reprobe()` 重置与手动硬编成功晋升），`MacosMediaProvider` 实现 `codec_evidence_snapshot` / `create_encoder_for_attempt` / `create_decoder_for_attempt`（按 `rc_decode_vt::supports_hardware_decode` 区分 `VerifiedHardware` / `DeclaredHardware` / `Software` / `NoImplementation`，保留真机 `8192×4320` HEVC 与 `4096×4096` H.264 物理上限，**绝不虚报未支持的编码格式**）；硬件编码器初始化失败归类为非阻塞横幅 `codec.encoder_init_failed` 且支持自动回退；
   - 内置**会话级编解码熔断器与手动重试**：自动模式避开历史故障格式，手动选择支持清除历史熔断重新尝试真实硬件初始化并在失败时自动恢复可用画面；
   - 控制中心「画质」子菜单提供：
     - **8 档码率预设**：**自动 `auto`（默认，建连固定以 `14M` 起步不继承旧版存量高额偏好，入流后按实时流像素率经 `recommended_auto_bitrate_bps` 分档动态调整上限：`10M` / `14M` / `16M` / `24M` / `36M`，如 `3024×1964@60` 给 `16M`、`3024×1964@120` 给 `36M` 上限，日常桌面/UFO 借 `MinAllowedFrameQP=24` 自适应收敛在 `1–6 Mbps`）** / 极致 `150M` / 旗舰 `100M` / 臻享 `60M` / 原画 `30M` / 超清 `14M` / 高清 `8M` / **流畅 `4M`**（`4_000_000` bps）；`UiSessionConfig` 透传独立 `prefer_hardware_decode`；
     - **S1 会话状态快照同步与回滚**：`poller.rs` 缓存并经 `session_snapshot` 重放 `DisplayConfig`（含 `client_supports_av1`）、`CodecChoiceState`（权威编解码能力、切换确认态与诚实加速证据）、`NetworkDiagnostics`（低频 NAT/过滤/直连诊断快照，排除出 `last_session_update` 防覆盖且 `Reconnecting` 时清空）、`PrivacyState`、`HostMuteState`、`MouseModeState`、`DisplaysState`、`CursorShapeState`；`session_command` 同步刷新 `active.meta` 与 `last_session_params`（切出/重开 S1 保留静音/剪贴板/码率/分辨率/帧率，重连从 `AppPrefs` 刷新 `fps`/`bitrate_bps`）；启动自动应用失败时正确回滚至 pre-prefs 初始态；
     - **单层动态帧率菜单（`#fps-options-list` + 屏幕原生刷新率徽章）**：移除原二级「更多帧率」悬浮菜单，固定基础 5 档 `30` / `60` / `90` / `120` / `144` 帧；收到被控端上报 `max_fps` 后直接隐藏超出物理上限的档位，若真实刷新率不在基础 5 档中（如 `75`/`165`/`240Hz`）自动追加并按降序展示，且**凡等于屏幕真实刷新率 `max_fps` 的档位（含恰好命中 `60`/`120`/`144Hz`）均贴 `屏幕原生` 徽章**；断连或未上报时复位兜底 5 档；当 `ComputeBweController` 触发自适应降帧/降分/切编解码时在菜单去重提示自适应原因并在分辨率项展示 `流 W×H` 徽标（且绝不将自适应物理降采样尺寸回写至被控 OS 逻辑分辨率，保持默认自动码率上限 `36 Mbps` 不变、`streamConfigVersion` 防异步回滚、1 Hz HUD FPS 单一真源）；手动锁定编码格式时调整帧率或分辨率不再自动覆写用户所选编码；
     - **画质模式偏好（`#codec-pref-seg`，`CodecSelectionPref`）**：支持「**自动均衡**（`auto`） / **办公清晰**（`office_clear`） / **游戏模式**（`ultra_low_latency`）」三档实时切换并持久化；仅控制静帧无损锐化与码率/延迟偏好，**不再干扰编解码器自动优先级**；会话窗口内切换仅按当前 `sid` 生效不误影响其他并发会话；切入「游戏模式」时自动暂停静止画面无损文字锐化（同步在菜单标注「游戏模式已暂停」）；
     - **3 项动态排序视频编码器菜单（无「自动」项）+ 零帧轻量硬编探针 + 硬件能力重检**：移除「自动选择」选项，仅展示 `AV1` / `HEVC (H.265)` / `H.264` 三项，由 Core 严格按 **`AV1 > HEVC > H.264`** 从双端硬编硬解候选中自动选择并直接勾选当前生效编码；不支持被控端硬编或本机硬解的格式置灰禁选并经 `appendChild`（零 `.innerHTML`、跨重排保持焦点）动态沉底按同顺序排列，注明具体原因（`被控端不支持硬编` / `本机不支持硬解` / `双端不支持硬编/硬解`）；当双端均无可用硬件编解码时允许 H.264 软编/软解（≤1080p）兜底，三项全部禁选并在底部展示「当前使用 H.264（软件兼容模式）」；保留「**重新检测硬件能力**」（`trigger_codec_reprobe` + 单飞异步 `ServiceRequest::ReloadHardwareCaps` 通知后台 `rc-host-agent` 非阻塞同步 HEVC/H.264 双槽探针缓存）与网络详情浮层第 3 组诚实加速归属展示。
3. **多显示器、虚拟屏、1:1 原画直出与 Compute BWE 编码算力自适应（`#11` + `v0.2.11` + `v0.2.35`）**
   - 顶栏屏幕 Tab 切换 + 快捷键 **「切换下一个屏幕（`⌥⌘N`）」** + 右键菜单与控制中心屏幕菜单切被控端分辨率：**建连、`SetCodec`、`SetStream(0,0,fps)`、`SwitchDisplay`、`RemoveVirtualDisplay` 全路径绝不调用 `CGDisplaySetDisplayMode` 改写被控端系统显示布局**；全生命周期（握手、空闲监听、切屏、虚拟屏增删、Detached 接管）自动以 `ClientPlatformHooks::display_max_refresh_hz` 封顶 `caps.fps`；撤销 HEVC/AV1 静态 `750M`/`500M` 像素率强缩，默认按 **1:1 物理 `backing` 原画直出**（当平台经 `display_native_resolution(display_id)` 确认帧缓冲处于超采样状态 `backing > native` 时，自动 HiDPI 策略先做方向对齐、保帧缓冲精确宽高比与 `>= logical` 1× 底线的面板原生软封顶，不改动 `session_max_res` / `display_hidpi`、低于原生档绝不反向放大；另保留协商编解码硬尺寸上限 + 16px 对齐及纯 H.264 `>=90fps` 1× 首连保护，`rc-encode-vt` 公开只读 `max_resolution_for(codec)`），并由独立纯状态机 `ComputeBweController` 基于零锁 `HostPipeline::compute_bwe_snapshot()` 在运行期真算力持续过载（排除预热 2s、静屏/低帧率源与网络背压 `d_tx_bp > 0`，3s 防抖）时阶梯降档（`SAFE_FPS_LADDER = [380, 240, 144, 120, 60, 30]` 跳过 `90fps` 守 `max_in_flight=3`、45s 冷却、30min 进程内存记忆上限 32 条、保纵横比非 HiDPI 下限，必要时透明切 H.264）；`Capabilities` / `DisplayConfig` 携带 `max_fps`、`display_width` / `display_height` / `display_hidpi` 及 4 项前向兼容自适应字段（`adaptive_reason` / `requested_width` / `requested_height` / `requested_fps`），使 `#11` 菜单准确高亮 `1512 × 982 (HiDPI) [原生]` 并区分 OS 显示模式与实际流尺寸；`partitionPresetsForMenu(..., 4)` 外层保留最多 **4 档**常用分辨率，其余收起至二级「更多」菜单，切 FPS 时发送 `(0, 0, fps)` 防误切系统模式；支持**会话结束自动恢复原分辨率** `DisplayModeSessionGuard`（回归测试见 `stream_menus_ui.rs` 与 `adaptive_stream_ui.rs`）；
   - **「一键消除黑边」**：按远端当前纵横比智能匹配缩放与自适应窗口比例；
   - **虚拟屏管理**（`list_session_displays` / `switch_session_display` / `create_session_virtual_display` / `remove_session_virtual_display`）：支持在无实体副屏或熄屏无头 Mac 上创建/销毁虚拟显示器；
   - **全屏模式与协商前分辨率门禁（`#13`）**：一键进入/退出原生全屏；Tauri 真实会话下绝不注入 `DEFAULT_MOCK_PRESETS`，协商未完成及连接/切桌/断连期间分辨率菜单展示禁用占位「等待会话协商…」并拦截点击与偏好落盘（兼容晚开 `Hud` 窗口），后端 `SetStreamParams` 同步校验结构合法性（放行纯切帧率 `(0, 0, fps > 0)`，拒绝 `(0, 0, 0)` 与半残维度）。
4. **熄屏唤醒与锁屏远控（Issue #2 + `v0.2.1`）**
   - 远控连接建立时自动检测显示器休眠并触发用户活动断言（`IOPMAssertion`）唤醒亮屏；
   - 锁屏桌面与未登录的登录窗口界面支持无阻塞采集与远程解锁操作，不再被错误挂起卡在静态等待画面。
5. **音频与双向剪贴板**
   - 48 kHz 立体声 IMA-ADPCM 实时音频，内置 **DTX 静音门控**（静音 200ms 后降至 `0 Kbps`）；
   - **音频采集自愈**：当被控端变更屏幕分辨率/拔插显示器导致采集流停机时，`AudioCapture::is_stopped()` 自动触发退避重启恢复（无需重连会话）；
   - **控制中心声音与安全项**：「播放远端声音」开关、「被控端静音运行」开关（`set_session_host_mute`，通过 CoreAudio 默认输出设备属性监听 + 无锁 self-pipe 跟随线程实时静音会话期内新接入/切换的耳机或外放设备，避免远程办公室外放泄露声音）及「远程结束后恢复被控端声音设置」（完整恢复全部已切换过的输出设备）；
   - **双向剪贴板同步**：支持文本实时同步及菜单栏一键启停开关；macOS 后端默认走 `AsyncPasteboardBackend` 进程级单后台工作线程异步 XPC（零阻塞主循环、严守 CB5 回声抑制、CB6 会话前隐私不外发与 1-to-N 单消费者焦点门控；读取支持 `public.utf8-plain-text` → `public.utf16-plain-text` → `public.utf16-external-plain-text` 严格解码回退及单代最多 6 次瞬态 XPC 失败有界重试止损；写入前回滚快照经 `PasteboardGetItemFlavorFlags` 跳过 `kPasteboardFlavorPromised` 延迟承诺 flavor 避免触发 5–10s 通用剪贴板阻塞，写入失败时刷新计数、清除 `last_written` 防重试吞并且绝不打明文日志，前置 `<= 1 MiB` 旧文本快照在 `PasteboardPutItemFlavor` 失败时回滚恢复）；S1 桌面窗/单应用代理窗获焦、兜底焦点归属及首次按下 `Cmd+V`/`Ctrl+V`（过滤长按连发）时经无锁 `sync_clipboard_now()` 唤醒后台工作线程（10ms 最小轮询地板）并触发 `ClipboardChannel` 120ms/5ms 快速轮询窗口，确保 Stream A `ClipboardNotify` 先于 Stream B `KeyV` 发出。
6. **实时网络状态 HUD、动态信号详情浮层与安全盾悬浮窗**
   - 顶部工具栏会话计时器左侧提供 **3 格动态变色信号图标（`#btn-net-signal`）**（按 RTT/丢包实时切绿 3 格 / 黄 2 格 / 红 1 格 / 断连灰态），点击展开 **4 段式网络与媒体详情浮层（`#net-detail-popover`）**：头部展示网络延时，第 1 组展示帧延时 / 帧率 / 带宽占用 / 丢包率，第 2 组展示加密通道（`UDP 局域网直连` / `UDP P2P 直连` / `TCP P2P` / `mTLS 中继`）、被控端 IP 与控制端 IP（**仅直连模式展示，走 `mTLS 中继` 时自动隐藏两行，避免误显本机私网/代理 TUN IP 或拿中继 IP 冒充被控端 IP**）、**本端 NAT（`#net-detail-self-nat`，映射类型 + 顺序对称步长 `Δ±N` + 过滤行为）**、**对端 NAT（`#net-detail-peer-nat`）**、**直连诊断（`#net-detail-direct-diag`，中继回退或直连失败时展示脱敏失败原因摘要并经 `title` 悬停展示完整原因，直连成功时展示最近已完成阶段耗时如 `UDP P2P 180ms` / `TCP P2P 420ms` / `LAN 12ms`）**、客户端版本与系统，第 3 组展示编解码器（`硬编/硬解` 等）、编码模式（`H265`/`H264`/`AV1`）与采集方式（`SCK`）；全量纯 `textContent`（零 `.innerHTML`），浮层隐藏时零内部 DOM 写入，断连/重连自动复位为 `--`；
   - 实时性能 HUD 展示传输通道、实时 FPS、实时码率、RTT、帧耗时、丢包率与当前分辨率/编码档位，可由「更多 → 显示网络状态」切换；HiDPI 逻辑与物理流不一致时拆分为两行（`1512×982 HiDPI` 与 `3024×1964 · HEVC`），非 HiDPI 保持单行（`1920×1080 · HEVC`）；
   - 安全盾按钮弹出：当前加密状态（`mTLS` 是否激活与对端证书 SHA-256 指纹）、防窥状态、静音与自动锁屏状态摘要。

### 5.7 单应用无缝窗口模式（Single-App Window Mode，`v0.2.47` 新增，`v0.2.48–v0.2.51` 迭代加固，`v0.2.52` Plan-A `28pt` 顶栏 / OpenUU+ 交互 / 音频 / 安全与稳定性全面重构）

将远端 macOS 上的单个应用以**本地原生独立窗口与 Dock 图标**形态无缝融入本机桌面（参考致谢 [OpenUU](https://github.com/onekb/OpenUU) MIT License，详见 `THIRD_PARTY_NOTICES.md`）：

1. **P1 居中模态应用选择器、活跃多窗管理栏与跨端多流控制面（`rc-ui/src/window_mode/` + `app-window-picker.js` / `app-window-picker-render.js`）**
   - 在 P1 设备页工具栏提供「应用窗口」入口，点击弹出顶层居中模态窗口（`#p1AppPicker` 独立于 `.p1__stack`，支持遮罩点击/`Escape`/关闭按钮关闭，连接与能力协商未就绪前即刻展示加载态并在 `capabilitiesReceived` 后由后端自动补发 `WindowListAppsReq`）：展示被控端运行中与已安装应用（含多进程/Helper 归属聚合与按批 `<= 8` 图标拉取，目录自动过滤自身 `RabbitControl`、`com.apple.dock`/程序坞、系统输入法与系统 UI 后台进程）、实时未读红点、已打开状态标记、搜索过滤、**活跃多窗管理栏（快速聚焦/切换/关闭已开应用窗口）**、**可折叠的音频模式与虚拟屏隔离设置区**（仅共享应用 / 系统混音 / 静音；物理屏 / 虚拟屏隔离）与「恢复屏外窗口 / 关闭全部应用窗口」；
   - 选择器拆分为逻辑与纯 DOM 渲染模块（`app-window-picker.js` + `app-window-picker-render.js`，零 `.innerHTML` / `.insertAdjacentHTML`），采用事件委托与原地增量 DOM 更新（避免图标回填或列表刷新打断点击/滚动焦点），内置顶部错误横幅（可关闭）与点击打开应用后的即时「打开中」态反馈；通过 `window_mode_set_picker_open` 同步选择器开关状态，关闭最后一个远端应用窗口/代理进程或关闭选择器且无其他工具/全屏会话时自动断开空闲 `tools_only` 无头会话并同步清理宿主机窗口追踪与采集流（杜绝残留「被控中」状态）；
   - 11 个前端 IPC 命令全部首行强检 `require_unlocked()?` + `require_authenticated()?`，写操作与 `mute_host: true` 额外强检 `!watch_only`；网络闪断自动重连后自动重放已开应用与音频/显示偏好；
   - `rc-ui` 保持 `#![deny(unsafe_code)]`，区分**非破坏性 OS 锁屏/休眠写门控冻结**（本机 macOS 锁屏或休眠期间由 `os_lock_observer` 暂停向代理窗口派发写控制，解锁后无缝恢复会话与已开窗口，不误杀代理）与**破坏性 App PIN 应用锁**（触发客户端 PIN 锁屏/登出/被踢/切设备/会后清理/自更新重启时立即安全回收全部代理进程）；独立模式且 `close_to_tray = false` 时存在活跃代理窗口闭主窗仅隐藏不误退（`RunEvent::ExitRequested` + `decide_main_window_close_action` 守卫）。
2. **`--dock-proxy` 独立原生多进程代理、Plan-A `28pt` 外部顶栏与 OpenUU+ 交互增强（`rc-dock-proxy-macos`）**
   - 每个远端应用动态生成有界槽位 `.app` 包装并由 `rc-ui --dock-proxy` 拉起独立原生 AppKit 进程，拥有独立 Dock 图标（合成右下角远控角标与动态未读红点、`8-corner + 4-neighbor BFS` 实时去背景图标）、**原生 `NSApp.mainMenu` 与 Dock 点击重开激活**（`proxy_menu_appkit.rs`）、原生 `Cmd+Tab` 窗口切换与 `kqueue` 父进程存活守卫；
   - **Plan-A `28pt` 零遮挡外部原生风格远控顶栏（`chrome_bar_appkit.rs` + `proxy_window_appkit.rs`）**：取代早期悬浮胶囊，采用紧贴远端内容区外上方的 `28pt` 独立原生风格顶栏与 `1pt` 强调边框，彻底消除对远端标签栏/工具栏的任何遮挡；配备标准原生红黄绿三灯、全宽拖拽移动与双击缩放、`<Title> · <DeviceName>` 标题栏、只读（`watch_only`）徽标、以及一键静音 / 打开主面板 / **显式关闭远端窗口**控制按钮；窗口创建即呈深色可见底色并附带首帧加载提示（首帧到达自动淡出）；
   - **OpenUU+ 交互语义对齐与增强**：
     - **分离本地脱离与远端关闭语义**：点击代理窗本地关闭按钮或 `Cmd+Q` 仅本地脱离代理窗口（保留远端应用运行），而原生 **`Cmd+W` 透传至远端应用**、顶栏「关闭远端窗口」按钮显式关闭对应远端窗口、**`Opt+Cmd+Q`** 显式退出远端应用；
     - **完整键鼠、光标与手势支持**：支持 `flagsChanged:` 修饰键实时追踪与 **`Cmd` 组合键松键可靠释放**（配合 `resolve_key_up_scancode` 零 `RefCell` 重入崩溃）、**远端动态光标形状同步**、**鼠标侧键 `X1`/`X2`** 及**触控板双指捏合缩放**；
     - **原生中文 IME 增强**：`ProxyInteractiveView` 实现原生 `NSTextInputClient`，提供 **IME 预编辑胶囊**并配置 `preferredTextAccessoryPlacement(.invisible)` 抑制系统冗余输入法浮标干扰；
   - **加固型代理 IPC 与无损 64 帧 FIFO 视频快路径（`ipc_security.rs` / `ipc_pre_route.rs` / `ipc_queue.rs` / `window_pipeline.rs`）**：UDS 监听目录与套接字强制 **`0700` 权限**，建连执行 **`getpeereid` UID 校验 + `LOCAL_PEERPID` PID 绑定 + 256-bit 会话令牌认证**；新增有界 `PreRouteBufferTable`（32 流 / 8 帧 / 2 MiB / 2s TTL）缓存先于路由绑定到达的早期首帧 IDR（绑定时在单向叶锁序内先排空再暴露路由，断链时释放 `Coordinator::inner` 后再补发 `WindowRequestIdr { reason: 0 }` 零同线程自死锁）；经 5 字节 UDS 视频快路径接收多流视频帧，采用高优先控制帧队列 + 按 `window_id` 隔离的 **64 帧严格保序无损 FIFO 解码队列**（含首帧前 `early_video` 64 帧缓冲）：队列溢出或单流 `wire_seq` 出现整帧丢包时立刻置 `awaiting_idr` / 标记 `broken_windows` 丢弃残缺后续 P 帧并节流请求 IDR 关键帧，彻底消除竖条拉丝/花屏，绝不阻塞 `ClientSession` 接收线程，由每窗独立 `WindowVideoPipeline`（VideoToolbox 硬解 + 共享 GPU 设备 Metal 呈现；`Normal` 窗维持 `async_present: true`，浮动弹窗/菜单启用独立解码线程同步呈现 `async_present: false` 与 `[80, 160, 320]ms` 条件变量首帧自愈）直出清晰画面；
   - 支持窗口 Resize 节流与纵横比吸附保护、首次创建超限普通窗自动钳制并带 700ms 反弹守卫单次回传 `ResizeWindow` 对齐 1:1 物理像素、子窗/浮动 Popover 坐标钳制与 `spec.resizable` 动态样式、非激活态右键自动激活代理 App、原生菜单提升至 `NSPopUpMenuWindowLevel (101)` 并配置 `FullScreenAuxiliary | MoveToActiveSpace`、`upsert_window_on_main` 新建窗口先注册/定位/显窗再启动视频管线、`RefCell` 重入零 Panic、`setReleasedWhenClosed(false)` + 关窗前置 `setDelegate(None)` 零 Double-Free 与正常 `app.stop(None)` + `applicationWillTerminate:` 幂等收口。
3. **被控端单窗硬件采集、动态单窗编码与静默输入路由（`rc-capture-macos` / `rc-encode-vt` / `rc-input-macos` / `rc-platform-macos`）**
   - **单窗 SCK 采集、真 2× HiDPI 虚拟屏与跨屏缩放重建**：基于 `SCContentFilter(desktopIndependentWindow:)` 独立采集各共享窗口，按屏幕真实物理像素与逻辑点换算 Retina 2× 缩放比（兼容 90°/270° 竖屏旋转显示器）；`CGVirtualDisplay` 声明并激活真 2× HiDPI 虚拟屏模式（`16×40ms` 最长 600ms 有界配置切换 + 1× 回退梯队与诊断日志，`1920×1080` 逻辑 / `3840×2160` 物理 `scale == 2.0`），双 SCK 窗口缓存（`SHAREABLE_CONTENT_CACHE` 与 `sck_cache`）均采用无锁 XPC + `epoch` 防旧回填并在迁移/救窗后 O(1) 零阻塞即时失效；`WindowSckBackend` 监测窗口跨显示器 `backingScaleFactor` 变化并优先触发 `RebuildForScaleChange` 刷新采集分辨率，同时内置 `ScaleSettleState`（每个目标缩放比最多 `[220ms, 650ms]` 有界重试 2 次）自愈 1×→2× 迁窗后首帧仍为 1× 的瞬态竞争（对纯 1× 旧应用零风暴）；配合 `core v0.2.68` `CapMsg::Rebuilt(Resolution)` 边沿码率重算、异步后台 `MigrateAppToVirtualDisplay` 自动迁移冷启动/新建/恢复窗口、`clock_origin_us` 锚定、`tools_only` 窗口流 `SetCodecPref`/`ClientMediaCaps` 即时同步与单流 `wire_seq` 整帧连续性校验，自动识别 `SCWindow::windowLayer() > 0` 全部浮动弹窗（含 `NativeMenu` 原生菜单与 `CustomPopover`）经 `32BGRA` 双趟精确包围盒裁剪透明阴影边距（`ALPHA_SHADOW_TRIM_THRESHOLD = 96`）并持久化上报逻辑点（pt）`content_inset`（无裁剪或回退不透明时主动清零），控制端代理原生菜单同步启用 `8.0pt` 圆角裁切与无父/孤立弹窗自适应缩放；
   - **动态单窗硬编与像素密度感知 QP**：经 `PlatformMediaProvider::create_window_encoder` 显式调用 `VtEncoder::new_for_window`（`dynamic_window_resolution = true`，走独立 `E6_VERIFIED_WINDOW_PROFILES`，全屏 `VtEncoder::new` 零触碰），针对小面积单应用窗口启用纯整数像素密度缩放 `min_allowed_frame_qp_for_stream`（以 `5.5 Mpx` 全屏为基准在 `[base, 4*base]` 等比放宽单窗等效码率下限，显著提升小窗文字与 UI 锐度），收到窗口动态 Resize、跨屏缩放变化或阴影裁剪产生的新尺寸 `CVPixelBuffer` 时有界排空旧在途 token、重建 `CompressionSession` 并强插 IDR；
   - **静默输入路由、全链路悬浮与原生中文 IME**：控制端 `ProxyInteractiveView` 实现原生 `NSTextInputClient`（中文/日文/韩文候选题窗跟随本机焦点并按 UTF-16 分块注入），并完整支持 `mouseEntered:` 首发坐标、`mouseMoved:` 16ms 节流尾帧单槽 `DispatchQueue::main().after` 保底刷新与 `mouseExited:` 无按键按下时发送 `ProxyInputPayload::Sync` 离开提示（同步清零 `ClientTxQueue` 残留 `MouseMove`）；被控端 `MacosWindowInputRouter` 经独立有序后台线程 `rc-win-input-dispatch` 派发（调用线程零 `sleep`、16ms 延迟 `mouseUp` FIFO 队列），物理屏下通过 80ms 窗口快照遮挡门控开放无遮挡悬浮注入（零抬窗）、虚拟屏下跨屏切入一次性 `warp_cursor` 后切平滑 `Moved`，由 `CursorRestoreWorker`（单调 `generation` 代际锁 + 40ms/8pt 物理鼠标接管仲裁）统一管理宿主光标保存与分级延迟归还（悬浮/虚拟屏点击滚轮 3000ms、离窗/关闭悬停窗 120ms、物理屏点击 180ms/滚轮 20ms、弹窗 350ms、断连立即归还），支持 `X1`/`X2` 侧键与触控板捏合缩放注入，且按原始 `vk` 追踪防 `Cmd+Keypad` 先松 `Cmd` 卡键；首次按下 `Cmd+V`/`Ctrl+V`（过滤长按连发）前经 `BeforePasteShortcut` 与代理窗获焦回调无锁触发 `sync_clipboard_now()` 即时唤醒剪贴板同步；
   - **4 态拓扑引擎与物理屏/虚拟屏隔离**：基于 `AXUIElement` 严格四维窗口匹配（不回退 `windows[0]`/`kAXMainWindow`）维护 `Normal` / `Minimized` / `Suppressed` / `OffSpace` 4 态；`topology_monitor` 缓存 `pid_map`（区分主线程超时 `None` 与真实退出 `Some(empty)` 避免误清空归属映射）、新增 `SckMissRetryTracker`（单窗最多 3 次 `force_refresh` + 未对齐抑制 `fast_sig` 提交并挂起 `80ms` 自动复查）与防饥饿 `PollCadenceScheduler`（保留更早截止时间 + 20ms 去重 + `rposition` + 排空已到期突发槽），`close_window_safely` / 屏外救窗 / 实时图标抓取全部异步卸载至单并发后台线程零阻塞媒体主循环；支持物理屏就地共享或虚拟屏隔离迁移（断连自动将窗口安全救回主屏）；`rc-host-agent` 在 `LoginWindow` 显式调用 `host.set_window_mode_allowed(false)` 强禁窗口模式，仅在 `Aqua` 桌面启用。
4. **统一 S1/选择器/代理音频与 CoreAudio Process Tap + SCK 双后端单应用音频（`rc-audio-macos/src/app_capture/`，`AUDIO-P0-1` 修复）**
   - 修复 `AUDIO-P0-1` 音频启停与静音状态分裂问题，统一 S1 全屏会话、应用窗口选择器与 `--dock-proxy` 顶栏静音控制为单一权威音频状态源；
   - macOS 14.2+ 优先启用 CoreAudio Process Tap 精准捕获被共享应用音频进程（实时 `io_block` 严格零 CoreAudio HAL 调用、零阻塞锁 Seqlock `AtomicAsbdSnapshot` + 仅 `try_lock` 固定容量环形缓冲零堆分配，`ActiveTap::drop` 严格按先停 IOProc → 毁 AggregateDevice → 毁 ProcessTap 顺序防 ABBA 死锁）；
   - `AllZeroFallbackSentinel` 仅在从未收到非零音频且连续静音超时触发，并经 `AsyncFallbackSlot` 由后台线程 `rc-audio-sck-fallback` 异步平滑回退至 SCK 应用音频捕获（绝不阻塞媒体主循环，也绝不擅自调用 `macos_host_mute`）。
5. **未读红点、系统通知直达与双向文件拖放（含文件拖入覆盖层与可取消 0ms 流式拖出 HUD）**
   - 被控端经 Accessibility 异步轮询 Dock 未读角标与通知中心横幅推送至控制端：代理进程实时合成 Dock 红点并通过 `UNUserNotificationCenter` 投递本地通知，点击通知直接激活并聚焦对应远端应用窗口；
   - **双向文件拖放（`drop_overlay_appkit.rs` + `drag_drop_appkit.rs`）**：本地文件拖入代理窗时实时渲染**文件拖入高亮视觉覆盖层**，由被控端 `deliver_dropped_file_to_window` 校验源与接收目录非符号链接、以 `OpenOptions::create_new(true)` + `O_NOFOLLOW` 原子复制落盘（绝不静默覆盖）并经 `/usr/bin/open -b <bid> --` 投递；远端窗口拖出仅在远端左键拖拽受控窗口时读取拖放板（严防宿主机本地拖拽隐私外泄），经控制端 `NSFilePromiseProvider` 实现 0ms 占位即放与后台流式落盘（全入口 `sanitize_drop_filename` 阻断路径穿越，配备非激活**可取消拖出进度 HUD** 及取消/失败安全清理）。
6. **应用窗口界面的安全盾控制、本人自控桌面密码解锁与 2× 虚拟屏清晰度引导（`window_mode/{security,commands,events}.rs` + `app-window-picker-{security,render,}.js` + `chrome_bar_appkit.rs` + `lock_screen_unlock.rs`）**
   - **全端统一安全盾与单一真源同步**：应用选择器顶栏与每个独立 `--dock-proxy` 28pt 顶栏均提供与远程桌面（S1）完全一致的 **32×32 纯图标安全盾按钮 + 6px 状态点**（按防窥/自动锁屏状态切换绿色已保护/青色自动锁屏/琥珀色需关注三态，配备完整 Lucide `#i-shield`/`#i-lock`/`#i-volume-x`/`#i-image` 图标与 `--privacy-preset-1..6` 主题 token）及双层玻璃拟态安全浮层/原生 `NSMenu`（折行右对齐防裁切、锁屏自动关闭），支持一键切换防窥模式（`关闭`/`隐私屏保` 含 6 预设与自定义图片上传压缩/`黑屏防窥`）、被控静音、断开后自动锁屏、立即锁定被控端屏幕与查看 mTLS 1.3 加密状态；通过 `sync_security_state_everywhere` 与 `session://lock-on-exit-pref` 实时同步全屏窗、应用选择器与全部代理窗口，杜绝多窗状态漂移；
   - **策略 2 自动清晰显示方案、首屏切换与按设备持久化**：应用选择器首屏控制栏直接内置「物理屏 / 虚拟屏 2×」分段开关（原折叠面板精简为「音频设置」单一真源；「移回主屏」仅在虚拟屏已有打开/打开中应用时显示），并在能力帧未就绪、报错或宿主机明确不支持/未就绪虚拟屏（`supports_window_virtual_display == Some(false)`，如未装 Parsec VDD 驱动的 Windows）时自动隐藏分段开关且后端原子拦截，同时在首屏控制栏展示克制的「仅物理屏」只读状态徽标（点击弹出安装 Parsec VDD 驱动与点击「刷新列表」的轻量引导 notice，不重复弹 toast；一旦被控端装好驱动并会话内动态推送 `Some(true)`，自动清除引导横幅并即时恢复分段开关；同 `(sid, handle_gen)` 通过 `auto_list_apps_requested_for_gen` 防二次 `Capabilities` 刷新触发冗余/乒乓拉取）；对未按设备显式配置的被控端，满足 `supports_window_virtual_display == Some(true)` 且 `SessionUpdate::DisplayConfig.display_hidpi == Some(false)`（如 1× Mac mini）时自动启用 2× HiDPI 虚拟屏（不落盘、换 2× 屏自动回物理屏，并在首屏 tooltip 提示 `display_scheme_auto`），而 2× Retina 主机默认保留物理屏；关闭最后一个受控应用时自动救回物理屏并 100ms 非阻塞销毁空闲虚拟屏；用户手动切换后按 `device_key` 原子持久化至 `AppPrefs.device_window_display_schemes`（`rescue_to_main` 与 `VirtualDisplayError` 仅做本会话运行时回退并抑制同会话自动重切，绝不覆写已保存偏好）；若用户手动切回物理屏（或老版 `None` 宿主）且对端仍为 1×，前置展示可关闭的 1× 清晰度引导横幅；
   - **本人自控直输密码解锁锁屏（覆盖 macOS Aqua 与 Windows `Winlogon`）**：当被控端锁屏且当前为本人账号自控（`OwnerTicket`、`!watch_only`）且非登录前界面（`LoginWindow` / Windows `--prelogin`）时，应用选择器隐藏普通控制栏并居中内联展示单主按钮桌面解锁卡片（支持系统密码直输与 `#i-eye`/`#i-eye-off` 显示切换、记住密码到本机 Keychain 与一键解锁、以及默认跟随已保存防窥偏好的「解锁后立即开启隐私屏保/黑屏防窥」勾选框），代理窗口状态横幅同步展示「输入密码解锁」快捷胶囊直达主窗解锁卡片（密码严禁经 UDS 传递）；远程桌面窗口（`session.html`）亦同步在画面顶部展示非遮挡「被控端已锁屏 · 输入密码解锁」快捷提示条（不拦截底层锁屏画面交互且可收起）并在左上角 S2 安全盾气泡内嵌同款本人自控桌面解锁表单（含 `#i-eye`/`#i-eye-off` 显示切换、解锁后防窥联动、记住密码与钥匙串一键解锁），且在便携模式无服务导致锁屏采集挂起时明确区分锁屏挂起与显示器熄屏唤醒提示；非本人协助、登录前界面或被控端无锁屏输入权限（macOS 未授辅助功能 / Windows 便携模式未装后台服务）时严格 fail-closed 并以跨平台准确文案引导进入完整桌面。

---

## 六、输入、外设、安全防窥与权限门控

1. **高精度鼠标、连续平滑滚轮与三种光标模式**
   - 按 `aspect-fit` 视口做归一化亚像素坐标映射；前端 `session.js` 缓存 `stage` 尺寸并做 `pointermove` 前沿 0ms + 4ms rAF 合批（按钮/键盘事件前强制 flush），后端 `send_input_event` 通过原子门禁镜像与独立 `ActiveInputTarget`、`SessionInputHandle` 彻底解耦 `session`/`prefs`/`server`/`auth` 与滚轮状态锁，配合 `BoundedInputQueue` 空转非空唤醒传输与 `InputBatcher` 高频（1 kHz）合批实现零卡顿直通注入；
   - **像素级连续平滑滚轮与向后兼容回退**：`session.js` 透传 `delta_mode`（`0=像素`/`1=行`/`2=页`）并在 rAF/6ms 微批中前沿 0ms 放行合并；`rc-client-core::WheelAccumulator` 跨事件累积亚像素/亚行余数，当被控端通过 `HostFlags::SUPPORTS_PIXEL_SCROLL` 协商支持时发送 `InputEvent::MouseWheelPixel`（`rc-input-macos` 通过 `ScrollEventUnit::PIXEL` + `kCGScrollWheelEventIsContinuous = 1` 注入），连接旧版被控端或收到 `delta_mode = 1/2` 时自动无损累积并回退至 `MouseWheel` 行单位；
   - **三种鼠标模式（对齐 UU 远控语义 + `SessionUpdate::CursorShapeState`）**：
     - `智能鼠标（smart，默认）`：被控端隐藏视频流内鼠标并经 `poll_host_cursor_shape`（优先探测 `NSCursor` 图像/热点/逻辑尺寸 `NSImage.size`，经 `kCGInterpolationHigh` 将 Retina/多倍 Rep 归一化为精确 `2×`（`scale_pct = 200`）或 `1×`（`scale_pct = 100`）直通 BGRA8 并纳入 FNV-1a `shape_id`，不因已弃用 `CGCursorIsVisible() == 0` 隐藏有效非透明光标）下发 `CursorShapeState { visible, has_custom_shape, shape_id, width, height, hotspot_x, hotspot_y, scale_pct, rgba_b64 }`；控制端关闭 Metal 光标合成，改由 WindowServer CSS/DOM 硬件光标层按 `shape_id:scale_pct` 经 `Image` 预加载（`naturalWidth > 0`）后缓存渲染 PNG 异形指针：对精确 `2×` 且 `<= 128px` 光标（含 Terminal.app `18×36` I-Beam，逻辑 `9×18 pt`）输出 `-webkit-image-set(url(1x) 1x, url(2x) 2x) hx hy, url(1x) hx hy, auto` 兼顾 Retina 锐度与准确逻辑尺寸，对显式 `scale_pct != 200` 按真实缩放比换算，对旧被控端 `scale_pct == 0` 向后兼容 `>36px` 启发式；`visible = false`、全透明位图（`alpha == 0`）、无自定义形状或观看模式下均安全回退系统本地默认光标（仅 `remote` 模式隐藏本地 DOM 光标）；新建会话窗自动置前聚焦（`set_focus`），`Metal` 挂载/摘除同步调用 `invalidateCursorRectsForView:`，并在舞台 `pointerenter`、窗口 `focus` 及首次悬停/移动（`pointermove`/`mouseover`）时经 `requestAnimationFrame`（带单调 `cursorRefreshSeq` 守卫）异步翻转刷新光标，无需先点击即可即时显示；
     - `使用被控端鼠标（remote）`：被控端保留画面内鼠标，隐藏主控端本地 DOM 光标（`is-remote-cursor`），适合全屏游戏等 3D 指针锁定场景；
     - `使用主控端鼠标（local）`：被控端隐藏鼠标，主控端始终显示本地系统 DOM 指针，不受远端 `CursorShapeState` 隐藏提示影响。
2. **键盘与快捷键映射**
   - 无粘滞修饰键与全链路防卡键注入（精确区分 8 槽位左右 `Shift`/`Option`/`Control`/`Command`，控制端在 `state/held_input.rs` 叶锁内将 DOM 与 `SystemShortcutTap` 原生按键线性化记账并在失焦/销毁/多会话切焦/切只读/锁屏/断开前先释放，前端 `session-input.js` 补全错过 `⌘` 按下边沿的组合键释放，被控端 `CgPoster` 在 `Detached`/刷新/停机/Drop 自动释放全部按住的鼠标键、普通键与修饰键）；
   - **跨平台 CapsLock 边沿脉冲统一与锁定态自动同步（`core#54`）**：全屏桌面（`session-input.js` + `CgCapture`）与单应用 Dock 代理（`rc-dock-proxy-macos`）均对 macOS 中文输入法短按噪声去重并统一输出 `[Key(0x3A, true), Key(0x3A, false)]` 边沿翻转脉冲；被控端经 `IOHIDSystem` (`IokitCapsLockBackend`) 翻转硬件态并在全屏 Private `CGEventSource` 与单应用 `CGEventPostToPid` 路径自动叠加 `AlphaShift`（锁屏密码注入强制隔离为 `AlphaShift=0`，`Drop` 不改动宿主机 CapsLock）；建连/重连/媒体恢复（非纯工具无头）、S1 窗口获焦、Dock 代理窗获焦及退出 `watch_only` 时通过控制面 `SetLockState`/`HostLockState` 自动对齐远端大写状态；
   - 支持**「发送系统快捷键到被控端」**开关 + 自定义例外配置弹窗（覆盖 `⌘Tab`/`⇧⌘Tab`、`⌘Space`、`⌘\``/`⇧⌘\``、`⌘W`、`⌘Q`、`⌘H`/`⌥⌘H`、`⌘M`、`⇧⌘3/4/5`、`⌥⌘Esc`、`⌃↑/↓/←/→` 及变体例外继承；S1 弹窗/菜单/输入框期间经 `set_session_shortcut_tap_suspended` 自动释放并暂停拦截）；
   - 控制中心**常用系统组合键一键发送**（Promise 严格串行保序发送）：`Spotlight (⌘Space)`、`切换应用 (⌘Tab)`、`强制退出应用 (⌥⌘Esc)`、`截屏 (⇧⌘3)`、`锁定屏幕 (⌃⌘Q)`。
3. **会话级安全与被控端防窥模式**
   - **观看模式（`set_session_watch_only`，严格硬化）**：控制端只看不注入输入；活动会话处于 `watch_only` 时，后端明确拒绝 `set_session_privacy_mode`、`set_session_host_mute`、`set_session_peripherals` 与 `LockRemoteScreen`（返回 `Err` 供前端回滚而不污染 `prefs`），且断开观看会话时绝不触发 `lock_on_exit` 锁定被控端屏幕；
   - **立即锁定被控端屏幕（`⌃⌘Q`）** 与 **远程结束后自动锁屏**；
   - **被控端防窥模式（`set_session_privacy_mode`）**：支持 `不启用` / `隐私屏保`（可上传、裁剪预览自定义图片 `get_privacy_custom_image` / `save_privacy_custom_image`）/ `黑屏防窥`；
   - **会话内加密连接 (mTLS 1.3) 强制只读状态**（全路径强制开启不可关闭；保留 `set_session_mtls_mode` IPC 签名兼容 Tauri ACL，传入 `enabled = false` 返回 `validation.invalid_input` 结构化错误）。
4. **双维度权限与工具通道硬闸门（#6 + `v0.2.1`）**
   - **连接权限分层**：`allow_remote_control`（是否允许作为被控端出现在对方「我的设备」及被远控）与 `allow_remote_assist`（是否允许他人在 P2 协助连接）完全解耦；
   - **被控端工具通道强制鉴权**：
     - 同账号免密自控（`authenticated_owner()`）豁免受限；
     - 访客协助（Guest）：**默认禁止远程终端（`allow_terminal = false`）** 与端口映射策略门控；**文件互传权限由设置项「被远程协助时允许文件互传（`allow_assist_file_transfer`）」热控制**，运行期关闭即刻中止在途传输、清理 `.rcpart` 临时文件并通知控制端灰化 W2 入口与弹出 `tool.forbidden`。

---

## 七、三大独立工具窗口与纯工具无头模式（W2 / W3 / W4）

### 7.0 纯工具无头模式（Tools-Only）与热升级
- 从设备卡片直接打开 W2 / W3 / W4 时，采用 `tools_only = true`（或发 `SetMediaPaused(true)`），**不启动屏幕采集与视频编解码管线**，秒开工具窗并支持毫秒级低开销通道通信；
- 纯工具期间可点击「进入桌面 →」调用 `upgrade_to_desktop` **原地平滑拉起 S1 视频流**，工具窗口不断连；反之关闭 S1 窗口但保留任意工具窗口时，自动发 `SetMediaPaused(true)` 停视频保工具存活。

### 7.1 W2 文件传输（13 个 Tauri 命令 + `file://event`）
- **双栏浏览**：本机（`file_list_local` / `file_mkdir_local` / `file_rename_local` / `file_delete_local`）与远端（`file_list_remote` / `file_mkdir_remote` / `file_rename_remote` / `file_delete_remote`）对称浏览与目录管理；纯 CSS `text-overflow: ellipsis` 零强制布局，同目录刷新/排序/工具栏切换保留已勾选项与滚动位置，批量完成/删除 `150ms` 防抖刷新且不打断在途目录导航，远端新建目录采用 FIFO + basename 匹配定时器队列；
- **双向并发传输与同名冲突确认（`#12`）**：支持多选全选、批量上传（`file_upload`，可选 `conflictPolicy: "fail" | "overwrite" | "auto_rename"`，默认 `fail` 防静默覆盖）、下载（`file_download`，同支持 `conflictPolicy`）、单任务取消（`file_cancel`）、清理已完成（`file_clear_finished`）与移除记录（`file_remove_transfer`）；`transfer-conflict.js` 统一处理同步下载冲突与异步上传/落盘 TOCTOU 乱序冲突弹窗（「跳过 / 自动重命名 / 覆盖」+ 同批「应用到其余」且严格保持 `tool.forbidden` 优先）；`session_poller::coalesce_file_events` 合并同 tick 冗余活跃进度，前端按 ID `rAF` 增量原地修补进度条、终态文件名与方向标签，消除洪水重绘与取消按钮点丢；
- **存储增强**：支持在 W1 设置接收目录（`pick_transfer_storage_dir` / `open_transfer_storage_dir`）；实时受 `ToolPermissions.allow_file_transfer` 门控。

### 7.2 W3 远程终端（18 个 Tauri 命令 + `terminal://event`）
- **浅色会话列表首屏与状态横幅修复（`v0.2.3`）**：展示当前活跃 PTY 会话与历史列表，`...` 溢出菜单支持**「重命名（`terminal_rename`）」**与**「终止会话（`terminal_close`）」**；准确区分初始连接中（「连接中…」/「正在检查远控连接状态…」）与真实断连提示，统一由 `.tm-mgr-banner` CSS 类渲染且严禁 `.innerHTML` / `.insertAdjacentHTML` 与内联 `style.display`；
- **多会话后台保活与高可靠输入通道（`#10` 加固）**：同会话最多同时保活 `8` 个后台 PTY，断线重附着（`terminal_attach`）自动回放最近 **`256 KiB` 滚动输出**，`xterm.js` 渲染并严禁 `.innerHTML`；支持脱离保留后台（`terminal_detach`）、新建（`terminal_open`）、输入（`terminal_input`，同时支持 UTF-8 `data` 与 Base64 原始字节 `data_b64` 保真 `xterm.onBinary` `0x80–0xFF` 字节序列，前端按 `16 KiB` UTF-8 安全切片 + 每终端串行 FIFO 队列 + `QueueFull` 退避重试与 Toast 错误回显，配合被控端 `4 MiB` 按需增长 PTY 待写队列完整承载 ≥1 MiB 大段粘贴落盘）与窗口大小同步（`terminal_resize`）；
- **字体体验同步与持久化（`v0.2.3` 增强）**：支持读取并 `@font-face` 加载本机字体字节流（`terminal_list_local_fonts` / `terminal_get_local_font_bytes`）与拉取/磁盘缓存远端字体（`terminal_list_remote_fonts` / `terminal_fetch_remote_font` / `terminal_get_remote_font_bytes`），通过 `terminal_set_font_prefs` + 前端 `localStorage`（`rc.terminal.fontPrefs.v1`）双重持久化本机/远端字体选择与字号（`10..=28`）并支持一键恢复默认，支持等宽过滤与字号调节；
- **按 `user_id` 持久化归属者终端**：同一登录用户重连自动认领已有终端会话，与访客隔离；
- **锁屏状态系统口令验证解锁（`v0.2.1` 新增）**：
  - 当被控端处于锁屏或 `LoginWindow` 时打开终端，先通过 `terminal_get_lock_state` 获知锁定态与系统用户名，弹出「验证系统密码」门禁（`terminal_unlock` 经 `verify_system_password` 真实验证 OS 口令，内置错误重试退避冷却）；
  - 支持勾选「记住此设备系统密码」加密存入本机系统钥匙串（`rc-ui/src/keychain.rs`），下次自动解锁（`terminal_try_auto_unlock`）并支持一键清除（`terminal_clear_saved_password`）。

### 7.3 W4 端口映射（5 个 Tauri 命令 + `portmap://update`）
- 列表管理、新建/编辑表单校验（`validate_map_form`）、增删与热启停（`portmap_list` / `portmap_add` / `portmap_toggle` / `portmap_delete`）；
- 映射规则本地持久化，并在远控或纯工具重连成功后按会话自动恢复生效（`portmaps_restored`）。

---

## 八、统一错误回显规范（`rabbitcontrol-spec v1.0.2`）

1. **统一结构化模型 `UiError`（10 个 camelCase 字段）**：
   `code` / `title` / `message` / `suggestion` / `severity`（`info|warning|error|critical`） / `presentation`（`inline|toast|banner|modal`） / `action` / `retryable` / `status?` / `detail?`。
2. **目录与平台覆写**：所有 REST、信令、中继、工具、代理、WoL、硬件编码器初始化与本地系统权限错误统一走 `rabbitcontrol-spec v1.0.2`（**119 错误码 / 132 线协议别名**，含 `#8` 新增 `signal.target_in_session` / `session.preempted` 与 `macos#22` 新增 `codec.encoder_init_failed`），各端不得再维护分散硬编码错误文案表；各端自带 `ErrorPlatform` 专属提示（如 macOS VideoToolbox / TCC、Windows DXGI-UAC / 硬编驱动、iOS Keychain、Android MediaCodec / MediaProjection）。
3. **四级无 XSS 渲染器（`error-display.js`）**：按 `presentation` 自动路由至表单行内提示（`inline`）、浮层轻提示（`toast`）、顶部告警横幅（`banner`）或阻塞模态弹窗（`modal`，自带焦点捕获并在 S1 会话窗口弹窗期间暂停远程键鼠输入防穿透）。

---

## 九、自更新、远程升级被控端、版本诊断与后台服务

**本地基准与手动工具（2026-12-13）**。`rc-render-macos/tests/curtain.rs` 与 `bench_target.rs` 在 nextest 的 `--list --format terse` 及其末尾带 `--ignored` 的枚举下直接结束，避免测试发现阶段弹出全屏窗口。其他参数照常解析。手工运行仍须显式选择场景并预留独占时间，涉及授权的真机命令由 `scripts/macos-dev-run.sh` 启动。采集侧只调整诊断日志条件的等价写法。默认测试和 `bench-metrics` 测试均不替代真机验收。

1. **本机应用自更新与镜像加速**
   - `check_for_updates` / `get_cached_release` / `get_update_mirror_url` / `save_update_mirror_url` / `start_self_update` / `cancel_self_update` / `restart_app_for_update`；
   - 支持 HTTPS 更新镜像前缀（`fetch_latest_release` 同步支持镜像优先并在镜像异常或返回非 JSON HTML 时自动回退直连 GitHub）、遵循代理配置、下载进度实时事件（`updater://progress`）、**防降级 SemVer 校验 + `SHA256SUMS` 校验 + 代码签名/证书钉扎复核 + 守护进程提权原子替换**；守护进程 120s IPC 安装超时后通过 `GetInstallUpdateStatus` 进入最长 `60s` 状态对账（避免前后台状态分叉与重复安装），新旧 `.app` 替换且回滚均失败时保留 `.bak` 备份目录并透出完整路径供人工恢复；
   - 启动期通过 `OnceLock` 固定缓存自身可执行文件 SHA-256 与版本快照（`AppVersionInfo` / `resolve_current_app_version`），`ServiceResponse::Pong` 返回 `binary_sha256` 与 `app_version`；`gui.sock` 的 `Ping` 与 `OpenMainGui` 零主线程事件循环阻塞，单实例守卫启动比对 `gui.sock` 指纹，发现旧版且空闲时下发 `ExitForUpgradeTakeover` 令旧前台直接退场（不二次拉起新进程）并平滑接管。
   - 主窗口静默更新检查采用 **10 分钟成功 TTL + 60 秒失败重试退避** 缓存（`runSilentUpdateCheckIfStale`），并在窗口回前台时按冷却节流刷新；检测到**本机程序**存在新版本时（仅比对本机 `get_app_info().version`，严格与被控端版本隔离），在主窗口顶部栏右上角胶囊左侧点亮独立绿色向上箭头圆形按钮（`#btnLocalAppUpdate`），点击直接弹出本机升级弹窗（`openUpdateDialog`）；
   - **安全 Markdown 更新说明渲染（`markdown.js` / `markdown.css`）**：主窗口本地「发现新版本」（`overlay.js`）、主窗口无头「远程升级被控端」（`app.js`）与 S1 会话「升级被控端」（`session.html` + `session.js`）三处更新弹窗的 Release Notes 统一通过 `RCMarkdown.renderTo` 纯 DOM 构建渲染（支持 ATX 标题、粗体、行内与围栏代码块、单层嵌套有序/无序列表与严格 `https:` 外链），零 `.innerHTML`/`.insertAdjacentHTML`，`<script>`/`javascript:` 等危险标签与 URL 均退化为纯文本。
2. **远程升级同账号被控端（Owner-Only，含 `v0.2.3` 主窗自动收口与 `#2` 残留旧前台收口）**
   - S1 顶栏、「控制中心 → 更多 → 升级被控端」及主窗口设备卡片在检测到对端版本落后时亮起「升级被控端」（`get_session_host_version` / `trigger_remote_update` / `cancel_remote_update`），支持仅同账号归属者触发，弱网下可由控制端直接通过工具通道中转推送安装包分片；已修复 `session.js` 点击「控制中心 → 更多 → 升级被控端」误调不存在函数 `closeAllPopovers()` 导致的无响应 bug（改用 `closePopover()`）、补充 `refreshLatestReleaseForModal()`（优先 `getCachedRelease`，缺失时 `checkForUpdates` 回退补齐发布说明 `notes`）并允许仅凭 `targetVersion` 展示确认弹窗与发起升级（回归测试见 `remote_update_ui.rs`）；
   - 主窗口远程升级弹窗完善了重启后版本与在线态轮询（`restarting` / `restarting_timeout` 手动复查 + `isVersionAtLeast` 判定），修复 `succeeded` 阶段早退自锁并在成功后忽略迟到进度事件，升级达标上线后自动清理定时器、刷新设备版本号与在线状态并完成弹窗收口；S1 远程更新弹窗点击取消严格等待 `Bridge.cancelRemoteUpdate()` Promise 返回并带代际/在途守卫，取消失败时内联报错且不乐观复位；
   - **跨平台支持 Windows 被控端远程检查与静默升级（`v0.2.69`）**：后端引入 `UpdateTargetPlatform(Macos | Windows)` 按平台隔离 `AppState::latest_releases` 缓存、`check_for_updates(target_os)` / `get_cached_release(target_os)` 与 `select_asset_for_platform`（Windows 仅匹配 x64 `.exe` 安装程序，绝不回退 `.zip`，ARM64 缺包时 fail-closed）；主窗（`latestReleasesByOs` + 设备列表右键「检查并更新此设备」+ P1 标题栏按设备系统展示版本号 + 存在 Windows 设备时独立节流静默检查）与 S1 会话窗（`releaseOs` + `releaseLookupGen` 强匹配，杜绝 macOS/Windows 版本互相污染，且升级重启阶段将 `SessionSwitching` 重连窗口扩展至 ~96s 适配 Windows 安装耗时）全链协同 `rabbitcontrol-win v0.2.20`；非桌面端（Android/iOS/Linux）保持屏蔽。
   - 远端无头升级重启阶段同步探测 `gui.sock` 并按指纹下发 `RestartForUpgrade`（`is_busy` 与 `is_main_visible` 仅在此分支按需延迟查询）：空闲且主窗可见时重启至新版、隐藏托盘时静默退出、存在活跃出站会话或工具窗口时拒绝强杀并向前端推送 `app://update-restart-required` 横幅/Toast（附「立即重启」操作）。
3. **版本与构建元数据透出（#8-1 / `#3` 前后台双端运行版本）**
   - `get_app_info` 统一暴露 `CoreBuildInfo`（`coreVersion`、`gitCommit`、`buildTimestamp`、`sessionProtocolVersion`、`punchVersion`、`beaconVersion`、`abiVersion`）以及系统服务实际运行版本字段（`serviceInstalled`、`daemonRunning`、`daemonVersion`、`daemonOutdated`、`agentRunning`、`agentVersion`、`agentOutdated`）；`ServiceStatusReport` 通过 `daemon.sock` / `agent.sock` 的 `Pong.app_version` 如实上报后台版本（旧版本进程缺失 `app_version` 时保持 `None` 不误填新版号）；「关于」弹窗（`overlay.js::openAbout`）与「复制版本信息」同步展示前台 GUI、后台 `rc-daemon` 与 `rc-host-agent` 实际运行版本、未安装/未运行状态及版本不一致/旧进程「需重启更新」提示。
4. **系统后台服务、多窗口生命周期与 Dock 隐身收口（macOS 系统服务 / Windows Service 对标）**
   - `get_service_status` / `install_system_service` / `uninstall_system_service` / `quit_app_completely`；
   - 自动探测 FileVault 全盘加密状态并给出提示（冷重启磁盘解锁后免登录即可被控）；检测到磁盘可执行文件 SHA-256 升级后触发 `RestartForUpgrade` 平滑重启接管；`LaunchDaemon` 与 `LaunchAgent` plist（运行时生成及打包模板）均显式配置 `ThrottleInterval = 10`、`SoftResourceLimits.NumberOfFiles = 4096` 与 `HardResourceLimits.NumberOfFiles = 8192` 及绑定用户 `RC_SERVICE_OWNER_UID`，安装/卸载经随机 `0700` 暂存与 `/usr/bin/osascript -` stdin 提权，安装先 `bootout` 再轮换 `ipc.secret` 并全深度收敛 `U:wheel 0700/0600` 与 `root:wheel 0700` `/Library/Logs/RabbitControl`，卸载彻底清理系统目录与日志残留，`query_service_status` 自动提示旧版 plist 权限/日志配置升级；
   - **主/子窗口收口与 Dock 状态协同**：`main.rs` 统一由 `decide_main_window_close_action`、`decide_child_window_destroyed_action`、`decide_reopen_action` 与 `finalize_after_child_window_destroyed` 驱动，区分会话/工具窗（`SESSION_AND_TOOL_LABELS`）与辅助子窗（`AUXILIARY_WINDOW_LABELS` 含 `"settings"`）；主窗关闭到托盘后，待最后一扇辅助或会话子窗销毁（`!has_any_open_child_window`）时独立模式切为 `ActivationPolicy::Accessory` 彻底隐去 Dock 图标，代理模式调用 `QuitForeground` 仅退出前台进程并保留 `rc-host-agent` 顶部状态栏图标（可通过菜单栏查看控制端与断开所有远控）；点击 Dock / `Reopen` 自动恢复 `Regular` 与主窗显示；`quit_app_completely`、应用锁 `lock_client` 与 `complete_uninstall_to_standalone_with` 通过 `close_all_child_windows` 统一收口清理全部子窗。

---

## 十、设置中心（W1）全项清单

| 分栏 | 设置项 | 存储与生效机制 |
|---|---|---|
| **常规** | 开机自启动（`#opt-autostart`） | `AppPrefs.autostart` + 用户级 `~/Library/LaunchAgents/com.rabbitcontrol.autostart.plist`（零提权 `plutil`/`launchctl`，安装系统服务时自动说明共存语义） |
| **常规** | 让这台 Mac 保持唤醒状态（`#opt-awake`：永不 / `10m` / `30m` / `1h`） | `AppPrefs.keep_awake_mode` + `KeepAwakeManager`（零 `unsafe` 托管 `/usr/bin/caffeinate -i -t <secs> -w <pid>`，`rc-ui` 独立模式与 `rc-host-agent` Aqua 会话协同生效，退出或切回 `never` 自动回收） |
| **常规** | 默认画质模式（`#opt-codec-pref-seg`：自动均衡 / 办公清晰 / 游戏模式） | `AppPrefs.codec_selection_pref` + `save_codec_selection_pref`（与 S3 画质菜单双向同步，游戏模式自动暂停静帧锐化） |
| **常规** | 静止画面无损文字锐化（`#opt-still-refinement`） | `AppPrefs.still_refinement_enabled` + `still_refinement_user_override`（`< 30 Mbps` 默认开、`>= 30 Mbps` 默认关；显式切换时 W1 设置与 S3 画质菜单双向同步并广播全会话，码率自动联动仅单会话生效并回刷 W1 设置页；会中实时 `SessionHandle::set_still_refinement_enabled`） |
| **常规** | 关闭窗口时（隐藏到菜单栏 / 退出程序） | `AppPrefs.close_to_tray`（独立模式隐藏主窗并切 `Accessory` 隐去 Dock 图标，启用后台服务时锁定为仅留 `rc-host-agent` 菜单栏图标；若仍有活跃会话/工具窗则延后收口） |
| **常规** | 允许通过远程开机启动（WoL） | `AppPrefs.allow_wol`（实时开关主网卡 MAC 采集与上报） |
| **常规** | 系统级后台被控服务（安装 / 卸载 / 启动后台服务 / 状态 / FileVault 说明） | `launchd` Daemon/Agent + 菜单栏/设置页整体退出（经 `gui.sock` 联动前台退出）+ 重开自动唤醒与 `wake_system_services` 兜底 |
| **常规** | 移动设备传输文件存储路径（修改路径 / 打开文件夹） | `AppPrefs.file_transfer_dir`（热同步至主机引擎，含防穿越校验） |
| **常规** | 诊断与日志：调试日志输出（`#opt-debug-log`）与打开日志目录（`#btn-open-debug-log-dir`） | `AppPrefs.debug_log_enabled`（默认关闭，零热路径开销；支持 `RC_DEBUG_LOG=1` 覆写），热同步 `rc-ui` 与后台 `rc-host-agent`（经 `ReloadPrefs`）；开启后由后台独立线程按 1 秒 UTC 墙钟对齐写入 `config_dir/logs/debug-host.log` 与 `debug-client.log`（16 MiB 自动轮转），覆盖采集→编码→Pacer/QUIC→重组/FEC→解码→Metal 呈现全链路单帧守恒对账、BWE 码率事件，以及统一接入的 **P2P 建连/打洞/升迁/回退结构化根因调试日志**（`P2pFailCause` 分类、候选路径与 `PunchRateBudget` 遥测）；经 `open_debug_log_dir` 一键在 Finder 打开日志目录 |
| **安全** | 加密连接 (mTLS 1.3) 只读状态（已强制开启，不可关闭） | `AppPrefs.default_encrypt_connection`（反序列化与补丁恒归一化为 `true`） |
| **安全** | 被远程协助时允许文件互传 | `AppPrefs.allow_assist_file_transfer`（热同步运行中的主进程与后台 Agent） |
| **安全** | 本机 mTLS 设备证书（状态与有效期 / 立即续签） | `CertManager` + REST CSR 签发 |
| **安全** | 已保存的被控端登录密码与自动解锁管理（列表总览 / 清除单台 / 一键清除全部） | `AppPrefs.device_auto_unlock` + macOS 登录钥匙串（`com.rabbitcontrol.terminal-unlock`，规范 9 位设备键 + 历史键回退），登出/踢线/切服/移除设备自动级联清理 |
| **键盘** | 快捷键扩展配置（当前桌面侧栏空态预留，核心快捷键已在 S1 外设子菜单就绪） | — |
| **网络** | 启用中继服务器 / 服务器地址 / 信令端口 / 中继端口 / 连接状态测试与保存 | `server.json` + 信令热重连 |
| **网络** | 默认连接模式（`#opt-conn-mode-seg`：自动 / 仅 P2P / TCP 中继） | `AppPrefs.connection_mode` + `save_connection_mode`（无会话即可持久化，新建连接生效） |
| **网络** | PCP v2 / UPnP / NAT-PMP 端口映射开关与实时外网映射状态 | `AppPrefs.upnp_enabled` |
| **网络** | 代理设置（不使用 / 系统代理 / 手动 SOCKS5 & HTTP CONNECT + 认证脱敏 + 清除已存密码） | `AppPrefs.proxy` + 活跃信令即时重连 |
| **网络** | 更新镜像加速前缀 | HTTPS 前缀校验落盘 |

> **零伪开关门禁**：已清理 W1 伪开关 `#opt-drag-send`、废弃 `localStorage("rc.settings.v1")` 与 O1 浮层伪重启/关机确认弹窗（`overlay.js`），W1 与 O1 全部设置与操作均绑定真实后端 IPC。

---

## 十一、跨端功能对齐总矩阵（macOS / Windows / iOS / Android）

> 图例：**全量对齐** = 与 macOS 保持对等体验与参数；**系统等价实现** = 交互与能力一致，底层替换为对应 OS API；**仅主控对齐** = 移动端默认作为控制端运行（除非明确开放移动被控）；**平台不适用** = 受系统沙盒/架构限制不强求。

| 能力域 | macOS（当前参考基线） | Windows（P1 桌面全栈对标） | iOS（移动主控优先） | Android（移动主控 + 可选协助被控） |
|---|---|---|---|---|
| Core v0.2.79 画面恢复与接收优化 | v0.2.68 锁定 Core v0.2.79 与 Apple Media v0.2.72 | [升级跟踪 #41](https://github.com/TokenBoom/rabbitcontrol-win/issues/41) | [默认取包 #30](https://github.com/TokenBoom/rabbitcontrol-ios/issues/30) | [默认取包 #65](https://github.com/TokenBoom/rabbitcontrol-android/issues/65) |
| 本地诊断与幕布工具 | nextest 枚举无界面，手动运行支持动态、静态幕布与探针 | 平台工具单独验收 | 平台不适用 | 平台不适用 |
| **启动门禁 / 账号 / ECC PKI / `OwnerTicket`** | ✅ 已落地 | ✅ 全量对齐 | ✅ 全量对齐（Keychain） | ✅ 全量对齐（Keystore） |
| **客户端本地锁屏** | ✅ 已落地 | ✅ 全量对齐 | 🟡 生物识别/PIN 锁（推荐） | 🟡 生物识别/PIN 锁（推荐） |
| **P1 我的设备 / P2 协助 / P3 全部设备** | ✅ 已落地 | ✅ 全量对齐 | ✅ 全量对齐（侧栏过滤/P3 只读/默认 `allow_remote_control=false`） | ✅ 全量对齐（P1 仅受控端、`allow_remote_control=true` 可从桌面端 P1/P3 进入控制、默认 `false`） |
| **四层路由（Route C）+ Bonjour/mDNS 双栈 LAN 发现 + 全链路 IPv6 双栈 P2P v2.1 / Tier 2b TCP P2P + RFC 8305 Happy Eyeballs + `Relay-first 400ms` 热切 + 自动重连** | ✅ 已落地（`core v0.2.56` 全链路 IPv6 双栈候选交换/`[::]:9901` 双栈监听/双栈 `TcpProbe`/RFC 8305 Happy Eyeballs/ULA+mDNS IPv6 + 原生 `dns_sd.h` 150ms AAAA 宽限窗 + `net_iface_macos` ULA/`IN6_IFF_*` 优选 + `network_monitor` `/64` 防抖与物理网卡离网兜底 + UI IPv6 方括号） | ⬜ 待升级 `core v0.2.56` + 补齐 `[::]:9901` 监听、Windows ULA/`GetAdaptersAddresses` 优选、双栈网络监控 `/64` 与 UI IPv6 方括号（已提适配 Issue） | ⬜ 待升级 `core v0.2.56` + 同步 `apple-media` `net_iface` ULA/`IN6_IFF_*` 优选 + UI IPv6 方括号与 `NWPathMonitor` 双栈（已提适配 Issue） | ⬜ 待升级 `core v0.2.56` + 核对 `android-media` `LinkProperties` ULA 透传 + UI IPv6 方括号与 `ConnectivityManager` 双栈（已提适配 Issue） |
| **PCP v2 / UPnP IGD / NAT-PMP + 出站代理（#5）** | ✅ 已落地 | ✅ 系统等价实现（WinHTTP 系统代理 + 手动 SOCKS5/HTTP） | ✅ `rc_proxy_set_config_json` 接入（#3 跟进中） | ✅ JNI 代理 + UPnP 开关（`android#1` 后已可接） |
| **Wake-on-LAN 远程开机（#7 & `core#55`）** | ✅ 已落地（4 级路由含向后兼容 `self_lan` 直发、服务端权威 `wol_reachable`/`wol_reachability_reason` 精确置灰与本地 `/24` 旧服兜底） | ✅ 系统等价实现（主网卡 MAC 上报 + `self_lan` + `wol_reachable` 精确置灰与原因 Tooltip） | ✅ 主控发 WOL（#3 跟进中） | ✅ 主控发 WOL + 可选本地 MAC 上报 |
| **远程重启 / 关机（`core#55` / `win#39`）** | ✅ 已落地（`rc-daemon` UID/单飞/`O_NOFOLLOW` fail-closed 复读 `/sbin/shutdown` + `HostPowerCoordinator` + AppKit 置顶倒计时窗 + P1/O1/P3 入口与实时倒计时取消横幅） | ✅ 全量对齐（`InitiateSystemShutdownExW` + `ServicePrefs.allow_remote_power` + `HostPowerCoordinator` + 原生 Win32 置顶倒计时窗 + WinUI 3 确认弹窗与倒计时横幅） | 🟡 仅主控对齐（发起远程重启/关机与倒计时取消，移动端默认 `Unsupported`） | 🟡 仅主控对齐（发起远程重启/关机与倒计时取消，移动端默认 `Unsupported`） |
| **硬件零拷贝管线 + 非对称 AV1/HEVC/H.264** | ✅ SCK + VT + Metal（M3+ AV1 硬解） | ✅ DXGI + NVENC/QSV/AMF（可接入 AV1 硬编/硬解）+ D3D11 | ✅ Metal + VT（A17 Pro+ AV1 硬解，`apple-media v0.2.0`） | ✅ MediaCodec AV1/HEVC/H.264 硬解 + ANativeWindow |
| **多屏切换 / 改分辨率 / 虚拟屏 / 无头自动虚拟屏 / 熄屏唤醒 / 真实刷新率封顶 & Compute BWE** | ✅ 已落地（`v0.2.78` 含 `CGVirtualDisplay` 无头自动虚拟屏与物理屏休眠精准区分 + 控制端 `no_display_output`/`no_display_hint` 提示 + 5 级刷新率回退链 + 1:1 原画直出 + `ComputeBweController` + 超限帧率禁用/自适应提示） | ✅ 无头自动虚拟屏已对齐（`v0.2.37` / `win#44`：Parsec VDD 自动挂载、`WinDisc` 屏蔽、`target_display_is_asleep` 虚拟屏免挂起与 `HostScreenHintTracker` 0ms 无屏提示）；刷新率封顶待后续对齐 | 🟡 远端屏幕切换与分辨率/帧率菜单（消费 `max_fps` 与 4 项自适应字段；`no_display_output`/`no_display_hint` 可选透出提示） | 🟡 远端屏幕切换与分辨率/帧率菜单（消费 `max_fps` 与 4 项自适应字段；`no_display_output`/`no_display_hint` 可选透出提示） |
| **防窥模式 / 自动锁屏 / 被控静音 / 观看模式** | ✅ 已落地 | ✅ 系统等价实现（遮罩窗 / `LockWorkStation` / WASAPI 静音） | 🟡 控制端触发控制中心指令（Watch-only / 锁对方屏 / 静音对方） | 🟡 控制端触发控制中心指令 + 协助被控侧基础提示 |
| **精确光标 / 快捷键映射 / 跨平台 CapsLock 同步（`core#54`） / 常用组合键** | ✅ 已落地（IOKit 硬件翻转 + Private Source/`CGEventPostToPid` `AlphaShift` + `SetLockState`/`HostLockState` 4 点自动同步 + 三路边沿脉冲去重） | ⬜ 待升级 `core v0.2.76`（`rc-input-win` 接 `sync_lock_state` + `VK_CAPITAL` 去重与获焦/建连同步，已提适配 Issue） | ⬜ 待升级 `core v0.2.76`（外接键盘 `CapsLock (0x3A)` 边沿脉冲归一化 + 可选获焦同步，已提适配 Issue） | ⬜ 待升级 `core v0.2.76`（`ImeInputBridge` 过滤 `KEYCODE_CAPS_LOCK` `repeatCount > 0` + 可选外接键盘获焦同步，已提适配 Issue） |
| **音频 48kHz + 静音门控 + 采集自愈** | ✅ 已落地 | ✅ WASAPI（覆写 `AudioCapture::is_stopped` 实现设备热插拔自愈） | ✅ 远端音频播放与静音 | ✅ 远端音频播放 + `AAudio` 采集（协助被控） |
| **W2 文件传输 + #6 权限硬闸门** | ✅ 已落地 | ✅ 全量对齐 | ✅ 全量对齐（`tool_permissions` 实时禁用 + Files 导入导出） | ✅ 全量对齐（SAF/下载目录 + 权限门控） |
| **W3 远程终端（8 PTY / 256KiB / 本机+远端字体缓存 / 横幅修复 / 锁屏验证）** | ✅ 已落地（`v0.2.3`，`v0.2.75` 同步 `core v0.2.87`） | ✅ 全量对齐（`v0.2.34` `rc-pty-win` ConPTY 被控 + xterm + DPAPI 凭据） | ✅ 远程终端主控面板 + 锁屏口令弹窗 | ✅ 远程终端主控面板 + 锁屏口令弹窗 |
| **W4 端口映射 + 纯工具热升级（`tools_only`）** | ✅ 已落地 | ✅ 全量对齐 | ✅ 工具页秒开 + 热切全屏桌面 | ✅ 工具页秒开 + 热切全屏桌面 |
| **统一 `UiError` 4 级 Presenter（`spec v1.0.3`）** | ✅ 已落地（`126 codes / 139 aliases`，含 `power` 域 7 项错误码与 `codec.encoder_init_failed` 精准分流） | ⬜ 待升级 `core v0.2.103` / `spec v1.0.3`（替换 `format_auth_error`） | ⬜ 待升级 `core v0.2.103` / `spec v1.0.3`（`RCErrorModels.swift` + 4 级 Presenter） | ✅ 已合入基础版，待同步 `spec v1.0.3` |
| **系统后台开机服务（FD 4096/8192）+ 提权自更新 + 远程升级自动收口** | ✅ `launchd` + 证书钉扎 | ✅ Windows Service + 签名校验 MSI/NSIS | 🔵 受 App Store 2.5.2 限制，CI 绑定 `core` 发布静态版本 | ✅ 运行期 `release-manifest.json` + `.sig` 热更新 `.so` + APK 自更新 |
| **被控端「本机被控中」状态提示与托盘管理（`#7` 演进）** | ✅ 已落地（主窗 `#localControlledBanner` + 菜单栏状态/断开所有远控） | ⬜ 待对齐（主窗全局横幅 + 托盘断开） | 🟡 平台不适用（仅协助被控时展示状态通知/横幅） | 🟡 协助被控时前台通知栏/悬浮条提示与一键断开 |
| **多控制端「被控中」全端同步、远程断开与弹窗接管（`#8`）** | ✅ 已落地（侧栏徽标 + P1 横幅/下拉断开 + 接管弹窗 + S1 被踢提示） | ⬜ 待对齐 | ⬜ 待对齐 | ⬜ 待对齐 |
| **网络与 NAT 诊断浮层透出（`core#9` R4：`SessionUpdate::NetworkDiagnostics`）** | ✅ 已落地（本端/对端 NAT 含步长与过滤 + 直连诊断失败原因/阶段耗时 + 晚挂载重放 + 隐藏零 DOM 写入） | ⬜ 待升级 `core` 并对齐网络详情浮层诊断行 | ⬜ 待升级 `core` 并对齐会话详情页 NAT/直连诊断 | ⬜ 待升级 `core` 并对齐会话详情页 NAT/直连诊断 |
| **单应用无缝窗口模式（Single-App Window Mode，`core v0.2.69` / `macos v0.2.61`）** | ✅ 已落地（支持 **1-to-N 多设备并发单应用代理**：`s{sid}:{app_id}` 复合键、16 槽位池、`WindowModeCaches` 按 `sid` 分桶、每会话独立 `watch_only`/通知/`BlurWindow` 与单消费者出站剪贴板焦点仲裁、`for_window_picker`/`picker_owned` 防误关非选择器无头任务 + 顶层居中模态选择器含活跃多窗管理栏/**首屏「物理屏 / 虚拟屏 2×」分段开关（策略 2：1× 非 HiDPI 自动 2× 虚拟屏、2× 默认物理屏、按设备持久化、支持三态 `supports_window_virtual_display` 屏蔽 Windows 误触）**/精简可折叠音频设置/前置 1× 非 HiDPI 清晰度引导横幅/对齐 S1 的 32×32 纯图标安全盾按钮与双层玻璃拟态浮层/本人自控内联桌面密码解锁卡片/关闭最后应用自动救回物理屏并 100ms 非阻塞回收空虚拟屏 + `--dock-proxy` 独立进程/Plan-A `28pt` 零遮挡外部原生顶栏/首创超限窗 700ms 守卫单次 `ResizeWindow`/OpenUU+ 交互/全链路鼠标悬浮（`mouseEntered`/`mouseMoved` 尾帧保底/`mouseExited` `Sync` 离窗 + 物理屏 80ms 遮挡门控无抬窗悬浮 + 虚拟屏跨屏一次性 `warp` + 3000ms/120ms 分级光标归还与物理鼠标接管仲裁）/原生右键菜单全链可见性与去白框闭环（被控端 `SckMissRetryTracker` + 防饥饿 `PollCadenceScheduler` + `WindowSckBackend` Crop/截图时间戳修复 + `core` `paused` 双门控/1-RTT 早期 UDP 补发/满配额驱逐与有界重试 + 控制端有界 `PreRouteBufferTable` + 非激活右键自动激活 + `NSPopUpMenuWindowLevel (101)`/`FullScreenAuxiliary|MoveToActiveSpace` + 先显窗定位再建管线 + 弹窗同步 Metal 呈现 `[80,160,320]ms` 首帧自愈 + `32BGRA` 双趟阴影裁剪与 `8.0pt` 圆角 + `active_content_insets` 逻辑点持久化）/加固 `0700` UDS 鉴权/非破坏性 OS 锁屏写门控冻结/64 帧严格保序无损 FIFO 解码队列/真 2× HiDPI 虚拟屏（`16×40ms` 激活 + `ScaleSettleState` 迁窗自愈 + 异步后台自动迁窗 + 采集重建边沿码率同步 + 拓扑缩放比感知）/单窗像素密度感知动态 VT/CoreAudio Process Tap + SCK 音频） | ⬜ 待升级 `core` 后按 Windows WGC / 任务栏窗口与 WASAPI Process Loopback 对标落地（已提 `win#26`/`win#27`/`win#31`；未装虚拟屏驱动时 `WindowPlatformHooks` 默认上报 `supports_window_virtual_display: Some(false)` 零误触；`WindowContentInset` 统一为逻辑点 pt） | 🔵 平台不适用（移动沙盒不提供独立桌面窗口/Dock；`ios#21`/`ios#22` 跟踪 `core` 基础升级） | 🔵 平台不适用（移动端无桌面独立窗口管理器；`android#47`/`android#48` 跟踪 `core` 基础升级） |
| **1-to-N 多设备同时并发远控（`core v0.2.69` / `macos v0.2.61`）** | ✅ 已落地（最多 `6` 台并发设备远控 `SessionRegistry`、动态多窗口 `session-{sid}` / `terminal-{sid}` / `transfer-{sid}` / `portmap-{sid}`、每会话独立高频输入快路径与 `ClipboardOutboundBroker/Gate` 单消费者出站剪贴板焦点仲裁、并发 W2/W3/W4 工具窗与真实 socket 端口映射冲突自动暂停、16 槽位多设备并发单应用 Dock 代理、P1/P2 多会话管理条与并行远程更新） | ⬜ 待升级 `core v0.2.69` 并对齐桌面端多会话注册表、多窗体、剪贴板单焦点出站门控与按设备显示方案偏好 | 🔵 移动端小屏单前景会话优先（`core v0.2.69` 100% 向后兼容） | 🔵 移动端小屏单前景会话优先（`core v0.2.69` 100% 向后兼容） |
| **Agent 远控 CLI + Skill（`rcctl` / `rcctl.exe`，`core v0.2.93`）** | ✅ 已落地（`crates/rc-ctl`：`rcctl` 单二进制 + 自动拉起本地 UDS 守护 + 复用 `rc-daemon`/`rc-host-agent` + `CVPixelBuffer` 同步 `CFRetain` 零拷贝截图 + `127.0.0.1` WebCodecs 实时监看与人工接管仲裁 + 多会话/剪贴板/文件传输/屏幕切换/锁屏解锁请求 + `rcctl skill install`） | ✅ 全量对齐（`rabbitcontrol-win/crates/rc-ctl`：`rcctl.exe` + Named Pipe 当前用户 SID SDDL 与同 SID 鉴权 + D3D11 staging 离屏留存截图 + Windows DPAPI + `rc-daemon`/`rc-host-win` 最小权限白名单 + `127.0.0.1` WebCodecs 实时监看与人工接管仲裁） | 🔵 平台不适用（移动沙盒无本地 CLI/Agent 宿主环境） | 🔵 平台不适用（移动端无本地 CLI/Agent 宿主环境） |
| **保存被控端系统登录密码与连接时自动解锁（`core v0.2.94`）** | ✅ 已落地（`commands/auto_unlock.rs` + `AutoDesktopUnlockMachine` 三态驱动、设备信息弹窗配置/在线验密（8s 超时 + 孤立回执隔离）/开关/清除、S1 可取消自动解锁横幅发 `DesktopUnlockCancel`、S2/单应用选择器「记住密码并在下次连接时自动解锁」与「使用已保存密码解锁」、联动 `privacy_after_unlock`、W1 安全总览与一键清除全部、W3 终端与桌面共用规范键、应用锁拦截、登出/切服/删设备级联清空） | ✅ 全量对齐（`rabbitcontrol-win` `DeviceCredWorker` 单线程 FIFO DPAPI + `desktop_auto_unlock/{mod.rs,device_info_ui.rs}` + S1 可取消横幅 + S2 记住/已保存解锁 + 设备信息弹窗在线校验 + W1 清除全部 + W3 终端联动 + 登出/切服/删设备级联清理） | ⬜ 待升级 `core v0.2.94` 适配（Keychain + Face ID/Touch ID 门禁，已提跟踪 Issue） | ⬜ 待升级 `core v0.2.94` 适配（Android Keystore + `BiometricPrompt` 门禁，已提跟踪 Issue） |

---

## 十二、跨端迭代核对铁律（Checklist）

任何新需求在 macOS 落地并同步至其他端时，请按以下顺序核对：

1. **核心优先下沉**：凡可跨平台复用的状态机、协议字段、错误码、路由策略、权限校验均留在 `rabbitcontrol-core` 或 `rabbitcontrol-spec`，平台仓仅实现 UI 与 4 个 IoC 钩子；
2. **协议前向兼容**：新增控制面字段使用可选或 `#[serde(default)]`，禁止破坏低延迟媒体热路径；
3. **能力如实上报**：各端 `encode_capabilities()` / `decode_capabilities()` / `refinement_capability()` 必须与实际已验证硬件后端严格一致，绝不虚报；
4. **权限与错误统一**：新增错误统一入 `rabbitcontrol-spec` 并按 4 级 Presenter 呈现；工具权限与被控开关必须由**被控端核心硬闸门 + 控制端 UI 实时联动**双重保障；
5. **版本元数据透出**：「关于 / 诊断」统一展示 `CoreBuildInfo`（`coreVersion` + `gitCommit` + `abiVersion` + 协议版本号），确保四端可一键比对协议一致性。
