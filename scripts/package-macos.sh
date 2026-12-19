#!/usr/bin/env bash
# macOS 原生打包脚本：直接产出签名好的 RabbitControl.app 与拖拽安装用 .dmg
#
# 特点：
#   - 零 npm / 零 cargo-tauri 外部工具依赖（纯 cargo + 系统 codesign / hdiutil）
#   - 单一事实源：自动读取 crates/rc-ui/tauri.conf.json 的 productName / version / identifier
#   - 优先使用登录钥匙串中的固定证书 "RabbitControl Dev" 签名（重编译不掉 macOS TCC 权限），
#     找不到该证书时自动回退 ad-hoc 签名（"-"），也可通过 --sign 显式指定证书名
#
# 用法：
#   ./scripts/package-macos.sh                 # 默认 release，产出 .app + .dmg
#   ./scripts/package-macos.sh --debug         # debug 快速打包
#   ./scripts/package-macos.sh --no-dmg        # 只产出 .app
#   ./scripts/package-macos.sh --sign "-"      # 强制 ad-hoc 签名（无开发证书机器用）
#   ./scripts/package-macos.sh --out ./dist    # 指定输出目录（默认 target/dist）

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UI_DIR="$REPO_ROOT/crates/rc-ui"
TAURI_CONF="$UI_DIR/tauri.conf.json"
ICON_ICNS="$UI_DIR/icons/icon.icns"
APP_ENTITLEMENTS="$UI_DIR/entitlements/RabbitControl.entitlements"
HELPER_ENTITLEMENTS="$UI_DIR/entitlements/RabbitControlHelper.entitlements"

PROFILE="release"
MAKE_DMG=1
SIGN_ID="${RC_DEV_CERT:-}"
SIGN_KEYCHAIN="${RC_SIGN_KEYCHAIN:-}"
OUT_DIR="$REPO_ROOT/target/dist"
TARGET_TRIPLE=""
VERSION_OVERRIDE=""
FORCE_TIMESTAMP=0

die() {
    echo "错误: $*" >&2
    exit 1
}

