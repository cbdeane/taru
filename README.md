<p align="center">
  <img src="images/taru-with-text.png" alt="Taru and Salli Sotka, the goldeneye mascot" width="420">
</p>

<h1 align="center">Taru</h1>

Taru is an early-stage, Rust-native framework for building agents with typed
tools, reusable configuration, and explicit execution authority. Start with
ordinary Rust functions and a model provider. Opt into memory, human approval,
or operating-system confinement as your application needs them.

## Getting started

Clone the repository and run the offline example with a recent Rust toolchain
supporting edition 2024:

```sh
git clone https://github.com/cbdeane/taru.git
cd taru
cargo run --locked --example hello
```

No API key or host service is needed for this example.

To use Taru in a Rust application today, add the Git dependency:

```toml
[dependencies]
taru = { git = "https://github.com/cbdeane/taru.git" }
tokio = { version = "1", features = ["macros", "rt"] }
```

Taru's OpenAI adapter uses `OPENAI_API_KEY` from the application's environment.
Choose a model available to your account via `OPENAI_MODEL`.

```rust
use taru::{Agent, AgentRuntime, ToolDiscovery::Eager, tool};
use taru::provider::OpenAI;

#[tool(description = "Add two integers")]
async fn add(a: i64, b: i64) -> Result<i64, &'static str> {
    a.checked_add(b).ok_or("integer overflow")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let agent = Agent::builder()
        .provider(OpenAI::from_env()?)
        .model(std::env::var("OPENAI_MODEL")?)
        .system_prompt("Use the available tools to answer questions.")
        .tool(add::tool(), Eager)
        .build()?;

    let response = AgentRuntime::new().run(&agent, "What is 12 + 30?").await?;
    println!("{}", response.text());
    Ok(())
}
```

The macro derives the model-facing argument schema from the Rust signature.
The original function remains callable from ordinary Rust code.

Provider turns and each batch of tool results have fixed local collection
limits, separate from configurable run limits and token budgets: 16 MiB of
content, 65,536 structural items, and JSON nesting of at most 128 values.
Overflow fails the run rather than returning partial results or continuing
with truncated data. These limits do not sandbox native tool code or cap its
own allocations.

Each run also has a fixed retained-history budget of 64 MiB and 262,144
structural items, independent of context compaction and `RunLimits`.
It counts user and retained assistant text, tool call IDs, names, JSON
arguments and results, and the duplicate IDs used for run-wide validation.
Compaction only changes requests, not this cumulative budget. Exceeding it
returns `ProviderError::RetainedHistoryLimit` instead of silently discarding
history or sending incomplete tool-call/result groups. Oversized initial
input is rejected before a run starts; later overflow fails the run without
rolling back tool effects. This is a structural payload bound, not an exact
process memory cap or a durable history policy.

## Design

- **Agents** are reusable definitions; `AgentRuntime` owns execution,
  cancellation, results, and observation.
- **Tools** are ordinary typed Rust operations. Register individual tools,
  logical `ToolSet`s, or `ToolCatalog`s explicitly. `Eager` and `Lazy` control
  when their schemas become visible to the model.
- **Context and memory** are separate concerns. Conversation compaction, scoped
  episodic and curated memory, preferences, rules, learned context, and Agent
  Skills are independently configurable.
- **Authority** is explicit. Approval rules govern invocation; resource
  authorization belongs at the resource boundary, and isolation requires an
  actual enforcing executor.

## Cancellation and operation outcomes

Dropping a run handle, a `run()` waiter after startup, or an observer does
not cancel execution. Use `runtime.cancel(id)` to request cooperative
cancellation, and await the run result to learn whether cancellation won.
`ProviderError::RunCancelled` and `RunStatus::Cancelled` mean that Taru's
local execution ended, not that external operations stopped.

Cancellation while waiting for approval prevents invocation when observed
before dispatch. Once invoked, a tool may have already caused effects,
including when its future is dropped or returns an error. Earlier completed
calls are not rolled back. Work started independently (such as a blocking
worker, spawned task, or remote request) may finish after the run ends.
Cancellation cannot preempt synchronous work in a running poll.

Live tool events distinguish local dispatch and accepted output, not external
commit: an observed start without a finish leaves the outcome uncertain, and
even a failed finish does not prove absence of effects. Taru does not
automatically retry uncertain operations. Tool authors and applications must
own effect-specific cleanup, idempotency and reconciliation before any retry.

## Execution and security

Normal native Rust tools run in the application process with its permissions.
Registration and approval do not sandbox arbitrary Rust code.

For applications that need a constrained Linux shell, use the bundled executor:

```rust
use taru::{Agent, AgentRuntime, BundledExecutor};
use taru::provider::OpenAI;

let agent = Agent::builder()
    .provider(OpenAI::from_env()?)
    .model(std::env::var("OPENAI_MODEL")?)
    .shell("workspace")
    .build()?;

let runtime = AgentRuntime::new()
    .with_executor(BundledExecutor::workspace("./project")?);

let response = runtime.run(&agent, "Summarize this project.").await?;
```

The workspace preset exposes a read-only workspace and private scratch, with
no configured sandbox network access. The bundled executor requires packaged
Linux helpers and kernel namespace support, but no Taru host daemon.

For centrally administered hosts, Taru also provides an optional host-service
executor with cgroup-based resource controls, protected-file read decisions
and approvals backed by eBPF LSM enforcement, and configured network services.
The supported shared-host boundary uses dedicated Linux application identities
and broker endpoints. Explicitly required unsupported guarantees fail closed.

See the [host operator guide](host-tools/README.md) for deployment, prerequisites,
policy inspection, and limitations. Executable-backed tools are an additional
execution option; their developer-facing API is still evolving.

## Status

Taru is pre-1.0 and under active development. The initial filtering milestone
is implemented for its documented Linux deployment scope. Native connectors,
credential management, durable workflows, and remote execution are future
work. The [engineering specification](TARU_LLM_ENGINEERING_SPEC.md) describes
the direction and distinguishes implemented features from proposed designs.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all-targets --locked
cargo test --doc --locked
```

The ordinary test suite does not require paid inference. Linux confinement
integration tests use separately supplied helpers; privileged host-service
verification belongs in an appropriate disposable Linux environment. See
the [engineering specification](TARU_LLM_ENGINEERING_SPEC.md) and
[host operator guide](host-tools/README.md) for those test paths.

See the [core performance benchmarks](benchmarks/README.md) for offline
reproduction commands, workload definitions, and baseline measurements.

## Meet Salli Sotka

<img src="images/taru-no-text.png" alt="Salli Sotka, a female goldeneye duck" width="180" align="right">

*Taru* is Finnish for a legend, myth, or tale. Our mascot, **Salli Sotka**,
is a female common goldeneye, a diving duck found throughout Finland.

In the *Kalevala*, Finland's national epic, a goldeneye lays six golden eggs
and one iron egg on Ilmatar's knee. Their broken fragments form the world,
symbolizing the foundations from which new systems can emerge.

Salli takes her name from the Finnish word *sallia*, meaning to allow or
permit. Just as the goldeneye dives beneath the water, Taru reaches beneath
userspace into the Linux kernel to enforce execution boundaries.

<br clear="all">

## License

A project license has not yet been selected.
