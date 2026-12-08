#!/bin/sh
# External OCI fixture. Run only as administrator in a disposable Linux VM.
set -eu
[ "$#" -eq 4 ] || {
    echo "usage: $0 /path/to/taru-init /path/to/taru-policy /path/to/runc /path/to/static-busybox" >&2
    exit 2
}
init=$1 policy=$2 runtime=$3 busybox=$4
[ "$(id -u)" -eq 0 ] || {
    echo "run this fixture as administrator in a disposable Linux VM" >&2
    exit 1
}
work=$(mktemp -d /run/taru-bpf.XXXXXX)
name=$(basename "$work")
cgroups=/sys/fs/cgroup/$name
pin_parent=/sys/fs/bpf/$(printf '%s' "$name" | tr . _)
pins=$pin_parent/enforcer
oci() { "$runtime" --root "$work/runc" --log "$work/runtime.log" --rootless=false "$@"; }
cleanup() {
    if [ "${own_cgroups:-0}" -eq 1 ]; then
        for tenant in a b; do
            oci delete --force "$tenant" >/dev/null 2>&1 || :
            if [ -d "$cgroups/$tenant" ]; then
                "$policy" retire "$pins" "$cgroups/$tenant" >/dev/null 2>&1 || :
                rmdir "$cgroups/$tenant" 2>/dev/null || :
            fi
        done
        if ! grep -qx 'populated 0' "$cgroups/cgroup.events"; then
            echo "workloads still active; preserving test state and enforcement at $pins" >&2
            exit 1
        fi
        rmdir "$cgroups"
    fi
    if [ "${own_pins:-0}" -eq 1 ]; then
        rm -f "$pins/link" "$pins/program" "$pins/taru_renew" "$pins/tenant_rules" "$pins/settings" "$pins/protected_files"
        rmdir "$pins"
    fi
    if [ "${own_parent:-0}" -eq 1 ]; then rmdir "$pin_parent"; fi
    # The fixture directory is unique and created above.
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
mkdir -m 700 "$pin_parent"
own_parent=1
mkdir "$cgroups"
own_cgroups=1
mkdir "$cgroups/a" "$cgroups/b"
printf 'taru-fixture\n' > "$work/fixture"
chmod 644 "$work/fixture"
if [ -e "$pins" ]; then
    echo "refusing to overwrite existing pins: $pins" >&2
    exit 1
fi
if "$init" verify "$pins"; then
    echo "reported ready without an enforcer" >&2
    exit 1
fi
"$init" install "$pins" "$cgroups" "$work/fixture"
own_pins=1
before=$("$init" verify "$pins")

wait_line() {
    for unused in $(seq 1 100); do
        if grep -qx "$2" "$1"; then return 0; fi
        sleep 0.05
    done
    cat "$1" >&2
    echo "missing expected line: $2" >&2
    return 1
}

start_fixture() {
    bundle=$work/$1
    if ! oci run --detach --bundle "$bundle" "$1" > "$bundle/log" 2>&1; then
        cat "$bundle/log" >&2
        [ ! -f "$work/runtime.log" ] || cat "$work/runtime.log" >&2
        exit 1
    fi
    wait_line "$bundle/log" unregistered-denied
}

for tenant in a b; do
    bundle=$work/$tenant
    mkdir -p "$bundle/rootfs/bin" "$bundle/gate"
    cp "$busybox" "$bundle/rootfs/bin/busybox"
    chmod 755 "$bundle/rootfs/bin/busybox" "$bundle/gate"
    (
        cat > "$bundle/config.json" <<EOF
{
  "ociVersion": "1.0.2",
  "root": {"path":"rootfs","readonly":true},
  "mounts": [
    {"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","mode=755"]},
    {"destination":"/fixture","type":"bind","source":"$work/fixture","options":["bind","ro","nosuid","nodev","noexec"]},
    {"destination":"/gate","type":"bind","source":"$bundle/gate","options":["bind","ro","nosuid","nodev","noexec"]}
  ],
  "process": {
    "terminal":false,
    "user":{"uid":65534,"gid":65534},
    "args":["/bin/busybox","sh","/probe"],
    "cwd":"/",
    "noNewPrivileges":true
  },
  "linux":{
    "cgroupsPath":"/$name/$tenant/workload",
    "namespaces":[{"type":"mount"},{"type":"pid"},{"type":"ipc"},{"type":"uts"},{"type":"network"}]
  }
}
EOF
        cat > "$bundle/rootfs/probe" <<'EOF'
set -eu
if result=$(/bin/busybox cat /fixture 2>&1); then
    echo "unexpected read before registration"
    exit 1
fi
case "$result" in *"Permission denied"*) echo unregistered-denied;; *) echo "$result"; exit 1;; esac
while [ ! -f /gate/go ]; do /bin/busybox sleep 0.05; done
if result=$(/bin/busybox cat /fixture 2>&1); then
    [ "$result" = taru-fixture ]
    echo allowed
else
    case "$result" in *"Permission denied"*) echo denied;; *) echo "$result"; exit 1;; esac
fi
EOF
    )
    start_fixture "$tenant"
done

if "$policy" register "$pins" "$cgroups" allow; then
    echo "registered the managed root as a tenant" >&2
    exit 1
fi
"$policy" register "$pins" "$cgroups/a" allow
"$policy" register "$pins" "$cgroups/b" deny
if "$policy" register "$pins" "$cgroups/b" allow; then
    echo "duplicate registration replaced B's rule" >&2
    exit 1
fi
if "$policy" retire "$pins" "$cgroups/a"; then
    echo "retired a live workload" >&2
    exit 1
fi
"$policy" inspect "$pins" "$cgroups/a" | grep '^allow:'
"$policy" inspect "$pins" "$cgroups/b" | grep '^deny:'
[ "$before" = "$("$init" install "$pins" "$cgroups" "$work/fixture")" ]
touch "$work/a/gate/go" "$work/b/gate/go"
wait_line "$work/a/log" allowed
wait_line "$work/b/log" denied
[ "$(cat "$work/fixture")" = taru-fixture ]
for tenant in a b; do
    oci delete --force "$tenant"
    "$policy" retire "$pins" "$cgroups/$tenant"
    if "$policy" inspect "$pins" "$cgroups/$tenant"; then
        echo "policy survived retirement: $tenant" >&2
        exit 1
    fi
done
rmdir "$cgroups/a"
mkdir "$cgroups/a"
rm "$work/a/gate/go"
start_fixture a
touch "$work/a/gate/go"
wait_line "$work/a/log" denied
oci delete --force a
echo "PASS: one shared enforcer allowed A, denied B, and left the host read unaffected"
