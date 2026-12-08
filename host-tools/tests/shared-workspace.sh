#!/bin/sh
# Run as administrator on a disposable BPF-capable Linux host.
set -eu
[ "$#" -eq 5 ] || {
    echo "usage: $0 TARU_INIT TARU_POLICY SHARED_SHELL BWRAP STATIC_BUSYBOX" >&2
    exit 2
}
[ "$(id -u)" -eq 0 ]
init=$1 policy=$2 client=$3 bwrap=$4 busybox=$5
root=$(mktemp -d /run/taru-shared-XXXXXX)
name=$(basename "$root")
managed=/sys/fs/cgroup/$name
execution=$managed/app-65534
pins=/sys/fs/bpf/$name/enforcer
socket=$root/executor.sock
peer_dir=$root/peer
peer_socket=$peer_dir/executor.sock
peer_execution=$managed/app-65531
stop() {
    if [ -n "${server:-}" ]; then
        kill -KILL "$server" 2>/dev/null || :
        wait "$server" 2>/dev/null || :
        server=
    fi
}
cleanup() {
    stop
    stop_peer
    if [ -d "$peer_execution" ]; then
        printf 1 > "$peer_execution/cgroup.kill"
    fi
    for pid in ${tcp_server:-} ${udp_server:-} ${http_server:-} ${https_server:-}; do
        kill "$pid" 2>/dev/null || :
        wait "$pid" 2>/dev/null || :
    done
    if [ -d "$execution" ]; then
        printf 1 > "$execution/cgroup.kill"
        wait_empty
        "$policy" retire "$pins" "$execution" 2>/dev/null || :
        rmdir "$execution"
    fi
    if [ -d "$peer_execution" ]; then
        wait_empty
        "$policy" retire "$pins" "$peer_execution" 2>/dev/null || :
        rmdir "$peer_execution"
    fi
    rmdir "$managed"
    rm -f "$pins/link" "$pins/program" "$pins/taru_renew" "$pins/tenant_rules" "$pins/settings" "$pins/protected_files"
    rmdir "$pins" "$(dirname "$pins")"
    rm -f "$socket" "$root/service.lock" "$root/server.log" "$root/client.log" \
        "$root/client.log.probe" "$root/client.log.held" "$root/client.log.mapping" "$root/pause.log" "$root/echo" "$root/workers.json" \
        "$root/broker-only" \
        "$root/workspace/fixture" "$root/workspace/named" "$root/workspace/saved" "$root/workspace/package"
    if [ -d "$root/approvals" ]; then
        rm -f "$root/approvals/decisions.lock"
        rmdir "$root/approvals"
    fi
    rm -f "$peer_socket" "$peer_dir/service.lock" "$peer_dir/server.log" \
        "$peer_dir/client.log" "$peer_dir/workers.json" "$peer_dir/approvals/decisions.lock"
    if [ -d "$peer_dir/approvals" ]; then rmdir "$peer_dir/approvals"; fi
    rmdir "$peer_dir"
    rmdir "$root/workspace" "$root"
}
wait_empty() {
    for unused in $(seq 1 100); do
        if grep -qx 'populated 0' "$managed/cgroup.events"; then return 0; fi
        sleep 0.05
    done
    echo "execution cgroup did not empty" >&2
    return 1
}
as_app() { "$busybox" chpst -u 65534:65534 "$client" "$socket" "$@"; }
as_peer() { "$busybox" chpst -u 65531:65531 "$client" "$peer_socket" "$@"; }
stop_peer() {
    if [ -n "${peer_server:-}" ]; then
        kill -KILL "$peer_server" 2>/dev/null || :
        wait "$peer_server" 2>/dev/null || :
        peer_server=
    fi
}
start_peer() {
    TARU_RESOURCE_READS='{"named":"allow"}' TARU_WORKER_CONFIG="$peer_dir/workers.json" "$policy" serve "$peer_socket" "$pins" "$managed" "$root/workspace" \
        "$root/workspace/fixture" "$bwrap" "$busybox" 65531 65530 65530 ask \
        >> "$peer_dir/server.log" 2>&1 &
    peer_server=$!
    for unused in $(seq 1 100); do
        if as_peer ':' >/dev/null 2>&1; then return 0; fi
        kill -0 "$peer_server" 2>/dev/null || break
        sleep 0.05
    done
    cat "$peer_dir/server.log" >&2
    return 1
}
review() { action=$1; shift; "$policy" "$action" "$socket" "$@"; }
begin_ask() {
    "$busybox" chpst -u 65534:65534 "$client" "$socket" "$1" "${2:-fixture}" \
        > "$root/client.log" 2>&1 &
    client_pid=$!
    for unused in $(seq 1 100); do
        preview=$(review pending)
        if [ -n "$preview" ]; then
            request=$(printf '%s\n' "$preview" | sed -n 's/.*"id":"\([a-f0-9-]*\)".*/\1/p')
            [ -n "$request" ]
            grep -qx 'populated 0' "$execution/cgroup.events"
            return 0
        fi
        kill -0 "$client_pid" 2>/dev/null || break
        sleep 0.05
    done
    cat "$root/client.log" >&2
    return 1
}
wait_populated() {
    for unused in $(seq 1 100); do
        if [ -r "$execution/cgroup.events" ] &&
            grep -qx 'populated 1' "$execution/cgroup.events"; then return 0; fi
        kill -0 "$client_pid" 2>/dev/null || break
        sleep 0.05
    done
    cat "$root/client.log" >&2
    return 1
}
expect_failure() {
    if "$@"; then
        echo "command unexpectedly succeeded: $*" >&2
        exit 1
    fi
}
start_call() {
    (
        exec "$busybox" chpst -u 65534:65534 "$client" "$socket" "$1"
    ) > "$root/client.log" 2>&1 &
    client_pid=$!
    wait_populated
}
start_long_call() {
    start_call '/bin/busybox sleep 30 & wait'
}
wait_counter() {
    for unused in $(seq 1 200); do
        if grep -Eq "^$2 [1-9][0-9]*$" "$execution/$1"; then return 0; fi
        sleep 0.05
    done
    cat "$execution/$1" >&2
    return 1
}
start() {
    "$policy" serve "$socket" "$pins" "$managed" "$root/workspace" \
        "$root/workspace/fixture" "$bwrap" "$busybox" 65534 65533 65533 "$1" \
        9< "$root/broker-only" >> "$root/server.log" 2>&1 &
    server=$!
    for unused in $(seq 1 100); do
        if as_app ':' >/dev/null 2>&1; then return 0; fi
        kill -0 "$server" 2>/dev/null || break
        sleep 0.05
    done
    cat "$root/server.log" >&2
    as_app ':'
    return 1
}

