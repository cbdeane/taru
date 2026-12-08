# Core performance baseline

The `core` benchmark is an offline, dependency-free (beyond the existing
Taru dependencies) harness using the ordinary public API and `#[tool]`
registration. It makes no inference requests and does not require credentials.
Run on an otherwise idle host with the lockfile's dependencies already cached:

```sh
cargo bench --locked --offline --bench core
# Linux: additionally measure bundled sandbox startup. Use trusted static
# helper binaries from the normal Taru bundle preparation process.
TARU_BENCH_BUNDLE=/absolute/path/to/libexec cargo bench --locked --offline --bench core
```

The output is CSV (Cargo build messages go to stderr). Missing sandbox helpers
are reported as a skip on stderr when the variable is unset; an explicitly
configured but failing sandbox fails the benchmark rather than yielding a
misleading measurement. Linux user namespaces must be available. See the
[host operator guide](../host-tools/README.md) for deployment context.

## Workloads and timing

Each row performs three untimed warm-up batches, then the indicated number of
measured batches. `Instant` wall-clock time covers the entire async batch;
median and nearest-rank p95 are in microseconds **per batch**, not per unit.
Throughput is units per batch divided by median batch time (not mean throughput).
Every runtime operation checks its result. Agent construction, catalog
registration, database creation/seeding, and executor configuration are
outside the timed batches. No profiling or optimization is performed.

| Workload | Batch | Unit |
|---|---|---|
| native_dispatch | One fresh run with one typed arithmetic tool call, two scripted provider turns | Run |
| catalog_eager_N | One run targeting the last of N one-tool sets in one eager catalog | Run |
| catalog_lazy_N | Same catalog, but selects the final tool using discovery before invocation (one additional provider turn) | Run |
| history_N | One run with N serial typed calls and N+1 provider turns; each full request contains all earlier call and result pairs; default no compaction | Tool call |
| concurrent_N | N fresh runs submitted together with `join_all` against the same runtime and reusable agent | Run |
| sqlite_search_N | Search seeded on-disk episodic store with N rows, two terms matching all rows, limit 10 | Search |
| sqlite_insert_N | Append one episode to the seeded store, after search; size grows by 54 (3 warmups and 51 measured inserts) | Insert |
| sandbox_startup | Fresh run executing `printf done` in a bundled workspace sandbox and checking exit status and stdout | Run |

History lengths are bounded by explicitly configured run limits. The provider
is deterministic and stateless across runs; call IDs and payloads are fixed
by the turn number. Database IDs and timestamps are fixed, except for the
unique temporary filename (removed on exit). SQLite uses the implementation's
normal connection, journaling and transaction settings, not a tuned benchmark
configuration. SQLite insert timing includes constructing the episode and
formatting its fixture strings.
The single-thread Tokio scheduler measures concurrent task throughput rather
than multi-core inference throughput. SQLite includes its normal blocking work
handoff. The sandbox row includes runtime overhead and cold sandbox/process
launch for each run, but not loading the executor configuration or staging the
helper binaries. All cases are warm host caches, not reboot/cold-disk tests.

These are end-to-end synthetic measurements, not isolated dispatch instruction
cost, model latency, token throughput, real-world catalog composition, or
security/containment verification. Comparisons should use the same workload,
compiler, build profile, CPU settings, filesystem and helpers; report multiple
runs and variation before claiming a regression or improvement. There are no
performance thresholds in tests.

## Build time and binary size

Measure a clean release build using an empty, dedicated target directory, not
`cargo clean` against a developer's existing build. Time the complete build of
the small offline `hello` example and benchmark executable together using the
locked dependencies, then repeat unchanged to measure a warm no-op build.
Use a fixed job count and record the exact compiler and environment. The
example is a representative consuming binary, not a standalone Taru CLI or a
measure of all possible dependencies and features. Record unstripped on-disk
bytes, with stripped bytes as a separate metric if desired.

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
time cargo build --release --offline --locked --example hello --bench core -j 6
time cargo build --release --offline --locked --example hello --bench core -j 6
stat -c '%s %n' "$CARGO_TARGET_DIR/release/examples/hello"
cp "$CARGO_TARGET_DIR/release/examples/hello" "$CARGO_TARGET_DIR/hello.stripped"
strip "$CARGO_TARGET_DIR/hello.stripped"
stat -c '%s %n' "$CARGO_TARGET_DIR/hello.stripped"
TARU_BENCH_BUNDLE=/absolute/path/to/libexec cargo bench --offline --locked --bench core -j 6
```

The clean build includes dependency compilation and linking; it excludes
network fetching, checkout, and toolchain installation. Cargo build cache is
empty, but the OS page cache and dependency source cache need not be. Do not
compare these times to incremental `cargo check`, debug, or different targets.

## Recorded baseline — 2026-12-08

Source: `49bc9098f61dd79de4b0d3c51f788acca5096152` plus this benchmark
harness; no runtime optimization changes. One local run, not a regression gate.

- NixOS Linux 7.3.6, x86_64; AMD Ryzen AI 5 340 (6 cores / 12 logical CPUs),
  approximately 31 GiB RAM; `powersave` CPU governor, boost enabled.
- Rust `1.99.0 (b940084d7 2026-09-28)`, LLVM 23.1.1, Cargo
  `1.99.0 (5f94df478 2026-08-27)`. Default Cargo release profile and target,
  no custom `RUSTFLAGS`; six build jobs. GNU strip 2.46.
- Temp database and build directory on local NVMe ext4 (rw, relatime).
- Bundled helper versions: Bubblewrap 0.12.0 and static BusyBox 1.37.0.
  SHA-256: `36613e508c7d1f3ef67279930cf00b633688e48a92501b5b633b68143a056952`
  (bwrap), `1bc0155ee5928b159d3d08aa360214388c2e10ad599190c3196ae40cce6a35e9`
  (busybox). Sandbox executed locally, not in a VM.
- A normal development host, not isolated or frequency-locked. The clean
  build overlapped ordinary validation commands; build time is an observed
  baseline, not a controlled compiler performance result.

| Build / size metric | Observed |
|---|---:|
| Clean release build, wall time | 56.746 s |
| Unchanged warm release build, wall time | 0.104 s |
| `hello` release binary, unstripped | 10,094,200 bytes |
| `hello` release binary, stripped copy | 7,852,040 bytes |

Runtime measurements: [raw baseline CSV](baseline-2026-12-08.csv), including
all workloads and the local bundled sandbox (no skipped rows).
