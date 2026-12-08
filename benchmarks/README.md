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
| sqlite_rare_N / sqlite_miss_N | Search the same store for the final fixture's unique numeric token / absent token, limit 10 | Search |
| sqlite_concurrent_N | Eight simultaneous broad searches on the same episodic connection | Search |
| curated_search_N / curated_rare_N / curated_miss_N | Search N Markdown-authored records, with the same broad / rare / absent queries, limit 10 | Search |
| curated_lookup_N | Exact lookup of the first current curated record | Lookup |
| curated_concurrent_N | Eight simultaneous rare searches on the same curated connection | Search |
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

## Conversation processing comparison (issue #7)

For a focused run of the history workloads, including local compaction:

```sh
TARU_BENCH_HISTORY=1 TARU_BENCH_ALLOCATIONS=1 \
  cargo bench --locked --offline --bench core > latency.csv 2> allocation.log
```

`history_N` uses no compaction; `window_N` retains four recent complete
turns with a 1,024-token estimated budget; `threshold_N` uses the same
budget without a fixed window. All use the same integer tool, fixed call
IDs, and ordinary runtime / default provider estimate. The script identifies
its turn from the last tool result ID so each strategy completes the same
number of calls even when earlier turns are removed. No network or inference
is involved. The historical baseline above used history length instead of
result ID to identify the turn, so use the new harness on both revisions for
an apples-to-apples comparison.

Allocation measurements are optional and run in a separate, untimed pass
of the same number of batches after timing. The benchmark's global allocator
wraps `System`, counting successful `alloc`, `alloc_zeroed` and `realloc`
requests and the total requested bytes (including the full new size of each
reallocation). Lines on stderr have the fields
`allocations,workload,batches,requests,total_requested_bytes`. This is
allocation traffic, not retained or peak memory; native library allocations
outside Rust's global allocator are not measured. Timing has counting disabled
but still includes the wrapper's relaxed flag check. For reproducibility,
compare the same instrumented harness on both source revisions. The counts
are process-wide; use the focused single-threaded history workloads rather
than concurrent external work when interpreting them.

The runtime still retains its full canonical conversation and charges the
same cumulative structural limits. It now clones only the initially selected
sliding-window or summary view, without cloning model instructions and tool
schemas for temporary summary requests. Summary payload serialization retains
its original encoding to preserve behavior with downstream Serde feature
unification. The default
estimator counts compact JSON bytes without allocating a temporary encoded
string. The estimate and the sequence of estimates presented to custom
providers remain unchanged. Token-threshold compaction still visits successive
whole-turn suffixes because a custom estimator need not be additive or
monotonic. No-compaction requests still need a full clone under the owned
public `ModelRequest` interface. OpenAI's native function call/result fields
still require JSON strings on the wire; no protocol changes were made.

Recorded on 2026-12-08, on the same NixOS / Ryzen AI 5 340 / powersave
host and Rust 1.99.0 toolchain described above, using the locked default
release profile. The before binary was built from `7c74c49` plus the new
benchmark harness only; the after binary used the runtime/compaction
changes as well. Raw latency and allocation traffic for the initial pass:

- [Before](conversation-before-2026-12-08.csv)
- [After](conversation-after-2026-12-08.csv)

The initial pass overlapped some compilation/validation and the tail of the
before pass overlapped the start of the after pass. Treat those timings as
exploratory; allocation counts remain meaningful for the isolated workload
processes. A separate sequential timing-only pass provides a second sample
of host variation.
Raw repeat timing: [before](conversation-before-repeat-2026-12-08.csv),
[after](conversation-after-repeat-2026-12-08.csv).

Selected results (repeat-pass median/p95 in microseconds per entire run;
allocation counts and requested bytes per run from the initial pass):

| Workload | Median before → after | p95 before → after | Allocation requests before → after | Requested bytes before → after |
|---|---:|---:|---:|---:|
| history_256 | 9,022 → 9,688 | 10,587 → 11,737 | 174,017 → 174,017 | 28,475,635 → 28,475,635 |
| window_256 | 10,011 → 569 | 10,811 → 655 | 178,356 → 14,627 | 28,595,077 → 2,285,491 |
| threshold_256 | 410,401 → 117,186 | 438,240 → 131,584 | 8,777,240 → 174,017 | 128,937,067 → 28,475,635 |

At 256 calls the window reduces allocation requests by 91.8%, requested
bytes by 92.0%, and repeat median latency by 94.3%. The threshold reduces
allocation requests by 98.0%, requested bytes by 77.9%, and repeat median
latency by 71.4%. The first pass also showed improvements for both strategies
(window median 10,188 → 735 µs; threshold 367,930 → 131,023 µs). The
unchanged full-history control varies across passes without an allocation
change; no latency improvement is claimed for it. The threshold remains
expensive at long histories because it must repeatedly ask for estimates.
These are small arithmetic tool payloads; summary and OpenAI serialization
latency, large JSON payloads, peak memory, real tokenizer behavior, and
remote provider latency were not independently benchmarked. Results are
local observations, not guarantees or regression thresholds.