usage() {
    cat << 'EOF'
用法: ./scripts/package-macos.sh [选项]

选项:
  --release           构建 release 包（默认）
  --debug             构建 debug 包
  --no-dmg            仅生成 .app，不打包 .dmg
  --sign <身份>       指定 codesign 签名身份（如 "RabbitControl Dev"、"Developer ID Application: ..." 或 "-"）
  --keychain <路径>   指定 codesign 使用的钥匙串路径（CI 临时钥匙串用）
  --out <目录>        指定输出目录（默认 target/dist）
  --target <triple>   指定 Cargo 目标三元组（如 aarch64-apple-darwin、x86_64-apple-darwin）
  --version <版本>    覆盖应用版本号与 DMG 文件名版本（自动去除可选前导 v）
  --timestamp         强制为 codesign 启用安全时间戳（Developer ID Application 证书自动启用）
  -h, --help          显示帮助
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release) PROFILE="release"; shift ;;
        --debug) PROFILE="debug"; shift ;;
        --no-dmg) MAKE_DMG=0; shift ;;
        --sign)
            [[ $# -ge 2 ]] || die "--sign 需要提供签名身份"
            SIGN_ID="$2"
            shift 2
            ;;
        --keychain)
            [[ $# -ge 2 ]] || die "--keychain 需要提供钥匙串路径"
            SIGN_KEYCHAIN="$2"
            shift 2
            ;;
        --out)
            [[ $# -ge 2 ]] || die "--out 需要提供输出目录"
            OUT_DIR="$2"
            shift 2
            ;;
        --target)
            [[ $# -ge 2 ]] || die "--target 需要提供 Cargo target triple"
            TARGET_TRIPLE="$2"
            shift 2
            ;;
        --version)
            [[ $# -ge 2 ]] || die "--version 需要提供版本号"
            VERSION_OVERRIDE="$2"
            shift 2
            ;;
        --timestamp) FORCE_TIMESTAMP=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "未知参数: $1（可用 --help 查看用法）" ;;
    esac
done

[[ "$(uname -s)" == "Darwin" ]] || die "本脚本仅支持在 macOS 上运行"
[[ -f "$TAURI_CONF" ]] || die "找不到 $TAURI_CONF"
[[ -f "$ICON_ICNS" ]] || die "找不到图标文件 $ICON_ICNS"
[[ -f "$APP_ENTITLEMENTS" ]] || die "找不到主应用权限描述文件 $APP_ENTITLEMENTS"
[[ -f "$HELPER_ENTITLEMENTS" ]] || die "找不到后台服务权限描述文件 $HELPER_ENTITLEMENTS"
plutil -lint "$APP_ENTITLEMENTS" >/dev/null || die "无效的 entitlements plist: $APP_ENTITLEMENTS"
plutil -lint "$HELPER_ENTITLEMENTS" >/dev/null || die "无效的 entitlements plist: $HELPER_ENTITLEMENTS"

[[ -f "$REPO_ROOT/Cargo.toml" ]] || die "找不到 $REPO_ROOT/Cargo.toml"

# 校验 Cargo.toml [workspace.package].version 与 tauri.conf.json version 严格一致，并读取应用元信息
META_LINE="$(
    python3 -c '
import json, re, sys
cfg = json.load(open(sys.argv[1], encoding="utf-8"))
cargo_text = open(sys.argv[2], encoding="utf-8").read()
m_sec = re.search(r"(?ms)^\[workspace\.package\]\s*(.*?)(?:^\[|\Z)", cargo_text)
m_ver = re.search(r"(?m)^\s*version\s*=\s*\"([^\"]+)\"", m_sec.group(1)) if m_sec else None
cargo_ver = m_ver.group(1).strip().lstrip("v") if m_ver else ""
tauri_ver = str(cfg.get("version", "")).strip().lstrip("v")
if not cargo_ver:
    sys.exit("无法从 Cargo.toml [workspace.package] 读取 version")
if not tauri_ver:
    sys.exit("无法从 tauri.conf.json 读取 version")
if cargo_ver != tauri_ver:
    sys.exit(f"版本漂移：Cargo.toml ({cargo_ver}) != tauri.conf.json ({tauri_ver})，请先同步版本号")
print(
    cfg.get("productName", "RabbitControl"),
    tauri_ver,
    cfg.get("identifier", "com.rabbitcontrol.dev"),
    cfg.get("bundle", {}).get("macOS", {}).get("minimumSystemVersion", "13.0"),
)
' "$TAURI_CONF" "$REPO_ROOT/Cargo.toml"
)" || die "读取应用元信息或校验版本号失败"
read -r PRODUCT_NAME APP_VERSION BUNDLE_ID MIN_MACOS <<< "$META_LINE"

# 允许本地开发运行器（macos-dev-run.sh ui）覆盖为独立 Bundle ID，避免与 /Applications 正式版冲突
if [[ -n "${RC_BUNDLE_ID_OVERRIDE:-}" ]]; then
    BUNDLE_ID="$RC_BUNDLE_ID_OVERRIDE"
fi

if [[ -n "$VERSION_OVERRIDE" ]]; then
    APP_VERSION="${VERSION_OVERRIDE#v}"
fi
[[ -n "$APP_VERSION" ]] || die "版本号不能为空"

if [[ -n "$TARGET_TRIPLE" ]]; then
    case "$TARGET_TRIPLE" in
        aarch64-apple-darwin) ARCH="arm64" ;;
        x86_64-apple-darwin) ARCH="x86_64" ;;
        *) ARCH="$TARGET_TRIPLE" ;;
    esac
else
    ARCH="$(uname -m)"
fi

if [[ -z "$SIGN_ID" ]]; then
    if security find-identity -p codesigning 2>/dev/null | grep -Fq '"RabbitControl Dev"'; then
        SIGN_ID="RabbitControl Dev"
    else
        SIGN_ID="-"
    fi
fi

echo "==> 构建 $PRODUCT_NAME v$APP_VERSION ($PROFILE, $ARCH)"
GIT_SHA="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || true)"
BUILD_ARGS=(-p rc-ui --bin rc-ui --bin rc-daemon --bin rc-host-agent -p rc-ctl --bin rcctl)
if [[ -n "$TARGET_TRIPLE" ]]; then
    BUILD_ARGS+=(--target "$TARGET_TRIPLE")
fi
if [[ "$PROFILE" == "release" ]]; then
    BUILD_ARGS+=(--release)
fi
(cd "$REPO_ROOT" && RC_APP_VERSION="$APP_VERSION" RC_GIT_SHA="$GIT_SHA" cargo build "${BUILD_ARGS[@]}")

if [[ -n "$TARGET_TRIPLE" ]]; then
    BIN_DIR="$REPO_ROOT/target/$TARGET_TRIPLE/$PROFILE"
else
    BIN_DIR="$REPO_ROOT/target/$PROFILE"
fi
SRC_BIN="$BIN_DIR/rc-ui"
DAEMON_BIN="$BIN_DIR/rc-daemon"
AGENT_BIN="$BIN_DIR/rc-host-agent"
CTL_BIN="$BIN_DIR/rcctl"
[[ -x "$SRC_BIN" ]] || die "构建产物不存在: $SRC_BIN"
[[ -x "$DAEMON_BIN" ]] || die "构建产物不存在: $DAEMON_BIN"
[[ -x "$AGENT_BIN" ]] || die "构建产物不存在: $AGENT_BIN"
[[ -x "$CTL_BIN" ]] || die "构建产物不存在: $CTL_BIN"

echo "==> 校验构建产物零仓库开发私钥残留"
python3 - "$REPO_ROOT" "$SRC_BIN" "$DAEMON_BIN" "$AGENT_BIN" "$CTL_BIN" <<'PY' || die "构建产物私钥扫描失败"
import json
import pathlib
import subprocess
import sys

repo_root = pathlib.Path(sys.argv[1])
bins = [pathlib.Path(p) for p in sys.argv[2:]]

meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(repo_root / "Cargo.toml")],
        text=True,
    )
)
rc_session_pkg = next(
    (p for p in meta.get("packages", []) if p.get("name") == "rc-session"),
    None,
)
if rc_session_pkg is None:
    sys.exit("ERROR: rc-session package not found in cargo metadata")