chmod 755 "$root"
(umask 077; printf 'not available to the sandbox\n' > "$root/broker-only")
mkdir -m 755 "$root/workspace" "$managed" "$peer_dir"
mkdir -m 700 "$(dirname "$pins")"
trap cleanup EXIT
printf 'protected fixture\n' > "$root/workspace/fixture"
chmod 644 "$root/workspace/fixture"
printf 'protected named file\n' > "$root/workspace/named"
chmod 644 "$root/workspace/named"
export TARU_PROTECTED_FILES="{\"named\":\"$root/workspace/named\"}"
expect_failure as_app ':'
"$init" install "$pins" "$managed" "$root/workspace/fixture"
link=$("$init" verify "$pins")

start deny
isolation=$(as_app "test ! -S '$socket' && ! (: <&9) 2>/dev/null")
printf '%s\n' "$isolation" | grep '"exit_code":0'
echo "PASS: sandbox cannot see broker socket or use inherited descriptor"
expect_failure env TARU_EXAMPLE_REQUIRE_READ_APPROVAL=fixture \
    "$busybox" chpst -u 65534:65534 "$client" "$socket" 'echo must-not-run' \
    > "$root/client.log" 2>&1
grep 'does not provide HostReadApproval' "$root/client.log"
expect_failure "$client" "$socket" ':'
expect_failure as_app 'cat fixture' fixture
denied=$(as_app 'cat fixture')
printf '%s\n' "$denied" | grep '"exit_code":1'
printf '%s\n' "$denied" | grep 'Permission denied'

# A stale cgroup appearing after readiness causes preparation to fail.
mkdir "$execution"
if as_app 'echo command-should-not-run' > "$root/client.log" 2>&1; then
    echo "launch succeeded after cgroup setup failed" >&2
    exit 1
