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