key_pem = pathlib.Path(rc_session_pkg["manifest_path"]).parent / "certs/dev-key.pem"
if not key_pem.is_file():
    sys.exit(f"ERROR: missing dev-key.pem at {key_pem}")

lines = []
in_pem = False
for raw in key_pem.read_text(encoding="utf-8").splitlines():
    s = raw.strip()
    if s == "-----BEGIN PRIVATE KEY-----":
        in_pem = True
        continue
    if s == "-----END PRIVATE KEY-----":
        break
    if in_pem and len(s) >= 32:
        lines.append(s.encode("ascii"))
if not lines:
    sys.exit("ERROR: failed to extract PEM body lines from dev-key.pem")

hits = []
for b in bins:
    blob = b.read_bytes()
    for needle in lines:
        if needle in blob:
            hits.append(str(b))
            break
if hits:
    sys.exit(f"ERROR: dev private key bytes found in packaged binary(ies): {hits}")
print(f"OK: scanned {len(bins)} macOS binaries against {len(lines)} dev-key.pem line(s); zero hits.")
PY

mkdir -p "$OUT_DIR"
APP_BUNDLE="$OUT_DIR/${PRODUCT_NAME}.app"
echo "==> 组装应用包: $APP_BUNDLE"

rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$SRC_BIN" "$APP_BUNDLE/Contents/MacOS/$PRODUCT_NAME"
cp "$DAEMON_BIN" "$APP_BUNDLE/Contents/MacOS/rc-daemon"
cp "$AGENT_BIN" "$APP_BUNDLE/Contents/MacOS/rc-host-agent"
cp "$CTL_BIN" "$APP_BUNDLE/Contents/MacOS/rcctl"
chmod +x \
    "$APP_BUNDLE/Contents/MacOS/$PRODUCT_NAME" \
    "$APP_BUNDLE/Contents/MacOS/rc-daemon" \
    "$APP_BUNDLE/Contents/MacOS/rc-host-agent" \
    "$APP_BUNDLE/Contents/MacOS/rcctl"