fi
grep 'shared BPF workspace unavailable' "$root/client.log"
[ ! -e "$execution" ]

# Disconnecting kills the whole execution and leaves the service usable.
stop
export TARU_MAX_PROCESSES=32 TARU_MAX_MEMORY_BYTES=134217728
export TARU_CPU_MILLICORES=200 TARU_MAX_OPEN_FILES=128 TARU_SCRATCH_BYTES=65536
start deny
as_app 'test "$(ulimit -n)" = 128 && ! (ulimit -n 129)' | grep '"exit_code":0'
snapshot=$(as_app --inspect)
printf '%s\n' "$snapshot" | grep '"backend":"host_service".*"workspace":"read_only".*"network":\[\].*"protected_reads":{"fixture":"deny"}'
printf '%s\n' "$snapshot" | grep '"scratch_bytes":{"value":65536,"source":"operator"}.*"max_tasks":{"value":32,"source":"operator"}.*"memory_bytes":{"value":134217728,"source":"operator"}.*"cpu_millicores":{"value":200,"source":"operator"}.*"open_files_per_process":{"value":128,"source":"operator"}'
[ ! -e "$execution" ]
fd_pressure=$(as_app "cd /scratch && /bin/busybox awk 'BEGIN { for (i=0;i<512;i++) print i > (\"fd-\" i) }'")
printf '%s\n' "$fd_pressure" | grep 'No file descriptors available'
printf '%s\n' "$fd_pressure" | grep '"exit_code":1'
scratch_pressure=$(as_app '! /bin/busybox dd if=/bin/busybox of=/scratch/filled bs=4096 count=32 && /bin/busybox wc -c /scratch/filled')
printf '%s\n' "$scratch_pressure" | grep 'No space left on device'
printf '%s\n' "$scratch_pressure" | grep '65536 /scratch/filled'
start_call 'while :; do :; done & first=$!; while :; do :; done & second=$!; /bin/busybox sleep 2; kill "$first" "$second"'
wait_counter cpu.stat nr_throttled
wait "$client_pid"
start_call '/bin/busybox sleep 2; i=0; while [ "$i" -lt 64 ]; do /bin/busybox sleep 4 & i=$((i + 1)); done; wait'
kill -STOP "$server"
wait_counter pids.events max
kill -CONT "$server"
wait "$client_pid"
start_call "/bin/busybox sleep 2; /bin/busybox awk 'BEGIN { for (i=0; i<2000000; i++) entries[i]=i }'"
# Preserve the group's counters after the kernel kills its processes.
kill -STOP "$server"
wait_counter memory.events oom_kill
kill -CONT "$server"
wait "$client_pid" || :
as_app ':' | grep '"exit_code":0'
echo "PASS: host CPU, task, memory, FD, and scratch limits under pressure"
start_long_call
[ "$(cat "$execution/pids.max")" = 32 ]
[ "$(cat "$execution/memory.max")" = 134217728 ]
[ "$(cat "$execution/memory.swap.max")" = 0 ]
[ "$(cat "$execution/cpu.max")" = '20000 100000' ]
kill -KILL "$client_pid"
wait "$client_pid" 2>/dev/null || :
wait_empty
as_app ':' | grep '"exit_code":0'
[ ! -e "$execution" ]
unset TARU_MAX_PROCESSES TARU_MAX_MEMORY_BYTES TARU_CPU_MILLICORES TARU_MAX_OPEN_FILES TARU_SCRATCH_BYTES

stop
export TARU_EXECUTION_TIMEOUT_SECS=1 TARU_MAX_OUTPUT_BYTES_PER_STREAM=1024
start deny
snapshot=$(as_app --inspect)
printf '%s\n' "$snapshot" | grep '"wall_time":{"value":{"secs":1,"nanos":0},"source":"operator"}.*"output_bytes_per_stream":{"value":1024,"source":"operator"}'
expect_failure as_app '/bin/busybox sleep 4' > "$root/client.log" 2>&1
grep 'executor operation timed out' "$root/client.log"
expect_failure as_app '/bin/busybox head -c 2048 /bin/busybox' > "$root/client.log" 2>&1
grep 'output limit exceeded' "$root/client.log"
[ ! -e "$execution" ]
as_app ':' | grep '"exit_code":0'
stop
unset TARU_EXECUTION_TIMEOUT_SECS TARU_MAX_OUTPUT_BYTES_PER_STREAM
start deny
echo "PASS: configurable host execution timeout and output limit"

