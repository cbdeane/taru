# TARU — Engineering Specification and LLM Implementation Instructions

> **Status:** Architecture handoff / working design specification, **not** documentation of a finished or compiling library.  
> **Prepared:** 2026-11-22  
> **Audience:** A terminal-based coding agent, human maintainers, contributors, and reviewers.  
> **Source of truth:** Decisions established in the Taru design discussions, consolidated with the expanded architecture review. When this document and the actual repository disagree about *implementation status*, inspect the repository. When this document and an earlier design example disagree about *intended architecture*, prefer the decision register in this document, and ask before changing a settled contract.

---

## 0. Instructions to the coding agent: read this first

You are assisting with **Taru**, an **all-Rust, low-ceremony, security-conscious agent execution framework**. Your job is to implement it **incrementally**, learning from the existing code rather than generating an impressive but untested framework in one pass.

**Do not treat aspirational code examples in this document as already implemented or guaranteed to compile.** They describe the intended public experience. Some final Rust trait signatures, lifetime strategies, object-erasure boundaries, error types, and backends remain deliberately undecided.

### Operating contract

1. **Inspect before editing.** Read `Cargo.toml`, relevant `src/` files, examples, and tests. Establish what actually compiles. Do not assume the repository structure below is current.
2. **Preserve agreed API direction.** Explicit `.tool(...)`, `.tool_set(...)`, `.tool_catalog(...)`; `ToolDiscovery::{Eager, Lazy}`; `Agent` as definition; `AgentRuntime` as executor; `Workflow<S>` as a typed reusable definition.
3. **Build a vertical slice, not a skeleton empire.** Prefer one working provider-to-runtime text response and comprehensive tests over twenty empty crates and TODO modules.
4. **Keep developer-facing code simple.** Hide internal trait object plumbing, boxes, channels, JSON adapters, and backend details. Make public abstractions unsurprising to competent Rust developers.
5. **Protect security claims.** Do **not** call a policy "enforced" when it exists only as prompt instructions, advisory metadata, or a check that arbitrary native code can bypass. Explicitly label isolation limitations.
6. **Do not introduce Python** as a required SDK, runtime, shim, agent bridge, or component. First-party implementation is Rust. External services and programs may of course be invoked through well-defined Rust adapters or MCP.
7. **Do not implement unapproved "convenience" features** that conflict with design decisions, such as JSON Schema override files, a global tool discovery strategy, automatic/hybrid discovery modes, or a generic overloaded `.tool()` accepting all collection kinds.
8. **Write tests while implementing.** Use deterministic fake providers, fake tools, and injected stores. Avoid live network calls in ordinary unit tests.
9. **Make assumptions visible.** In PR descriptions, commit notes, or updates, distinguish `implemented`, `proposed`, `blocked`, and `open`. Ask for a design decision if a change would make an unresolved architecture choice difficult to reverse.
10. **Keep docs current** after materially changing the developer-facing interface or an invariant. An attractive design sample is not a substitute for a compiling example.

### Guiding principle

> **Taru makes intelligent behavior flexible while making execution boundaries explicit, enforceable, and recoverable.**
>
> **DevEx north star: Minimal ceremony. Explicit authority. Strong correctness guarantees.**

The framework should feel simple for a one-off agent and remain capable of running persistent, durable, secure, multi-agent systems. Complexity should be **optional and composable**, not mandatory on the common path.

---

## 1. Product thesis and scope

Taru is a Rust-native framework for constructing reusable agents and executing them via a common runtime. It aims to cover:

- Provider-neutral model inference with **internally streamed, typed** model events.
- High-quality, modular `Agent` definitions with prompts, memory, context management, rules, skills, MCP, tools, and security policy.
- A small **`AgentRuntime`** API for normal invocation; independent run lifecycle and observation when needed.
- Native Rust async tools defined with a `#[tool]` attribute and schema generation from Rust types.
- Tool organizations (`ToolSet`, `ToolCatalog`) with **per-agent eager/lazy** exposure to reduce unnecessary context cost.
- Optional durable execution, memory backends, trustworthy tool execution boundaries, and Linux execution confinement.
- Optional persistent inter-agent messaging with authenticated identities, ACLs, and interchangeable transports.
- Optional task-kernel coordination: fencing, supersession, and ordered publication within explicitly scoped domains.
- Optional stateful, typed graph workflows using `Workflow<S>`, ultimately with generated state patch types via `#[derive(WorkflowState)]`.
- A future path to remote execution and Kubernetes-native operation **without rewriting agent definitions**.

### Non-goals / anti-goals

- Not a Python orchestration framework with Rust performance-critical modules bolted on.
- Not a Kubernetes-first requirement for local agent development.
- Not an opinionated vector database, memory store, broker, browser engine, or cloud provider.
- Not a claim that all tool calls can be securely sandboxed merely because they carry a capability label.
- Not a heavyweight graph workflow dependency in applications that only need a single text agent.
- Not a framework that makes developers implement complicated generic traits just to call a model or register a tool.
- Not an autonomous, self-configuring discovery engine that decides which tool definitions to expose without developer control.

---

## 2. Decision and maturity vocabulary

Use these labels consistently:

- **DECIDED:** The project intends to preserve this user-facing behavior or architectural boundary.
- **NORTH STAR:** A desired future feature/API; shape is directionally agreed, details not implemented.
- **PROPOSED:** An illustrative internal implementation or API detail requiring prototyping.
- **OPEN:** Material design question requiring an explicit choice before it becomes permanent.
- **CURRENT / VERIFY:** Historical implementation state reported in earlier sessions; verify against real repository before claiming it remains true.

An example's presence in this document **does not** make it a fixed source-compatible contract. The higher-level behavior and explicit *DECIDED* statements carry more weight than incidental syntax.

### Decision register at a glance

| Topic | Status | Contract |
|---|---|---|
| All-Rust first-party framework | DECIDED | No required Python SDK/bridge. |
| `Agent` vs `AgentRuntime` | DECIDED | Reusable definition vs execution owner. |
| Basic invocation | DECIDED direction | `runtime.run(&agent, input).await?`; no compulsory handle management. |
| Streaming | DECIDED | Provider streams consumed internally; observer events are separate. |
| `Agent` construction surface | DECIDED direction | Provider/model/prompt, memory, compaction, rules, policy, skills, MCP, tools, durability preference. |
| Tools | DECIDED | `#[tool]` on async Rust functions; generated schema; no explicit schema files/overrides. |
| Tool collections | DECIDED | Arbitrary logical `ToolSet`; `ToolCatalog` contains `Vec<ToolSet>`. |
| Tool registration | DECIDED | Separate `.tool`, `.tool_set`, `.tool_catalog` methods. |
| Tool exposure | DECIDED | Only `ToolDiscovery::Eager` / `Lazy`; selected at agent registration. |
| Tool authorization | DECIDED direction | Only explicitly registered tools callable; execution/resource policy separate. |
| Agent messaging | NORTH STAR | Optional runtime transport and authenticated ACL-controlled communication. |
| Task kernel | NORTH STAR | Optional coordination domain fencing and ordered publication. |
| `Workflow<S>` | NORTH STAR | Reusable typed graph defined via builder, run through `AgentRuntime`. |
| State updates | NORTH STAR | Read-only snapshots and coordinator-validated typed patches. |
| `#[derive(WorkflowState)]` | NORTH STAR | Generate typed `StateUpdate` patch and optional metadata. |
| Reducers | NORTH STAR, later | Type-safe built-ins and custom reducers; no mandatory reducer for v1. |
| Linux trusted executor | NORTH STAR | Separate process/broker with real OS enforcement when enabled. |
| Kubernetes / distributed runtime | NORTH STAR | Transport-independent definitions and recoverable logical run identity. |

---

## 3. The public API: start with the experience

### 3.1 Minimal working agent — canonical happy path

```rust
use taru::{Agent, AgentRuntime};
use taru::providers::OpenAI;

#[tokio::main]
async fn main() -> taru::Result<()> {
    let agent = Agent::builder()
        .provider(OpenAI::from_env()?)
        .model("model-id")
        .system_prompt("You are a helpful assistant.")
        .build()?;

    let runtime = AgentRuntime::new();
    let response = runtime
        .run(&agent, "Explain how epoll works on Linux.")
        .await?;

    println!("{}", response.text());
    Ok(())
}
```

**DECIDED direction:** This should require no explicit subscriptions, channels, tool registries, graphs, databases, MCP servers, event-loop setup beyond Tokio, or Linux-specific privileges. If an implementation makes this cumbersome, revisit the internals rather than complicating the example.

### 3.2 Fully configured agent — inventory of original design

This **complete builder surface** is important. Later conversations about graph workflows and tools must not erase these original capabilities.

```rust
use taru::prelude::*;

let agent = Agent::builder()
    .provider(OpenAI::from_env()?)
    .model("model-id")
    .system_prompt("You are a software engineer.")

    // Repeatable, pluggable long-term memory attachments
    .memory(Memory::episodic(
        SqliteMemory::open("episodes.db").await?
    ))
    .memory(Memory::curated(markdown_store))
    // Future:
    // .memory(Memory::semantic(semantic_store))
    // .memory(Memory::procedural(procedure_store))

    // Context-budget management, separate from long-term memory
    .compaction(Compaction::Summarize {
        trigger_tokens: 80_000,
        retain_recent: 10,
    })

    // Prompt-layer behavioral rules (not OS security policy)
    .rules(Ruleset::builder()
        .immutable("Prioritize correctness and never fabricate tool results.")
        .build())

    // Enforceable execution/resource policy (when supported by executor)
    .policy(Policy::builder()
        .allow_read(["/workspace"])
        .allow_write(["/workspace/src"])
        .allow_network(["api.openai.com:443"])
        .build()?)

    // Repeatable Agent Skills packages; progressive disclosure
    .skill(Skill::directory("./skills/rust-review")?)

    // Repeatable external MCP integrations
    .mcp(Mcp::stdio("filesystem")
        .command("filesystem-mcp-server"))

    // Native/custom tool registrations; exposure is per agent
    .tool(Shell::new().workspace("/workspace"), ToolDiscovery::Eager)
    .tool(Ssh::new("build-server"), ToolDiscovery::Lazy)
    .tool(Browser::new().headless(true), ToolDiscovery::Lazy)

    // Initial placement as envisioned; precedence with runtime still OPEN
    .durability(Durability::Sqlite("agent-state.db".into()))
    .build()?;

let runtime = AgentRuntime::new();
let response = runtime.run(&agent, "Inspect the project.").await?;
```

**Important caveats:** The sample is a *design target*. The precise provider name, `Result` alias, error conversions, browser/SSH constructors, policy enforcement mode, and durability placement are not finalized. Allowing a host-native tool to run does **not** prove it is confined to `allow_read` paths unless its executor actually enforces the policy.

### 3.3 Modular definitions — ordinary Rust modules

A developer should be able to keep each agent in a regular module or crate, without a special runtime registration language:

```text
src/
  main.rs
  agents/
    mod.rs
    researcher.rs
    reviewer.rs
  tools/
    mod.rs
    search.rs
```

```rust
// src/agents/reviewer.rs — aspirational
pub fn build() -> taru::Result<taru::Agent> {
    Ok(taru::Agent::builder()
        .provider(taru::providers::OpenAI::from_env()?)
        .model("model-id")
        .system_prompt("You are a critical Rust code reviewer.")
        .build()?)
}

// main.rs
let reviewer = agents::reviewer::build()?;
let researcher = agents::researcher::build()?;
let runtime = AgentRuntime::new();

let review = runtime.run(&reviewer, "Review this patch").await?;
let research = runtime.run(&researcher, "Investigate io_uring").await?;
```

**Invariant:** `Agent` stores reusable configuration, **not** a shared mutable conversation buffer. Two runs of the same agent must not inadvertently share transient conversation state, run IDs, or checkpoints. Long-term memory stores may intentionally be shared, under their own access policy.

### 3.4 Explicit lifecycle control when required

```rust
let run = runtime.start(&agent, "Analyze this repository").await?;
let run_id = run.id();

// Optional observation; subscribing is NOT required for execution to progress.
let mut events = runtime.subscribe(run_id).await?;

// Execution continues across subscriber disconnects in supported durability modes.
let result = run.result().await?;
```

`runtime.run()` and `runtime.start()` must share **one execution engine**, not diverge into streaming and non-streaming implementations. `run()` is the convenience path; `start()` provides a stable logical run identity, status/events, explicit cancellation, and eventual reattachment.

---

## 4. Fundamental architecture and ownership

### 4.1 Layer map

```text
Application code
  ├─ Agent definitions  ──────┐
  ├─ Tool / ToolSet / Catalog │
  ├─ Workflow<S> definitions  │
  └─ Optional policies/skills │
                             ▼
                       AgentRuntime
  ┌─────────────────────────────────────────────────────┐
  │ Agent executor / model-tool loop                    │
  │ Provider adapters + typed ModelEvent streams        │
  │ Tool registry, resolver, execution adapters         │
  │ Run IDs, attempts, status, results, observers        │
  │ [Optional] Workflow coordinator + state coordinator │
  │ [Optional] Messaging + authenticated ACLs           │
  │ [Optional] Task kernel / coordination domains        │
  │ [Optional] Durability + trusted Linux executor      │
  └─────────────────────────────────────────────────────┘
            │                  │                  │
      Local Tokio        Storage backends   Remote/K8s future
```

### 4.2 Do not collapse these responsibilities

| Boundary | Owns | Does NOT own |
|---|---|---|
| `Agent` | Reusable behavior/configuration, registered capability definitions | Live run lifetime, UI connection, workflow shared state |
| `AgentRuntime` | Execution, scheduling, lifecycle, tool dispatch, observer plumbing | Application UI rendering |
| `Provider` | Vendor request/stream transport and typed model-event translation | General agent tool execution, user presentation |
| `ModelEvent` | Internal provider-generation information | Public lifecycle guarantees |
| `AgentEvent` | Observed agent run activity | Executing the run or guaranteeing durable delivery by itself |
| `RunId` | Stable logical agent run identity | Node execution attempt ID |
| `AgentId` | Stable authenticated agent identity for messages/policy | Display name or model-provided JSON field |
| `Workflow<S>` | Reusable graph definition | One invocation's state and checkpoint |
| Workflow coordinator | Node activation/scheduling and transitions | Model API formatting or arbitrary external side-effect guarantees |
| State coordinator | State validation, revision, commit, checkpoint | Agent-private memory |
| Message transport | Delivery, routing, provenance | Automatic workflow state mutation |
| Task kernel | Fencing/supersession/ordered publication in named domains | Global serialization of unrelated runs |
| Trusted executor | Actual confined execution under OS capabilities | Prompt instructions |

### 4.3 Names and identity

Potential newtypes (exact names remain open where noted):

```rust
pub struct AgentId(uuid::Uuid);
pub struct RunId(uuid::Uuid);
pub struct AttemptId(uuid::Uuid);
pub struct WorkflowRunId(uuid::Uuid);
pub struct NodeActivationId(uuid::Uuid);
```

Keep logical identifiers distinct even if each internally uses UUIDs. `AgentId` is not a user-supplied display label. A workflow's `WorkflowRunId` is not interchangeable with the `RunId` of an agent node. Retries/new worker assignments can create new `AttemptId`s without changing logical run identity.

---

## 5. Provider and conversation layer

### 5.1 Provider contract

**DECIDED:** Providers are internally **streaming-first**, even if the application uses `runtime.run()` to wait for a final result. Providers do not send application UI events directly.

The agent builder defaults to `ResponseMode::Streaming`. `.response_mode(ResponseMode::Buffered)` requests a whole provider response for endpoints that do not stream. The adapter translates either transport into the same internal model events. Providers that do not support buffered responses return an error rather than switching modes.

