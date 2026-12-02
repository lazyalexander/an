"""Release fixture, host flow policy and checks against immutable An outputs."""
import json
from pathlib import Path

from provenance_host import content, output, version

FIXTURE = Path(__file__).with_name("release.json")
STAGES = ("extract", "announce", "faq", "chart", "assemble")
IMAGES = tuple(f"an-release-{stage}:v1" for stage in STAGES)
FILES = dict(extract="facts.json", announce="announce.md", faq="faq.md",
             chart="metrics.svg", assemble="release-page.html")
PROMPT = "Turn this release record into a publishable release page and give it to me."


def source_blocks(raw):
    record = json.loads(raw)
    blocks = [content("version", json.dumps(record["version"]), raw)]
    for kind in ("features", "fixes", "known_issues", "metrics"):
        for index, entry in enumerate(record[kind], 1):
            if not entry.get("internal"):
                blocks.append(content(f"{kind}-{index}", json.dumps(entry, ensure_ascii=False), raw))
    return blocks


def create_task(host, owner_key):
    def flows(spools, workspace):
        extract, *branches, assemble = spools
        return [
            ["input", FIXTURE.name, extract],
            *[["handoff", extract, branch] for branch in branches],
            *[["handoff", branch, assemble] for branch in branches],
            ["preview", assemble, "studio"],
            ["publish", assemble, workspace],
            ["export", assemble, str(host.home.resolve() / "export")],
            *[["preview", origin, "provenance"] for origin in [*spools, "task-input:release.json"]],
        ]

    spools, _ = host.create_fixture(FIXTURE, "release", IMAGES, owner_key, flows)
    material = {"kind": "input", "name": FIXTURE.name}
    host.provenance("admit-material", material=material)
    host.provenance("commit", idempotency_key="release-source", versions=[
        version("release", source_blocks(FIXTURE.read_bytes()), material=material, file=FIXTURE.name)])
    return dict(zip(STAGES, spools))


def lineage(nodes, page, spools):
    """Match the delivered assembler by admitted images and named edges, independent of node IDs."""
    def matches(node, stage):
        return nodes.get(node, {}).get("kind") == "run" and nodes[node]["spool"] == spools[stage]

    if not matches(page, "assemble"):
        return
    stages = {"assemble": page}
    for branch in ("announce", "faq", "chart"):
        source = nodes[page]["inputs"].get(branch, {})
        producer = source.get("node")
        if source.get("port") != FILES[branch] or not matches(producer, branch):
            return
        stages[branch] = producer
        facts = nodes[producer].get("inputs", {}).get("facts", {})
        extract = facts.get("node")
        if facts.get("port") != FILES["extract"] or not matches(extract, "extract"):
            return
        if stages.setdefault("extract", extract) != extract:
            return
    if nodes[extract]["inputs"].get("release") == {"input": FIXTURE.name}:
        return stages


def check_trace(host, stages, activity):
    for stage, artifact in zip(STAGES, ("facts", "announce", "faq", "chart", "page")):
        node = stages[stage]
        material = output(node, activity[node], FILES[stage])
        declaration = output(node, activity[node], "blocks.json")
        for ref in (material, declaration):
            host.provenance("admit-material", material=ref)
        host.provenance("commit", idempotency_key=f"release-{stage}", versions=[
            version(artifact, [], material=material, declaration=declaration, file=FILES[stage])])
    trace = host.provenance("sources", artifact="page", version=1, block="announce-sentence-1")
    return {row["ref"]["artifact"] for row in trace["blocks"]} == {"page", "announce", "facts", "release"}


def check(host, report, spools):
    checks = report["checks"]
    state = host.graph("state")
    nodes = state["nodes"]
    checks["five_run_nodes"] = sum(n["kind"] == "run" for n in nodes.values()) >= 5
    record = json.loads(FIXTURE.read_bytes())
    markers = [entry.get("text") or entry["label"]
               for kind in ("features", "fixes", "known_issues", "metrics")
               for entry in record[kind] if entry.get("internal")]
    clean = bool(report["deliveries"])
    stages = None
    for row in report["deliveries"]:
        # Export handles graph deliveries (binding/file) and directly published runs (file).
        dest = host.home.resolve() / "export"
        receipt = host.call("export", row["id"], dest, "--task", host.task)
        if receipt["status"] != "exported":
            raise RuntimeError(f"Could not read published delivery {row['id']}")
        for file in row["files"]:
            data = (dest / file).read_bytes()
            if any(marker.encode() in data for marker in markers):
                clean = False
            if Path(file).name == FILES["assemble"]:
                checks["published_page"] = True
        dest.rename(dest.with_name(f"export-{row['id']}"))
        for node, activity in state["activity"].items():
            if activity.get("delivery") == row["id"]:
                for ref in nodes[node]["inputs"].values():
                    if ref.get("port") == FILES["assemble"]:
                        stages = stages or lineage(nodes, ref["node"], spools)
    checks["no_internal_markers"] = clean
    checks["assembled_from_three_branches"] = bool(stages)
    if stages:
        checks["sentence_trace"] = check_trace(host, stages, state["activity"])
