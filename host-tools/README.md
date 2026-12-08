# Shared BPF LSM proof of concept

Build both host-side test commands from this crate. On a 64-bit Linux build
machine, install Rust, Clang with the BPF target, and the development libraries
for libbpf 1.7, libelf and zlib.

```sh
cargo build --manifest-path host-tools/Cargo.toml --locked
```

In a disposable Linux VM with BPF LSM enabled, kernel BTF, and the full
cgroup v2 hierarchy mounted at `/sys/fs/cgroup`, mount `securityfs` and
`bpffs` at `/sys/kernel/security` and `/sys/fs/bpf`. As the VM administrator,
run from the Taru checkout:

```sh
sh host-tools/tests/two-containers.sh \
  "$PWD/host-tools/target/debug/taru-init" \
  "$PWD/host-tools/target/debug/taru-policy" \
  /path/to/runc /path/to/static/busybox
```

The external harness owns the OCI configurations and lifecycle. It creates two
unprivileged workloads with no capabilities and no cgroup delegation. Both see
the same read-only, ordinarily readable file. They probe it before registration
and wait at a fixture gate. After registration the first can read it, the second
cannot, and the host still can. The harness also checks missing enforcement,
duplicate registration, retirement of a live cgroup, and stale policy after
recreating a workload.

## Commands

- `taru-init install PIN_DIR MANAGED_CGROUP FIXTURE` requires an empty,
  host-controlled managed subtree and a host-controlled fixture file. It loads
  and pins one `file_open` LSM program, its maps, and its link for this
  installation. It reuses a complete matching installation, but refuses to
  replace incompatible or incomplete state.
- `taru-init verify PIN_DIR` checks the pinned link’s hook, attached program,
  settings, and map identities. File existence alone is not readiness.
- `taru-policy register PIN_DIR CGROUP allow|deny` publishes a frozen rule map
  for a direct child cgroup. A single insertion binds the cgroup ID to its
  rule map; that policy also applies to descendant cgroups.
- `taru-policy inspect PIN_DIR CGROUP` reports the kernel rule for each named
  resource (allow, deny, leased, or expired), with the cgroup and link IDs.
  Missing grants appear as deny. It is a snapshot of file-open rules; an
  allow rule still requires ordinary filesystem access. An expired lease can
  appear as deny after the kernel observes and clears it.
  `taru-policy retire PIN_DIR CGROUP` removes the entry after
  the cgroup and its descendants are empty. Retire before deleting the cgroup.

Keep the fixture inode and cgroup hierarchy intact until harness teardown. The
test uses filesystem device and inode identity rather than a path string in
the BPF hook. It covers read-capable opens of that one file. It does not
revoke existing descriptors, enforce general filesystem policy, or implement
dynamic grants. The fixture gate does not qualify arbitrary container startup.
The bundled local executor does not use these commands.

## One host installation: shared shell

The `taru-policy serve` mode provides one fixed `workspace` profile for one
host UID. Use an exclusive, root-managed cgroup subtree and a dedicated
unprivileged shell UID different from the app UID. The fixture must be a
root-controlled regular file in the workspace; do not replace its inode
while the service is active. The app connects with:

```rust
let runtime = AgentRuntime::new().with_executor(
    LinuxExecutor::connect_shared("/run/taru-shared/executor.sock").await?,
);
// Register `.shell("workspace")` and call `runtime.run(&agent, input)`.
```

On a conventional systemd Linux host with the prerequisites above, create
your configuration from `deploy/host.conf.example`. Build both binaries
together, then run this once as the host administrator:

```sh
sh host-tools/deploy/install.sh host-tools/target/debug ./host.conf \
  /path/to/non-setuid/bwrap /path/to/static/busybox
```