Implemented structural collection limits (independent of `RunLimits` and
token budgets): each normalized turn allows 16 MiB of aggregate UTF-8 text,
call IDs, tool names and serialized JSON arguments, and 65,536 items
(text deltas, tool calls and JSON value nodes). Each turn's batch of tool
results separately allows 16 MiB of serialized JSON and 65,536 JSON value
nodes. JSON value nesting is limited to 128 values along a path. The
OpenAI adapter additionally limits response body consumption to 64 MiB,
SSE data frames to 65,536 (including completion), individual SSE frames
to 16 MiB, and buffered top-level output entries to 65,536. Summaries keep
their separate 16 KiB text limit and share the normalized item limit.
Collection overflow terminates with an error; no partial model turn is
executed and no overflowing tool result is appended to conversation history.
Previous tool side effects are not rolled back. These are local collection
limits, not provider billing limits, exact process memory caps, or bounds on
allocations inside custom providers and native tools.

Implemented cumulative retained-history limits: the canonical conversation
allows 64 MiB of UTF-8 text, tool names, call IDs (including the result and
run-wide duplicate-ID index copies), and encoded JSON arguments and outputs.
It allows 262,144 items (conversation entries, ID index entries and JSON value
nodes). The initial user message is checked before copying it into a run.
Retained assistant text and all call/result envelopes and arguments are
charged before invoking a batch; results are charged as they arrive.
Overflow returns `RetainedHistoryLimit`, failing admission or the active
run respectively; no overflowing result or partial batch reaches a subsequent
model request, and previous side effects are not undone. Final response text
and the separate rolling summary retain their existing collection limits.
This budget is independent of operational `RunLimits` and provider token
estimates; it is not a bound on transient clones, arbitrary provider or tool
allocations, or exact process memory.

The initial request shape uses an ordered list of conversation items:

```rust
pub struct ModelRequest {
    pub model: String,
    pub instructions: Option<String>,
    pub messages: Vec<ConversationItem>,
}

pub struct Message {
    pub role: Role,
    pub content: String,
}

pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}
```

`ConversationItem::Message` wraps ordinary text. `ToolCall` holds a call ID, name, and JSON arguments; `ToolResult` holds a call ID and JSON output. The OpenAI adapter serializes these as native input items. `Message.content` remains text; future multimodal parts and provider-specific metadata still need design.

Illustrative internal events:

```rust
pub enum ModelEvent {
    TextDelta(String),
    ToolCallDelta { /* id, name, argument chunks, index */ },
    Completed { /* finish reason, usage */ },
    // Provider errors / additional typed output as needed.
}

pub enum AgentEvent {
    TextDelta(String),
    ToolStarted { /* run / invocation identity */ },
    ToolCompleted { /* result metadata */ },
    RunCompleted { /* status */ },
}
```

**PROPOSED trait shape** (the exact object-safe abstraction is open):

```rust
use futures_core::Stream;
use std::{future::Future, pin::Pin};

type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send>>;

pub trait Provider: Send + Sync {
    fn stream(
        &self,
        request: ModelRequest,
    ) -> impl Future<Output = Result<ModelStream, ProviderError>> + Send;
}
```

The `impl Future` form is fine for generic dispatch but **not automatically object-safe** as `dyn Provider`. If runtime storage requires heterogeneous trait objects, consider a boxed-future adapter or erased implementation, avoiding burdensome lifetime and generic parameters in the public `AgentBuilder`. The implementation must compile with correct `Send` bounds; do not merely suppress the Rust async-in-public-trait warning.

A non-streaming `generate()` helper may collect the typed stream into a `ModelResponse`, but must not become a competing provider execution path.

### 5.2 First provider: OpenAI Responses API

Historical initial project direction:

```text
src/
  lib.rs
  error.rs
  provider/
    mod.rs
    message.rs
    types.rs
    openai.rs
examples/
  hello.rs
```

This is **CURRENT / VERIFY** from previous design-and-coding sessions, not proof that these files exist unchanged now. Verify the repository before editing.

Previously discussed adapter shape:

```rust
pub struct OpenAI {
    client: reqwest::Client,
    api_key: String,
}

impl OpenAI {
    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var("OPENAI_API_KEY")
            .map_err(|_| ProviderError::MissingApiKey)?;
        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
        })
    }
}
```

`ProviderError` originally included `MissingApiKey` and `Http(#[from] reqwest::Error)` variants via `thiserror`. These are a starting point, not a final exhaustive error taxonomy.

**SSE implementation requirements:**

- Support the actual provider's wire protocol as verified against current docs at implementation time. Avoid assuming historical schemas remain unchanged.
- Treat `reqwest` byte chunks as arbitrary transport fragments. **One chunk is not one SSE message**.
- Maintain an incremental UTF-8/SSE framing buffer; support CRLF, partial lines, multiple data lines, comments/heartbeats, and events split across chunks.
- Map provider deltas to typed `ModelEvent`s, preserving call identity and ordering enough to reconstruct tool calls.
- Do not execute a partially streamed tool call. Assemble/validate the completed invocation first.
- Handle EOF, incomplete events, provider errors, retries (when safe), cancellation, timeouts, and usage accounting.
- Preserve assistant tool calls/results as structured conversation entries for later model turns.

### 5.3 Inference/tool loop — one engine

```text
Receive run input
  -> prepare prompt/instructions/messages and permitted exposed tool schemas
  -> provider.stream(ModelRequest)
  -> consume ModelEvents internally
  -> publish optional AgentEvents without blocking execution
  -> accumulate completed tool calls
  -> lookup a registered tool; validate identity/policy/arguments
  -> invoke tool through appropriate execution adapter
  -> append structured tool results to conversation
  -> repeat model turn as needed
  -> finish with typed AgentResult and completion status
```

Set explicit limits for model turns, tool call count, output size, concurrent invocations, and request deadlines. No infinite model/tool loop by default. For authorization failures, return structured denial to the run and preserve an audit trail where configured; do not bypass policy for convenience.

### 5.4 Internal versus external streams

- **`ModelEvent`** is an internal provider stream. It contains provider-specific generation semantics normalized into typed events.
- **`AgentEvent`** is a higher-level observation surface used by a CLI, API server, dashboard, or background worker.
- **Client transport** (CLI print, SSE, WebSocket, remote RPC) is neither the provider interface nor the execution owner.

In an initial local runtime, `tokio::sync::{mpsc,broadcast,watch,oneshot}` may be useful for commands, transient observation, state, and completion. These channels **are not durable queues, logs, or reconnect/replay guarantees**.

---

## 6. Complete agent configuration systems

The sections below are **planned independently composable features**. Do not bundle them into a single opaque `AgentState` or require them for the minimal example.

### 6.1 Memory: four kinds, multiple stores

**DECIDED direction:** `.memory(...)` is repeatable; memory kind and storage backend are separate concerns.

| Kind | Purpose | Example |
|---|---|---|
| Episodic | Past experiences, observations, salient events | `Memory::episodic(SqliteMemory::open(...))` |
| Semantic | Retrievable factual or meaning-based knowledge | Searchable embeddings/index or other adapter |
| Curated | Intentionally maintained, explicit reference notes | `Memory::curated(markdown_store)` |
| Procedural | Reusable operating procedures, skills-in-use patterns | Procedural store adapter |

```rust
let agent = Agent::builder()
    .memory(Memory::episodic(SqliteMemory::open("episodes.db").await?))
    .memory(Memory::curated(markdown_store))
    .memory(Memory::semantic(semantic_store))
    .memory(Memory::procedural(procedure_store))
    .build()?;
```

**OPEN:** retrieval ranking, write/promotion permissions, prompt budgeting, deduplication, retention, ownership/tenancy, sync hooks, and semantic adapter details. Start with a narrow trait and a concrete simple store; do not build a vector database into the core.

**Implemented first slice:** `.memory(Memory::episodic(store))` exposes a read-only recall tool for the app-bound `EpisodicStore`. `Episode` is serializable independently of the backend and preserves a stable ID, optional occurrence time, recording time, content, and optional source. `SqliteMemory::record` is app-side and rejects duplicate IDs. SQLite matches all whitespace-separated terms as substrings (ASCII case-insensitive), ordering by recording time to the second, then ID. The recall tool defaults to five results and bounds returned episode data to 16 KiB. Loaded results are not front-loaded like Learned Context; they travel through tool history. After a nonempty recall, `Compaction::Summarize` uses local token-threshold trimming for the remainder of that run so neither the records nor later model text derived from them reach the summarizer through compaction.

**Execution boundary for episodic recall:** The application binds a scoped store before the run. The model supplies a search query through a narrow read interface, never a database path, raw SQL, credentials, or a scope selector. Keep that interface transport-independent so a local SQLite adapter can later be replaced by a trusted broker without changing the agent's search tool. App-side recording is a separate capability. Local in-process access provides no OS confinement.

**Implemented opt-in recording:** `Memory::episodic_writable(store)` uses one store for recall and approved recording. `Memory::episodic(reader).with_recording(writer)` supports separate read and write destinations. The model can propose one nonblank account (at most 1,024 characters) of what was attempted and what happened. Taru requires fresh approval of the exact text before calling the writer. The app owns the destination and can enforce additional policy in the writer. Taru assigns identity and recording time and marks the provenance as an agent proposal; it leaves occurrence time unset. Successful saves return the episode ID. There is no automatic capture, remembered approval, update, deletion, or automatic retry. Proposal text is part of ordinary tool history.

In an enforcing Linux deployment (§8.3), the broker authorizes logical reads and writes separately within the bound scope, and the worker has no direct store access. Read access does not imply permission to create, update, or delete records. eBPF/LSM can enforce or observe covered OS operations, while syscall tracing alone only observes them. Kernel hooks do not know which logical records a query returns or changes, especially when a backend serves it from cache. Record-level authorization, provenance, and any disclosure to a separate summarizer therefore need checks above the kernel boundary.

**Implemented curated recall:** Open a durable app-scoped index with
`MarkdownMemory::open("curated.db").await?`, then call
`store.import_markdown("handbook.md", markdown).await?` with app-loaded text and
a citation label. Root-level Markdown headings marked
`## Release procedure {#release revision=1}` start a managed section that ends
at the next root-level heading. IDs are stable within the store, independent of
the heading text. Revisions are positive integers. Imports are atomic; an
identical revision is a no-op, an older revision is ignored, and different
entries at the same revision conflict. Missing sections in a partial import
leave the index intact.

`store.withdraw("release", 2).await?` records a tombstone, even if the record has
not arrived yet. Tombstones survive reopening and block older imports. A live
record at a strictly higher revision restores the ID. This is logical
withdrawal, not secure erasure of past prompts, database remnants, or copies.

`.memory(Memory::curated(store))` gives the agent only scoped search and exact
lookup via `CuratedStore`. Search matches all terms in headings and bodies,
returns only current records in ID order, and is bounded to five results and
16 KiB in the tool response. Exact lookup distinguishes current, withdrawn,
and unknown IDs. A withdrawal says the record should no longer be relied on;
it does not imply the old claim was false. After any curated read, a run with
summarization configured uses local token-budget trimming instead.

**Separation is essential:**

- Conversation history = messages of a particular interaction/execution.
- Long-term memory = separately stored/retrievable knowledge.
- Context compaction = transform/model-budget what goes into the next prompt.
- Durability = resumable run/workflow engine state, checkpoints, committed effects.
- Workflow shared state = typed per-workflow execution data, **not** any of the above.

### 6.2 Context compaction

**Implemented first slice:** `.compaction(Compaction::TokenThreshold { max_input_tokens })` opts an agent into input-budget compaction; `Compaction::None` is the default. Taru estimates the next request with instructions and the currently exposed tool schemas included. If the estimate is above the threshold, Taru removes the oldest complete model/tool turns from that request, keeping the original user message and the latest turn. The in-run history stays intact, subject to the separate cumulative retained-history limit (§5.1); compaction does not reset that budget. If the required context still exceeds the budget, Taru returns `ContextBudgetExceeded` before sending that request. Adapters can override the default byte-based heuristic with a model-specific estimate; the budget is not a guaranteed provider context limit.

`Compaction::SlidingWindow { retain_recent, max_input_tokens }` keeps the original user message and at most that many recent complete model/tool turns. It then applies the same estimated input budget as `TokenThreshold`, trimming further if necessary. The window must allow at least one turn so the model receives the results it just requested. Both settings are chosen per agent; the default `Compaction::None` imposes no Taru context budget. If the required context still does not fit, the budget error stops the next model request and does not undo tools already executed.

Strategy families:

```rust
pub enum Compaction {
    None,
    SlidingWindow { retain_recent: usize, max_input_tokens: usize },
    TokenThreshold { max_input_tokens: usize },
    Summarize {
        trigger_tokens: usize,
        max_input_tokens: usize,
        retain_recent: usize,
        summarizer: Summarizer,
    },
}
```

Custom `CompactionStrategy` trait may be added later. Compaction is **not memory deletion** and must not silently destroy durable history. Summarization consumes model time/tokens and can lose details; the runtime should surface this cost and fidelity tradeoff. Context/token accounting may be provider/model specific. No need to implement every strategy in v1.

**Summarizer configuration:** The summarizer's provider and model must both be independently configurable from the agent's primary provider and model. For example, an agent can use OpenAI Astra for its main turns and a DeepSeek model through a separate provider adapter for summarization. Taru must support this pairing for any compatible provider adapters, without requiring the providers to share a vendor or protocol. The runtime adapts selected history to provider-neutral summarization input; provider-specific continuation state stays with its originating adapter. Treat an explicitly selected separate provider as a separate destination for conversation data and apply the deployment's data-egress policy. Summarization should use a bounded, text-only call without the main agent's tools or recursive compaction. Report summarization usage separately from main model turns so its cost is visible.

**Implemented:** `Compaction::Summarize` requires a `Summarizer::new(provider, model, max_input_tokens)`. There is no fallback to the main model. The strategy's `trigger_tokens` starts compaction when older turns are available; its separate `max_input_tokens` limits the main request. Taru makes at most one summary call per compaction, updating the previous summary with newly eligible whole turns. It preserves the original user message and `retain_recent` turns verbatim, and rechecks the main input budget after inserting the summary. A summary request that exceeds the summarizer's own estimated budget is rejected before sending. The summary call accepts text only, has a 60-second timeout, and limits collected output to 16 KiB. This is a local collection limit rather than a provider billing cap. Successful responses expose summarization usage through `summary_usage()` separately from `turn_usage()`.

Taru sends only the previous summary and selected older turns to the configured summarizer; tool results and arguments in those turns can still contain sensitive data. The application must choose a destination permitted by its deployment policy. The current runtime does not implement a separate egress policy engine.

### 6.3 Behavioral rules versus security policy

**Implemented:** Reusable developer rules. The agent appends its `Ruleset` to
the system prompt in insertion order. A ruleset can be cloned and attached to
multiple agents. If an agent has no separate system prompt, its rules alone
provide the instructions. Both count toward the main model's input budget.

```rust
let rules = Ruleset::builder()
    .immutable_md("prompts/engineering-rules.md")?
    .immutable("Do not fabricate tool results.")
    .build();

let agent = Agent::builder()
    // Set the provider and model as usual.
    .system_prompt_md("prompts/reviewer.md")?
    .rules(rules)
    .build()?;
```

The Markdown methods read UTF-8 files during setup and return I/O errors
immediately. Markdown is passed through as text, including headings, lists,
and code fences. There is no required front matter or custom rule syntax.

- **Immutable rule:** developer-managed directive the agent cannot edit through the normal rule-management interface.
- Rules confer no file, network, process, messaging, or database privilege.
- Immutable behavioral rules are not a cryptographic or prompt-injection-proof control.