cp "$ICON_ICNS" "$APP_BUNDLE/Contents/Resources/icon.icns"
printf 'APPL????' > "$APP_BUNDLE/Contents/PkgInfo"

cat > "$APP_BUNDLE/Contents/Resources/com.rabbitcontrol.daemon.plist.template" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.rabbitcontrol.daemon</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Applications/${PRODUCT_NAME}.app/Contents/MacOS/rc-daemon</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>RC_DAEMON_MODE</key>
        <string>1</string>
        <key>RC_CONFIG_DIR</key>
        <string>/Library/Application Support/RabbitControl</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>KeepAlive</key>
    <dict>
        <key>PathState</key>
        <dict>
            <key>/Library/Application Support/RabbitControl/run/manual-stop</key>
            <false/>
        </dict>
    </dict>
    <key>ProcessType</key>
    <string>Adaptive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>4096</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>/Library/Logs/RabbitControl/daemon.stdout.log</string>
    <key>StandardErrorPath</key>
    <string>/Library/Logs/RabbitControl/daemon.stderr.log</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>${BUNDLE_ID}</string>
    </array>
</dict>
</plist>
EOF

cat > "$APP_BUNDLE/Contents/Resources/com.rabbitcontrol.agent.plist.template" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.rabbitcontrol.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Applications/${PRODUCT_NAME}.app/Contents/MacOS/rc-host-agent</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>RC_DAEMON_MODE</key>
        <string>1</string>
        <key>RC_CONFIG_DIR</key>
        <string>/Library/Application Support/RabbitControl</string>
    </dict>
    <key>LimitLoadToSessionType</key>
    <array>
        <string>LoginWindow</string>
        <string>Aqua</string>
    </array>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>4096</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>KeepAlive</key>
    <dict>
        <key>PathState</key>
        <dict>
            <key>/Library/Application Support/RabbitControl/run/manual-stop</key>
            <false/>
        </dict>
    </dict>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>${BUNDLE_ID}</string>
    </array>
</dict>
</plist>
EOF

