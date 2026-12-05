# RabbitControl macOS 常用开发指令

default:
    @just --list

c crate:
    cargo check -p {{crate}}

ct crate:
    cargo check -p {{crate}} --tests

t crate:
    cargo test -p {{crate}}

cw:
    cargo check --workspace

ta:
    cargo test --workspace -- --test-threads=1

f:
    cargo fmt --all
    cargo clippy --workspace --all-targets -- -D warnings

ui-check:
    #!/usr/bin/env bash
    set -euo pipefail
    while IFS= read -r f; do
        node --check "$f"
    done < <(find crates/rc-ui/ui/assets/js -name '*.js' | sort)
    node -e "const v = require('./crates/rc-ui/ui/assets/js/validate.js'); if (v.validateTargetAddr('127.0.0.1') !== '' || v.validateTargetAddr('127.0.0.1 bad') === '') process.exit(1);"
    UI_FILES=()
    while IFS= read -r f; do UI_FILES+=("$f"); done < <(find crates/rc-ui/ui/assets/js -name '*.js' | sort)
    while IFS= read -r f; do UI_FILES+=("$f"); done < <(find crates/rc-ui/ui -maxdepth 1 -name '*.html' | sort)
    if grep -nE '\.innerHTML\b|\.insertAdjacentHTML\b|\.outerHTML\b|document\.write\s*\(' "${UI_FILES[@]}"; then
        echo "UI scripts and pages must not use .innerHTML, .insertAdjacentHTML, .outerHTML, or document.write" >&2
        exit 1
    fi
    python3 -c '
    import glob, re, sys
    for path in sorted(glob.glob("crates/rc-ui/ui/*.html")):
        text = open(path, encoding="utf-8").read()
        for m in re.finditer(r"<script\b[^>]*>(.*?)</script>", text, re.S | re.I):
            if m.group(1).strip():
                sys.exit(f"Inline <script> block forbidden in {path}")
    '
    for s in scripts/*.sh; do
        bash -n "$s"
    done
    python3 -c '
    import json, re, sys
    cargo_text = open("Cargo.toml", encoding="utf-8").read()
    m_sec = re.search(r"(?ms)^\[workspace\.package\]\s*(.*?)(?:^\[|\Z)", cargo_text)
    m_ver = re.search(r"(?m)^\s*version\s*=\s*\"([^\"]+)\"", m_sec.group(1)) if m_sec else None
    cargo_ver = m_ver.group(1).strip() if m_ver else ""
    tauri_ver = str(json.load(open("crates/rc-ui/tauri.conf.json", encoding="utf-8")).get("version", "")).strip()
    if not cargo_ver or cargo_ver != tauri_ver:
        sys.exit(f"Version mismatch: Cargo.toml={cargo_ver!r} vs tauri.conf.json={tauri_ver!r}")
    '
    python3 -c '
    import os, re, sys
    bad = []
    for dirpath, _, filenames in os.walk("crates"):
        for fn in sorted(filenames):
            if not fn.endswith(".rs"):
                continue
            p = os.path.join(dirpath, fn)
            norm = p.replace(os.sep, "/")
            if "/src/" not in norm or fn == "tests.rs" or "/tests/" in norm or fn.endswith("_tests.rs") or fn == "test_support.rs":
                continue
            text = open(p, encoding="utf-8").read()
            if re.search(r"^\s*#\[(?:tokio::)?test(?:\b|\()", text, re.M) or re.search(r"#\[cfg\([^\n]*test[^\n]*\)\]\s*\n(?:#\[[^\n]+\]\s*\n)*\s*mod\s+tests\s*\{", text):
                bad.append(norm)
    if bad:
        sys.exit("Inline tests forbidden in production .rs files:\n" + "\n".join(bad))
    '
    python3 -c '
    import os, sys
    over = []
    for dirpath, _, filenames in os.walk("crates"):
        for fn in sorted(filenames):
            if not fn.endswith(".rs"):
                continue
            p = os.path.join(dirpath, fn)
            norm = p.replace(os.sep, "/")
            if "/src/" not in norm or fn == "tests.rs" or "/tests/" in norm or fn.endswith("_tests.rs") or fn == "test_support.rs":
                continue
            n = sum(1 for _ in open(p, encoding="utf-8"))
            if n > 1200:
                over.append(f"{n:5d} {norm}")
    for dirpath, _, filenames in os.walk("crates/rc-ui/ui/assets/js"):
        for fn in sorted(filenames):
            if not fn.endswith(".js"):
                continue
            p = os.path.join(dirpath, fn)
            norm = p.replace(os.sep, "/")
            n = sum(1 for _ in open(p, encoding="utf-8"))
            if n > 1200:
                over.append(f"{n:5d} {norm}")
    if over:
        sys.exit("Production .rs/.js files exceeding 1200-line hard limit:\n" + "\n".join(over))
    '
    python3 -c '
    import os, plistlib, sys
    required_entitlements = [
        "crates/rc-ui/entitlements/RabbitControl.entitlements",
        "crates/rc-ui/entitlements/RabbitControlHelper.entitlements",
    ]
    forbidden_prefixes = (
        "com.apple.developer.",
        "application-identifier",
        "com.apple.application-identifier",
        "keychain-access-groups",
        "com.apple.security.application-groups",
        "com.apple.security.get-task-allow",
        "aps-environment",
    )
    for p in required_entitlements + ["crates/rc-ui/Info.plist"]:
        if not os.path.isfile(p):
            sys.exit(f"Required plist missing: {p}")
        with open(p, "rb") as f:
            data = plistlib.load(f)
        if p.endswith(".entitlements"):
            if not data:
                sys.exit(f"Entitlements plist must not be empty: {p}")
            for k in data:
                if any(k == fp or k.startswith(fp) for fp in forbidden_prefixes):
                    sys.exit(f"Restricted entitlement {k!r} forbidden in {p}")
    '

v: f ui-check ta
    @echo "✓ all checks passed"

clean-disk:
    ./scripts/clean-disk.sh

clean:
    cargo clean

dev-cert:
    ./scripts/macos-dev-run.sh check-cert

dev-probe:
    ./scripts/macos-dev-run.sh cli -- probe --json

dev-cli *args:
    ./scripts/macos-dev-run.sh cli {{args}}

dev-test crate *args:
    ./scripts/macos-dev-run.sh test {{crate}} {{args}}

dev-ui *args:
    ./scripts/macos-dev-run.sh ui {{args}}

package-macos *args:
    ./scripts/package-macos.sh {{args}}

ui:
    cargo run -p rc-ui

ui-preview port="8791":
    cd crates/rc-ui/ui && python3 -m http.server {{port}}