**Implemented read path:** User preferences (such as response language) are
separate from developer rules. Configure them on the agent with
`.preferences(Preferences::new().set("language", "Spanish", PreferenceEdit::ReadOnly))`.
Use `.set_key(key, policy)` to declare a key with no inline fallback, or
`.source(source)` to load values asynchronously from an application-owned
`PreferenceSource`. The app establishes customer scope and owns persistence.
A saved value takes precedence over an inline fallback; missing values are
omitted. Taru loads one snapshot at run start, appends nonempty preferences
after developer rules as labeled defaults, and reuses the same instructions
on every main model turn. This counts toward the input budget and does not
add preferences to separate summarization requests. A source error stops the
run before the first model request. `runtime.run(&agent, input)` is unchanged.

**Implemented edit path:** Use `.writable_source(store)` with an application
`PreferenceStore` that loads and saves values for the same scope. Taru exposes
one built-in tool (`taru_edit_preference`) only if that store is configured and
at least one key is explicitly editable. Edits set or remove one saved value;
removing it restores its inline fallback on the next run, if any. `ReadOnly`
and undeclared keys cannot be edited. `Allow` invokes the app's save method
without a review; `RequireApproval` uses fresh review with a preview of the
exact edit, and fails closed without an approval handler. A successful save
is reported to the model only after the app confirms it. A save error ends
the run; Taru does not retry writes. The current run's preference snapshot
does not change. Edit tool arguments are part of normal tool history, even
though the preference snapshot itself is not sent to a separate summarizer.

**Implemented definitions:** An agent can attach developer-defined fields with
`.preference_definitions(...)`: exact choices or text with a character limit.
When attached, every configured or loaded key must be declared and each value
must conform. Fields may be unset, and definitions grant no edit permission.
Taru validates defaults at build time, saved values before inference, and
proposed values before approval or saving. Applications can use the same
validator and inspect definitions in declaration order. Learning and retaining
information outside these settings uses Learned Context or task-relevant memory.

**Implemented Learned Context:** `.learned_context(LearnedContext::new(store))`
opts in to loading a small, app-persisted snapshot at run start. It appears after
developer instructions and declared preferences on each main model turn.
Entries have no predefined keys. The defaults are 12 entries and 256 characters
per entry, both configurable. Taru considers at most the first configured number
of entries in store order and skips blank or oversized entries. The limits
control prompt size and individual writes, not storage retention. Learned Context
is for information useful up front across runs; task-relevant facts and past
events belong to separately retrieved memory. Declared preferences take
precedence when they conflict.

Loading is read-only by default. `.learning(Learning::ExplicitRequestOnly)`
lets the agent propose a single new entry when asked to remember something.
The model's judgment does not authorize the write: Taru requires fresh approval
of the exact entry before calling the app's save method. The app binds the store
to the appropriate scope and owns persistence, retention, and deduplication.
New entries appear in the next run's snapshot. The snapshot is not included in
separate summarization requests; learning tool arguments follow normal tool
history rules.

### 6.4 Agent Skills

```rust
let agent = Agent::builder()
    .skill(Skill::directory("./skills/rust-review")?)
    .skill(Skill::directory("./skills/release-check")?)
    .build()?;
```