# Crash while a command and its child are live; pinned enforcement survives.
start_long_call
stop
if wait "$client_pid"; then
    echo "client succeeded across service crash" >&2
    exit 1
fi
[ "$link" = "$("$init" verify "$pins")" ]
expect_failure as_app ':'

start allow
allowed=$(as_app 'cat fixture')
printf '%s\n' "$allowed" | grep '"exit_code":0'
printf '%s\n' "$allowed" | grep 'protected fixture'
[ ! -e "$execution" ]
mv "$pins/link" "$pins/held_link"
# The pinned attachment still exists, but the configured installation is no
# longer verifiable. A live socket is not sufficient to admit a run.
expect_failure as_app --inspect
if as_app 'echo command-should-not-run' > "$root/client.log" 2>&1; then
    mv "$pins/held_link" "$pins/link"
    echo "client accepted an unverifiable installation" >&2
    exit 1
fi
mv "$pins/held_link" "$pins/link"
grep 'shared BPF workspace unavailable' "$root/client.log"
echo "PASS: shared shell policy, failed admission and service restart"

stop
start ask
printf '{"profiles":{"offline":{}},"workers":{"peer-worker":{"path":"%s","profile":"offline"}}}\n' \
    "$busybox" > "$peer_dir/workers.json"
start_peer
as_peer 'cat named' | grep 'protected named file'
as_app 'cat named' | grep 'Permission denied'
as_peer 'cat fixture' | grep 'Permission denied'
expect_failure "$busybox" chpst -u 65531:65531 "$client" "$socket" ':'
expect_failure "$busybox" chpst -u 65531:65531 "$client" "$socket" --inspect
expect_failure "$busybox" chpst -u 65534:65534 "$client" "$peer_socket" ':'
expect_failure as_app --worker peer-worker offline
TARU_EXAMPLE_REQUIRE_OFFLINE=1 as_peer --worker peer-worker offline | grep '"exit_code":127'
mkdir -m 755 "$peer_dir/duplicate"
expect_failure "$policy" serve "$peer_dir/duplicate/executor.sock" "$pins" "$managed" "$root/workspace" \
    "$root/workspace/fixture" "$bwrap" "$busybox" 65534 65533 65533 allow
rm "$peer_dir/duplicate/service.lock"
rmdir "$peer_dir/duplicate"

"$busybox" chpst -u 65531:65531 "$client" "$peer_socket" \
    'cat fixture; /bin/busybox sleep 8; cat fixture' fixture > "$peer_dir/client.log" 2>&1 &
peer_client=$!
peer_request=
for unused in $(seq 1 100); do
    peer_request=$("$policy" pending "$peer_socket" | sed -n 's/.*"id":"\([a-f0-9-]*\)".*/\1/p')
    [ -z "$peer_request" ] || break
    sleep 0.05
done
[ -n "$peer_request" ]
expect_failure review approve "$peer_request"
"$policy" approve "$peer_socket" "$peer_request"
begin_ask 'cat fixture'
expect_failure "$policy" deny "$peer_socket" "$request"
review deny "$request"
expect_failure wait "$client_pid"

start_long_call
grep -qx 'populated 1' "$peer_execution/cgroup.events"
peer_policy=$("$policy" inspect "$pins" "$peer_execution")
printf '%s\n' "$peer_policy" | grep '^leased:.*resource fixture$'
printf '%s\n' "$peer_policy" | grep '^allow:.*resource named$'
stop
expect_failure wait "$client_pid"
expect_failure "$policy" serve "$socket" "$pins" "$managed" "$root/workspace" \
    "$root/workspace/fixture" "$bwrap" "$busybox" 65533 65534 65534 allow
