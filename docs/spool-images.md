# Spool image requirements

An v0.3 uses `/bin/sleep infinity` as the idle process for explicitly loaded instances. The image must supply this executable and support that argument. Registration tests the pinned image in a disposable, network-isolated container with a read-only root filesystem. A failed readiness check prevents registration.

Each guest command ends at a VM stop boundary. An confirms the container has stopped and restarts its idle process before publishing results or accepting another command. The instance ID and mounted data persist across commands; guest processes and in-memory services end at the boundary. This adds a container stop/start to each command.

The proposed contract for reusing an admitted spool across runs and following up after an instance is reclaimed is in [Spool, instance, container and run (中文)](spool-execution.zh-CN.md).

## spool/v2 image admission

Ship the domain instructions as a nonblank, regular UTF-8 file at `/spool/SKILL.md` (maximum 256 KiB). Put at least one nonempty regular file under the real directory `/spool/code/`. Programs and dependencies may use any language. Describe commands, inputs and declared outputs in the skill. A writable task may copy the generator into `/work`; the packaged baseline is read-only.

Registration checks the native linux/arm64 variant in an isolated disposable container, then streams the stopped filesystem export on the host. The admission record pins the image digest, platform variant digest, contract version and skill digest. Re-register legacy images before loading or dispatching new commands. Task state lists authorized image admission summaries, and the task-scoped MCP tool `an_skill(spool)` reads the admitted instructions before load. A successful admission describes structure and runtime compatibility; domain acceptance belongs to the spool author and agent.

Probe and task containers explicitly select the admitted platform. Unload and reload instances created before platform pinning. Export paths may use up to 4096 bytes each. The scanner accepts up to 16,384 entries under /spool, including the directory itself, with a combined path budget of 4 MiB.

### Interface manifest

Package a regular UTF-8 file at `/spool/spool.yaml`. Run `an check spool.yaml` before building. Build the native CLI with `cargo build --release --locked`. The check prints the spool name on success and reports invalid fields or YAML syntax on stderr.

```yaml
schema: an.spool/v1
name: document-renderer
summary: Render a Markdown document as a PDF.
inputs:
  - name: source
    description: Source document
    media_types: [text/markdown]
    required: true
outputs:
  - name: document
    description: Rendered document
    media_types: [application/pdf]
```

All shown keys are required. Either port list may be empty. Names start with a lowercase ASCII letter and contain up to 64 lowercase letters, digits or hyphens. Port names must be unique within each direction. Supply nonblank descriptions and a nonempty list of distinct concrete media types without parameters. These declarations help the agent choose a spool. Runtime authorization continues to use workspace and harness policies.

An reads one YAML document, at most 64 KiB, with at most 16 nested collections and 4096 nodes. Duplicate and unknown keys, anchors, aliases, merge keys and explicit tags are rejected. Registration checks the actual image export and binds the manifest digest to the admitted image and platform variant. Existing spool/v1 admissions need re-registration. Rebuild images missing the manifest before registering their new digest. Task state exposes the name and summary; an_skill returns the full admitted interface.

### Declaring panels with an.spool/v2

Use the v1 interface fields and add a `panels` map (which can be empty). Each entry declares a title, kind, required binding names and optionally an `optional` list of additional binding names. These are the panel's artifact slots, independent of guest command ports. An optional `html` path refers to a self-contained regular UTF-8 document under `spool/code/panels/` in the image. The file must fit the admitted code snapshot (1 MiB per file, 8 MiB in total). Existing v1 manifests remain supported.

```yaml
panels:
  timing:
    title: Rotation period in seconds
    kind: surface
    bindings: []
    decision: {type: adjust, field: seconds, value_type: integer, options: [1, 2, 3, 4, 5], default: 3}
```

| Decision | Required response |
| --- | --- |
| `choose`, `compare` | `choice` names one of at least two required artifact bindings |
| `point` | Normalized `x` and `y` on a bound artifact |
| `region` | Normalized `x`, `y`, `width`, `height` on a bound artifact |
| `adjust` | The named `field` of `value_type` (integer, number or string), optionally constrained by `options` and initialized with `default` |
| `confirm` | Boolean `confirmed` |

Use `decision.extra` to add required text or coordinate fields. Every surface, including a custom HTML one, requires a decision. A delivery panel declares `kind: delivery` and only presents the bound published files. The [Markdown review manifest](../examples/markdown_review/spool/spool.yaml) declares a choice between two frozen suggestions.

### Fixed headless operations in an.spool/v3

A v3 image packages a name, summary and a nonempty operations map. Each operation declares its summary, an executable under /spool/code, an ordered list of parameters, named inputs, public output filenames and audit filenames. Registration checks the executable in the pinned image export. All parent directories must be real directories. Load a v3 spool read-only.

Use an_catalog or an_skill to discover the admitted interface. Submit an operation name, named parameters and a selection of declared output filenames. Each parameter supplies one positional argument from the declared choices. The same resolution runs at graph admission and instance submission. The CLI accepts `an run --task TASK --instance INSTANCE --operation OP --parameters '{"ending":"lf"}' --inputs INPUT_MAP --output revised.md`. Legacy v1/v2 images keep their existing argv interface.

Public outputs and audit files are regular files directly under /output. The operation must produce every selected output and every declared audit file. Both consume the existing output budget. Only selected public outputs enter the private candidate, MCP transfer and graph ports. To inspect a declared audit file set, request graph evidence with type `audit` under the existing preview permission. Other scratch files are cleared before the next run.

The [fixed Markdown manifest](../examples/markdown_review/fixed/spool.yaml) declares prepare and finalize. Its [review application](../examples/markdown_review/review_app.py) runs outside the spool and exposes a local GUI through a task-granted MCP artifact tool. The agent sends the private candidate run as an_source and the waiting attempt ID as an_graph_attempt. An checks both before opening the tool and before importing its answer. An imports the selected answer as an immutable artifact. Declare an `mcp_result` node with the granted `tool`, a single candidate input from a single-output run and the output `result`. Submit `mcp_results: [{"node":"review-0","attempt":"...","artifact":"artifact-..."}]` against the current graph revision to complete the waiting node. An verifies the waiting attempt, producing run, task and current tool grant. A later run consumes `{"node":"review-0","port":"result"}` through the ordinary DAG. Re-review appends new nodes.

Build and exercise this workflow from the repository root. The acceptance fixture uses its own temporary task and registry and grants its test transfers. The Python interpreter needs the MCP SDK. Automated review uses Chrome and playwright-core (optionally set PLAYWRIGHT_CORE to the module path). Use --interactive to choose both drafts yourself.

```sh
cargo build --locked
container build -t an-markdown-review:fixed-v3 examples/markdown_review/fixed
python3 tests/fixed_review.py
```
