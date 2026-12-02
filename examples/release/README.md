# Release pack

A fresh agent receives a private release record for Mossfolio, a fictional field notebook. An gives only the extractor access to the record. Three independent runs turn its public facts into announcement prose, a FAQ and a before/after chart. The assembler combines all three into a standalone HTML page. A person reviews the page in the assembler’s confirmation panel before publication. In the automated trial the host plays that role and approves publication only for the confirmed revision.

```mermaid
flowchart LR
    R[release.json] --> E[extract]
    E --> A[announce]
    E --> F[faq]
    E --> C[chart]
    A --> P[assemble]
    F --> P
    C --> P
    P --> H[confirm-release]
    P --> D[delivery]
    H -->|confirmed| D
```

The assembler names its three required input ports in `assemble/spool.yaml`. For graph run IDs named after their stages, its `an_graph_submit` node uses this mapping. Each key becomes a directory under `/input`.

```json
{"inputs": {
  "announce": {"node": "announce", "port": "announce.md"},
  "faq": {"node": "faq", "port": "faq.md"},
  "chart": {"node": "chart", "port": "metrics.svg"}
}}
```

For every run, declare the primary output and `blocks.json` and pass `--provenance`. The host registers the public source entries as original blocks of `release` v1. After delivery it admits each completed run’s file and block declarations, then queries the first announcement sentence in `page` v1 back through `announce` and `facts` to `release`. Only the HTML file needs to be bound to the panel and delivery.

Build from the repository root with Apple Container running. The real trial also needs a configured Codex CLI.

```sh
cargo build --locked
container build --tag an-release-extract:v1 examples/release/extract
container build --tag an-release-announce:v1 examples/release/announce
container build --tag an-release-faq:v1 examples/release/faq
container build --tag an-release-chart:v1 examples/release/chart
container build --tag an-release-assemble:v1 examples/release/assemble
python3 tests/agent_trial.py --case release
```

Run `python3 tests/test_release_spools.py` to exercise the same guest commands locally. They accept `AN_INPUT_DIR` and `AN_OUTPUT_DIR` for the two mounted directories.
