<p align="center"><img src="assets/icon.png" alt="An" width="96"></p>

# An

English · [简体中文](README.zh-CN.md)

**An is the layer between an agent and the programs it needs to run.** The agent tells An what to do through a task-scoped MCP gateway. An turns those instructions into a graph of programs, runs each one in an isolated, digest-pinned spool image, passes outputs along the edges, and hands the final result back to the agent.

```
agent ──MCP──▶ An ──▶ spool A ──▶ spool B ──▶ result ──▶ agent
                       └──────▶ spool C ──┘
```

Because every step goes through An, it can also check permissions before each run, let people or delegated agents make decisions at gated steps, and record which versions each run received and produced. Later, a reviewer can follow a sentence in the final result back to the decision and inputs behind it. Spool authors define how their programs process documents and how output blocks cite sources. Spools run on Apple Container.

## Quick start

```sh
cargo build --locked                  # CLI and stdio MCP gateway (target/debug/an)
python3 tests/acceptance.py           # quick checks: cargo test, no containers
```

To run the headless minutes example end to end (requires [Apple Container](https://github.com/apple/container)):

```sh
container build --tag an-minutes-organize:provenance examples/minutes/organize
container build --tag an-minutes-format:confirmation examples/minutes/format
python3 examples/minutes/provenance.py
```

`python3 tests/acceptance.py --list` shows every registered check; use `cargo build --release --locked` for an installable binary.


The [headless minutes example](examples/minutes/provenance.py) follows one decision through an announcement, an action list and a later revision. The [Markdown review example](docs/graph-studio.md) shows how Studio presents a choice and lets a person retrieve the revised file and its patch.

Pressure drawing, CAD, image providers and the visual composition benchmark live on the [visual experiment branch](https://github.com/lazyalexander/an/tree/experiment/visual-studio). Published files can still be opened, exported or used as the original input of a new task on `dev`. Run unfinished visual workflows on the experiment branch.

The fixed-operation Markdown example sends two drafts to a separate MCP review application. The graph waits for a browser selection and the same read-only spool produces the final draft. [Run the example](docs/spool-images.md#fixed-headless-operations-in-anspoolv3)

[Architecture](docs/architecture.md) · [Spool image format](docs/spool-images.md) · [Workspace bindings](docs/workspaces.md) · [Permissions](docs/permissions.md) · [Incremental tasks and Studio](docs/graph-studio.md) · [Configuration](docs/configuration.md)

[Backend roadmap](docs/backend-roadmap.zh-CN.md) · [Capability inventory](capabilities.toml)

[Acceptance runner](docs/acceptance.zh-CN.md)
