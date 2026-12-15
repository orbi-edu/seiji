#!/usr/bin/env bash
# Root test of the Linux tenant helpers (exec-as, kill-as, tenant provision).
#
#   cargo build --locked --bin seiji && sudo scripts/ci-linux-root.sh target/debug/seiji
#
# It changes the host: it installs the binary as /usr/local/bin/seiji and deploy/sudoers.seiji as
# /etc/sudoers.d/seiji, and creates the daemon account `seiji` and test accounts `seiji-ci*`. It
# removes what it created when it ends. Run it only on a throwaway machine: a CI runner or a
# container.
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 1; }
[ $# = 1 ] || { echo "usage: $0 <seiji binary>" >&2; exit 1; }
bin=$(realpath "$1")
repo=$(cd "$(dirname "$0")/.." && pwd)
cd /

helper=/usr/local/bin/seiji
work=$(mktemp -d)
created=()
cleanup() {
    for user in seiji-citest seiji-citest2 seiji-cioutsider seiji-cisystem seiji-ciadmin; do
        userdel -r "$user" >/dev/null 2>&1 || true
    done
    for item in "${created[@]}"; do
        case $item in
            user:*) userdel -r "${item#user:}" >/dev/null 2>&1 || true ;;
            group:*) groupdel "${item#group:}" >/dev/null 2>&1 || true ;;
            file:*) rm -f "${item#file:}" ;;
        esac
    done
    rm -rf "$work"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
expect_eq() { [ "$1" = "$2" ] || fail "$3: got '$1', want '$2'"; }
# refused <extended regex the error must match> <command...>
refused() {
    local want=$1 out
    shift
    if out=$("$@" 2>&1); then fail "not refused: $*"; fi
    grep -Eq "$want" <<<"$out" || fail "$*: got '$out', want /$want/"
}
# What sudo (and sudo-rs, the default on recent Ubuntu) prints when a command is not allowed.
sudo_denied="a password is required|I'm afraid I can't do that"
# The daemon's own path to the helpers: `sudo -n <helper> ...` as the account `seiji`.
as_daemon() { sudo -u seiji -- sudo -n "$helper" "$@"; }

[ -e "$helper" ] || created+=("file:$helper")
install -o root -g root -m 755 "$bin" "$helper"
visudo -cf "$repo/deploy/sudoers.seiji" >/dev/null
[ -e /etc/sudoers.d/seiji ] || created+=("file:/etc/sudoers.d/seiji")
install -o root -g root -m 440 "$repo/deploy/sudoers.seiji" /etc/sudoers.d/seiji
if ! getent passwd seiji >/dev/null; then
    useradd --system --user-group --home-dir /var/lib/seiji --create-home --shell /usr/sbin/nologin seiji
    created+=("user:seiji")
fi
getent group seiji-tenants >/dev/null || created+=("group:seiji-tenants")

cat >"$work/seiji.json" <<'EOF'
{
  "seats": 1,
  "capacity": { "ios": 0, "android": 0 },
  "defaultQuota": { "monthlyMinutes": 60, "maxConcurrent": 1, "maxLeaseMinutes": 30, "idleMinutes": 10 },
  "isolation": { "mode": "os_user" }
}
EOF
# The tenant writes pidfiles here, as Runner sets up <dataDir>/run/pids.
chmod 711 "$work"
install -d -o seiji -m 1733 "$work/pids"

# Provisioning.
out=$("$helper" tenant provision -c "$work/seiji.json" citest)
case $out in "Linux account seiji-citest ready (uid "*) ;; *) fail "provision printed '$out'" ;; esac
"$helper" tenant provision -c "$work/seiji.json" citest2 >/dev/null
uid=$(id -u seiji-citest)
[ "$uid" -ge 1000 ] || fail "tenant uid $uid is below 1000"
tenants=$(getent group seiji-tenants | cut -d: -f3)
IFS=: read -r _ _ _ _ _ home shell < <(getent passwd seiji-citest)
expect_eq "$home" /home/seiji-citest "home"
expect_eq "$shell" /usr/sbin/nologin "shell"
expect_eq "$(stat -c %a "$home")" 700 "home mode"
expect_eq "$(stat -c %U "$home")" seiji-citest "home owner"
expect_eq "$(passwd -S seiji-citest | cut -d' ' -f2)" L "password state"
expect_eq "$(id -g seiji-citest)" "$tenants" "primary group"
if getent group kvm >/dev/null; then
    id -nG seiji-citest | tr ' ' '\n' | grep -qx kvm || fail "seiji-citest is not in kvm"
fi
ok "provision creates a locked tenant with a private home"

chmod 755 "$home"
"$helper" tenant provision -c "$work/seiji.json" citest >/dev/null
expect_eq "$(stat -c %a "$home")" 700 "home mode after repair"
ok "provision repairs a tenant"

# exec-as through the daemon's sudo rule.
expect_eq "$(as_daemon exec-as seiji-citest --pidfile "$work/pids/id.pid" -- /usr/bin/id -u)" "$uid" "uid"
expect_eq "$(as_daemon exec-as seiji-citest -- /usr/bin/id -g)" "$(id -g seiji-citest)" "gid"
expect_eq "$(as_daemon exec-as seiji-citest -- /usr/bin/id -G)" "$(id -G seiji-citest)" "groups"
for gid in $(as_daemon exec-as seiji-citest -- /usr/bin/id -G); do
    [ "$gid" != 0 ] || fail "the tenant kept the root group"