start deny
[ ! -e "$execution" ]
grep -qx 'populated 1' "$peer_execution/cgroup.events"
"$policy" inspect "$pins" "$peer_execution" | grep '^leased:.*resource fixture$'
wait "$peer_client"
grep 'protected fixture\\nprotected fixture' "$peer_dir/client.log"
[ ! -e "$peer_execution" ]
as_app 'cat fixture' | grep 'Permission denied'
stop_peer
echo "PASS: concurrent SDK principals, isolated workers and approvals, and independent restart"

stop
export TARU_RESOURCE_READS='{"named":"ask"}'
start ask
review open-session
command='cat named; cat fixture'
export TARU_EXAMPLE_REQUIRE_READ_APPROVAL=named
begin_ask "$command" named
unset TARU_EXAMPLE_REQUIRE_READ_APPROVAL
printf '%s\n' "$preview" | grep '"resource":"named"'
review approve-for-session "$request"
wait "$client_pid"
grep 'protected named file' "$root/client.log"
grep 'fixture.*Permission denied' "$root/client.log"
as_app "$command" named | grep 'protected named file'
begin_ask "$command" fixture
review approve "$request"
wait "$client_pid"
grep '"stdout":"protected fixture' "$root/client.log"
grep 'named.*Permission denied' "$root/client.log"
mv "$root/workspace/named" "$root/workspace/saved"
printf 'replacement\n' > "$root/workspace/named"
expect_failure as_app 'cat named'
mv "$root/workspace/saved" "$root/workspace/named"
as_app 'cat named' | grep 'Permission denied'
stop
unset TARU_RESOURCE_READS
echo "PASS: independent named read grants, resource-scoped remembering, and replacement rejection"

