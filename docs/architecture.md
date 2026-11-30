# Architecture

An manages the flow of artifacts through a workspace. The harness agent plans work and reviews its results. An schedules isolated spools on Apple Container, checks each protected transfer, and records the versions consumed and produced. A person can inspect the resulting delivery, make a decision in Studio or the CLI, and resume from the published version in a later task.

## Artifact flow designs (中文)

1. [Decision provenance and downstream effects](artifact-flow.zh-CN.md)
2. [Artifact versions and cross-document block references](artifact-revisions.zh-CN.md)
3. [Human, agent and An responsibilities](decision-authority.zh-CN.md)
4. [Workspace, session, task and turn](workspace-lifecycle.zh-CN.md)
5. [Spool, instance, container and run](spool-execution.zh-CN.md)
6. [Identity, authorization and delegation](material-permissions.zh-CN.md)
7. [How agents access An](agent-access.zh-CN.md)
8. [Natural interaction and the role of models](natural-interaction.zh-CN.md)

The [container engine design (中文)](container-engine.zh-CN.md) describes the execution boundary, recovery rules and headless acceptance checks.

## Implementation order

The [backend roadmap](backend-roadmap.zh-CN.md) owns the development sequence. The [capability inventory](../capabilities.toml) records supported scope, gaps, executable checks and a link to the latest baseline report. Reports under docs/baselines retain the results for each tested revision. The eight designs above explain the contracts.

The earlier Studio-centered proposal remains in [repository history](https://github.com/lazyalexander/an/blob/d7572d2/docs/architecture.md). The [Studio protocol](graph-studio.md) documents the existing integration. Domain workflows and their rendering choices belong in the example spools.

## Backend change guide

| When changing | Start here | Contract to preserve |
| --- | --- | --- |
| Workspace binding, task lifetime or primary inbox | [Workspace modules](../src/workspace.rs) | Inbox entries refer to frozen blocks and survive producer closure. |
| A provenance command | [Operation policy](../src/provenance/operation.rs) and [dispatch](../src/provenance/mod.rs) | Declare MCP availability explicitly. Authorization still checks the caller and scope. |
| A decision, correction or notification | [Decision modules](../src/provenance/decisions/mod.rs) | Keep decision receipts and notification attempts independently identifiable. |
| Revision collection | [Retention queries](../src/provenance/retention.rs) and [collector](../src/store/gc.rs) | Keep reachable material and evidence, including evidence visible through active grants. |
| A graph node kind | [Admission](../src/graph/admission.rs) and [scheduler](../src/graph/scheduler.rs) | Validate before recording the graph revision. Commit permission consumption together with its result. |
| Instance/run lifecycle or worker settlement | [Record adapters](../src/instances/records.rs), [lifecycle](../src/instances/lifecycle.rs) and [worker](../src/instances/worker.rs) | Preserve JSON extensions, lock/transaction order, and capacity until termination is confirmed. A failed local restoration still requires cleanup. |

Run the architecture test after changing module boundaries. Its [TOML contract](../architecture.toml) covers the domain dependencies, CLI and MCP entry points, inbox storage access, the grant record adapter for authentication and snapshot delegation, and the collector boundary.

## Executable governance

The [phased Rust refactoring record (中文)](rust-refactoring.zh-CN.md) tracks the current governance work and its acceptance boundary.

The architecture checker rejects unknown/missing fields, invalid types, duplicate entries, missing or escaping paths, and inconsistent adapter references before checking source boundaries. Its own positive and negative cases run through `cargo test --test architecture`. Domain dependency isolation uses a real Cargo compilation; the facade, SQL table, grant-storage and include checks remain conservative text checks. They are not complete Rust name resolution or SQL analysis, and new governed callers must be registered in `architecture.toml`.

Production SQLite connections must go through `store::connect`. `Cargo.toml` denies Clippy's `disallowed_methods`, while `clippy.toml` lists all connection constructors audited against rusqlite 0.36, including raw-handle constructors. The factory has a function-local expectation; isolated test modules have explicit exceptions. Audit this list and `tests/fixtures/sqlite-constructors.rs` whenever rusqlite changes. This does not restrict all SQL access or replace transaction/authorization checks.

`python3 tests/acceptance.py --check clippy` runs repository Clippy and compiles constructor fixtures to demonstrate rejection (including an imported alias) and legitimate factory/test exceptions. Plain `cargo clippy --offline --all-targets -- -D warnings` enforces the production policy but does not exercise the fixtures. The new checks use the existing local acceptance path; no remote CI is configured.

## Backend entry points

CLI parsing and dispatch live in [cli.rs](../src/cli.rs). Permission flags are translated by [the permission CLI](../src/permission/cli.rs), while the permission module owns authorization, locking, policy reads and transactions. MCP tool invocation lives in [the gateway](../src/mcp.rs), with downstream server registration and listing in [server.rs](../src/mcp/server.rs).

[Layout parsing](../src/runtime/layout.rs) returns admission metadata and captured code separately. The [registration workflow](../src/runtime.rs) waits for export completion and cleans up its probe before committing the code revision and admission.
