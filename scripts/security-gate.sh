#!/usr/bin/env bash
# Offline Automated Security Regression Gate for VemakuiaOS (zero sudo, ulimit -c 1).
set -euo pipefail

# Prevent any intentional escape test subprocess from writing core dumps.
ulimit -c 1

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

PASS=0
step() {
    echo "==> [SECURITY-GATE] $1"
}
ok() {
    PASS=$((PASS + 1))
    echo "    OK: $1"
}

step "1/3 P1/P2 security regression suites across hardened crates"
cargo test -p nfua-helperd-rs -- firewall ident packages registry
cargo test -p nfua-polkit-agent-rs -- classify secret
cargo test -p nfua-lockscreen-rs -- locker daemon
cargo test -p nfua-accounts-rs -- changes pictures autologin widgets
cargo test -p nfua-filedialog-rs -- fdcore file_jobs portal
cargo test -p nfua-network-agent-rs -- nm_dbus
cargo test -p nfua-security-rs -- checks safety
cargo test -p nfua-syscheck-rs -- eac privacy safety shell_report security_baseline
ok "P1/P2 crate security regression tests"

step "2/3 nfua-syscheck-rs --security-baseline --json (zero-write)"
BASELINE_JSON="$(NFUA_SYSCHECK_NO_WRITE=1 cargo run --quiet -p nfua-syscheck-rs -- --security-baseline --json --no-write)"
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["schema_version"] == 1
assert d["privacy_scrubbed"] is True
assert isinstance(d["active_lsms"], list)
assert isinstance(d["sysctls"], dict)
assert "boot_security" in d
assert "regressions" in d
print("    baseline: kernel={} ll_abi={} sysctls={}".format(
    d["kernel_release"], d["landlock_abi"], len(d["sysctls"])
))
' "$BASELINE_JSON"
ok "nfua-syscheck --security-baseline --json"

step "3/3 Hygiene & zero-personal-leak check on gate script"
if grep -rnE '/home/[a-zA-Z0-9._-]+/' scripts/security-gate.sh; then
    echo "FAIL: hardcoded personal /home path found" >&2
    exit 1
fi
ok "hygiene check (zero personal paths, zero sudo, ulimit -c 1)"

echo "SECURITY GATE PASSED ($PASS/3 stages)"