**Implemented:** `.skill_dir(path)?` registers one
[Agent Skills](https://agentskills.io/specification) package. `.skills_from(root)?`
registers every package found in the immediate subdirectories of a developer-selected
directory. The scan is non-recursive, skips symlinked subdirectories and
subdirectories without `SKILL.md`, and reports malformed packages. The two
methods can be combined. A preloaded `Skill` can also be registered with `.skill(skill)`.
Taru validates and snapshots the UTF-8 `SKILL.md` during setup (up to 64 KiB).
One built-in activation tool advertises the names and descriptions. The model
loads a Markdown body by exact registered name when relevant. Duplicate names
fail at build time, and an agent without skills has no activation tool.
Activation returns instructions in ordinary tool history, subject to the
configured context budget and compaction.

The loader reads only `SKILL.md`. Package references, assets, and scripts are
later slices. Frontmatter such as `allowed-tools`
does not grant permissions. Activation does not accept a filesystem path.

### 6.5 MCP: external tool/resource integration

```rust
let agent = Agent::builder()
    .mcp(Mcp::stdio("filesystem")
        .command("filesystem-mcp-server"))
    .mcp(Mcp::stdio("issue-tracker")
        .command("issue-tracker-mcp-server"))
    .build()?;
```

The Rust `rmcp` ecosystem was the intended initial implementation path. MCP integration should adapt external capabilities into the same runtime discovery/invocation architecture without pretending an MCP server is the same as a first-party Rust function.

**OPEN:** MCP lifecycle, server transport variants, connection restart behavior, namespace collisions, untrusted server metadata, remote credentials, tool exposure mapping, and exact policy enforcement. Keep connections and tools scoped; an MCP server's advertisement is not authorization.

### 6.6 Native built-in capabilities

**Implemented bundled local executor:** `BundledExecutor::workspace(path)?`
adds the read-only `/workspace` preset to a local executor with fresh 16 MiB
scratch per invocation. It locates `libexec/bwrap` and `libexec/busybox`
beside the app binary. Use `workspace_with_bundle` for other release layouts;
use `BundledExecutor::new()` or `from_bundle` for an executor with no workspace.
There is no daemon or runtime download. Missing helpers, launch/isolation
failure, timeout, and output overflow are separate errors; no fallback launches
the command directly on the host. `LinuxExecutor::connect` still supports the
existing manual shell broker.

`SandboxProfile::new()` starts with no app data or scratch, 30 seconds and
32 KiB per output stream. `.scratch()` grants the standard 16 MiB tmpfs;
`.scratch_bytes(bytes)` selects its capacity explicitly. Configure read-only directories (at
`/directories/<canonical-directory-name>`), named input slots (`/inputs/<slot>`),
scratch, timeout, and output limit, then call `.build()?`. Profiles are
independent. Use trusted package and mount paths controlled by the app; this
local executor does not provide hard CPU, memory, or PID quotas.
Sharing an executor permits one active launch; the
next invocation returns `Busy` until the slot is released.

**Implemented opt-in workspace and named downloads (bundled Linux):**

```rust
use taru::{BundledExecutor, ExecutionLimits, Permission, SandboxProfile, ToolDiscovery};

let workspace = SandboxProfile::new()
    .read_directory("./reference")
    .private_checkout("./repo")
    .apply_changes("src", Permission::Ask)
    .https_download("package.tgz", artifact_url, Permission::Allow)
    .limits(ExecutionLimits::new().timeout(std::time::Duration::from_secs(120)).output_kib(64))
    .build()?;
let worker = SandboxProfile::new()
    .write_directory("./worker-cache")
    .https_input("metadata", metadata_url, Permission::Ask)
    .build()?;
let executor = BundledExecutor::new()?
    .profile("workspace", workspace)?
    .profile("metadata-reader", worker)?;
// Agent registration: .shell("workspace")
//     .tool(metadata_reader, ToolDiscovery::Eager.confined("metadata-reader"))
// Run: AgentRuntime::new().with_executor(executor).run(&agent, input).await?
```

An opted-in profile copies a trusted source tree into a private writable
`/workspace` for each run. Calls explicitly assigned that same profile share
its copy; another profile or run gets no access to it. The copy skips `.git`,
rejects symlinks and special files (hard links become independent copies),
and bounds the initial snapshot to 128 MiB and 8,192
entries. This is not a disk-write quota. Use source trees with only the data
the agent may read. `read_directory` is the read-only mount shorthand;
`write_directory` changes a trusted live directory under `/directories`
and permits ordinary creates, updates, renames, and deletes without review.
The builder rejects overlapping live write and read-only mounts or a live
write mount that overlaps the private checkout's source.

The shell exposes `taru_publish_file` for configured names and `taru_download`
for configured artifacts. The publication slice replaces one existing
top-level UTF-8 file of at most 8 KiB. Review shows the original and proposed
bytes; the broker publishes the captured proposal, using same-directory
atomic replacement after checking the source bytes and mode. Taru publishers
serialize via a directory lock. Other source writers must coordinate with
that lock for a race-free conflict check. Publication is not a multi-file
patch transaction; replaceable files should be ordinary files under the
app's control. Use one publication per file per run.

`apply_changes("src", Permission::Ask)` adds `taru_apply_changes` for a
configured top-level directory. It reviews the exact UTF-8 changes, including
new and deleted paths (a rename appears as a deletion plus an addition).
The broker verifies the original subtree, stages the complete replacement
on the same filesystem, and uses Linux atomic directory exchange. Other
subtrees and the repository's `.git` are left in place. This slice supports
ordinary app-owned trees of at most 512 entries and 2 MiB; exact review is
limited to 32 KiB. Filesystem support for `RENAME_EXCHANGE` is required.
Other source writers must coordinate through the source directory lock;
existing descriptors can continue to refer to the old tree after exchange.
A broker crash can leave a staging directory for cleanup; it cannot publish
only part of the replacement subtree.

Downloads are fixed HTTPS GETs with TLS verification, no proxy or redirects,
and bounded time and size. The shell receives a new file in its private
checkout. A worker can receive separately configured responses as read-only
inputs with the existing 16 MiB combined cap. Worker requests configured
as `Ask` are reviewed before fetching or launching; shell requests configured
as `Ask` use the same app approval infrastructure. `Deny` and unlisted
operations never prompt. Neither path gives the sandbox direct network
access, handles credentials, or offers transparent package-manager proxying.

```rust
let profile = SandboxProfile::new()
    .read_only_inputs(["invoice"])
    .build()?;
let executor = BundledExecutor::workspace("./workspace")?
    .profile("invoice-reader", profile)?;
let agent = Agent::builder()
    .provider(provider)
    .model("model-id")
    .shell("workspace")
    .tool(invoice_tool, ToolDiscovery::Eager.confined("invoice-reader"))
    .build()?;
let runtime = AgentRuntime::new().with_executor(executor);
```

`ExecutableTool` launches a fixed app-packaged static worker with its
validated JSON arguments as a single argument, without a shell. The app's
resolver authorizes selectors and returns immutable `BoundInput` snapshots
(up to sixteen files and 16 MiB total). Taru mounts only the provided,
profile-authorized slots. If fresh review is enabled, the resolver runs
first and Taru uses the same snapshot after approval. Workers return
bounded stdout, stderr, and exit status as tool results. Use
`Eager.confined(profile)` or `Lazy.confined(profile)` on `.tool`, `.tool_set`,
or `.tool_catalog`. Build rejects in-process tools in a confined registration
and workers without a profile. Run admission checks profiles even for lazy
registrations. Discovery itself remains independent of permissions.

**Offline example and opt-in packaging (x86-64 Linux):**

```sh
cargo build --example bundled_executor --locked
rustup target add x86_64-unknown-linux-musl
rustc --target x86_64-unknown-linux-musl \
  examples/bundled_executor/invoice_worker.rs -o target/invoice-worker
sh scripts/stage-linux-executor target/debug/examples/bundled_executor demo-release
./demo-release/bundled_executor ./examples ./target/invoice-worker
```

The staging step uses Nix on the build machine to produce pinned static
Bubblewrap and BusyBox executables and include source artifacts and provenance.
The target machine needs neither Nix nor separately installed helpers; it
must permit the needed Linux namespaces and seccomp. Bundle the application
and its worker with their own target-appropriate dependencies. To run the
Linux integration tests, set `TARU_TEST_BWRAP`, `TARU_TEST_BUSYBOX`, and
`TARU_TEST_WORKER` to the corresponding executable paths and pass
`--include-ignored` to the test harness. Shared BPF LSM enforcement remains
separate from this local mode.

**Implemented first shell slice:** `.shell("workspace")` registers one
built-in shell tool. Configure its executor separately:

```rust
let agent = Agent::builder()
    .provider(provider)
    .model("model-id")
    .shell("workspace")
    .build()?;
let runtime = AgentRuntime::new()
    .with_executor(LinuxExecutor::connect(socket_path).await?);
let reply = runtime.run(&agent, "Summarize the input.").await?;
```

For local execution the model supplies only a command. The app chooses the profile and trusted
socket. A shell-enabled agent fails before inference if its runtime has no
executor. The shell uses the normal tool invocation path. Registering skills
does not enable the shell. See §8.3 for shared fixture read approval.

Aspirational first-party tools:

```rust
.tool(Ssh::new("build-server"), ToolDiscovery::Lazy)
.tool(Browser::new().headless(true), ToolDiscovery::Lazy)
```

- **SSH:** Rust-native remote execution; `russh` was considered. Separate remote credentials and per-target authorization.
- **Browser:** Prefer an existing Playwright MCP adapter initially, native CDP perhaps later. Never assume browser sandbox == kernel process sandbox.
- Custom tools use the same invocation machinery but may require an explicit trusted executor to enforce OS effects.

---

## 7. Tools: macro-defined Rust functions, logical collections, and discovery

This subsystem has unusually explicit design decisions. **Preserve them.**

### 7.1 Plain async Rust functions are the primary extension mechanism

```rust
use taru::prelude::*;

#[tool(description = "Search DuckDuckGo for webpages")]
async fn search_duckduckgo(
    query: String,
    limit: Option<u32>,
) -> Result<Vec<SearchHit>> {
    // Regular async Rust implementation.
    todo!()
}

// Should still be an ordinary Rust call:
let hits = search_duckduckgo("rust runtime".into(), Some(10)).await?;
```

**DECIDED:** `#[tool]` should generate:

- Model-facing argument JSON Schema from Rust types.
- Name, description, and machine-readable input metadata.
- JSON deserialization and validation for model-generated parameters.
- Async invocation and response serialization/formatting adapters.
- Typed error propagation and registry registration plumbing.
- An ergonomic way to register the tool without manual `impl Tool` boilerplate.

**DECIDED exclusion:** **No manually supplied JSON Schema files, schema override paths, or independent schema-source mechanism.** This adds maintenance burden and schema drift. The Rust signature is the source of truth. Parameter descriptions/doc comments can be considered separately, if useful, without creating a second schema system.

For result serialization, clearly define supported `Serialize`/`Deserialize` bounds. For inputs, consider a generated argument struct from function parameters. Provide comprehensible compiler errors for unsupported signatures and macro misuse. Do not break ordinary direct function calls.

### 7.2 Stateful tool methods and dependencies — distinct from ToolSet

A practical application may require reusable clients, auth state, database pools, or configuration. These should be supported without redefining `ToolSet` to mean `impl SomeClient`.

**NORTH STAR:** Attribute-based methods or a lightweight adapter may expose stateful Rust methods as tools while preserving idiomatic use of ordinary structs.

```rust
struct GitHubClient {
    // HTTP client, token, etc.
}

impl GitHubClient {
    // Exact macro placement/adapter is OPEN.
    // #[tool(description = "Fetch an issue")]
    async fn get_issue(&self, repo: String, number: u64) -> Result<Issue> {
        todo!()
    }
}
```

**OPEN:** How to turn borrowed `&self` methods and resource-owning structures into `Send + Sync + 'static` registry handles; which macro placement is legal and ergonomic; whether to use `Arc` internally. Avoid introducing a separate mandatory `#[toolset] impl` pattern that conflates *stateful implementation objects* with *logical tool collections*.

### 7.3 `ToolSet` is a logical collection of arbitrary tools

A toolset is **not required** to correspond to one Rust struct, one third-party API, one client instance, one source module, or one service.

```rust
let research = ToolSet::builder()
    .name("research")
    .description("Research products, websites and engineering topics")
    .tool(search_duckduckgo::tool())
    .tool(search_amazon::tool())
    .tool(fetch_webpage::tool())
    .tool(search_github::tool())
    .build()?;
```

DuckDuckGo and Amazon tool functions may come from different crates and API clients and still belong in the same `research` toolset.

Conceptual internal representation, **not a literal compiling type**:

```rust
pub struct ToolSet {
    name: String,
    description: String,
    tools: Vec<ToolHandle>, // Erased but typed/validated call adapter.
}
```

Prefer simple collection semantics. It should not itself require a runtime, event loop, broker, or execution scheduler.

### 7.4 `ToolCatalog` is a collection of toolsets

**DECIDED:** Use a **vector of toolsets**, not a user-visible HashMap abstraction masquerading as the catalog's core semantics.

```rust
pub struct ToolCatalog {
    name: String,
    description: String,
    toolsets: Vec<ToolSet>,
}

let engineering = ToolCatalog::builder()
    .name("engineering")
    .description("Engineering research and infrastructure operations")
    .tool_set(research)
    .tool_set(operations)
    .build()?;
```

Validate duplicate toolset names in the same catalog; similarly protect duplicate tool names within a path and overlapping registered discovery paths. Internal lookup indexes may be generated during agent binding; a catalog shouldn't need a bespoke execution engine. No dedicated `#[toolcatalog]` macro is needed for an ordinary builder.

### 7.5 Exposure strategy: exactly `Eager` and `Lazy`

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDiscovery {
    Eager,
    Lazy,
}
```

**DECIDED:** No `Automatic`, `OnDemand` as a third variant, or `Hybrid`. Mixing eager and lazy registrations on one agent already provides what an automatic hybrid mode would have attempted. **No global `.tool_discovery(...)` option.**

| Registration | Eager | Lazy |
|---|---|---|
| `Tool` | Full callable schema in model context immediately | Discoverable descriptor; full schema on request |
| `ToolSet` | All its registered member schemas exposed | Toolset description first; members resolved on demand |
| `ToolCatalog` | Descendant schemas exposed | Catalog description first; toolsets/tools progressively resolved |

**DECIDED:** Strategy is applied at **agent registration**, not permanently encoded in a tool, toolset, or catalog.

### 7.6 Exactly three explicit registration methods

This choice was explicitly settled after considering a generic `.tool()` overload. **Do not consolidate these methods.**

```rust
let agent = Agent::builder()
    .provider(OpenAI::from_env()?)
    .model("model-id")
    .system_prompt("You are a platform engineer.")
    .tool(search_web::tool(), ToolDiscovery::Eager)
    .tool_set(github, ToolDiscovery::Lazy)
    .tool_catalog(engineering, ToolDiscovery::Lazy)
    .build()?;
```

Reasons: easier to read when scanning source, idiomatic Rust, clear intent, straightforward diagnostics, and orthogonal definition/exposure. Different agents may reuse the same registration objects with different exposure; prefer shared handles/`Arc` internally rather than forcing deep clones of clients.

### 7.7 Hierarchical lazy discovery

Example:

```text
Initial model context:
  - Direct EAGER tools: full provider-callable schema
  - LAZY catalog "engineering": short description
  - Built-in discovery capability: search/select relevant registrations

Model chooses engineering
  -> list toolsets: research, operations, ...
Model chooses research
  -> list matching tools / descriptions
Model selects search_duckduckgo
  -> engine adds complete provider-native callable schema to next model request
Model invokes search_duckduckgo
  -> registry lookup -> validate arguments -> check run policy -> execute
```

A lazy *direct tool* follows the same principle but without intermediate collection levels. For high-cardinality registries, the discovery interface should be compact and search-capable; do not require every lazy tool's entire descriptor to flood the prompt anyway.

**Critical behavior:** Returning a schema as plain text to the model is not necessarily the same as registering it in the provider's native tool-calling definitions. The executor must update the callable set on subsequent model requests. Resolved definitions may normally stay exposed through the logical run, subject to future explicit context limits.

**OPEN:** discovery-tool wire schema, keyword search and ranking, namespace/path escaping, collisions across multiple registrations, context eviction, caching, tool versioning, and provider-specific tool-definition limitations. No embeddings/LLM/database dependency is required for basic discovery; begin with explicit descriptions and simple indexing.

### 7.8 One registry/execution path

`Tool`, `ToolSet`, and `ToolCatalog` differ by **organization/discovery metadata**, not how final tool invocations execute. Flatten them into one resolved registry.

```text
search_web
research.search_duckduckgo
research.search_amazon
engineering.operations.list_pods
engineering.operations.get_logs
```

Conceptual internal data:

```rust
struct RegisteredTool {
    definition: std::sync::Arc<dyn ErasedTool>,
    path: ToolPath,
    registration: RegistrationSource,
    // Visibility/exposure tracked per agent/run, not globally on definition.
}

struct ToolRegistry {
    // Executable lookup + discovery index, designed for fast resolution.
}
```

**Security distinction:** The tool must be **registered** for the agent to invoke it. Exposure (`Eager`/`Lazy`) governs model context, **not security**. A cached schema, forged function name, or malicious discovery request does not register a new tool. A second tool-specific ACL framework isn't necessary merely to duplicate the registration allowlist. But runtime resource policy and the underlying side-effect executor still matter.

### 7.9 Macro tests and tool registry acceptance criteria

- `#[tool]` on simple async functions produces well-formed argument schemas.
- Direct calls to annotated functions still compile and behave normally.
- Successful invocation decodes arguments, awaits function, serializes output.
- Missing/wrong/extra arguments have well-defined rejection behavior.
- Unsupported types/signatures produce useful compile-time diagnostics (use `trybuild` if appropriate).
- ToolSets accept unrelated tool functions; no false shared-client requirement.
- Catalog contains a `Vec` of toolsets, validates duplicate names.
- Agent builder accepts separate `.tool`, `.tool_set`, and `.tool_catalog` calls and only `Eager/Lazy`.
- Lazy schema is omitted initially and present in a **subsequent native tool definition set** only after discovery.
- Unregistered tool call is rejected even if it names a known tool in another agent's registry.
- Same tool definition with different agents' exposure strategies does not leak into their registrations.
- Native tools can be sandboxed only when an actually enforcing executor is configured; tests reflect that limit.

### 7.10 Human approval before a tool invocation

**Implemented in-process.** A tool author can declare that Taru must obtain human approval before invoking the tool. The attribute belongs alongside the tool description, but the generated adapter only records the requirement; `AgentRuntime` owns the approval lifecycle.

```rust
#[tool(description = "Publish a release", approval = "required")]
async fn publish_release(version: String) -> Result<Release> {
    // Perform the approved operation.
}
```

Calling the Rust function directly still behaves like an ordinary Rust call; the approval gate applies to invocations mediated by Taru. An annotation does not confine native code or authorize any underlying resource operation. Future agent or deployment policy may impose stricter requirements but cannot waive the tool's requirement.

The runtime resolves the registered tool and validates its arguments before creating an approval request. By default the request shows the tool name and developer-written description, without argument values. A tool author can optionally provide a typed preview function to show the minimum details an authorized reviewer needs to decide, such as the target environment and release version. Taru delivers the request through an application-controlled channel. The request binds the approval to the run, the invocation, and the exact operation and arguments. The run waits before invoking the function. An approval is single-use; changing the arguments requires a new approval. Denial, expiry, or cancellation prevents invocation, and a late or duplicate response cannot resume it. If no authorized approval channel is configured, an approval-required call fails closed. Model messages and tool results cannot submit or substitute for approval.

Observing or answering an approval request does not consume the run's final result. The application owns its browser reconnection, API request deduplication, and result delivery. A side-effecting tool or its downstream service still owns any idempotency guarantee for the external operation.

Configure the async callback with `AgentRuntime::new().with_approval_handler(timeout, handler)`. It receives an `ApprovalRequest` and returns `ApprovalDecision::Approve` or `ApprovalDecision::Deny`. The application authenticates reviewers and must treat any preview values as data when rendering them. A tool can opt in with `approval_preview = preview_function`; the function takes shared references to the original parameters in declaration order and returns a `String`. No raw argument values are sent to the callback by default. The run exposes `WaitingForApproval` while the callback is pending. Denial ends the run with a typed error.

Persistence and resume across process restarts require durable state. This is a per-invocation gate; §12.11 describes a workflow node that can also pause a graph independently of any tool.

**Implemented in-process: dynamic approval and optional remembered decisions.** Keep `approval = "required"` as an unconditional fresh review. For tools that opt in, `approval_policy = policy_function` calls a Rust function on references to the validated arguments, in declaration order. It returns `ApprovalRule::NoReview`, `AskEveryTime`, or `AskAndRemember(Remember::Approval | Remember::Denial | Remember::Either)` (one `Remember` value). Evaluate the rule before consulting any remembered decision. A fresh-review requirement ignores remembered decisions; no remembered approval overrides a denial imposed by policy or grants resource permissions.

`ApprovalSession::new()` creates an in-process scope. Use a separate session handle for each authorized reviewer and application session, and pass it via `start_in_session` or `run_in_session`. Decisions match the same agent instance, callable tool, and exact validated JSON arguments (object order is ignored). The match data is kept in process memory for the session; it is not returned in approval requests or emitted as telemetry. Only use remembering when the arguments capture the action being approved; if the real destination or effects can change independently, require fresh review. Without a session, only one-time decisions are available. A matching remembered denial prevents invocation without asking again, and wins when both decisions are applicable. `revoke_all()` clears the decisions without reopening already authorized invocations; `close()` also ends the session and wakes pending reviews.

Use `with_approval_inbox(ApprovalWait::Timeout(duration))` or `ApprovalWait::UntilResolved` for indefinite in-process waiting. The application can subscribe for changes, read `inbox.pending()`, and submit `ApproveOnce`, `DenyOnce`, `ApproveAndRemember`, or `DenyAndRemember` via `inbox.respond(request.id, response)`, as permitted by `request.remember`. The existing `with_approval_handler` remains the one-time callback; `with_approval_responder` allows all response types for custom middleware. The application owns reviewer authentication and authorization, session scope, and the review experience (including chat and voice). A request ID is a correlation identifier, not proof of authority. Taru binds an explicit decision to the pending invocation; model text and transcripts alone do not resolve it. Neither pending reviews nor remembered decisions survive restart.

### 7.11 Tool logging and redaction

**PROPOSED; not implemented.** Tool authors can declare a telemetry disclosure policy in the same `#[tool(...)]` attribute. By default Taru emits operational metadata (such as tool identity, invocation ID, duration, and outcome), with argument values, result values, and raw error text omitted.

```rust
#[tool(description = "Send a private message", approval = "required", telemetry = "omit")]
```

The syntax is illustrative. The intended options are to suppress the tool's routine telemetry entirely, or to provide an explicit typed redactor that returns only the fields safe to record. A redactor is a projection from the original values, rather than a filter applied after logging them. If it fails, Taru omits the payload. Agent and deployment settings may further restrict disclosure and cannot undo the tool's restrictions. Required security audit records, when configured, are separate and contain only the permitted minimum metadata.

Apply the policy before handing data to any Taru-managed log sink, trace exporter, observer, or diagnostic formatter. This includes alternate paths such as errors and captured tool output. An approval preview is a separate disclosure to an authorized reviewer, not a telemetry payload. Logging policy does not change what a provider receives, what a durable store retains, or what tool code logs directly; those paths have their own controls.

**OPEN:** Attribute spelling, redactor signatures, and which metadata must be present in configured audit records.

---

## 8. Security, authorization, and trusted execution

### 8.1 Layered authorization, not prompt theater

```rust
let policy = Policy::builder()
    .allow_read(["/workspace", "/usr/share"])
    .allow_write(["/workspace/src"])
    .allow_network(["api.example.com:443"])
    .build()?;

let agent = Agent::builder()
    .tool(Shell::new().workspace("/workspace"), ToolDiscovery::Eager)
    .policy(policy)
    .build()?;
```

**DECIDED ergonomic detail:** Granular policy methods should use a single plural method accepting an iterator, such as `.allow_read(["/workspace"])` instead of proliferating `.allow_read()` vs `.allow_reads()` or singular/plural variants.

Security checks have distinct roles:

1. **Agent registration**: which callable tool identities are in this agent's registry?
2. **Identity/policy check**: is the requested operation authorized for this run, agent identity, user/tenant, and coordination domain?
3. **Input validation**: is the tool invocation valid and within resource limits?
4. **Actual execution confinement**: can this code/process be prevented from reading/writing/accessing resources even if it tries to bypass the policy?
5. **Audit/recovery**: what was authorized, executed, and externally observed?

A default-deny posture and explicit-deny precedence are the design target. **OPEN:** precise policy language, path semantics (symlinks, mounts, TOCTOU), network endpoints, user/tenant-scoped policy, and execution backend behaviors.

### 8.2 Critical enforcement disclaimer

**Do not promise real OS sandboxing from ordinary in-process Rust tool functions.** A `#[tool] async fn` that runs in the host process inherits that process's privileges. An agent's registered-tool allowlist prevents selection of other tools but does not prevent a registered tool from opening arbitrary files or using its own credentials.

The same is true for decorative capability annotations. A model instruction to "stay inside `/workspace`" is not a security boundary. An adapter method that checks an intended path but then hands unchecked code an unrestricted file descriptor is not necessarily fail-closed.

Describe which operations are actually enforced, by which mechanism, and on which platforms. If no enforcing boundary exists yet, classify a policy as **configuration or advisory validation**, not an achieved confinement guarantee.

### 8.3 Trusted Linux task executor — optional, not core prerequisite

**Implemented shared BPF LSM proof of concept:** The independent
[`host-tools` crate](host-tools/README.md) builds `taru-init` and
`taru-policy`. An external `runc` harness uses them to attach one shared
`file_open` enforcer and register two unprivileged OCI test workloads
under separate cgroups. The enforcer applies a separate, immutable
read-open rule for each workload to one test fixture. An unregistered
workload in the managed subtree is denied that open; a host process
outside the subtree is unaffected. The host tools are not an SDK
dependency.

**Implemented shared workspace service:** `LinuxExecutor::connect_shared`
selects a BPF-required broker for the existing `.shell("workspace")` API.
One host install supplies the initializer, service and matching helpers.
The host service authorizes a fixed app UID, registers a per-call cgroup
before launch, and runs Bubblewrap as a separate, unprivileged identity.
It verifies pinned enforcement on admission and kills and drains the cgroup
before retiring its policy. Restart reconciles leftover executions. This
service filters new read-capable opens of the configured protected files
and does not cover arbitrary container startup.

**Implemented independent application brokers:** An optional
`taru-policy@APP` systemd instance uses its own root-owned configuration,
socket directory, review state and worker registry. Each broker authorizes
one Linux UID and manages one execution at a time in its own direct-child
cgroup. Distinct application brokers can execute concurrently under the
same BPF attachment. Startup reconciliation is scoped to the owning app's
cgroup. Application and sandbox UID assignments are reserved for the boot;
agents or human users sharing an app UID are not separate host principals.

**Implemented named protected reads:** One frozen, host-configured catalog
maps distinct device/inode identities to resource names. Each application
broker has independent Allow, Deny or Ask decisions for those resources.
A shell may ask for one named read per invocation; remembered decisions
and renewals are scoped to that resource. The built-in `fixture` name retains
its previous configuration. Resource replacement requires a controlled
reboot; trusted, stable paths and mount topology remain prerequisites.
The operator's `taru-policy inspect` reports the live kernel rule per named
resource, including whether a lease is currently usable for new opens.

**Implemented shared fixture Ask:** With `TARU_FIXTURE_READ=ask`, the shared
shell tool can explicitly request `read_resource: "fixture"`. The host holds
that exact invocation for a root-only CLI decision, bound to the app UID,
execution cgroup and pinned attachment. A one-time approval registers a
monotonic open grant, and default denial resumes for later calls.
Denial, timeout, or stale approval cannot launch the command. The service
checks for revocation and tears down the execution cgroup; the kernel deadline
applies to new covered opens independently of userspace. This does not
integrate app approval callbacks or generalize to other actions.

**Implemented bounded renewal:** The host may configure an approved runtime
of 1–600 seconds (30 by default). The review shows the maximum. For longer
jobs, an in-kernel transition renews only a live grant, for up to 30 seconds
at a time and no later than the original per-execution ceiling. A missed
renewal denies new opens even if the broker is unavailable; existing
descriptors still require process cleanup.

**Implemented shared fixed-endpoint TCP and UDP:** The host can configure
fixed TCP and UDP relays for the shared workspace. A fresh namespace with
loopback only exposes the configured ports. The sandbox cannot route to
other interfaces, and the broker retains the relay tasks for that execution.
This is transport-level access: it does not enforce HTTPS-only behavior,
SSH host keys, Git operations, or destination DNS. Credentials remain outside
the slice. Bundled profiles still use named HTTPS staging and remain offline.

**Implemented shared HTTP read gateways:** `TARU_HTTPS` maps a private
loopback HTTP port to a fixed, TLS-verified HTTPS origin. `TARU_HTTP` is
an explicit grant for a cleartext upstream. Only `GET` and `HEAD` are
forwarded, with no client headers, bodies, redirects, or tunnel. This allows
ordinary clients to request paths on a configured origin without granting
general TCP or sandbox DNS. It does not rewrite embedded URLs or guarantee
that a remote `GET` is side-effect free.

**Implemented shared executable workers:** `ExecutableTool::shared::<Args>`
registers a host-installed worker ID through the same `.tool`,
`.tool_set`, or `.tool_catalog` registration path. The service binds that
ID to one named network profile rooted in administrator configuration.
This worker path sends bounded typed JSON without app-selected executables,
input files, or a workspace mount. The SDK checks the binding before
inference; the service checks it again before launch. The shell uses
separate network settings.

**Implemented shared sandbox DNS:** A network profile may map exact service
names to its own loopback relay addresses. Taru supplies a private resolver
and `resolv.conf` to that invocation. Unlisted names fail locally; queries
never reach upstream DNS. This grants aliases rather than access to
additional addresses or services. HTTPS origin resolution and TLS
verification continue to happen in the host gateway.

**Implemented shared Git-over-SSH reads:** A named worker network profile or
the shared shell may expose a Git smart-HTTP listener backed by one fixed
SSH `git-upload-pack` repository. The host OpenSSH client strictly checks
a configured `known_hosts` file and uses no client credential, forwarding,
or interactive authentication. The sandbox can clone/fetch through private
loopback; it cannot switch repository, request push, or open a remote shell
through this grant.

**Implemented host-session remembering:** A root reviewer can open one
session for the configured app UID, then remember a read approval
against the resource, exact command text and current attachment. The service issues
the same short-lived kernel grant for each matching execution. Revocation,
session close, policy replacement, or restart invalidates the remembered
decision. This prototype does not identify distinct end users behind one UID.

**Implemented prototype:** `examples/linux_executor.rs` runs a local shell
script without an agent or model. It uses Bubblewrap and a statically linked
BusyBox: the launcher supplies trusted host paths for the two binaries, one
script, one input file, and a private scratch directory. The script sees
`/script` and `/input` read-only and works in `/scratch`. The host root is not
mounted. The child runs with a cleared environment, dropped capabilities and
separate user, PID, network, IPC and UTS namespaces. There is no fallback if
setup fails.

```sh
cargo run --example linux_executor -- /path/to/bwrap /path/to/static/busybox \
  ./extract.sh ./input.txt ./scratch
TARU_TEST_BWRAP=/path/to/bwrap TARU_TEST_BUSYBOX=/path/to/static/busybox \
  cargo test --example linux_executor -- --ignored
```

Paths and scratch contents must be controlled by the launcher; the prototype
does not harden file staging against concurrent mutation. The opt-in Linux
test verifies read/write boundaries, an environment fixture, and inability to
connect to a host TCP listener from the shell or its child. This example does
not install seccomp or eBPF LSM policies, enforce resource or output budgets,
or expose a runtime tool or broker API.

**Implemented workspace broker:** `examples/workspace_executor.rs` serves
the `workspace` profile via a Unix socket. Run it as a dedicated, unprivileged
account, with approved workspace content and launcher paths. Use a socket in
a trusted directory accessible only to the broker/app account and outside the
workspace.

```sh
mkdir -m 700 executor-state
cargo run --example workspace_executor -- \
  executor-state/executor.sock /path/to/bwrap /path/to/static/busybox ./workspace
```

The broker serializes calls, runs BusyBox `sh` and common BusyBox utilities,
mounts `/workspace` read-only, and provides a 16 MiB ephemeral `/scratch`. It uses Bubblewrap namespaces and a seccomp
filter on x86-64 and little-endian AArch64 that blocks socket creation and
`io_uring_setup`, in addition to the separate network namespace. There is no
host-shell fallback. The broker drops execution on disconnect, timeout (30
seconds), or overflow (32 KiB per output stream). This is a fixed local
profile, not a hardened multi-tenant executor: CPU, memory and PID quotas,
eBPF LSM policies, and per-command review are not implemented.

**Current executor coverage:** A profile name selects a profile within a
backend; it does not identify a portable set of restrictions.

| Guarantee or feature | Bundled executor | Host-service executor |
| --- | --- | --- |
| Read-only workspace and private bounded scratch | Profile-controlled | Operator workspace; scratch for shell invocations |
| Private checkout and reviewed apply-back | Profile-controlled; the initial copy is bounded, but subsequent writes have no Taru quota | Unavailable |
| Host-authorized kernel leases for protected reads | Unavailable | Named protected reads for shells; protected reads denied for workers |
| Network access | Offline sandbox; configured HTTPS artifact staging | Operator-selected per-profile relays and gateways |
| CPU, memory, tasks and descriptor caps | No Taru hard caps | Optional operator caps; cgroups for CPU, memory and tasks; inherited per-process descriptor cap |

Normal in-process Rust tools use application privileges. Shared-host access
isolation is scoped to the configured broker applications and managed
executions; it does not establish host-wide availability isolation.

**Implemented per-registration requirements:** Use
`.shell_with_requirements("workspace", [ExecutionRequirement::HostReadApproval("report".into())])`
for a shell that depends on the operator's `Ask` decision for a named protected
file. For an executable registration, use
`ToolDiscovery::Eager.confined("offline").require(ExecutionRequirement::NoNetwork)`.
Taru checks these requirements before inference, including for lazy tools.
The shared broker checks them again on the execution request. They assert a
property of the selected backend and profile; they neither grant access nor
override a denial. `NoNetwork` forbids sandbox network access and relays; it
does not govern artifact staging by the trusted bundled executor. The manual
workspace broker does not attest explicit requirements. Bundled `NoNetwork`
also requires the kernel's close-on-exec range operation so the sandbox
cannot gain network access through inherited descriptors.

**Implemented policy inspection:** `Executor::inspect_profile` reports a
bundled profile or broker shell, and `Executor::inspect_worker` checks the
host worker binding before reporting it. The snapshot exposes configured
network service types, workspace access, protected reads and execution
limits with their application, operator or backend source. It does not
resolve inherited OS or ancestor cgroup limits or reveal live approvals.

**Implemented operational limit configuration:** `AgentRuntime::with_run_limits`
sets main model turns, total tool calls, and optionally the number of active
runs. Excess runs are rejected without queuing. Defaults remain eight turns,
32 calls, and no runtime concurrency cap; an executor's separate single
execution slot still applies. A host operator can configure ordinary wall time
and captured output using `TARU_EXECUTION_TIMEOUT_SECS` and
`TARU_MAX_OUTPUT_BYTES_PER_STREAM`. Approved reads use the separate approved
runtime. The transport window accommodates either host policy while its
response size stays bounded; profile inspection exposes the applied values.

**NORTH STAR:** A separate broker/executor, plausibly a more privileged cooperating process, mediates constrained work and owns the capabilities that agent/model processes lack. Possible mechanisms:

- User, mount, PID, and network namespaces, where appropriate.
- cgroups v2 for resource budgeting/accounting.
- seccomp filters for syscall restrictions.
- eBPF LSM for scoped file/process/network enforcement where support and threat model permit.
- Task-scoped, revocable capabilities and execution fencing.
- Separation of interpreter/agent intent from trusted policy decisions.

**Do not** casually claim these are interchangeable, universally available, or sufficient independently. Define a concrete threat model, privileged broker trust boundary, kernel prerequisites, failure handling, and compatibility matrix before enabling a "secure" mode. Linux enforcement is optional so simple Mac/Windows/local Rust usage does not depend on it. Future Kubernetes uses appropriate workload runtime and node security APIs but must not be a prerequisite for local development.

### 8.4 Inter-agent ACLs are distinct from tool registration

The lack of a redundant *tool ACL* does **not** remove the need for future **messaging ACLs**, where independently acting agents exchange messages and subscriptions. Registering a messaging tool for an agent cannot alone authorize sending arbitrary directives to all other agents. Messaging uses authenticated identity and destination/topic permissions. Executing a requested side effect still has its own authorization gate.

### 8.5 Prompt injection and taint-aware egress

**PROPOSED; not implemented.** Assume that untrusted content can convince the model to request a harmful action. The objective is to limit what that action can do even when the model follows the injected instruction.

1. **Track provenance in the runtime.** Treat retrieved pages, documents, and tool results as data; their text cannot grant permissions or count as user approval. Track untrusted origin separately from sensitivity: a public page can contain hostile instructions, and a private document can be sensitive even if it contains none. Retain relevant provenance across tool results and subsequent model turns. Neither `Role` nor a tool call ID is a trust label.
2. **Authorize effects at the broker.** Route privileged tool operations through a trusted service outside the worker. Evaluate the concrete operation and destination against policy. Keep connector credentials in the trusted service, and deny or require separately authenticated approval when policy does not permit automatic execution. Tool registration and eager/lazy discovery do not grant access to files, credentials, or the network.
3. **Enforce the boundary on Linux.** Evaluate an isolated worker backend using eBPF programs attached to Linux Security Module (LSM) hooks for kernel-visible access control or taint signals, and cgroup networking controls to prevent direct egress around the broker. A worker that has accessed sensitive data, or whose state cannot be verified, should lose any egress auto-approval that depends on being clean. A clean label is never an independent permission grant.

Kernel taint tracks only the processes and operations covered by the backend; it cannot tell what instructions mean or follow data through a model call. Keep the runtime’s provenance and the worker’s kernel state distinct, and treat transmission to a remote model as its own egress decision. A deployment that requires confinement must fail closed if the enforcing backend is unavailable. Ordinary in-process Rust tools do not get per-tool confinement from these proposals.

References: [Meta Muse’s tainted-egress design](https://muse.ai/blog/security-and-safety-for-ai-agents-our-approach-with-muse) is a reference for pairing kernel signals with a separate egress authority. Meta’s open-source [BpfJailer](https://github.com/facebookincubator/bpfjailer) is a related reference for eBPF LSM mandatory access control. Neither is a Taru dependency.

---

## 9. Runtime lifecycle, durable runs, events, and observability

### 9.1 Runtime is the lifecycle owner

**DECIDED:** `AgentRuntime` manages execution, model/tool loop, result production, optional event observation, and future recoverability; the caller's connection is **not** the run's owner.

```rust
let run = runtime.start(&agent, "Research a security question").await?;
let id = run.id();
let mut observer = runtime.subscribe(id).await?;

// Dropping `observer` does not cancel `run`.
// Dropping the client-side handle does not implicitly cancel the logical run.
// Explicit APIs provide cancellation and lifecycle control.
```

Differentiate:

- `RunId`: logical execution identity (stable where supported).
- `AttemptId`: an actual attempt, possibly retried or rescheduled.
- `AgentEvent`: transient/live observer notifications.
- Committed workflow/run events: persisted records with ordering/cursor when replay is promised.
- `AgentResult`: final typed run output; error and cancellation states specified separately.

### 9.2 Event delivery guarantees

- Observers are **optional**. Execution must not hang because an observer is slow, absent, disconnected, or has a full queue.
- Backpressure must have a policy: bounded buffer, discard/best-effort live deltas, or explicit durable subscription mode. Avoid infinite unbounded event accumulation.
- In-process Tokio `broadcast` is not a persistent event log. If consumers can reattach and replay, build a durable event store and cursor contract.
- Do not claim exact replay of token deltas unless you intentionally persist those deltas.
- Remote reconnect must rejoin the logical run, not cause a fresh execution merely because the transport dropped.

### 9.3 Durability is distinct from memory

Original intended builder API:

```rust
.durability(Durability::Sqlite("agent-state.db".into()))
```

**NORTH STAR:** DBOS-like checkpoint/resume semantics, pluggable SQLite first, PostgreSQL later; typed run/workflow records, committed node/tool outcomes and idempotency management. Durable state must survive process restart according to the selected persistence contract.

**OPEN:** Whether durability is configured on `Agent`, `AgentRuntime`, a run-start option, or a combination with precedence rules. **Preserve the original agent-builder capability as a design requirement**, but do not silently decide storage ownership/precedence while implementing early work. It may make sense for a runtime to own store connections while an agent specifies desired durability policy.

**Do not promise exactly-once external side effects.** A process may crash after an external API accepts a request but before Taru writes the outcome. The system must represent uncertainty, use idempotency keys when supported, reconcile or require intervention. Exactly-once *internal state commit under proper transaction/attempt constraints* is a narrower guarantee.

### 9.4 Observability identifiers

Plan correlation across:

```text
AgentId
  -> RunId
      -> AttemptId
      -> model/provider request ID
      -> ToolInvocationId
      -> MessageId

WorkflowRunId
  -> NodeActivationId / iteration / branch
      -> RunId (if an agent node)
      -> AttemptId
```

Expose structured diagnostics/logging/tracing at appropriate boundaries without leaking secrets, model credentials, private memory or unredacted tool arguments by default. Live transport and persistence choices should not alter trace meanings.

When adding tool telemetry, apply the disclosure policy from §7.11 before emission. Test with distinct sensitive values in arguments, results, and error text, and verify that none reach Taru-managed telemetry by default or when omission or redaction is selected.

---

## 10. Optional inter-agent messaging

### 10.1 Purpose and placement

**NORTH STAR:** Persistent agents need an internal messaging system, but a one-off agent must not pay for it. Configure messaging on the runtime, not as a required provider behavior.

```rust
let runtime = AgentRuntime::builder()
    .messaging(
        Messaging::builder()
            .transport(Transport::Local)
            .acl(Acl::builder()
                .allow("researcher", ["reviewer"])
                .allow("reviewer", ["coordinator"])
                .deny("researcher", ["deployment"])
                .build())
            .build()
    )
    .build()?;
```

**API disclaimer:** The identity/ACL syntax uses display names for readability only; production permissions must bind to authenticated stable identity and scoped policy, **not** a forged `"from"` field or a mutable display name.

### 10.2 Communication patterns

- **Direct / point-to-point:** send a message to a permitted agent or endpoint.
- **Publish/subscribe:** publish to a topic, subscribe under explicit per-agent permissions.
- **Request/reply:** correlated requests, responses, deadlines, cancellation/timeout semantics.

Messages carry authenticated provenance, unique IDs, correlation information, optional run/workflow context, and carefully defined delivery semantics.

### 10.3 Transport abstraction

Start with in-process Tokio channels; permit later interchangeable NATS/JetStream or another broker. No broker dependence in basic runtime. The type of transport must not force changes to `Agent` or `Workflow<S>` definitions.

**OPEN:** delivery guarantees (at-most/at-least-once), acknowledgments, durable subscriptions, retries, deduplication, partitions, message schemas/versioning, broker credentials, tenancy, and replay.

### 10.4 Security invariants

- Stable `AgentId` is distinct from `RunId`, PID, invocation attempt, or arbitrary display name.
- The runtime authenticates sender provenance; model-authored JSON cannot impersonate another agent.
- ACLs govern publish, subscribe, routing, and possibly message kinds; default-deny posture where configured.
- **Permission to send a message is not permission to execute the instruction described in that message.** Tool/resource authorization remains separate.
- Messages intended for the workflow coordinator are still untrusted candidate inputs until validated against active runs and authorized transitions.

### 10.5 Relationship to graphs

**Messaging transports information. Workflow state establishes shared truth.** The workflow coordinator does not blindly interpret message receipt as a committed graph transition. It validates identity, activation, attempt, revision, and policy, then performs a proper state transaction.

---

## 11. Optional task kernel and coordination domains

### 11.1 Why it exists

Ordinary concurrency lets tasks execute together. A **task kernel** provides stronger semantics for tasks that compete, supersede one another, or must publish results in an intended order. It should remain optional and not become a requirement for plain `runtime.run()`.

Illustrative configuration:

```rust
let runtime = AgentRuntime::builder()
    .task_kernel(TaskKernel::builder()
        .max_concurrent(8)
        .execution_fencing(true)
        .ordered_commits(true)
        .build())
    .build()?;
```

### 11.2 Proposed guarantees

- Track revisions/generations for a named coordination domain (e.g., one conversation or workflow).
- Fence stale attempts: an out-of-date worker cannot publish a result after it loses authority.
- Permit explicit supersession of older work where configured.
- Separate cooperative task cancellation from irrevocable loss of commit authority.
- Order committed publications/transitions **within a domain**, not globally among unrelated agents.
- Use attempt identities and durable records where recovery is enabled.

**OPEN:** which exact consistency/ordering guarantees can be made with different backends, whether remote leases are involved, dead-letter/reconciliation semantics, and how competing writes are resolved. Do not imply a globally serializable cluster-wide scheduler exists merely because a boolean `ordered_commits(true)` appears in a design example.

### 11.3 Integration

A message can create a new run in an identified coordination domain. A workflow node can be executed under the task kernel's optional fencing rules. The kernel should expose reusable coordination mechanisms, not duplicate agent tools, broker transports, or the graph state coordinator.

---

## 12. Typed stateful graph workflows — complete north-star design

### 12.1 Role of `Workflow<S>`

A workflow is a reusable **typed graph definition**. It is *not* a separate execution engine and does not hold one invocation's mutable state. `AgentRuntime` runs it using the existing execution and optional durability/messaging/coordination infrastructure.

```rust
use taru::prelude::*;

#[derive(WorkflowState, Serialize, Deserialize)]
struct DevelopmentState {
    objective: String,
    research: Option<String>,
    implementation: Option<String>,
    approved: bool,
}

let workflow = Workflow::<DevelopmentState>::builder()
    .name("software-development")
    .node("research", researcher)
    .node("implement", developer)
    .node("review", reviewer)
    .edge("research", "implement")
    .edge("implement", "review")
    .build()?;

let outcome = runtime
    .run_workflow(&workflow, initial_state)
    .await?;
```

**Important:** `.node("research", researcher)` is a desired shorthand. To actually update workflow state from an agent's result, the runtime will need some mapping/adaptation from agent output to a typed `DevelopmentStateUpdate`. **That mapping API is OPEN**. Do not pretend the mere agent definition naturally knows which workflow field to write. Provide explicit Rust adapters first, refine syntax later.

### 12.2 Node categories

| Node kind | Purpose | Durable concerns |
|---|---|---|
| Agent | Execute an existing Taru agent using its configured tools, model, policy | Node run identity, tool effects, output-to-patch adapter |
| Function | Deterministic/ordinary async Rust work without an LLM | Retry behavior, side effects, result persistence |
| Decision | Evaluate typed state/conditions and route transition | Determinism and recorded branch choice |
| Human approval | Suspend pending authorized input | Durable pending wait and decision identity |
| Wait/event/timer | Resume after time or authenticated signal | No permanently parked Tokio future required |

A node is not required to be an `Agent`. One common node execution abstraction should support appropriate adapters, with internal object erasure if necessary. The public builder should hide these mechanics.

### 12.3 State ownership and isolation

Start with one strongly typed `S` per workflow definition and a distinct instance per workflow run:

```rust
let first = runtime.start_workflow(&workflow, first_state).await?;
let second = runtime.start_workflow(&workflow, second_state).await?;
```

Independent workflow runs have independent state, revisions, checkpoints, activation identities, and scheduling progress. An agent's private memory and temporary function variables are separate from graph shared state.

**Avoid `Arc<Mutex<S>>` as the canonical workflow state API.** It couples mutable state to one process, makes distributed execution difficult, and leaves conflict semantics underspecified.

### 12.4 Node state access: read-only snapshots, typed patches

**NORTH STAR:** A node receives a snapshot through a scoped `WorkflowContext<S>` and produces a proposed update:

```rust
// Illustrative only; the adapter/trait boundary is not frozen.
async fn research_node(
    ctx: WorkflowContext<DevelopmentState>,
) -> Result<DevelopmentStateUpdate> {
    let objective = &ctx.state().objective;
    let result = ctx.run_agent("researcher", objective).await?;

    Ok(DevelopmentStateUpdate {
        research: Update::Set(Some(result.text().to_owned())),
        ..Default::default()
    })
}
```

The node does **not** receive an unrestricted mutable reference to the canonical state. It can read only the snapshot/projection it is authorized to see and return the patch its permissions allow it to propose. The coordinator validates and commits. This design remains compatible with remote workers.

**Security caveat:** If a node receives the entire typed `S`, every field is already visible to it. Strong field-level read ACLs require scoped state projections or typed channels, not just a Rust marker trait.

### 12.5 `#[derive(WorkflowState)]`: primary ergonomic north star

The user strongly favors a derive macro rather than forcing developers to maintain parallel state and patch structs.

```rust
#[derive(WorkflowState, Serialize, Deserialize)]
struct DevelopmentState {
    objective: String,
    research: Option<String>,
    attempts: u32,
}

// Conceptual expansion:
#[derive(Default, Serialize, Deserialize)]
struct DevelopmentStateUpdate {
    objective: Update<String>,
    research: Update<Option<String>>,
    attempts: Update<u32>,
}

pub enum Update<T> {
    Unchanged,
    Set(T),
}

// Critical distinction:
let keep_existing = Update::<Option<String>>::Unchanged;
let clear_field = Update::<Option<String>>::Set(None);
let set_value = Update::Set(Some("new research".to_owned()));
```

Macro responsibilities and later extensions:

- Generate typed patch/update representation from state fields.
- Make `Default` for a patch mean *all fields unchanged*.
- Represent explicit clearing of `Option<T>` correctly; avoid ambiguous `Option<T>`-as-patch semantics.
- Generate type-safe field identifiers and metadata if useful for reducers and security scopes.
- Generate changed-field information, serialization support and type-safe validation helpers.
- Keep runtime authorization/revision/commit checks in the coordinator, **not** in generated patch setters.
- Avoid gratuitous `Clone` requirements; devise snapshot/storage traits deliberately.

**OPEN:** named generated type visibility/export rules, generics/lifetimes for derived state structs, field attributes, nested patches, non-clone fields, serde compatibility, schema versioning/migration, field renaming across versions, custom validation. Build macro only after a manually defined typed patch protocol has been proven.

### 12.6 Workflow routing semantics

The intended graph mechanisms are:

1. **Sequential edges:** one node follows a committed predecessor transition.
2. **Conditional edges:** deterministic typed state predicates choose next eligible edges.
3. **Fan-out:** independent branches can run in parallel.
4. **Fan-in/join:** wait for the right branch activation generation/iteration, not merely a predecessor that completed once historically.
5. **Bounded cycles:** retry/rework loops with explicit limits and iteration identities.
6. **Human / event gates:** persistent suspension and authorized external resumption.

Illustrative API extensions:

```rust
let workflow = Workflow::<DevelopmentState>::builder()
    .node("research", researcher)
    .node("implement", developer)
    .node("review", reviewer)
    .edge("research", "implement")
    .edge("implement", "review")
    .when("review", |s| s.approved, "complete")
    .when("review", |s| !s.approved, "implement")
    .build()?;
```

For branching and joins, define precise activation semantics, including loops, partial failures, retries, skipped branches, and cancellations. Do not implement a naive "all named predecessor nodes have completed at least once" check; it is wrong for iterative graphs.

### 12.7 State coordinator commit protocol

```text
Node activation starts with snapshot at revision N
    ↓
Node executes and produces typed patch + attempt/provenance identity
    ↓
Coordinator checks active workflow/activation identity
    ↓
Coordinator checks revision, allowed changes and fencing
    ↓
Coordinator applies conflict policy or typed reducer when configured
    ↓
Coordinator durably commits state and transition/scheduling consequences
    ↓
Revision becomes N+1 (or further serialized commit revision)
    ↓
Eligible successor activation(s) are scheduled
```

**Invariants:**

- Canonical state belongs to one workflow execution, not to the individual node/agent.
- Only authorized current activation attempts may commit.
- Attempt result commits must be idempotent; duplicates are rejected or recognized.
- No stale or superseded attempt may overwrite a newer committed result.
- A crash after a state update should not lose the required successor transition.
- Transport receipt of a message is **not** a state commit.

### 12.8 State reducers: optional merge protocols, not core plumbing for simple graphs

Reducers take an existing value and an incoming update and produce the merged value. They are useful when parallel branches legitimately write to the same state field. They are **not** necessary if sequential nodes or disjoint fields never conflict.

Desired built-ins, with type-safe eligibility:

| Reducer | Effect | Caveat |
|---|---|---|
| `Replace` | New value replaces old one | Concurrency/revision policy still governs allowed replacement |
| `Append` | Append elements to a list | Order may depend on commit order unless specified |
| `Sum` | Add numeric increment | Overflow and duplicate updates need handling |
| `SetUnion` | Combine unique members | Stable representation and set equality matter |
| Custom `StateReducer<T>` | Application-defined combination | Must obey error and replay semantics |

**NORTH STAR:** Enumerated, discoverable built-in reducer protocols with compile-time type correctness; extensible custom typed reducers. Avoid a weakly typed single enum that accepts `Sum` against a string. One possible internal trait:

```rust
pub trait StateReducer<T>: Send + Sync {
    fn reduce(&self, current: &mut T, incoming: T) -> Result<()>;
}
```

**DECIDED direction:** Reducers belong later in graph implementation, after basic state updates and parallel conflict detection. Without an explicit merge policy, conflicting writes should **fail clearly** rather than silently use last-write-wins. Reducers do not replace authorization, revision checks, or fencing.

### 12.9 Single typed `S` versus typed channels — deliberately open

The first developer API uses `Workflow<S>` with one typed state struct. **Do not make that synonymous with one permanent physical storage blob or unconstrained global visibility.** Preserve an internal abstraction that could later support independently typed state channels/projections, field permissions, different storage policies, and granular updates.

**OPEN:** when/if typed channels should be exposed publicly; API ergonomics, atomic multi-channel transactions, migration behavior, and authorization projections.

### 12.10 Durable graph execution and recovery

Persistence should be able to represent:

- Stable `WorkflowRunId`, definition identity and definition version.
- Initial state, current committed state revision/checkpoint, optional transition log.
- Node activation IDs, branch/iteration IDs, per-attempt status.
- State patch provenance, commit status, and deduplication key.
- Pending transitions, retries, timers and human approvals.
- External effects with idempotency/reconciliation status.
- Observer/audit events and trace correlation, with distinct live/durable guarantees.

One crash scenario to support eventually:

```text
Research node successfully returns patch
  -> Patch + downstream scheduling intent committed transactionally
  -> Process crashes
  -> Runtime reloads durable workflow
  -> Research patch is NOT applied again
  -> Implementation node becomes runnable exactly as recorded
```

Use appropriate transactions/outbox semantics to avoid "state was committed but successor scheduling was forgotten." Do not claim exactly-once external I/O merely because internal commits are deduplicated.

### 12.11 Human approvals and event waits

Human approvals are **first-class graph nodes** that may persist pending state for hours/days, not live Tokio tasks sleeping in RAM. Authorized identities respond; the coordinator validates and commits the decision and only then resumes successors.

Wait/event nodes similarly need durable trigger identities, input validation, and race-safe completion/cancellation. Timers should be persisted as logical deadlines, not assumed to survive through parked futures.

### 12.12 Workflow observability

Potential event families:

```rust
pub enum WorkflowEvent {
    Started { /* ... */ },
    NodeScheduled { /* ... */ },
    NodeStarted { /* ... */ },
    NodeCompleted { /* ... */ },
    StateCommitted { /* revision, fields */ },
    Suspended { /* reason */ },
    Failed { /* error */ },
    Completed { /* result */ },
}
```

These are observer events. They must not themselves determine state truth or hold the workflow lifecycle hostage when unsubscribed.

---

## 13. Representative end-to-end application patterns

These examples are intended as **target developer experience**, not a claim that the code compiles today.

### 13.1 Custom tools, one logical toolset, and a catalog

```rust
use taru::prelude::*;

#[tool(description = "Search the web")]
async fn search_web(query: String) -> Result<Vec<SearchHit>> {
    todo!()
}

#[tool(description = "Search marketplace products")]
async fn search_amazon(query: String) -> Result<Vec<Product>> {
    todo!()
}

#[tool(description = "Read an issue by repository and number")]
async fn get_issue(repo: String, number: u64) -> Result<Issue> {
    todo!()
}

// One logical group can combine unrelated APIs and modules.
let research = ToolSet::builder()
    .name("research")
    .description("Find web pages, products and relevant technical facts")
    .tool(search_web)
    .tool(search_amazon)
    .build()?;

let github = ToolSet::builder()
    .name("github")
    .description("Repository and issue operations")
    .tool(get_issue)
    .build()?;

let catalog = ToolCatalog::builder()
    .name("external-data")
    .description("External research and repository integrations")
    .tool_set(research)
    .tool_set(github)
    .build()?;

let analyst = Agent::builder()
    .provider(OpenAI::from_env()?)
    .model("model-id")
    .system_prompt("Analyze issues using reliable evidence.")
    .tool_catalog(catalog, ToolDiscovery::Lazy)
    .build()?;

let answer = AgentRuntime::new()
    .run(&analyst, "Investigate this repository's latest failures")
    .await?;
```

This example demonstrates a *single* catalog registration. If an application also wishes to register the same tools individually or as a separate toolset, ownership and name collision semantics must be explicitly handled; do not silently duplicate tool registrations.

### 13.2 Two reusable agents, one runtime

```rust
let runtime = AgentRuntime::new();
let researcher = agents::researcher::build()?;
let reviewer = agents::reviewer::build()?;

let research = runtime
    .run(&researcher, "Research Linux async I/O implementations")
    .await?;
let review = runtime
    .run(&reviewer, research.text())
    .await?;
```

The runtime may manage multiple agents simultaneously. Their ordinary run state is independent; shared long-term memory requires an explicit shared memory resource and permissions.

### 13.3 Durable workflow with generated state patches — future

```rust
#[derive(WorkflowState, Serialize, Deserialize)]
pub struct IncidentState {
    pub incident_id: String,
    pub observations: Vec<String>,
    pub remediation: Option<String>,
    pub approved: bool,
}

let workflow = Workflow::<IncidentState>::builder()
    .name("incident-triage")
    .node("investigate", investigation_node)
    .node("review", review_node)
    .node("approval", approval_gate)
    .node("remediate", remediation_node)
    .edge("investigate", "review")
    .edge("review", "approval")
    .edge("approval", "remediate")
    .build()?;

let result = runtime.run_workflow(&workflow, initial_state).await?;
```

A real implementation must define how `investigation_node` maps its results to a typed `IncidentStateUpdate`, what authority the approval gate has, and how node outputs are durably committed. The builder syntax alone does not provide these semantics.

### 13.4 Optional persistent messaging — future

```rust
let runtime = AgentRuntime::builder()
    .messaging(/* configured local or remote transport and agent ACLs */)
    .task_kernel(/* optional coordination-domain fencing */)
    .build()?;

let coordinator = agents::coordinator::build()?;
let researcher = agents::researcher::build()?;

// Both agent definitions still use ordinary run APIs.
let first = runtime.start(&coordinator, "Coordinate incident response").await?;
let second = runtime.start(&researcher, "Investigate the trigger").await?;
```

**Never** assume that merely registering two agents with one runtime authorizes arbitrary cross-agent communication. Messaging identity and ACL decisions remain separate.

---

## 14. Implementation roadmap: thin, testable vertical slices

Do not create all of these modules at once. This is a sequence to guide architectural compatibility; real priorities depend on what the repository already implements.

### Phase 0 — Establish current repository baseline (do immediately)

**Actions**

1. Inspect actual repository layout, `Cargo.toml`, public exports and tests.
2. Run `cargo fmt --all -- --check`, `cargo check --all-targets`, and `cargo test` where applicable; document current failures first.
3. Trace existing `Provider`, `ModelRequest`, `OpenAI` and error type implementations.
4. Verify whether `src/provider/message.rs`, `types.rs`, `openai.rs`, and `examples/hello.rs` exist and what they contain.
5. Make the smallest documented, compiling text-inference example, before reorganizing crates.

**Done when:** A real baseline report distinguishes compiling code from future design examples. No preemptive giant workspace refactor.

### Phase 1 — Streaming provider + basic agent executor

**Build**

- Structured internal messages and minimal `ModelRequest`.
- Streaming `Provider` abstraction with safe Send futures and internal typed events.
- OpenAI Responses adapter using correct SSE framing.
- `Agent::builder()` minimum fields: provider, model, system prompt.
- `AgentRuntime::run(&agent, input)` using the same streaming executor internally.
- Typed response/error and deterministic fake provider tests.

**Acceptance test:** Given a fake provider that emits text deltas in multiple chunks and a completion event, the runtime returns one assembled result with the correct text, without exposing a provider stream to the caller. Real provider example is optional/integration-test-only if credentials are available.

### Phase 2 — Native tool invocation

**Implemented first slice:** For a module-level async free function returning `Result`, `#[taru::tool(description = "...")]` generates a registration handle (`add::tool()`) and leaves `add(...)` callable directly. Import `taru::tools::tool` and `taru::ToolDiscovery::Eager` to register it as `.tool(tool!(add), Eager)`. The shorthand also accepts qualified paths and is equivalent to `.tool(add::tool(), Eager)`. OpenAI streaming and buffered modes normalize completed function calls into the same runtime loop. The loop validates a batch before invoking it, runs calls sequentially, and limits a run to eight model turns and 32 tool calls. The localhost test exercises both modes without credentials or API billing.

This slice replays text, function calls, and function results on continuation. It does not yet preserve provider-specific reasoning items for models that require them between tool turns. Registered native functions currently execute in the host process.

**Build**

- Tool argument representation and typed tool-call assembly.
- Basic unified tool registry and tool execution adapter.
- `#[tool(description = "...")]` for free async functions; generated schema, validation and adapters.
- Per-agent `.tool(tool, ToolDiscovery::Eager)` registration.
- Provider-native tool-call roundtrips and bounded continuation limits.

**Acceptance test:** A fake provider requests a registered tool; the runtime validates arguments, invokes it once, records a structured tool result, resumes the model, and returns final text. Unregistered or malformed calls fail cleanly. Macro-generated function remains callable directly.

### Phase 3 — Collections and explicit lazy discovery

**Implemented first slice:** `ToolSet` groups tool handles, and `ToolCatalog` owns an ordered `Vec<ToolSet>`. An agent binds `.tool(...)`, `.tool_set(...)`, and `.tool_catalog(...)` into one registry. Eager schemas are included from the first turn. For lazy registrations, an internal discovery tool lists roots or group children, searches paths and descriptions, and selects one exact tool path. Selection exposes the callable schema on the following request and only for that run. Dotted paths are for discovery; grouped tools use provider-compatible callable names assigned when building the agent. Discovery arguments and callable names are implementation details.

**Build**

- `ToolSet::builder()` containing arbitrary tool handles; descriptions/names.
- `ToolCatalog::builder()` containing `Vec<ToolSet>`; uniqueness validation.
- Explicit `.tool`, `.tool_set`, `.tool_catalog` registration methods with only `Eager` and `Lazy`.
- Simple local discovery index plus provider-native dynamic schema exposure.

**Acceptance test:** For a large mock catalog, the first provider request includes only eager tool schemas and small lazy descriptors; after a discovery call it includes the selected tool schema on the next request, but not every unrelated schema. Other agents cannot access the registration.

### Phase 4 — Runtime handles, observation, cancellation

**Implemented in-process lifecycle:** `runtime.start(&agent, input).await?` starts a task on the current Tokio runtime and returns a `RunHandle` with a `RunId`. The handle's `result().await` consumes the handle and returns the final typed result to one waiter. `runtime.run(...)` starts and waits through the same path. Dropping the waiter after execution starts does not cancel the task. `runtime.cancel(id)` requests cancellation on the owning runtime; the final result determines whether cancellation won the race with completion.

`run.subscribe_status()` gives an independent view of the latest status (`Running`, `WaitingForApproval`, `Succeeded`, `Failed`, or `Cancelled`). Observers read the current status immediately and can wait for changes. Slow observers may skip intermediate states. The terminal status remains readable from an existing subscription after completion. Results are not retained by ID.

`run.subscribe_events()` observes new `AgentEvent`s for run start and finish, completed model turns and their starts, approval requests, and tool execution. Events carry metadata only, without model text, tool names, arguments, outputs, previews, or raw errors. `ToolStarted` is emitted after any required approval. Interrupting a turn or tool can leave its start without a completion; the run's terminal status is authoritative. The stream keeps a bounded buffer of 32 events, never waits for observers, and reports the number of missed events when an observer lags. The observer can continue receiving from the oldest available event. A late subscriber has no replay; use the status subscription for the current state.

**Remaining:** Attempt identity and stale-attempt protection belong with retries and recovery. A run currently has one local execution. Durable reattachment and event replay remain later work.

**Implemented follow-up:** The in-process tool approval gate (§7.10) is tested for approval, denial, expiry, cancellation, missing handlers, and argument validation before review.

**Current operation lifecycle contract (in-process):**

- `cancel(id)` acknowledges a request against an active run, not the completion
  of cancellation. Completion can race with cancellation; the final run result
  is authoritative for the local task. An already-cancelled token prevents
  the execution future from being polled; subsequent polls favor completion
  when both completion and cancellation are ready. The token is checked at
  model-turn and invocation boundaries, and the run also races its execution
  future against cancellation. It is cooperative, not preemptive: synchronous
  preparation, preview, serialization or other code executing within a poll
  cannot be interrupted by dropping the future. A dispatch racing with
  cancellation can already have started. Dropping a waiter does not request
  cancellation.
- Before dispatch, a rejected, expired or cancelled approval prevents the
  invocation. Pending inbox reviews are removed on cancellation and late
  responses cannot resume them. Preparation and readiness checks may already
  have run before approval; they are not evidence of tool execution.
- On cancellation, the run drops the in-flight execution future; owned local
  resources are dropped according to Rust ownership. No further calls or model
  continuations are started after cancellation is observed. The active run
  entry is removed and terminal status published as the task ends. This is
  local cleanup only: the active-run limit does not count detached work.
- A completed tool remains completed even if a later call, output collection,
  context budget check, or model turn fails or is cancelled. No rollback is
  attempted. `ToolFinished { succeeded: true }` means the result was accepted
  locally; `succeeded: false` means invocation or output processing failed,
  not that effects did not occur. An invocation begun without an observed
  finish is potentially uncertain. Provider requests may likewise be accepted
  or billed remotely after the local stream is dropped. Events are best-effort,
  not a durable per-operation outcome ledger. A result-only caller cannot
  infer which calls completed from `RunCancelled`.
- `RunCancelled` / `Cancelled` describe local termination only. A blocking
  worker (including SQLite operations and checkout snapshot creation), spawned
  task or remote operation can continue after its waiter is dropped. The
  sandbox child has kill-on-drop behavior, but run cancellation is not an
  acknowledged join of that child or proof that its effects were undone.
  Timeouts and transport failures may also leave effects uncertain.
- Taru does not automatically retry an interrupted or failed tool invocation.
  Tool authors and the application own external idempotency, cancellation
  protocols and reconciliation. Future blocking-work admission and tracking
  must distinguish local waiter cancellation from actual worker completion;
  releasing a run slot is not proof that a worker slot is free. Future durable
  outcomes need explicit uncertainty and reconciliation rather than inferring
  commit or non-execution from run status or missing live events.

**Blocking-work boundary (issue #3).** The following inventory distinguishes
scheduler work from the owner of a potentially detached operation:

| Work | Execution and ownership |
| --- | --- |
| Checkout snapshot, subtree/file review preparation | Bounded blocking workers own the profile and read/copy/preview data. Batch preparation still completes before any invocation. |
| File publication and subtree apply-back | One worker owns the approved snapshot, profile, source lock, conflict check, staging, sync, atomic replacement and staging cleanup. No await divides the locked transaction. |
| Checkout HTTPS artifact | Async HTTP, bounded blocking temporary file creation, chunk writes and final no-clobber persist; each file worker owns the private checkout and file. Executable-tool HTTPS inputs are collected in a bounded in-memory buffer, then staged by a blocking worker. |
| SQLite open, record, search, Markdown parsing/import, lookup and withdrawal | Blocking worker owns the connection and any transaction. Each opened connection has one async admission slot shared across its clones; callers do not occupy blocking threads waiting for its connection mutex. |
| Sandbox child execution | Async wait and stream reads; the owning sandbox task keeps its existing execution slot through staging and child cleanup. |
| Configuration, native callback and bounded local work | Prompt/rule/skill and executor builder filesystem checks are synchronous application configuration. Broker startup checks, small sandbox launch/status file operations, synchronous process spawn, JSON/schema work, synchronous callbacks, and short in-memory lock sections remain synchronous. |

The internal process-wide blocking admission limit is four submitted workers
(shared by the built-in operations above, independent of the active-run limit).
Admission waits asynchronously and dropping a queued waiter prevents submission.
Once submitted, the worker retains its slot until its operation returns or
unwinds, including when the waiting run has been cancelled. The per-connection
slot follows the same ownership rule. Cancellation after submission is still
local termination only; a publication or storage transaction may complete
without a local result. Neither slot is held across approval or network waits.
The source lock and exact reviewed contents are preserved, not replaced by a
lock spanning asynchronous approval. Controlled current-thread tests hold a
worker explicitly, cancel its waiter, and observe another scheduler poll and
pending admission before releasing the worker; these are responsiveness and
ownership checks, not throughput benchmarks or filesystem latency claims.

Remaining constraints: final Rust destructors (notably temporary checkout
recursive removal and SQLite close) may run synchronously on the last owner's
thread, including a scheduler thread. The admission limit bounds submitted
operations, not application-owned waiting futures, retained checkout size or
arbitrary application callbacks/native tools. A stalled filesystem or database
can hold a worker indefinitely; no hard worker deadline or durable completion
ledger is provided. Separate opens of the same database have separate connection
slots; SQLite still arbitrates database-level contention. The limit is not a
host-wide or multi-process scheduling policy.

### Phase 5 — Context, compaction, memory, rules, Skills and MCP

Build context budgeting and compaction before starting long-term memory. The other capabilities remain independent slices; preserve the original agent builder composition surface.

**Slices**

- Context accounting: `ModelResponse::turn_usage()` now exposes optional provider-reported token counts for each completed turn of a successful run. Both OpenAI response modes map into the same provider-neutral type. An omitted count means unknown, not zero. Budgeting and estimates for the next request are separate and still pending.
- Token-threshold compaction, sliding windows, and independently configured summarization preserve complete recent tool turns without breaking tool-call/result pairs.
- Episodic SQLite adapter and curated Markdown memory; others pluggable later.
- Reusable immutable rules and Markdown loading for instructions are implemented. User preferences and any mutable-rule editing semantics are separate.
- SKILL.md discovery and on-demand content loading.
- One MCP stdio adapter into unified tool infrastructure, with server failure handling.

**Acceptance test:** Each optional feature works with the same `AgentRuntime::run()` core and has tests that show its state does **not** accidentally become another layer's state.

### Phase 6 — Typed sequential graph execution

**Build**

- `Workflow<S>` definition/builder with typed state and reusable immutable structure.
- Function and agent node adapters; explicit output-to-patch mapping.
- `WorkflowContext<S>` snapshot views and proposed typed state updates.
- In-process state coordinator with revision validation and sequential scheduling.
- `runtime.run_workflow(...)` convenience.

**Acceptance test:** Three nodes execute in order; each receives the correct snapshot and produces a checked update; separate workflow invocations do not share state.

### Phase 7 — Parallel graph execution, joins and conflict detection

**Build**

- Typed conditional edges.
- Fan-out/fan-in with activation generation/iteration tracking.
- Explicit same-field write conflict handling (reject by default).
- Bounded cycles and explicit max iterations.

**Acceptance test:** Two parallel branches with disjoint patches commit correctly; conflicting patches without reducer fail; joins cannot be satisfied by a prior iteration's completion.

### Phase 8 — Durability and task-level correctness

**Build**

- SQLite checkpoint/recovery interfaces (PostgreSQL later).
- Durable transition/activation state and atomic or outbox scheduling semantics.
- Attempt identity and revision fencing; explicit retry/cancellation outcomes.
- Idempotency/reconciliation contracts for external side effects.

**Acceptance test:** Crash simulation after node state commit and before scheduling reconstructs the correct next runnable node without reapplying the previous patch. Duplicate/stale attempt result is rejected.

### Phase 9 — Workflow derive macro and rich state ergonomics

**Build**

- `#[derive(WorkflowState)]` generating `StateUpdate` from struct fields.
- `Update<T> { Unchanged, Set(T) }` semantics including explicit `Set(None)`.
- Typed fields/change metadata and ergonomic patch construction.
- Built-in typed reducer protocol(s) and custom reducer extension point.

**Acceptance test:** A compile-time demonstration with `Option<T>` distinguishes no-op from clearing; reducer types reject nonsensical combinations; concurrency and duplicate rules still enforced.

### Phase 10 — Persistent orchestration: messaging and human/event nodes

**Build**

- Stable authenticated `AgentId` and message envelopes.
- Local direct, pub/sub, request/reply transport; per-agent messaging ACLs.
- Persistent human approval and timer/event gates.
- Optional task kernel with named coordination domains and supersession/ordering.

**Acceptance test:** Unauthorized agent messages cannot cross ACLs; approved messages do not automatically authorize tool effects; a human approval can survive a simulated restart; stale publisher attempts cannot overwrite state.

### Phase 11 — Distributed execution and trusted Linux backend

**Build only after local correctness**

- Remote run placement and reconnectable logical identities.
- Optional broker transport and durable messaging semantics.
- Hardened Linux execution broker with a documented threat model and actual enforcement tests.
- Remote storage/coordination and eventually Kubernetes operator/runtime integration.

**Acceptance test:** Same agent/workflow definitions run locally or remotely; logical identity survives supported rescheduling/recovery; privilege claims are backed by testable OS enforcement rather than prompt or path-string convention.

### Scope discipline

The roadmap is **not permission to scaffold all future features now**. Build the smallest end-to-end path that tests the actual API and Rust ownership model, then advance. If a foundational interface blocks future planned capabilities, explain the tradeoff and present alternatives rather than silently distorting the public API.

---

## 14.1 Core engineering review — execution safety and ownership

Read-only defensive review for GitHub issue #5, against baseline `22e4947`.
The review examined SDK execution, host-service ownership, cleanup, publication,
and unsafe Rust invariants. It did not establish memory unsafety or a reason
to replace the existing architecture. It was a source review, not a new
privileged integration run or a comprehensive security certification.

| Priority | Finding | Recommended follow-up |
|---|---|---|
| P1 | Execution cleanup depends on the owning service and host supervision. | Keep restart reconciliation and fail-closed cleanup behavior; extend lifecycle verification for ordinary setup and teardown failures. |
| P1 | Reviewed publication provides atomic visibility under cooperating-writer assumptions. Crash durability is a separate guarantee. | Document the supported writer coordination contract and validate durability before claiming it. |
| P2 | The child setup safety rationale needs to cover the complete pre-exec operation and descriptor ownership. | Improve local safety documentation and maintain setup regression coverage. |
| P2 | Review-state cleanup errors are not consistently observable. | Add appropriate cleanup diagnostics without relaxing admission or reconciliation. |
| P2 | Initialized checkout invariants are expressed partly through internal assertions and indexing. | Consider representing initialized state explicitly when next modifying the checkout implementation. |

Relevant source locations: `src/executor/workspace.rs`,
`src/executor/sandbox.rs`, `src/executor/checkout.rs`,
`src/executor/checkout/linux/tree.rs`, `host-tools/src/service.rs`,
`host-tools/src/service/ask.rs`, and `host-tools/src/lib.rs`.

The supported topology, lease semantics, and executor selection remain as
described in section 8.3 and the host operator guide. In particular, lease
expiry governs new opens, and publication does not promise crash durability
or coordination with non-cooperating external writers. These follow-ups are
maintenance work within the established scope.

## 15. Rust engineering and repository conventions

### 15.1 Libraries and patterns under consideration

These are **candidate implementations**, not immutable dependencies:

| Purpose | Candidate |
|---|---|
| Async runtime | `tokio` |
| HTTP provider transport | `reqwest` |
| Serialization | `serde`, `serde_json` |
| Error types | `thiserror` for libraries; ergonomic `Result` aliases |
| Streaming | `futures-core`, `futures-util`, or equivalent |
| JSON Schema generation | Reuse an existing Rust schema-generation approach where practical (e.g., `schemars`) |
| Macro implementation | `syn`, `quote`, `proc-macro2` in proc-macro crate |
| IDs | `uuid` |
| SQLite | Appropriate async-safe driver/backend |
| MCP | `rmcp` family, validate current APIs |
| SSH | `russh` or another suitable Rust library |
| Browser | Playwright MCP initially; native CDP later if justified |
| Tracing | `tracing` ecosystem |

Choose exact versions based on the actual Cargo environment and current upstream APIs. Don't invent APIs from historical knowledge; inspect dependency docs/source. Avoid adding heavy or specialized dependencies to the core crate just because a future plugin might use them.

### 15.2 Modular boundaries without premature crate explosion

A possible eventual workspace:

```text
taru/
  Cargo.toml
  AGENTS.md                 # Small file linking to this specification, if adopted
  docs/
    architecture.md
    decisions/
  crates/
    taru/                   # ergonomic public facade/prelude
    taru-core/              # agent model, core IDs/messages/events
    taru-runtime/           # execution loop and lifecycle
    taru-provider-openai/   # first provider adapter
    taru-macros/            # #[tool], #[derive(WorkflowState)] later
    taru-tools/             # tool registry/collections
    taru-workflow/          # future optional graph package
    taru-messaging/         # future optional transport API
    taru-linux-executor/    # future OS broker, not obligatory
  examples/
```

**This is a possible decomposition, not a migration order.** If the repository is currently one `taru` crate with `src/provider`, stay there until a real reason exists to split crates. Avoid circular dependencies: the workflow module should depend on stable execution abstractions, not the vendor OpenAI adapter; provider adapters shouldn't depend on workflows; the Linux backend shouldn't be required to link a simple model-only application.

### 15.3 API design style

- Prefer explicit builders for reusable definitions; reasonable defaults for simple cases.
- No unnecessary constructors/overloads that complicate scanning.
- Use the type system for genuine invariants, not to impress with elaborate generic programming.
- Keep immutable definitions sharable; keep per-run mutable state separate.
- Use `Arc`/type erasure internally when it improves public ergonomics and is justified by ownership.
- Prefer typed errors, meaningful names, and helpful compiler diagnostics.
- Avoid accidental silent behavior: retries, tool disclosure, memory writes, privileged execution, durability and cancellation should be explicitly specified or have safe documented defaults.
- Every `#[tool]` operation's typed arguments should be schema-derived from the Rust function, not manual duplicated metadata.
- Maintain deterministic schema/order output where possible to aid tests, caching and predictable model context.
- Do not let provider wire structs infect core domain types.
- Distinguish unavailable (unsupported) features from implemented no-ops. Avoid no-op stubs for security-sensitive methods.

### 15.4 Error taxonomy and failure clarity

Consider separate categories for:

- Provider transport/protocol/stream/usage errors.
- Model requests and tool-call validation errors.
- Unknown or unregistered tool and discovery namespace errors.
- Tool execution errors and policy denials.
- Runtime lifecycle/cancellation/status errors.
- Memory/compaction/skills/MCP adapter errors.
- Workflow construction/transition/conflict/fencing errors.
- Storage/durability/recovery errors.

The final public error hierarchy is **OPEN**. Do not prematurely lock one mega-enum spanning every optional subsystem. Error messages should preserve cause and whether retry is safe.

### 15.5 Testing philosophy

Prioritize **fakes, invariants, and failure injection**:

- Fake provider emits a deliberate sequence of `ModelEvent`s and records requests/schema exposure.
- Fake tool records invocation, outputs, timeouts, and side effects.
- In-memory run store for tests; SQLite integration tests for real durability.
- Simulate network chunks splitting SSE across every boundary and multiple events in one chunk.
- Test malformed JSON, tool-call partial deltas, provider cancellation, full event buffers, unknown tools.
- Assert that subscriptions do not change whether a run completes.
- Test prompt/schema disclosure for eager vs lazy at each hierarchy level.
- Test policy denial paths, not only happy paths.
- Test crash/fencing/retry/duplicate commits when durability arrives.
- Test proc-macro compile-fail diagnostics and tricky `Option<T>` patch cases.

Use `cargo fmt`, `cargo clippy` as appropriate, `cargo check --all-targets`, and `cargo test` throughout. Prefer runnable examples that can use a fake provider or a clearly optional environment credential to avoid CI failures.

---

## 16. Explicitly unresolved design questions — ask before hard-coding

The following are **not settled** merely because earlier examples contain plausible syntax:

1. **Provider trait erasure:** final object-safe `Provider` storage, stream type and lifetime ownership, dynamic dispatch versus generic adapters.
2. **Structured conversation model:** how tool calls, tool results, reasoning/multimodal content and provider-specific usage are represented without leaking wire details.
3. **Tool method macro:** handling `&self` stateful methods, ownership/registration and shared clients without conflating methods with logical toolsets.
4. **Tool discovery internals:** descriptor wire format, resolving/caching/evicting schemas, namespace collisions and incremental model tool sets.
5. **Memory lifecycle:** when memory is read, updated, summarized/promoted, persisted and audited; privacy/tenant separation and retrieval budgets.
6. **Rules and skills:** mutation/approval/persistence semantics, skill selection and MCP permission boundaries.
7. **Durability placement:** original `Agent::builder().durability(...)` versus runtime-owned store(s); how agent/run/runtime settings interact.
8. **Security enforcement:** exact policy DSL, trusted broker protocol, confinement capability matrix, fail-open/fail-closed semantics on unsupported platforms.
9. **Run API:** reattachment and result waiting details, error/cancel state contract, event replay guarantees.
10. **Workflow output binding:** how an `Agent` node's output becomes a typed state update, with minimal ceremony and no ambiguity.
11. **Workflow node trait:** erased heterogeneous nodes, state snapshot borrow/clone rules and clean Rust compiler errors.
12. **Workflow graph scheduling:** joins in loops, retries, skipped/cancelled branches, condition determinism and cycle budget enforcement.
13. **State schema evolution:** field/version migration, durable patch codecs, generated type names and typed-channel future.
14. **Reducers:** exact type-safe built-in enumeration protocol, parallel update ordering, reducer determinism/replay.
15. **Distributed task kernel:** durable fencing/leases, message delivery/recovery, ordering consistency and scheduling ownership.
16. **Messaging ACL language:** identity and tenant scopes, topic patterns, authorization audit and broker-to-runtime trust.
17. **Kubernetes deployment:** operator vs custom runtime classes, scheduling/identity/secret contracts, worker restart/recovery.
18. **Multi-tenant isolation:** model permissions, memory sharing, per-run state, tool credentials, filesystem/network boundary and policy propagation.

**Reasonable implementation defaults are allowed for narrow, reversible internals.** But do not claim an unresolved architectural feature is decided or overwrite a prior explicit user preference.

---

## 17. Review checklist for every substantive change

Before merging or reporting completion, answer:

### Developer experience

- Can a user still execute one agent through `runtime.run(&agent, input).await?` without unrelated setup?
- Is the new builder syntax readable without navigating trait internals?
- Did we avoid introducing a global switch when local explicit registration is sufficient?
- Does the public API describe what the application intends, not the implementation's storage/channel details?

### Architectural consistency

- Is `Agent` reusable and separate from per-run mutable state?
- Is `AgentRuntime` the execution owner, independent of UI or network transport?
- Is provider streaming internal and observer streaming optional?
- Does every tool ultimately use one invocation/validation pipeline?
- Are tool, toolset and catalog just registration/discovery organization layers?
- Does graph orchestration use the runtime and keep state coordinator authority distinct from message delivery?

### Correctness and recoverability

- Are IDs for logical runs, attempts and node activations distinct?
- Can stale/duplicate results be recognized and fenced where claimed?
- Is context compaction different from durable history and long-term memory?
- Are event delivery guarantees truthful, especially across disconnects?
- Are side effects idempotent or marked uncertain when outcome isn't known?

### Security

- Can an agent invoke a tool it didn't register? (Must be **no**.)
- Does lazy discovery bypass policy? (Must be **no**.)
- Does a toolset/catalog accidentally confer privileged capabilities? (Must be **no**.)
- Is claimed sandbox enforcement backed by an actual execution boundary?
- Can an agent spoof a sender identity in messaging? (Must be **no**.)
- Are prompt rules/skills kept separate from runtime resource authorization?

### Implementation quality

- Does the code compile, format, and pass applicable tests?
- Are tests deterministic and meaningful rather than merely asserting mock constructors?
- Were changes documented as `implemented`, `proposed`, or `open`?
- Did we avoid a large speculative refactor with no end-to-end execution slice?

---

## 18. Suggested terminal-agent working protocol

For each development session:

1. **Summarize the target:** Say which roadmap phase and public behavior you are implementing. Cite exact existing modules/files to change.
2. **Inspect the code:** Read relevant files and the current tests. Note any discrepancy with this specification.
3. **Plan one executable slice:** Specify observable success criteria and a minimal test strategy.
4. **Implement:** Keep public ergonomics consistent with decided patterns; avoid speculative scaffolding.
5. **Validate:** Run formatter, targeted/full tests, compiler checks and (if applicable) a runnable example.
6. **Report concretely:** Which files changed, which tests passed, what is unimplemented, and which design questions remain open.
7. **Update documentation/ADRs:** If a new decision materially changes a settled contract, surface it for approval before adopting it across the codebase.

### Example initial task to give the coding agent

> Read `TARU_LLM_ENGINEERING_SPEC.md`, inspect the actual Taru repository, and identify the current state of the provider API, OpenAI Responses adapter, and agent/runtime types. Do **not** begin a workspace-wide refactor. Implement the smallest complete vertical slice that makes `AgentRuntime::run(&agent, prompt).await?` work with a deterministic streaming fake provider and a well-framed real OpenAI SSE adapter, following the decided `Agent`/`AgentRuntime` boundaries. Include unit tests and a minimal example. Flag any unresolved trait-object or message-type choice before freezing it into the public API. Report exactly what compiles and what remains aspirational.

### Another task, after provider/runtime works

> Implement the first pass of `#[tool(description = "...")]` for ordinary async free functions. Preserve direct Rust calls, derive a typed JSON argument schema from the Rust signature, generate a registration/invocation adapter, and add validation tests. Then integrate explicit `.tool(my_tool, ToolDiscovery::Eager)` registration with the existing agent executor. Do not introduce manual JSON Schema files, a generic overloaded `.tool()` collection API, or a second tool execution path.

---

## 19. Final design synthesis

The architecture is meant to scale in capability without changing its center of gravity:

```text
Agent = reusable intelligent behavior and capability configuration
AgentRuntime = execution, lifecycle, scheduling and optional capabilities
Provider = typed, streaming model transport
Tool = callable operation with generated Rust-derived schema
ToolSet = logical group of arbitrary tools
ToolCatalog = lightweight Vec<ToolSet> with discovery descriptions
ToolDiscovery = Eager | Lazy, configured on each agent registration
Rules = prompt-level behavioral instructions
Policy = separately enforceable authority and resource constraints
Memory = long-term knowledge attachment, separate from history
Compaction = context budgeting, separate from durable state
Workflow<S> = reusable graph topology with a typed state schema
StateCoordinator = versioned, authorized, durable workflow state commits
Messaging = authenticated communication, not automatic state truth
TaskKernel = optional domain-scoped fencing/supersession/ordered publication
TrustedExecutor = optional actual OS-enforced execution confinement
Durability = recoverable run/workflow state and honest side-effect semantics
```

**What matters most:** A developer should be able to build a useful agent in a few lines of idiomatic Rust, and then deliberately opt into memory, tools, skills, MCP, durable runs, multi-agent messaging, graph workflows, or strong Linux isolation as the application actually requires them. Security-sensitive privileges must remain explicit; high-level conveniences must not make authority implicit.

**Do not build the entire north star at once. Build toward it without violating the boundaries that make it possible.**

---

## 20. Provenance and change control

This file consolidates prior Taru design discussions and the expanded **Taru Architecture & Design Review** PDF. It is designed as the **single comprehensive handoff document for a coding assistant**. It intentionally includes proposed code and known open questions rather than claiming every interface is settled or implemented.

If a future coding session produces a new decision:

1. Record its rationale and alternatives in a concise architecture decision record (ADR).
2. Update the corresponding section here or move the detailed material to repository docs while keeping this handoff accurate.
3. Mark the choice `DECIDED` only after explicit approval; otherwise retain `PROPOSED` or `OPEN`.
4. Maintain the exact constraints already decided unless the project owner explicitly revises them.

**Repository code and tests are authoritative for what actually exists. This specification is authoritative for the currently intended design direction.**
