//! Offline, full-runtime benchmarks. See benchmarks/README.md.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::{future::Future, hint::black_box, num::NonZeroUsize, time::Instant};

struct CountingAllocator;
static COUNT: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// Count successful allocation/reallocation requests, not live or peak memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        record(ptr, layout.size());
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        record(ptr, layout.size());
        ptr
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        record(ptr, size);
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}
fn record(ptr: *mut u8, size: usize) {
    if !ptr.is_null() && COUNT.load(Relaxed) {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size, Relaxed);
    }
}

use futures_util::{future::join_all, stream};
use serde_json::{Value, json};
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, Compaction, CuratedLookup, CuratedStore, Episode, EpisodicStore,
    MarkdownMemory, RunLimits, SqliteMemory, ToolCatalog, ToolDiscovery, ToolSet,
};

#[taru::tool(description = "Add one to a number")]
async fn increment(number: u32) -> Result<u32, &'static str> {
    Ok(number + 1)
}

struct Script {
    calls: usize,
    catalog: Option<(usize, ToolDiscovery)>,
    browse: bool,
}

fn call(id: String, name: &str, arguments: Value) -> ModelEvent {
    ModelEvent::ToolCall(ModelToolCall {
        call_id: id,
        name: name.into(),
        arguments,
    })
}

fn events(event: ModelEvent) -> ModelStream {
    Box::pin(stream::iter([Ok(event), Ok(ModelEvent::Completed)]))
}

impl Provider for Script {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        if self.browse {
            let (size, _) = self.catalog.unwrap();
            let event = match request.messages.last().unwrap() {
                ConversationItem::Message(_) => call(
                    "list".into(),
                    "taru_discover_tools",
                    json!({"action":"list", "path":format!("catalog.set_{}", size - 1)}),
                ),
                ConversationItem::ToolResult { call_id, output } if call_id == "list" => {
                    assert_eq!(
                        output["entries"][0]["path"],
                        format!("catalog.set_{}.increment", size - 1)
                    );
                    call(
                        "search".into(),
                        "taru_discover_tools",
                        json!({"action":"search", "query":format!("CATALOG.SET_{}.INCREMENT", size - 1)}),
                    )
                }
                ConversationItem::ToolResult { call_id, output } if call_id == "search" => {
                    assert_eq!(output["entries"].as_array().unwrap().len(), 1);
                    assert_eq!(
                        output["entries"][0]["path"],
                        format!("catalog.set_{}.increment", size - 1)
                    );
                    ModelEvent::TextDelta("done".into())
                }
                _ => panic!("unexpected browse history"),
            };
            assert_eq!(request.tools.len(), 1);
            return Ok(events(event));
        }
        let turn = match request.messages.last().unwrap() {
            ConversationItem::ToolResult { call_id, .. } if call_id == "select" => 1,
            ConversationItem::ToolResult { call_id, .. } => {
                call_id
                    .strip_prefix("call_")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
                    + 1
            }
            _ => 0,
        };
        let lazy = matches!(self.catalog, Some((_, ToolDiscovery::Lazy)));
        if let Some((size, ToolDiscovery::Lazy)) = self.catalog
            && turn == 0
        {
            assert_eq!(request.tools.len(), 1);
            return Ok(events(call(
                "select".into(),
                "taru_discover_tools",
                json!({"action":"select", "path":format!("catalog.set_{}.increment", size - 1)}),
            )));
        }
        let completed = turn - usize::from(lazy);
        if completed > 0 {
            let Some(ConversationItem::ToolResult { output, .. }) = request.messages.last() else {
                panic!("missing result")
            };
            assert_eq!(output, &json!(42));
        }
        if completed == self.calls {
            return Ok(events(ModelEvent::TextDelta("done".into())));
        }
        let tool = if let Some((size, discovery)) = self.catalog {
            assert_eq!(request.tools.len(), if lazy { 2 } else { size });
            let tool = match discovery {
                ToolDiscovery::Lazy => request
                    .tools
                    .iter()
                    .find(|tool| tool.name != "taru_discover_tools")
                    .unwrap(),
                ToolDiscovery::Eager => request.tools.last().unwrap(),
            };
            assert!(
                tool.description
                    .starts_with(&format!("catalog.set_{}.increment:", size - 1))
            );
            tool
        } else {
            assert_eq!(request.tools.len(), 1);
            &request.tools[0]
        };
        Ok(events(call(
            format!("call_{turn}"),
            &tool.name,
            json!({"number":41}),
        )))
    }
}

fn agent(calls: usize, catalog: Option<(usize, ToolDiscovery)>) -> Agent {
    compact_agent(calls, catalog, Compaction::None)
}

fn compact_agent(
    calls: usize,
    catalog: Option<(usize, ToolDiscovery)>,
    compaction: Compaction,
) -> Agent {
    catalog_agent(calls, catalog, compaction, false)
}