## Tool registry and discovery comparison (issue #8)

```sh
TARU_BENCH_CATALOG=1 TARU_BENCH_ALLOCATIONS=1 \
  cargo bench --locked --offline --bench core > latency.csv 2> allocation.log
```

This focused mode retains the native dispatch and existing eager/lazy catalog
workloads at 1, 10, 100 and 1,000 tools; it additionally runs `catalog_browse_N`,
a fresh run listing the last set and searching for its tool by an uppercase
path phrase (one result), without selecting or invoking any tool. Each browse
run checks the returned path and that only discovery is exposed. Every row
uses 101 samples, three warmups, and a separate 101-batch allocation pass.
Agent binding remains outside the measured interval. The offline provider
consumes owned requests but does not encode HTTP payloads.

Measured on 2026-12-08 using the host and toolchain above, locked default
release profile. Before source: `303d90b` with the updated harness only;
after: the same harness with registry/discovery changes.

Raw data (allocation rows exclude Cargo output; totals cover 101 runs):

- [Before latency](registry-before-2026-12-08.csv), [allocations](registry-before-allocations-2026-12-08.csv)
- [After latency](registry-after-2026-12-08.csv), [allocations](registry-after-allocations-2026-12-08.csv)
- [Before repeat timing](registry-before-repeat-2026-12-08.csv), [after repeat timing](registry-after-repeat-2026-12-08.csv)

Selected initial-pass results (microseconds per run; allocation requests
per 101 runs):

| Workload | Median before → after | p95 before → after | Allocation requests before → after |
|---|---:|---:|---:|
| native_dispatch | 4.448 → 4.839 | 4.970 → 5.580 | 7,979 → 7,979 |
| catalog_eager_1 | 4.378 → 4.689 | 4.839 → 5.200 | 8,080 → 8,080 |
| catalog_eager_1000 | 913.796 → 947.770 | 1,217.777 → 1,078.164 | 3,642,060 → 3,640,444 |
| catalog_lazy_1 | 9.618 → 9.878 | 10.319 → 10.820 | 31,209 → 31,108 |
| catalog_lazy_1000 | 29.576 → 10.450 | 45.595 → 11.101 | 31,209 → 31,108 |
| catalog_browse_1 | 10.139 → 11.251 | 10.980 → 12.333 | 32,522 → 32,017 |
| catalog_browse_1000 | 78.066 → 19.186 | 88.106 → 20.328 | 436,118 → 32,017 |

At 1,000 tools, lazy selection median latency falls by approximately 65%
and browse by 75% in the initial pass; the repeat pass shows 74% and 78%
reductions respectively (32.832 → 8.456 µs and 81.193 → 18.044 µs).
Browse allocation requests fall by 93% at 1,000 tools. Small workloads
fluctuate, with some slower medians; a hash lookup can cost more than a
short scan. Eager catalogs show no consistent latency improvement. These
are local measurements on a shared, frequency-scaled development host, not
statistically controlled regression thresholds.
The changes trade additional binding-time index memory (name/path maps,
ordered child indices, and lowercase descriptor copies) for faster exact
lookup and allocation-free per-entry substring matching. Search still scans
ordered descriptions/paths to preserve matching and pagination semantics.
Exposure borrows the immutable eager index list and copies it only on first
lazy selection; definitions iterate only exposed registrations in registration
order. The public `ModelRequest` owns `Vec<ToolDefinition>` containing owned
`String` and JSON `Value` fields, so each request still deep-clones its visible
schemas. A shared schema/provider request representation would change public
ownership contracts; no such API change is made. Binding cost, peak/retained
memory, schema-heavy fixtures, and remote provider cost were not measured.

## SQLite memory comparison (issue #9)

```sh
TARU_BENCH_MEMORY=1 cargo bench --locked --offline --bench core > latency.csv
```

Both stores are seeded with 100, 1,000 and 10,000 short records through
their ordinary app-side APIs. All episodes share the same recording second;
the stable IDs are ascending. The curated records are imported in one Markdown
document, with revision 1, matching text in the body, and distinct stable IDs.
Each query batch uses 51 measured samples and three warmups. The concurrent
rows submit eight futures together via `join_all` on a shared handle, so
their batch times include async admission, blocking handoff, serialized
database work and the wait for the last result. Throughput is for all eight
searches, not eight independent connections. Seeding, opening, and Markdown
import are not timed; the existing episodic insert row includes the normal
durable single-row write. No cache, journal, or SQLite durability settings
are changed.