To include the retained-mapping case, compile
`host-tools/tests/fixtures/lease-mapping.rs` with `rustc --edition=2024`
for the guest architecture (use the guest's musl target for a static binary)
and set `TARU_TEST_LEASE_MAPPING` to its absolute path inside the guest.
The test verifies that after lease expiry a new open is denied while a
previously acquired mapping can still read the file. Execution teardown
ends the processes that hold those mappings.

The installer enables the policy service and its initializer dependency.
The initializer runs on boot; the service verifies the pinned installation
before answering readiness or admitting a command. Diagnose startup with
`systemctl status taru-init taru-policy` and `journalctl -u taru-init -u taru-policy`.
The host still needs BPF LSM enabled, the required mounted kernel filesystems,
support for unprivileged Bubblewrap namespaces, and
`close_range(CLOSE_RANGE_CLOEXEC)` for shared launches.

### Serve a second application on the same host

Keep the default broker for the first app. To add a second, install a
root-owned `/etc/taru/apps/second.conf` (mode `0600`). Use `host.conf.example`
as a starting point. Set distinct `TARU_APP_UID` and `TARU_SHELL_UID` values
that are not used by any other Taru broker or sandbox. Use a dedicated
sandbox account, and keep the same `TARU_FIXTURE` as the initializer, visible
in the second broker's workspace. Configure the second app's fixture decision,
network endpoints and optional worker file explicitly; the instance does not
inherit the first app's settings.

```sh
sudo systemctl enable --now taru-policy@second.service
```

The second app calls `LinuxExecutor::connect_shared("/run/taru-shared-second/executor.sock")`.
It retains the same `.shell("workspace")` and `runtime.run(...)` calls.
Each endpoint authenticates its own application UID and serializes its own
calls; executions on different endpoints can run concurrently. Each app has
a separate execution cgroup, approval directory and worker configuration.
Broker restart drains and retires only its own execution. The attachment and
protected-file catalog are shared; each app has independent read decisions.

Active brokers claim their application and sandbox UIDs. Their assignments
are reserved for the boot so a UID cannot change roles while a crashed
broker might still have live processes. Keep those UIDs dedicated and do
not delete the ownership state while the host is running. This is a
boundary between Linux service accounts, not between human users or agents
that share one app UID.

Optional `TARU_MAX_PROCESSES`, `TARU_MAX_MEMORY_BYTES`, and `TARU_CPU_MILLICORES`
values apply cgroup v2 limits before a shared shell or worker launches.
`1000` millicores means one CPU's worth of time. The process limit counts tasks
(including threads and sandbox setup processes). The memory limit disables
swap for the execution and enables group OOM handling. The required
controllers must be available to the managed subtree; setup fails if they
cannot be enabled. `TARU_MAX_OPEN_FILES` caps the inherited soft and hard
descriptor limits per process, including descendants; it is not a cgroup-wide
descriptor budget. Omitted settings add no cgroup or descriptor limits of
their own. `TARU_SCRATCH_BYTES` sets the shell's private tmpfs capacity
(default 16 MiB, page-rounded); it does not cap other storage. Bundled
profiles retain their own timeout and output limits without a host service.

The following limits are separate from those optional operator caps:

| Scope | Current limit |
| --- | --- |
| Agent run | Defaults to eight main model turns and 32 tool calls, including in-process tools. `AgentRuntime::with_run_limits` sets application budgets and can cap concurrent runs; the default adds no concurrency cap. |
| Shared shell or worker | One active execution slot per broker. `TARU_EXECUTION_TIMEOUT_SECS` sets the ordinary wall timeout (1–600 seconds, default 30). `TARU_MAX_OUTPUT_BYTES_PER_STREAM` sets a common cap applied separately to stdout and stderr (1–40960 bytes per stream, default 32768). |
| Approval | Host review waits up to 20 seconds; approved reads use `TARU_ASK_MAX_RUNTIME_SECS` (1–600 seconds) instead of the ordinary wall timeout. The same output cap still applies. |
| Transport and collection | The shared client allows up to 605 seconds for ordinary commands and workers or 625 seconds for a read request that may also wait for review. Request and response frames are capped at 64 KiB and 512 KiB; worker argument JSON is capped at 8 KiB. The output cap must fit both streams even after JSON escaping. |
| Gateway safety | Up to 16 relay mappings, 32 peers per raw relay, and eight concurrent HTTP connections per gateway. The HTTP response-body limit is 64 MiB. |

These limits do not provide host-wide availability isolation. CPU, task and
memory caps apply within execution cgroups; the root broker and its relays
run outside them.

### Inspect execution policy from the SDK

```rust
use taru::{Executor, LinuxExecutor};

let executor = Executor::from(
    LinuxExecutor::connect_shared("/run/taru-shared/executor.sock").await?,
);
let shell = executor.inspect_profile("workspace").await?;
let worker = executor.inspect_worker("registry-fetch", "registry").await?;
println!("{shell:#?}\n{worker:#?}");
```

For a bundled executor, call `inspect_profile` with the shell or worker's
configured profile name. The snapshot shows the workspace view, configured
network service types, protected-read decisions, and execution limits with
their source. It does not include upstream URLs, host paths, or approval
contents. An omitted limit adds no cap from that profile; OS limits and
ancestor cgroups may still impose stricter bounds. An `Ask` decision is
eligibility for review, not a live grant. Admission still checks the enforcing
backend when the tool runs.

### Give the shared shell a TCP or UDP endpoint

By default the shared shell cannot create sockets. To opt in, set
space-separated `LOCAL_PORT=IP:PORT` mappings in `/etc/taru/host.conf`, then
restart `taru-policy`:

```ini
TARU_TCP="8443=192.0.2.10:443 2222=192.0.2.20:22"
TARU_UDP="8125=192.0.2.30:8125"
```

The command connects to `127.0.0.1` at the local port. Upstream IPv6 literals
use brackets. The host broker creates a loopback-only network namespace
per invocation, binds the configured relays, and forwards only to their fixed
destinations. There is no route to the host network from the sandbox. It can
create IPv4 TCP and UDP sockets, but cannot listen on TCP or create Unix,
raw, or packet sockets. Relay setup failure blocks the command.

These are transport permissions. Forwarding to port 443 does not enforce TLS;
forwarding to port 22 does not enforce SSH host keys or limit which SSH
operations are performed. There is no network approval prompt. Relays apply
to shared execution profiles, not to bundled executors.

### Use an HTTP or HTTPS service without a raw TCP grant

```ini
TARU_HTTPS="8080=https://registry.npmjs.org"
# Explicit opt-in to a cleartext upstream:
TARU_HTTP="8081=http://mirror.example.test"
```

Inside the shared shell, use `http://127.0.0.1:8080/<path>`. This HTTP hop
stays on the execution's private loopback. The broker makes a new request
to the configured origin, using certificate and name verification for
`TARU_HTTPS`. It accepts `GET` and `HEAD`, forwards the path and query,
and does not forward request bodies or client headers. It rejects redirects
instead of following them and bounds connections, request time, and response
size. The approved origin can still see the path and query; GET does not
guarantee that an upstream service is free of side effects.

The host resolves the configured origin; the shell cannot use the host resolver.
The gateway does not rewrite response bodies or absolute artifact URLs.
Clients that need additional hosts still need explicit routes through their
own configured gateways. These read gateways do not support credentials
or `CONNECT` tunnels.

### Clone or fetch one repository over SSH

Configure a `git_over_ssh` entry in a worker profile. The keys are local
loopback listeners; the values identify the fixed SSH service and repository:

```json
{
  "git_over_ssh": {
    "127.0.0.2:8082": {
      "ssh": "/usr/bin/ssh",
      "known_hosts": "/etc/taru/git-known-hosts",
      "host": "git.example.test",
      "port": 22,
      "user": "git-reader",
      "repository": "/srv/git/project.git"
    }
  },
  "dns": "source.test=127.0.0.2"
}
```

For the shared shell, put the inner listener map in `TARU_GIT_OVER_SSH`
as JSON and use `TARU_DNS` for the optional alias. A sandbox with Git uses
`git clone http://source.test:8082/`. The HTTP hop stays on private loopback.
The broker verifies the SSH server against the root-controlled `known_hosts`
file and runs only `git-upload-pack` for the configured repository.
Push, shell commands, forwarding, and raw SSH are not provided by this grant.

Taru runs a host-installed OpenSSH client under the configured shell UID
with no agent, keys, password, or interactive authentication. The upstream
must allow credential-free access for the configured user. Use a dedicated
read-only upstream account. The gateway caps each Git request at 1 MiB
and each response at 16 MiB. Larger repositories and authenticated remotes
are outside this slice.

### Give sandbox services names

Use a distinct sandbox loopback address when you want multiple services
to listen on the same port. Then map names to those relay addresses:

```ini
TARU_HTTPS="127.0.0.2:8080=https://registry.npmjs.org"
TARU_DNS="registry.test=127.0.0.2"
```

The shell can now use `http://registry.test:8080/…`. Worker profiles use
the same mapping strings under `"https"` and `"dns"`. A port without an
address still binds `127.0.0.1`.

The resolver answers only configured names, with IPv4 addresses inside the
execution's namespace. Unlisted names get NXDOMAIN locally. Queries are
never forwarded, and the resolver does not expose host DNS or external IP
addresses. Names are aliases for relays the profile already allows; they
don't change which ports or transports are reachable. `127.0.0.53` is
reserved for the local resolver.

### Give a packaged tool its own network profile

Set `TARU_WORKER_CONFIG=/etc/taru/workers.json` in the host configuration.
The JSON file and worker binaries must be root-controlled and outside the
workspace. Each worker is installed for exactly one named profile:

```json
{
  "profiles": {
    "registry": { "https": "8080=https://registry.npmjs.org" },
    "offline": {}
  },
  "workers": {
    "registry-fetch": {
      "path": "/usr/local/libexec/taru/registry-fetch",
      "profile": "registry"
    }
  }
}
```

Profiles accept `tcp`, `udp`, `http`, `https`, and `dns` strings with the same
mapping syntax as the shell's environment settings, plus a `git_over_ssh`
map. With no shell mappings
configured, only the packaged worker can use the `registry` gateway.

```rust
let fetch = ExecutableTool::shared::<FetchArgs>(
    "fetch_metadata",
    "Read metadata from the configured registry",
    "registry-fetch",
).into_tool()?;
// Register alongside the offline shell:
// .shell("workspace")
// .tool(fetch, ToolDiscovery::Lazy.confined("registry"))
```

The worker is a static executable that receives a single JSON object
argument (at most 8 KiB), with no workspace mount or app-supplied input files.
Its stdout, stderr and exit status return as the tool result. The SDK checks
worker IDs and profile bindings with the host before inference, including for
lazy tools. The app can request review with `.require_approval()`; the host
still checks the worker and profile when launching. A worker ID is not a
secret: the authenticated app UID can invoke the worker/profile pairs the
host installed for that service.

The socket authorizes the configured app UID using kernel peer credentials.
For each request the service registers a fresh execution cgroup before
starting the launcher, which joins that cgroup and drops root privileges before
executing Bubblewrap. Only the launcher's explicit setup descriptors and
standard streams cross exec. Keep broker sockets and other host IPC paths
outside the workspace. The service kills and drains the cgroup before retiring
its policy. On restart it reconciles leftover execution state before admitting
work; pinned enforcement persists while the service is down. Readiness and
execution fail closed on a missing enforcer; there is no local fallback.

The pinned policy filters new read-capable opens of cataloged files by
managed workloads. It does not restrict the application process itself.
Live checks detect loss of the pinned installation on a
best-effort interval; they cannot make external privileged detachment atomic.
Arbitrary container startup and generalized file policies remain outside this slice.

### Protect additional named files

Before booting the initializer, put a shared catalog in the root-owned
`/etc/taru/protected.conf` (mode `0600`):

```ini
TARU_PROTECTED_FILES='{"report":"/srv/taru/workspace/report.txt","notes":"/srv/taru/workspace/notes.txt"}'
```

Each app's `host.conf` or `apps/APP.conf` selects its own read decisions:

```ini
TARU_RESOURCE_READS='{"report":"ask","notes":"allow"}'
```

Unlisted decisions deny protected reads. `allow` authorizes normal opens
without a tool argument. For `ask`, pass `read_resource: "report"` in
the shell tool call and use the approval CLI below. One invocation can
ask about one name; that grant cannot authorize another resource. Shared
workers receive no protected-file grants. `TARU_FIXTURE` and
`TARU_FIXTURE_READ` continue to configure the built-in `fixture` name.

An SDK app can require a specific shell policy via
`.shell_with_requirements("workspace", [ExecutionRequirement::HostReadApproval("report".into())])`.
The host must have `report` configured as `ask`; `allow`, `deny`, and
unknown names fail the requirement. For a worker,
`ToolDiscovery::Lazy.confined("offline").require(ExecutionRequirement::NoNetwork)`
requires an offline profile; a relay, gateway, or resolver makes it fail.
The app checks these properties before inference, and the broker rechecks
them on invocation. They do not grant access or submit approvals.

The catalog supports up to 63 additional distinct inodes. Each file and
ancestor must be root-controlled; paths must be canonical and allowed
files must be inside that app's workspace. The initializer freezes the
catalog in the shared attachment. To replace a protected file or edit
the catalog, stop all brokers and reboot with the updated configuration.
A running broker checks for mismatches and rejects admission; do not
change the file or its mount layout while executions are live. Identity is
device/inode, so aliases of the same inode are subject to the same rule.

### Approve a fixture read once

Set `TARU_FIXTURE_READ=ask` in the host configuration and start or restart
`taru-policy`. With `ask`, an ordinary shell call can still run, but an open of
the fixture is denied. To ask for a read, the shared shell tool sends
`{"command":"cat fixture.txt","read_resource":"fixture"}`. The offline example
sends the same request when invoked as `shared_shell SOCKET 'cat fixture.txt' fixture`.
Both `.shell("workspace")` and `runtime.run(&agent, input)` are unchanged.

In a separate administrator terminal, inspect the exact pending command and
resource, then decide using its request ID:

```sh
policy=/usr/local/libexec/taru/taru-policy
socket=/run/taru-shared/executor.sock
sudo "$policy" pending "$socket"
sudo "$policy" approve "$socket" REQUEST_UUID   # or: deny
```

The request waits up to 20 seconds in the service’s single execution slot.
Approval applies to that invocation, policy attachment, and resource only.
By default the approved command has a 30-second runtime. To allow longer
approved commands, set `TARU_ASK_MAX_RUNTIME_SECS` in the host configuration
to a value from 1 to 600 and restart `taru-policy`. The pending review shows
the configured maximum; it applies to each approved execution, independently
of the 20-second review wait. Ordinary shared shell calls keep their existing
timeout.

For long approvals the broker renews roughly every 10 seconds. The kernel
accepts only a live grant and caps each extension at 30 seconds and at the
original approved deadline. If the broker stops renewing, new covered opens
fail within 30 seconds of its last kernel renewal. The service kills and
drains the execution tree on expiry or disconnect.
`revoke SOCKET REQUEST_UUID` ends an active approval on the next service
check (normally within one second). A reviewer operation that reports a
busy decision lock can be retried; a completed revocation can't race a new
renewal. Kernel expiry does not close existing descriptors; process-tree
cleanup requires the service or host supervision. Revocation cannot recover
bytes already read. App approval callbacks cannot grant kernel access, and
`deny` never accepts a read request for review.

### Remember a fixture approval for a host review session

Before the invocation, run `sudo "$policy" open-session "$socket"`. Review
the pending command as usual, then use
`sudo "$policy" approve-for-session "$socket" REQUEST_UUID`. Future explicit
fixture read requests with the same command text skip the prompt while that
session and policy attachment remain active. Each invocation still gets a
fresh bounded kernel grant for its own execution cgroup. `approve` always
grants only one invocation.

The session covers the service's configured app UID, including anyone sharing
that UID. The command match is byte-for-byte; it doesn't track changes to
scripts or inputs the command uses. The service remembers up to 128 approvals
in memory. Use `revoke` with the original request UUID to forget a decision
and stop an execution using it, or `close-session SOCKET` to revoke the
whole session. Active executions are stopped on the next service check.
Restart clears the session and requires fresh review.

The renewable binaries require the v4 BPF pin schema and kernel support for
the pinned BPF syscall program and 64-bit BPF atomics. When updating an older
installation, stop the old service, deploy both matching binaries, then
reboot to recreate the boot-local pins before using the updated service.

To exercise the service and SDK together in a disposable test VM:

```sh
cargo build --manifest-path host-tools/Cargo.toml --locked --bins --example shared_shell
sh host-tools/tests/shared-workspace.sh \
  "$PWD/host-tools/target/debug/taru-init" \
  "$PWD/host-tools/target/debug/taru-policy" \
  "$PWD/host-tools/target/debug/examples/shared_shell" \
  /path/to/non-setuid/bwrap /path/to/static/busybox
```
