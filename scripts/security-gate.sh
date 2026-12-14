#!/usr/bin/env bash
# Offline Automated Security Regression Gate for NFUA OS (zero sudo, ulimit -c 1).
set -euo pipefail

# Prevent any intentional seccomp/escape test subprocess from writing core dumps.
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

step "1/5 nfua-cap Landlock (ABI v1-v11) + Seccomp + SO_PEERPIDFD escape suite"
cargo test -p nfua-cap
ok "nfua-cap unit + forked escape tests"

step "2/5 nfua-cap CLI probe & opt-in exec smoke"
PROBE_JSON="$(cargo run --quiet -p nfua-cap -- probe --json)"
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert "landlock_abi" in d and "seccomp_filter" in d and "peerpidfd" in d
assert isinstance(d["active_lsms"], list)
print("    probe: landlock_abi={} seccomp={} peerpidfd={}".format(
    d["landlock_abi"], d["seccomp_filter"], d["peerpidfd"]
))
' "$PROBE_JSON"
cargo run --quiet -p nfua-cap -- exec --profile optin-default -- /usr/bin/true
ok "nfua-cap CLI probe + exec"

step "3/5 P1/P2 security regression suites across hardened crates"
cargo test -p nfua-helperd-rs -- firewall ident packages registry
cargo test -p nfua-polkit-agent-rs -- classify secret
cargo test -p nfua-lockscreen-rs -- locker daemon
cargo test -p nfua-accounts-rs -- changes pictures autologin widgets
cargo test -p nfua-phonelink-rs -- tls daemon
cargo test -p nfua-filedialog-rs -- fdcore file_jobs portal
cargo test -p nfua-network-agent-rs -- nm_dbus
cargo test -p nfua-security-rs -- checks safety
cargo test -p nfua-syscheck-rs -- eac privacy safety shell_report security_baseline
ok "P1/P2 crate security regression tests"

step "4/5 nfua-syscheck-rs --security-baseline --json (zero-write)"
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

step "5/5 Hygiene & zero-personal-leak check on nfua-cap + gate script"
if grep -rnE '/home/[a-zA-Z0-9._-]+/' crates/nfua-cap/src crates/nfua-cap/tests scripts/security-gate.sh; then
    echo "FAIL: hardcoded personal /home path found" >&2
    exit 1
fi
ok "hygiene check (zero personal paths, zero sudo, ulimit -c 1)"

echo "SECURITY GATE PASSED ($PASS/5 stages)"