fn catalog_agent(
    calls: usize,
    catalog: Option<(usize, ToolDiscovery)>,
    compaction: Compaction,
    browse: bool,
) -> Agent {
    let builder = Agent::builder()
        .provider(Script {
            calls,
            catalog,
            browse,
        })
        .model("offline")
        .compaction(compaction);
    match catalog {
        None => builder.tool(increment::tool(), ToolDiscovery::Eager),
        Some((size, discovery)) => {
            let mut catalog = ToolCatalog::builder()
                .name("catalog")
                .description("Local arithmetic tools");
            for index in 0..size {
                catalog = catalog.tool_set(
                    ToolSet::builder()
                        .name(format!("set_{index}"))
                        .description("Arithmetic")
                        .tool(increment::tool())
                        .build()
                        .unwrap(),
                );
            }
            builder.tool_catalog(catalog.build().unwrap(), discovery)
        }
    }
    .build()
    .unwrap()
}

async fn measure<F: Future<Output = ()>>(
    label: &str,
    batches: usize,
    units: usize,
    mut workload: impl FnMut() -> F,
) {
    for _ in 0..3 {
        workload().await;
    }
    let mut samples = Vec::with_capacity(batches);
    for _ in 0..batches {
        let start = Instant::now();
        workload().await;
        samples.push(start.elapsed().as_secs_f64() * 1_000_000.0);
    }
    if std::env::var_os("TARU_BENCH_ALLOCATIONS").is_some() {
        ALLOCS.store(0, Relaxed);
        BYTES.store(0, Relaxed);
        COUNT.store(true, Relaxed);
        for _ in 0..batches {
            workload().await;
        }
        COUNT.store(false, Relaxed);
        eprintln!(
            "allocations,{label},{batches},{},{}",
            ALLOCS.load(Relaxed),
            BYTES.load(Relaxed)
        );
    }
    samples.sort_by(f64::total_cmp);
    let median = samples[batches / 2];
    let p95 = samples[(batches * 95).div_ceil(100) - 1];
    println!(
        "{label},{batches},{units},{median:.3},{p95:.3},{:.3}",
        units as f64 * 1_000_000.0 / median
    );
}

async fn run(runtime: &AgentRuntime, agent: &Agent) {
    let result = runtime.run(agent, "Increment the number.").await.unwrap();
    assert_eq!(black_box(result.text()), "done");
}

fn episode(id: usize) -> Episode {
    Episode {
        id: format!("episode-{id:08}"),
        occurred_at: None,
        recorded_at: time::OffsetDateTime::UNIX_EPOCH,
        content: format!("Local fixture migration complete record {id:08}"),
        source: None,
    }
}

