# Taru — Coding Agent Instructions

**Read [`TARU_LLM_ENGINEERING_SPEC.md`](./TARU_LLM_ENGINEERING_SPEC.md) in full before modifying architecture or implementing new APIs.** It contains the current agreed design, proposed developer-facing Rust APIs, implementation roadmap, security invariants, and explicitly unresolved choices.

## Operating rules

1. Inspect the actual Cargo workspace, source, examples and tests before editing. The spec contains intended APIs; not all code exists or compiles yet.
2. Work in small, tested vertical slices. Never scaffold the whole future framework in one pass.
3. Preserve the settled contracts: `Agent` is reusable configuration; `AgentRuntime` owns execution; provider streaming is internal; tools use `#[tool]`; explicit `.tool`, `.tool_set`, `.tool_catalog` registration; only `ToolDiscovery::{Eager, Lazy}`; `ToolSet` is a logical group; `ToolCatalog` holds a `Vec<ToolSet>`.
4. Keep the minimal developer API simple: `runtime.run(&agent, input).await?`.
5. Keep security claims honest. Tool registration, prompts, labels, or advisory path checks do not sandbox arbitrary Rust code. Do not silently expand authority.
6. Ask before committing an architectural choice marked **OPEN** in the engineering spec. Present tradeoffs rather than assuming a plausible API example is final.
7. Run formatter, compiler checks, and relevant tests; report what changed, what passed, and what remains aspirational.
8. No Python dependency for Taru's first-party SDK/runtime. Keep code Rust-native.

**North star:** Minimal ceremony. Explicit authority. Strong correctness guarantees.
