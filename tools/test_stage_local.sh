#!/usr/bin/env bash
# Lightweight self-check for tools/stage-local.sh (no real ~/.local/libexec/nfua writes).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STAGE_SH="$REPO_ROOT/tools/stage-local.sh"
ME="$(id -un)"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "1) bash -n syntax check"
bash -n "$STAGE_SH"

echo "2) OPSEC check: generic /home/user, /home/example, and /home/home locale bytes must PASS"
DUMMY_CLEAN="$TMP_DIR/dummy-clean"
printf 'hello /home/user/project /home/example/demo /homemanca /home/home yok/home\n' > "$DUMMY_CLEAN"
"$STAGE_SH" --opsec-check "$DUMMY_CLEAN"

echo "3) OPSEC check: /home/<current-user>/secret must FAIL"
DUMMY_PATH_LEAK="$TMP_DIR/dummy-path-leak"
printf 'config at /home/%s/secret/token\n' "$ME" > "$DUMMY_PATH_LEAK"
if "$STAGE_SH" --opsec-check "$DUMMY_PATH_LEAK" 2>/dev/null; then
    echo "FAIL: expected OPSEC check to reject /home/<current-user>/secret" >&2
    exit 1
fi

echo "4) OPSEC check: bare <current-user> must FAIL"
DUMMY_USER_LEAK="$TMP_DIR/dummy-user-leak"
printf 'built by %s on workstation\n' "$ME" > "$DUMMY_USER_LEAK"
if "$STAGE_SH" --opsec-check "$DUMMY_USER_LEAK" 2>/dev/null; then
    echo "FAIL: expected OPSEC check to reject bare <current-user>" >&2
    exit 1
fi

echo "5) Dry-run and independent staging test with mock cargo"
MOCK_TARGET="$TMP_DIR/target"
MOCK_DEST="$TMP_DIR/dest"
MOCK_CARGO="$TMP_DIR/mock-cargo"
mkdir -p "$MOCK_TARGET/release-fast"

cat > "$MOCK_CARGO" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [[ "\${1:-}" == "metadata" ]]; then
    exec cargo "\$@"
fi
# Build mock: nfua-wm succeeds cleanly, nfua-shell-bin leaks username.
pkg=""
for ((i=1; i<=\$#; i++)); do
    arg="\${!i}"
    if [[ "\$arg" == "-p" ]]; then
        next=\$((i + 1))
        pkg="\${!next}"
    fi
done
if [[ "\$pkg" == "nfua-wm-rs" ]]; then
    printf '#!/bin/sh\necho /home/user/ok /home/home\n' > "$MOCK_TARGET/release-fast/nfua-wm"
    chmod 0755 "$MOCK_TARGET/release-fast/nfua-wm"
    exit 0
elif [[ "\$pkg" == "nfua-shell-bin" ]]; then
    printf '#!/bin/sh\necho /home/%s/leak\n' "$ME" > "$MOCK_TARGET/release-fast/nfua-shell-bin"
    chmod 0755 "$MOCK_TARGET/release-fast/nfua-shell-bin"
    exit 0
fi
exit 1
EOF
chmod +x "$MOCK_CARGO"

# Dry-run on clean nfua-wm must exit 0 and leave MOCK_DEST untouched.
CARGO="$MOCK_CARGO" CARGO_TARGET_DIR="$MOCK_TARGET" \
    "$STAGE_SH" --dry-run --dest "$MOCK_DEST" nfua-wm
if [[ -e "$MOCK_DEST/nfua-wm" ]]; then
    echo "FAIL: --dry-run must not write to dest" >&2
    exit 1
fi

# Independent staging: nfua-wm succeeds and stages, nfua-shell-bin fails OPSEC, overall exit != 0.
set +e
CARGO="$MOCK_CARGO" CARGO_TARGET_DIR="$MOCK_TARGET" \
    "$STAGE_SH" --dest "$MOCK_DEST" nfua-wm nfua-shell-bin
rc=$?
set -e
if [[ "$rc" -eq 0 ]]; then
    echo "FAIL: expected non-zero exit when one target fails OPSEC" >&2
    exit 1
fi
if [[ ! -x "$MOCK_DEST/nfua-wm" ]]; then
    echo "FAIL: nfua-wm should have been staged independently" >&2
    exit 1
fi
if [[ -e "$MOCK_DEST/nfua-shell-bin" ]]; then
    echo "FAIL: leaking nfua-shell-bin must not be staged" >&2
    exit 1
fi

echo "ALL stage-local tests PASSED"