async fn sqlite() {
    // Unique temporary path, no existing user data. Remove even on unwind.
    struct Db(std::path::PathBuf);
    impl Drop for Db {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    for size in [100, 1000, 10000] {
        let db =
            Db(std::env::temp_dir().join(format!("taru-bench-{}.sqlite", uuid::Uuid::new_v4())));
        let store = SqliteMemory::open(&db.0).await.unwrap();
        for id in 0..size {
            store.record(episode(id)).await.unwrap();
        }
        measure(&format!("sqlite_search_{size}"), 51, 1, || async {
            let results = store.search("migration complete", 10).await.unwrap();
            assert_eq!(black_box(results.len()), 10);
            assert_eq!(results[0].id, "episode-00000000");
        })
        .await;
        let rare = format!("{:08}", size - 1);
        for (label, query, expected) in [("rare", rare.as_str(), 1), ("miss", "absent", 0)] {
            measure(&format!("sqlite_{label}_{size}"), 51, 1, || async {
                assert_eq!(store.search(query, 10).await.unwrap().len(), expected);
            })
            .await;
        }
        measure(&format!("sqlite_concurrent_{size}"), 51, 8, || async {
            join_all((0..8).map(|_| async {
                assert_eq!(
                    store.search("migration complete", 10).await.unwrap().len(),
                    10
                );
            }))
            .await;
        })
        .await;
        let curated = MarkdownMemory::open(&db.0).await.unwrap();
        let markdown: String = (0..size)
            .map(|id| format!("## Local fixture {{#note-{id:08} revision=1}}\nMigration complete record {id:08}\n\n"))
            .collect();
        curated
            .import_markdown("fixture.md", markdown)
            .await
            .unwrap();
        for (label, query, expected) in [
            ("search", "migration complete", 10),
            ("rare", rare.as_str(), 1),
            ("miss", "absent", 0),
        ] {
            measure(&format!("curated_{label}_{size}"), 51, 1, || async {
                let hits = curated.search(query, 10).await.unwrap();
                assert_eq!(hits.len(), expected);
                if expected == 10 {
                    assert_eq!(hits[0].id, "note-00000000");
                }
            })
            .await;
        }
        measure(&format!("curated_lookup_{size}"), 51, 1, || async {
            assert!(matches!(
                curated.lookup("note-00000000").await.unwrap(),
                CuratedLookup::Current { .. }
            ));
        })
        .await;
        measure(&format!("curated_concurrent_{size}"), 51, 8, || async {
            join_all((0..8).map(|_| async {
                assert_eq!(curated.search(&rare, 10).await.unwrap().len(), 1);
            }))
            .await;
        })
        .await;
        let mut id = size;
        measure(&format!("sqlite_insert_{size}"), 51, 1, || {
            let item = episode(id);
            id += 1;
            let store = &store;
            async move {
                store.record(item).await.unwrap();
            }
        })
        .await;
    }
}

#[cfg(target_os = "linux")]
async fn sandbox(runtime_samples: usize) {
    struct Shell;
    impl Provider for Shell {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let event = match request.messages.last().unwrap() {
                ConversationItem::Message(_) => call(
                    "shell".into(),
                    "taru_shell",
                    json!({"command":"printf done"}),
                ),
                ConversationItem::ToolResult { output, .. } => {
                    assert_eq!(output["exit_code"], 0);
                    assert_eq!(output["stdout"], "done");
                    ModelEvent::TextDelta("done".into())
                }
                _ => panic!("unexpected shell history"),
            };
            Ok(events(event))
        }
    }
    let Some(bundle) = std::env::var_os("TARU_BENCH_BUNDLE") else {
        eprintln!("SKIP sandbox: set TARU_BENCH_BUNDLE to directory containing bwrap and busybox");
        return;
    };
    let workspace = tempfile::tempdir().unwrap();
    let executor = taru::BundledExecutor::workspace_with_bundle(workspace.path(), bundle).unwrap();
    let runtime = AgentRuntime::new().with_executor(executor);
    let agent = Agent::builder()
        .provider(Shell)
        .model("offline")
        .shell("workspace")
        .build()
        .unwrap();
    measure("sandbox_startup", runtime_samples, 1, || {
        run(&runtime, &agent)
    })
    .await;
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    println!("workload,samples,units_per_sample,median_us,p95_us,units_per_second_at_median");
    if std::env::var_os("TARU_BENCH_MEMORY").is_some() {
        sqlite().await;
        return;
    }
    let runtime = AgentRuntime::new().with_run_limits(RunLimits {
        max_model_turns: NonZeroUsize::new(257).unwrap(),
        max_tool_calls: 256,
        max_concurrent_runs: None,
    });
    if std::env::var_os("TARU_BENCH_HISTORY").is_some() {
        for calls in [8, 32, 128, 256] {
            for (kind, compaction) in [
                ("history", Compaction::None),
                (
                    "window",
                    Compaction::SlidingWindow {
                        retain_recent: 4,
                        max_input_tokens: 1024,
                    },
                ),
                (
                    "threshold",
                    Compaction::TokenThreshold {
                        max_input_tokens: 1024,
                    },
                ),
            ] {
                let agent = compact_agent(calls, None, compaction);
                measure(&format!("{kind}_{calls}"), 51, calls, || {
                    run(&runtime, &agent)
                })
                .await;
            }
        }
        return;
    }
    let native = agent(1, None);
    measure("native_dispatch", 101, 1, || run(&runtime, &native)).await;
    for size in [1, 10, 100, 1000] {
        for (label, discovery) in [
            ("eager", ToolDiscovery::Eager),
            ("lazy", ToolDiscovery::Lazy),
        ] {
            let agent = agent(1, Some((size, discovery)));
            measure(&format!("catalog_{label}_{size}"), 101, 1, || {
                run(&runtime, &agent)
            })
            .await;
        }
    }
    if std::env::var_os("TARU_BENCH_CATALOG").is_some() {
        for size in [1, 10, 100, 1000] {
            let agent = catalog_agent(0, Some((size, ToolDiscovery::Lazy)), Compaction::None, true);
            measure(&format!("catalog_browse_{size}"), 101, 1, || {
                run(&runtime, &agent)
            })
            .await;
        }
        return;
    }
    for calls in [8, 32, 128, 256] {
        let agent = agent(calls, None);
        measure(&format!("history_{calls}"), 51, calls, || {
            run(&runtime, &agent)
        })
        .await;
    }
    for count in [1, 8, 32, 128] {
        measure(&format!("concurrent_{count}"), 51, count, || async {
            join_all((0..count).map(|_| run(&runtime, &native))).await;
        })
        .await;
    }
    sqlite().await;
    #[cfg(target_os = "linux")]
    sandbox(31).await;
    #[cfg(not(target_os = "linux"))]
    eprintln!("SKIP sandbox: Linux required");
}