stop
printf '#!/bin/sh\nexec "%s" cat\n' "$busybox" > "$root/echo"
chmod 755 "$root/echo"
"$busybox" nc -lk -s 127.0.0.1 -p 38081 -e "$root/echo" &
tcp_server=$!
"$busybox" udpsvd 127.0.0.1 38082 "$busybox" cat &
udp_server=$!
export TARU_TCP='48081=127.0.0.1:38081' TARU_UDP='48082=127.0.0.1:38082'
start deny
network=$(as_app '
    printf tcp-data | /bin/busybox nc -w 2 127.0.0.1 48081
    printf udp-data | /bin/busybox nc -u -w 2 127.0.0.1 48082
    ! /bin/busybox nc -z -w 1 127.0.0.1 38081 &&
    ! /bin/busybox nc -z -w 1 127.0.0.1 48082 &&
    ! /bin/busybox nc -l -p 49000
')
printf '%s\n' "$network" | grep '"exit_code":0'
printf '%s\n' "$network" | grep 'tcp-data'
printf '%s\n' "$network" | grep 'udp-data'
unset TARU_TCP TARU_UDP
echo "PASS: TCP and UDP relays, direct host endpoint blocked, listening denied"

stop
printf 'gateway-payload\n' > "$root/workspace/package"
"$busybox" httpd -f -p 127.0.0.1:38083 -h "$root/workspace" &
http_server=$!
export TARU_HTTP='48083=http://127.0.0.1:38083 127.0.0.2:48083=http://127.0.0.1:38083'
export TARU_DNS='mirror.test=127.0.0.2'
if [ -n "${TARU_TEST_OPENSSL:-}" ]; then
    (
        cd "$root/workspace"
        exec "$TARU_TEST_OPENSSL" s_server -quiet -accept 127.0.0.1:38084 \
            -cert "$TARU_TEST_TLS_CERT" -key "$TARU_TEST_TLS_KEY" -WWW
    ) </dev/null > "$root/client.log.probe" 2>&1 &
    https_server=$!
    export TARU_HTTPS='48084=https://127.0.0.1:38084'
    export SSL_CERT_FILE="$TARU_TEST_TLS_CA"
fi
start deny
as_app '/bin/busybox wget -qO- http://127.0.0.1:48083/package' | grep 'gateway-payload'
as_app '/bin/busybox wget -qO- http://mirror.test:48083/package' | grep 'gateway-payload'
as_app '/bin/busybox wget -O- http://unlisted.test:48083/package' | grep 'bad address'
as_app "printf 'POST /package HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n' |
    /bin/busybox nc -w 2 127.0.0.1 48083" | grep '405 Method Not Allowed'
if [ -n "${TARU_TEST_OPENSSL:-}" ]; then
    as_app '/bin/busybox wget -qO- http://127.0.0.1:48084/package' | grep 'gateway-payload'
    stop
    export TARU_HTTPS='48084=https://localhost:38084'
    start deny
    rejected=$(as_app '/bin/busybox wget -O- http://127.0.0.1:48084/package')
    printf '%s\n' "$rejected" | grep '502 Bad Gateway'
    printf '%s\n' "$rejected" | grep '"stdout":""'
    unset TARU_HTTPS SSL_CERT_FILE
fi
unset TARU_HTTP TARU_DNS
echo "PASS: read-only HTTP gateway"
stop
if [ -n "${TARU_TEST_NETWORK_WORKER:-}" ]; then
    cat > "$root/workers.json" <<EOF
{"profiles":{"registry":{"http":"127.0.0.2:48083=http://127.0.0.1:38083","dns":"registry.test=127.0.0.2"},"offline":{}},"workers":{"fetch":{"path":"$TARU_TEST_NETWORK_WORKER","profile":"registry"}}}
EOF
    export TARU_WORKER_CONFIG="$root/workers.json"
    start deny
    as_app --worker fetch registry | grep 'worker-only gateway passed'
    snapshot=$(as_app --inspect-worker fetch registry)
    printf '%s\n' "$snapshot" | grep '"worker":"fetch".*"workspace":"absent".*"network":\["http_read_gateway","private_dns"\].*"protected_reads":{}'
    if printf '%s\n' "$snapshot" | grep -Eq '38083|registry\.test'; then
        echo "policy inspection disclosed upstream connection details" >&2
        exit 1
    fi
    expect_failure as_app --inspect-worker fetch offline
    [ ! -e "$execution" ]
    expect_failure env TARU_EXAMPLE_REQUIRE_OFFLINE=1 \
        "$busybox" chpst -u 65534:65534 "$client" "$socket" --worker fetch registry \
        > "$root/client.log" 2>&1
    grep 'does not provide NoNetwork' "$root/client.log"
    as_app '/bin/busybox wget -O- http://127.0.0.1:48083/package' | grep 'Operation not permitted'
    if as_app --worker fetch offline > "$root/client.log" 2>&1; then
        echo "shared worker accepted a different profile" >&2
        exit 1
    fi
    grep 'worker `fetch` is not installed for profile `offline`' "$root/client.log"
    expect_failure as_app --worker missing registry
    unset TARU_WORKER_CONFIG
    stop
    echo "PASS: shared worker profile, profile-local DNS, offline shell, and invalid worker bindings"
fi
if [ -n "${TARU_TEST_GIT_SSH:-}" ]; then
    export TARU_GIT_OVER_SSH="$("$TARU_TEST_GIT_SSH" config)"
    start deny
    start_long_call
    target_pid=$(head -n 1 "$execution/cgroup.procs")
    "$TARU_TEST_GIT_SSH" clone "$target_pid"
    kill -KILL "$client_pid"
    wait "$client_pid" 2>/dev/null || :
    wait_empty
    stop
    export TARU_GIT_OVER_SSH="$("$TARU_TEST_GIT_SSH" wrong-key)"
    start deny
    as_app '/bin/busybox wget -O- "http://127.0.0.1:48085/info/refs?service=git-upload-pack"' |
        grep '502 Bad Gateway'
    stop
    unset TARU_GIT_OVER_SSH
    echo "PASS: Git clone, push rejection, and pinned SSH host-key failure"
fi
start ask
as_app 'cat fixture' | grep 'Permission denied'
expect_failure as_app 'cat fixture' unknown

begin_ask 'cat fixture'
printf '%s\n' "$preview" | grep '"command":"cat fixture"'
expect_failure "$busybox" chpst -u 65534:65534 "$policy" approve "$socket" "$request"
review approve "$request"
wait "$client_pid"
grep 'protected fixture' "$root/client.log"
expect_failure review approve "$request"
as_app 'cat fixture' | grep 'Permission denied'

begin_ask 'echo must-not-run'
review deny "$request"
expect_failure wait "$client_pid"
grep 'read request denied' "$root/client.log"
[ ! -e "$execution" ]

begin_ask 'echo must-not-run'
kill -KILL "$client_pid"
wait "$client_pid" 2>/dev/null || :
as_app ':' | grep '"exit_code":0'
expect_failure review approve "$request"

begin_ask 'cat fixture; /bin/busybox sleep 60'
review approve "$request"
wait_populated
review revoke "$request"
expect_failure wait "$client_pid"
grep 'read approval revoked' "$root/client.log"
[ ! -e "$execution" ]

review open-session
begin_ask 'cat fixture'
review approve-for-session "$request"
wait "$client_pid"
begin_ask 'echo must-not-run'
replacement="$(dirname "$pins")/replacement"
"$init" install "$replacement" "$managed" "$root/workspace/fixture"
mv "$pins" "$(dirname "$pins")/previous"
mv "$replacement" "$pins"
review approve "$request"
expect_failure wait "$client_pid"
grep 'read approval no longer matches active enforcement' "$root/client.log"
[ ! -e "$execution" ]
previous="$(dirname "$pins")/previous"
rm "$previous/link" "$previous/program" "$previous/taru_renew" "$previous/tenant_rules" "$previous/settings" "$previous/protected_files"
rmdir "$previous"
begin_ask 'cat fixture'
review deny "$request"
expect_failure wait "$client_pid"
review close-session

begin_ask 'echo must-not-run'
expect_failure wait "$client_pid"
grep 'read approval timed out' "$root/client.log"
expect_failure review approve "$request"
[ ! -e "$execution" ]

# Pause the service so userspace cleanup cannot account for the denial.
begin_ask '/bin/busybox sleep 60'
review approve "$request"
wait_populated
kill -STOP "$server"
probe() {
    sh -c 'printf "%s" "$$" > "$1/cgroup.procs"; exec "$2" chpst -u 65533:65533 "$2" cat "$3"' \
        probe "$execution" "$busybox" "$root/workspace/fixture"
}
probe | grep 'protected fixture'
# Open a descriptor before expiry and keep it open across the lease boundary.
sh -c '
    printf "%s" "$$" > "$1/cgroup.procs"
    exec "$2" chpst -u 65533:65533 "$2" sh -c \
        "exec 3<\"\$1\" || exit 1; echo ready; /bin/busybox sleep 32; cat <&3" hold "$3"
' hold "$execution" "$busybox" "$root/workspace/fixture" > "$root/client.log.held" 2>&1 &
held_pid=$!
for unused in $(seq 1 100); do
    if grep -qx ready "$root/client.log.held"; then break; fi
    sleep 0.05
done
grep -qx ready "$root/client.log.held"
if [ -n "${TARU_TEST_LEASE_MAPPING:-}" ]; then
    sh -c '
        printf "%s" "$$" > "$1/cgroup.procs"
        exec "$2" chpst -u 65533:65533 "$3" "$4"
    ' mapping "$execution" "$busybox" "$TARU_TEST_LEASE_MAPPING" "$root/workspace/fixture" \
        > "$root/client.log.mapping" 2>&1 &
    mapping_pid=$!
    for unused in $(seq 1 100); do
        if grep -qx mapped "$root/client.log.mapping"; then break; fi
        sleep 0.05
    done
    grep -qx mapped "$root/client.log.mapping"
fi
sleep 31
"$policy" inspect "$pins" "$execution" | grep '^expired:.*resource fixture$'
if probe > "$root/client.log.probe" 2>&1; then
    echo "kernel accepted a read after the grant expired" >&2
    exit 1
fi
grep 'Permission denied' "$root/client.log.probe"
wait "$held_pid"
grep -qx 'protected fixture' "$root/client.log.held"
rm "$root/client.log.held"
if [ -n "${mapping_pid:-}" ]; then
    wait "$mapping_pid"
    grep -qx 'protected fixture' "$root/client.log.mapping"
    echo "PASS: existing read-only mapping remains usable after the read lease expires"
fi
rm "$root/client.log.probe"
kill -CONT "$server"
expect_failure wait "$client_pid"
grep 'read grant expired' "$root/client.log"
[ ! -e "$execution" ]
echo "PASS: one-shot approval, revocation, kernel expiry, and retained read descriptor"

begin_ask 'cat fixture'
expect_failure review approve-for-session "$request"
review open-session
expect_failure review approve-for-session "$request"
review approve "$request"
wait "$client_pid"

begin_ask 'cat fixture'
review approve-for-session "$request"
wait "$client_pid"
grep 'protected fixture' "$root/client.log"
as_app 'cat fixture' fixture | grep 'protected fixture'
as_app 'cat fixture' | grep 'Permission denied'
remembered_request=$request
begin_ask 'cat ./fixture'
review deny "$request"
expect_failure wait "$client_pid"
review revoke "$remembered_request"
begin_ask 'cat fixture'
review deny "$request"
expect_failure wait "$client_pid"

command='cat fixture; /bin/busybox sleep 3'
begin_ask "$command"
review approve-for-session "$request"
wait "$client_pid"
"$busybox" chpst -u 65534:65534 "$client" "$socket" "$command" fixture \
    > "$root/client.log" 2>&1 &
client_pid=$!
wait_populated
review close-session
expect_failure wait "$client_pid"
grep 'read approval session is no longer active' "$root/client.log"
[ ! -e "$execution" ]
review open-session
begin_ask "$command"
review deny "$request"
expect_failure wait "$client_pid"

begin_ask 'cat fixture'
review approve-for-session "$request"
wait "$client_pid"
stop
start ask
begin_ask 'cat fixture'
expect_failure review approve-for-session "$request"
review deny "$request"
expect_failure wait "$client_pid"
echo "PASS: session approval reuse, exact command matching, revocation, close and restart"

stop
export TARU_ASK_MAX_RUNTIME_SECS=38
export TARU_RESOURCE_READS='{"named":"ask"}'
TARU_EXECUTION_TIMEOUT_SECS=40 start_peer
as_peer '/bin/busybox sleep 36; echo normal-execution-finished' > "$peer_dir/client.log" 2>&1 &
peer_client=$!
export TARU_EXECUTION_TIMEOUT_SECS=2
start ask
snapshot=$(as_app --inspect)
printf '%s\n' "$snapshot" | grep '"protected_reads":{"fixture":"ask","named":"ask"}'
printf '%s\n' "$snapshot" | grep '"approved_read_wall_time":{"value":{"secs":38,"nanos":0},"source":"operator"}'
[ -z "$(review pending)" ]
begin_ask 'for n in 1 2 3 4 5 6 7 8 9; do cat named && /bin/busybox sleep 4 || exit 1; done' named
printf '%s\n' "$preview" | grep '"max_runtime_seconds":38'
review approve "$request"
wait "$client_pid"
grep '"exit_code":0' "$root/client.log"
grep 'protected named file' "$root/client.log"
wait "$peer_client"
grep 'normal-execution-finished' "$peer_dir/client.log"
stop_peer
unset TARU_EXECUTION_TIMEOUT_SECS

begin_ask '/bin/busybox sleep 90'
review approve "$request"
wait_populated
expect_failure wait "$client_pid"
grep 'read grant expired' "$root/client.log"
[ ! -e "$execution" ]
echo "PASS: repeated reads beyond 30 seconds and hard runtime cutoff"

stop
export TARU_ASK_MAX_RUNTIME_SECS=70
start ask
begin_ask '/bin/busybox sleep 90'
review approve "$request"
wait_populated
if [ -n "${TARU_TEST_PAUSE_RENEWAL:-}" ]; then
    "$TARU_TEST_PAUSE_RENEWAL" "$server" > "$root/pause.log" 2>&1 &
    tracer=$!
    for unused in $(seq 1 300); do
        if grep -q '^Paused ' "$root/pause.log"; then break; fi
        kill -0 "$tracer" 2>/dev/null || break
        sleep 0.05
    done
    grep '^Paused ' "$root/pause.log"
    if review revoke "$request" > "$root/client.log.probe" 2>&1; then
        echo "revocation reported success during an in-flight renewal" >&2
        exit 1
    fi
    grep 'cannot lock review decisions' "$root/client.log.probe"
    wait "$tracer"
else
    kill -STOP "$server"
    sleep 31
    kill -CONT "$server"
fi
expect_failure wait "$client_pid"
grep 'kernel rejected renewal' "$root/client.log"
[ ! -e "$execution" ]
echo "PASS: kernel rejects a late renewal without needing a denied open"