cat > "$APP_BUNDLE/Contents/Info.plist" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>${PRODUCT_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>${PRODUCT_NAME}</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${PRODUCT_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${APP_VERSION}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MIN_MACOS}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSUIElement</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>RabbitControl 需要屏幕录制权限以在被控端采集本机画面与系统音频。</string>
    <key>NSAudioCaptureUsageDescription</key>
    <string>RabbitControl 需要系统音频采集权限以将本机音频传输给控制端。</string>
    <key>NSLocalNetworkUsageDescription</key>
    <string>RabbitControl 需要本地网络权限以发现局域网内的设备并建立低延迟直连。</string>
    <key>NSAppleEventsUsageDescription</key>
    <string>RabbitControl 需要管理员授权以安装或卸载系统级后台服务及执行本地更新替换。</string>
    <key>NSBonjourServices</key>
    <array>
        <string>_rabbitcontrol._udp</string>
    </array>
</dict>
</plist>
EOF

echo "==> 代码签名 (identity=$SIGN_ID, bundle_id=$BUNDLE_ID)"
CODESIGN_COMMON_ARGS=(--force)
if [[ -n "$SIGN_KEYCHAIN" ]]; then
    CODESIGN_COMMON_ARGS+=(--keychain "$SIGN_KEYCHAIN")
fi
USE_RUNTIME=0
USE_TIMESTAMP=0
if [[ "$SIGN_ID" != "-" ]]; then
    USE_RUNTIME=1
    CODESIGN_COMMON_ARGS+=(--options runtime)
    if [[ "$FORCE_TIMESTAMP" -eq 1 || "$SIGN_ID" == "Developer ID Application:"* ]]; then
        USE_TIMESTAMP=1
        CODESIGN_COMMON_ARGS+=(--timestamp)
    else
        CODESIGN_COMMON_ARGS+=(--timestamp=none)
    fi
fi

HELPER_SIGN_ARGS=("${CODESIGN_COMMON_ARGS[@]}")
APP_SIGN_ARGS=("${CODESIGN_COMMON_ARGS[@]}")
if [[ "$USE_RUNTIME" -eq 1 ]]; then
    HELPER_SIGN_ARGS+=(--entitlements "$HELPER_ENTITLEMENTS")
    APP_SIGN_ARGS+=(--entitlements "$APP_ENTITLEMENTS")
fi

codesign "${HELPER_SIGN_ARGS[@]}" --sign "$SIGN_ID" --identifier "${BUNDLE_ID}.daemon" "$APP_BUNDLE/Contents/MacOS/rc-daemon"
codesign "${HELPER_SIGN_ARGS[@]}" --sign "$SIGN_ID" --identifier "${BUNDLE_ID}.agent" "$APP_BUNDLE/Contents/MacOS/rc-host-agent"
codesign "${HELPER_SIGN_ARGS[@]}" --sign "$SIGN_ID" --identifier "${BUNDLE_ID}.ctl" "$APP_BUNDLE/Contents/MacOS/rcctl"
codesign "${APP_SIGN_ARGS[@]}" --sign "$SIGN_ID" --identifier "$BUNDLE_ID" "$APP_BUNDLE"
codesign --verify --strict "$APP_BUNDLE/Contents/MacOS/rc-daemon"
codesign --verify --strict "$APP_BUNDLE/Contents/MacOS/rc-host-agent"
codesign --verify --strict "$APP_BUNDLE/Contents/MacOS/rcctl"
codesign --verify --deep --strict "$APP_BUNDLE"

DMG_PATH=""
if [[ "$MAKE_DMG" -eq 1 ]]; then
    DMG_PATH="$OUT_DIR/${PRODUCT_NAME}-${APP_VERSION}-${ARCH}.dmg"
    STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rc-dmg-stage.XXXXXX")"
    trap 'rm -rf "$STAGE_DIR"' EXIT

    cp -R "$APP_BUNDLE" "$STAGE_DIR/"
    ln -s /Applications "$STAGE_DIR/Applications"

    rm -f "$DMG_PATH"
    echo "==> 生成 DMG 安装镜像: $DMG_PATH"
    for attempt in 1 2 3; do
        if hdiutil create \
            -volname "$PRODUCT_NAME" \
            -srcfolder "$STAGE_DIR" \
            -ov \
            -format UDZO \
            "$DMG_PATH" >/dev/null; then
            break
        fi
        if [[ "$attempt" -eq 3 ]]; then
            die "hdiutil create 连续失败 3 次: $DMG_PATH"
        fi
        echo "hdiutil create 第 ${attempt} 次失败，2 秒后重试..." >&2
        rm -f "$DMG_PATH"
        sleep 2
    done
    rm -rf "$STAGE_DIR"
    trap - EXIT
    if [[ "$SIGN_ID" != "-" ]]; then
        DMG_SIGN_ARGS=(--force)
        if [[ -n "$SIGN_KEYCHAIN" ]]; then
            DMG_SIGN_ARGS+=(--keychain "$SIGN_KEYCHAIN")
        fi
        if [[ "$USE_TIMESTAMP" -eq 1 ]]; then
            DMG_SIGN_ARGS+=(--timestamp)
        else
            DMG_SIGN_ARGS+=(--timestamp=none)
        fi
        codesign "${DMG_SIGN_ARGS[@]}" --sign "$SIGN_ID" "$DMG_PATH"
        codesign --verify --strict "$DMG_PATH"
    fi
fi

echo ""
echo "打包完成："
echo "  App: $APP_BUNDLE ($(du -sh "$APP_BUNDLE" | awk '{print $1}'))"
if [[ -n "$DMG_PATH" ]]; then
    echo "  DMG: $DMG_PATH ($(du -sh "$DMG_PATH" | awk '{print $1}'))"
fi
echo "  签名: $SIGN_ID ($BUNDLE_ID)"