Measured on 2026-12-08 on the NixOS / Ryzen AI 5 340 / powersave host and
Rust 1.99.0 toolchain described above. Baseline source: `8d2bc56`, with
the expanded benchmark harness. Trial and final binaries use the same
harness and locked default release profile.

- [Before](memory-before-2026-12-08.csv), [repeat](memory-before-repeat-2026-12-08.csv)
- [Index trial](memory-index-trial-2026-12-08.csv), [repeat](memory-index-trial-repeat-2026-12-08.csv)
- [Final](memory-after-2026-12-08.csv), [repeat](memory-after-repeat-2026-12-08.csv)
- Separate allocation passes (`TARU_BENCH_ALLOCATIONS=1`), [before](memory-before-allocations-2026-12-08.csv),
  [final](memory-after-allocations-2026-12-08.csv)

Selected repeat-pass measurements at 10,000 records (median / p95 µs per
batch, rounded; concurrent rows contain eight searches):

| Workload | Before | Index trial | Final |
|---|---:|---:|---:|
| Episodic broad | 4,274 / 5,103 | 40 / 113 | 2,163 / 3,730 |
| Episodic rare | 2,340 / 2,545 | 2,142 / 3,793 | 1,093 / 2,091 |
| Episodic miss | 2,405 / 2,992 | 2,706 / 3,237 | 1,093 / 1,696 |
| Episodic concurrent broad | 34,377 / 42,772 | 380 / 545 | 16,134 / 23,777 |
| Episodic insert | 853 / 1,241 | 917 / 1,190 | 931 / 1,133 |
| Curated broad | 32 / 80 | 28 / 38 | 22 / 28 |
| Curated rare | 5,798 / 7,001 | 3,713 / 5,368 | 1,443 / 2,199 |
| Curated miss | 5,908 / 6,479 | 3,648 / 4,488 | 1,377 / 2,031 |
| Curated exact lookup | 16 / 21 | 17 / 21 | 9 / 11 |
| Curated concurrent rare | 48,538 / 56,517 | 20,764 / 36,100 | 12,025 / 16,843 |

The trial added an index on `taru_episodes(recorded_seconds DESC, id ASC)`.
It enabled the broad ordered query to stop at ten matches instead of
filtering and sorting across the full table. But selective queries still
required scanning the complete index and fetching rows: the initial trial
10,000-row rare and miss medians rose from 1,107 / 1,175 µs to
2,852 / 3,417 µs. An ordinary B-tree cannot directly accelerate arbitrary
substring matches. The trial also added a reusable ASCII scratch buffer
to curated search but still allocated owned records for every scanned row.
Without evidence that broad matching dominates real workloads, the
episodic order index is not retained; it would impose additional storage,
write maintenance, and index construction on existing databases. The final
episodic implementation remains unchanged, and its timings demonstrate
substantial host variation between passes rather than a speedup. FTS
tokenization or SQLite's built-in ASCII-only `lower()` would not preserve
the curated Unicode substring contract.

Final curated search borrows and validates the SQLite text columns while
scanning; only matching rows are copied into owned result records. One
reusable buffer holds the heading and body, lowercased in place for ASCII.
Non-ASCII uses the same whole-string Unicode lowercase operation as before,
including contextual casing; it still allocates a lowercase copy. The scratch
buffer retains its largest capacity until this search completes, not across
searches. The final initial pass at 10,000 records
also reduces curated rare, miss and concurrent medians from 2,693 /
2,737 / 22,218 µs to 2,210 / 1,654 / 14,197 µs respectively, despite
the unchanged episodic control running slower on that pass. Broad search
already stops after ten matches and exact lookup already uses the primary
key; no consistent improvement is claimed for these small tasks.

The allocation-counting pass confirms the difference independently of
wall-clock fluctuations. Across 51 rare searches of 1,000 records, Rust
allocation requests fall from 408,204 to 561, and requested bytes from
10,698,576 to 47,787. Across 51 eight-search rare batches, allocation
requests fall from 3,265,683 to 4,539. These counts describe allocation
traffic only, not peak memory or SQLite's native allocations. The allocation
passes ran separately from the reported latency measurements and overlapped
ordinary validation commands.

Both APIs still serialize operations per opened connection using the
existing async admission semaphore and blocking worker ownership; cancellation
and the process-wide worker limit are untouched. Revision conflicts,
tombstones, scoped handles and atomic writes are unchanged. These short,
ASCII-heavy, warm-cache fixtures do not measure Unicode-heavy documents,
large bodies, cold storage, write/read mixtures, separate connections,
multi-process lock contention, long-running readers or migration time.
The scan remains linear in the number of nonmatching records, and shared
connection latency increases as searches queue. No connection pooling,
WAL policy, denormalized search index or other architectural change is
justified by these tests alone.
