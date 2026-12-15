#!/usr/bin/env bash
# Fast local developer binary staging for NFUA OS Rust binaries.
# Default profile: release-fast (thin LTO, 16 codegen units).
# Pass --release for full fat-LTO release profile.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"

PROFILE="release-fast"
DRY_RUN=0
DEST_DIR="${HOME}/.local/libexec/nfua"
TARGETS=()

usage() {
    cat <<'EOF'
Usage: tools/stage-local.sh [OPTIONS] [TARGET...]

Options:
  --release            Build with --profile release (default: release-fast)
  --dry-run            Build and run OPSEC check without copying to dest
  --dest <dir>         Stage binaries into <dir> (default: $HOME/.local/libexec/nfua)
  --opsec-check <bin>  Run OPSEC strings check on <bin> and exit
  -h, --help           Show this help

Targets default to: nfua-wm nfua-shell-bin
EOF
}

opsec_check() {
    local bin="$1"
    if [[ ! -f "$bin" ]]; then
        echo "FAIL: binary not found for OPSEC check: $bin" >&2
        return 1
    fi
    local me
    me="$(id -un)"
    local leaks
    leaks="$(strings -n 6 "$bin" | grep -iE "(${me}|/home/[a-z0-9._-]+/)" | grep -viE "/home/(user|example)/" || true)"
    if [[ -n "$leaks" ]]; then
        echo "FAIL: OPSEC leak detected in $bin:" >&2
        printf '%s\n' "$leaks" | head -n 20 >&2
        return 1
    fi
    return 0
}

resolve_target() {
    local name="$1"
    if command -v python3 >/dev/null 2>&1; then
        local resolved
        if resolved="$(
            cd "$REPO_ROOT" && "${CARGO:-cargo}" metadata --no-deps --format-version 1 \
                | python3 -c '
import json, sys
req = sys.argv[1]
meta = json.load(sys.stdin)
for pkg in meta.get("packages", []):
    bins = [t["name"] for t in pkg.get("targets", []) if "bin" in t.get("kind", [])]
    if req in bins:
        print(f"{pkg[\"name\"]} {req}")
        sys.exit(0)
for pkg in meta.get("packages", []):
    if pkg["name"] == req:
        bins = [t["name"] for t in pkg.get("targets", []) if "bin" in t.get("kind", [])]
        if bins:
            print(f"{pkg[\"name\"]} {bins[0]}")
            sys.exit(0)
sys.exit(1)
' "$name" 2>/dev/null
        )"; then
            printf '%s\n' "$resolved"
            return 0
        fi
    fi

    case "$name" in
        nfua-wm)
            printf '%s %s\n' "nfua-wm-rs" "nfua-wm"
            ;;
        nfua-shell-bin|nfua-cap|nfua-capture-d)
            printf '%s %s\n' "$name" "$name"
            ;;
        *-rs)
            printf '%s %s\n' "$name" "${name%-rs}"
            ;;
        *)
            if [[ -d "$REPO_ROOT/apps/${name}-rs" ]]; then
                printf '%s %s\n' "${name}-rs" "$name"
            else
                printf '%s %s\n' "$name" "$name"
            fi
            ;;
    esac
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)
            PROFILE="release"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --dest)
            if [[ $# -lt 2 ]]; then
                echo "error: --dest requires a directory argument" >&2
                exit 2
            fi
            DEST_DIR="$2"
            shift 2
            ;;
        --opsec-check)
            if [[ $# -lt 2 ]]; then
                echo "error: --opsec-check requires a binary path" >&2
                exit 2
            fi
            opsec_check "$2"
            exit $?
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            while [[ $# -gt 0 ]]; do
                TARGETS+=("$1")
                shift
            done
            ;;
        -*)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            TARGETS+=("$1")
            shift
            ;;
    esac
done

if [[ ${#TARGETS[@]} -eq 0 ]]; then
    TARGETS=("nfua-wm" "nfua-shell-bin")
fi

staged=0
failed=0

for target in "${TARGETS[@]}"; do
    read -r pkg bin < <(resolve_target "$target")
    echo "==> [$PROFILE] building $bin (package: $pkg)"

    if ! (cd "$REPO_ROOT" && RUSTFLAGS="--remap-path-prefix=${HOME}=/src" "${CARGO:-cargo}" build --profile "$PROFILE" -p "$pkg" --bin "$bin"); then
        echo "FAIL: build failed for $target ($pkg / $bin)" >&2
        failed=$((failed + 1))
        continue
    fi

    bin_path="$TARGET_DIR/$PROFILE/$bin"
    if [[ ! -f "$bin_path" ]]; then
        echo "FAIL: expected built binary missing: $bin_path" >&2
        failed=$((failed + 1))
        continue
    fi

    if ! opsec_check "$bin_path"; then
        failed=$((failed + 1))
        continue
    fi

    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "DRY-RUN: would stage $bin_path -> $DEST_DIR/$bin"
        staged=$((staged + 1))
        continue
    fi

    if ! mkdir -p "$DEST_DIR"; then
        echo "FAIL: could not create destination dir: $DEST_DIR" >&2
        failed=$((failed + 1))
        continue
    fi

    tmp_dst="$DEST_DIR/.${bin}.tmp.$$"
    if cp -f "$bin_path" "$tmp_dst" && chmod 0755 "$tmp_dst" && mv -f "$tmp_dst" "$DEST_DIR/$bin"; then
        echo "STAGED: $DEST_DIR/$bin"
        staged=$((staged + 1))
    else
        rm -f "$tmp_dst"
        echo "FAIL: atomic stage failed for $bin -> $DEST_DIR/$bin" >&2
        failed=$((failed + 1))
    fi
done

echo "==> summary: staged=$staged failed=$failed profile=$PROFILE"
if [[ "$failed" -gt 0 ]]; then
    exit 1
fi