done
as_daemon exec-as seiji-citest -- /usr/bin/id -G | tr ' ' '\n' | grep -qx "$tenants" || fail "no seiji-tenants in the tenant's groups"
expect_eq "$(stat -c '%U %a' "$work/pids/id.pid")" "seiji-citest 644" "pidfile owner and mode"
grep -qx '[0-9][0-9]*' "$work/pids/id.pid" || fail "pidfile holds '$(cat "$work/pids/id.pid")'"
ok "exec-as runs /usr/bin/id as the tenant and writes the pidfile as the tenant"

env_out=$(as_daemon exec-as seiji-citest --env FOO=bar -- /usr/bin/env)
for line in HOME=/home/seiji-citest USER=seiji-citest LOGNAME=seiji-citest SHELL=/bin/sh FOO=bar; do
    grep -qx "$line" <<<"$env_out" || fail "no $line in the tenant's environment"
done
if grep -q '^SUDO_' <<<"$env_out"; then fail "sudo's environment reached the tenant"; fi
expect_eq "$(as_daemon exec-as seiji-citest -- /bin/pwd)" /home/seiji-citest "default cwd"
expect_eq "$(as_daemon exec-as seiji-citest --cwd /tmp -- /bin/pwd)" /tmp "--cwd"
ok "exec-as clears the environment and starts in the home"

refused "$sudo_denied" as_daemon exec-as seiji-citest -- /usr/bin/sudo -n /usr/bin/true
refused "Permission denied" as_daemon exec-as seiji-citest -- /bin/ls /home/seiji-citest2
refused "Permission denied" sudo -u seiji -- /bin/ls /home/seiji-citest
refused "must run as root \(through sudo\)" sudo -u seiji -- "$helper" exec-as seiji-citest -- /usr/bin/id
refused "$sudo_denied" sudo -u seiji -- sudo -n "$helper" exec-drop seiji-citest -- /usr/bin/id
refused "$sudo_denied" sudo -u seiji -- sudo -n "$helper" tenant provision citest
ok "the tenant cannot regain root or read another home; the daemon has no other root command"

# kill-as.
as_daemon exec-as seiji-citest --pidfile "$work/pids/sleep.pid" -- /bin/sleep 300 &
job=$!
for _ in $(seq 50); do [ -s "$work/pids/sleep.pid" ] && break; sleep 0.1; done
pgid=$(cat "$work/pids/sleep.pid")
as_daemon exec-as seiji-citest2 --pidfile "$work/pids/other.pid" -- /bin/sleep 300 &
other_job=$!
for _ in $(seq 50); do [ -s "$work/pids/other.pid" ] && break; sleep 0.1; done
other=$(cat "$work/pids/other.pid")
refused "Operation not permitted" as_daemon kill-as seiji-citest "$other" 15
kill -0 "$other" || fail "kill-as reached another tenant's process"
refused "refusing pgid 1" as_daemon kill-as seiji-citest 1 15
as_daemon kill-as seiji-citest "$pgid" 15
wait "$job" 2>/dev/null || true
if kill -0 "$pgid" 2>/dev/null; then fail "kill-as did not stop the tenant's process"; fi
as_daemon kill-as seiji-citest2 "$other" 15
wait "$other_job" 2>/dev/null || true
ok "kill-as signals only the tenant's own processes"

# Accounts that are not tenants.
refused 'no Linux account "seiji-cinobody"' as_daemon exec-as seiji-cinobody -- /usr/bin/id
refused '"root" is a system account' as_daemon exec-as root -- /usr/bin/id
refused '"root" is a system account' as_daemon kill-as root 2 15
useradd --create-home seiji-cioutsider
refused '"seiji-cioutsider" is not in "seiji-tenants"' as_daemon exec-as seiji-cioutsider -- /usr/bin/id
refused '"seiji-cioutsider" is not in "seiji-tenants"' as_daemon kill-as seiji-cioutsider 2 15
refused 'already exists and is not a Seiji tenant account' "$helper" tenant provision -c "$work/seiji.json" cioutsider
useradd --system --no-create-home --groups seiji-tenants seiji-cisystem
refused '"seiji-cisystem" is a system account' as_daemon exec-as seiji-cisystem -- /usr/bin/id
admins=0
for group in sudo wheel adm root; do
    getent group "$group" >/dev/null || continue
    useradd --create-home --groups "seiji-tenants,$group" seiji-ciadmin
    refused '"seiji-ciadmin" is an admin; refusing' as_daemon exec-as seiji-ciadmin -- /usr/bin/id
    refused '"seiji-ciadmin" is an admin; refusing' as_daemon kill-as seiji-ciadmin 2 15
    userdel -r seiji-ciadmin >/dev/null 2>&1
    admins=$((admins + 1))
done
[ "$admins" -ge 2 ] || fail "no admin group to test"
ok "exec-as and kill-as refuse unknown, outside, system and admin accounts"

echo "PASS"
