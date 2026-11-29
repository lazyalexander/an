"""Reopen a handed-in report's execution after its disposable image tag moves."""
import json
from pathlib import Path
import subprocess
import tempfile
import uuid

from single_review_approval import compare_approvals
import stage_six_materials
from review_disclosure import exercise_disclosure
from parallel_reviews import parallel_reviews
from provenance_host import Host, content, endpoint, output, version


GUEST = """from pathlib import Path
import sys
files = [p for p in Path('/input').rglob('*') if p.is_file()]
assert len(files) == 1, files
lines = files[0].read_text().splitlines()
assert lines[-1] == 'Private internal note'
Path('/output/report.txt').write_text(lines[int(sys.argv[1])])
"""

NARROW_GUEST = """from pathlib import Path
root = Path('/input')
assert sorted(str(p.relative_to(root)) for p in root.rglob('*') if p.is_file()) == ['minutes/1.txt','minutes/2.txt']
texts = [(root/'minutes'/name).read_text() for name in ['1.txt','2.txt']]
assert texts == ['Opening confirmed','Room confirmed']
assert not list(Path('/work').iterdir())
assert not list(Path('/output').iterdir())
Path('/output/report.txt').write_text(texts[0])
"""



def exercise(host, repo, refs):
    tag = repo + ":latest"
    def image(*args):
        subprocess.run(["container", "image", *args], check=True, stdout=subprocess.DEVNULL, text=True)

    image("tag", "an-minutes-organize:provenance", tag)
    refs.append(tag)
    spool = host.call("register", tag)
    assert spool.split("@")[0].endswith(repo), spool
    refs.append(spool)
    selector = ["--harness", "headless", "--session", "editor"]
    workspace = host.call("workspace", "create", "--spool", spool, *selector)["workspace"]
    source = host.home / "minutes.txt"
    lines = ["Opening confirmed", "Room confirmed", "Time confirmed"]
    private = "Private internal note"
    source.write_text("\n".join([*lines, private]))
    other = host.home / "other.txt"
    other.write_text(stage_six_materials.fixture_text())
    host.begin(host.call("task", "new", *selector, "--input", source, "--input", other)["task"])
    mat = {"kind": "input", "name": source.name}
    host.provenance("admit-material", material=mat)
    host.provenance("commit", idempotency_key="register-minutes", versions=[
        version("minutes", [content(f"p{i}", line, source.read_bytes()) for i, line in enumerate([*lines, private])],
                file=source.name, material=mat)])
    prior = None
    instances = set()
    receipts = []
    for index, author in enumerate(["original-reviewer", "original-reviewer", "second-reviewer"]):
        name = f"review-{index}"
        node = {"id": name, "kind": "run", "spool": spool, "argv": ["python3", "-c", GUEST, str(index)],
                "inputs": {"minutes": {"input": source.name}}, "outputs": ["report.txt"]}
        if prior:
            node["follow_up"] = prior["id"]
        host.submit(name, [node])
        state = host.wait(name)
        run = state["evidence"]
        assert run["spool"] == spool and state["instance"] not in instances
        instances.add(state["instance"])
        if index == 0:
            work = run["work"]
        assert run["work"] == work
        material = output(name, state, "report.txt")
        host.provenance("admit-material", material=material)
        text = lines[index]
        host.provenance("commit", idempotency_key=name, reported_participant=author, versions=[
            version(name, [content("finding", text, text.encode(), endpoint("minutes", f"p{index}"))],
                    kind="report", file="report.txt", material=material)])
        block = endpoint(name, "finding")
        grant = host.provenance("grant", target=host.task, rights=[{"right":"submit_review","source":block}])
        receipt = host.provenance("submit-review", token=grant["token"], source=block, idempotency_key=name)
        assert receipt["attempt"] == run["run"]
        if prior:
            assert receipt["follow_up"] == prior["id"]
        receipts.append(receipt)
        projected = host.provenance("sources", **block)["blocks"][0]
        assert projected["reported_participant"] == author
        if index < 2:
            assert host.call("unload", "--task", host.task, "--instance", state["instance"])["status"] == "unloaded"
        if index == 0:
            prior = receipt
            image("delete", tag)
            image("tag", "an-minutes-format:confirmation", tag)
            replacement = host.call("register", tag)
            assert replacement.split("@")[-1] != spool.split("@")[-1]
            refs.append(replacement)
            wrong_image = {**node, "id": "wrong-image", "follow_up": prior["id"], "spool": replacement}
            host.call("graph", "--task", host.task, "submit",
                      body={"idempotency_key": "wrong-image", "base_revision": host.graph("state")["revision"],
                            "nodes": [wrong_image]}, denied="original read-only spool")

            invalid = {**node, "id":"wrong-input", "follow_up":prior["id"],
                       "inputs":{"minutes":{"input":other.name}}}
            host.submit("mismatched-material", [invalid])
            failed = host.graph("state")["activity"]["wrong-input"]
            assert failed["status"] == "failed" and "inputs differ" in failed["error"] and not failed.get("run")
    # Leave a warm ordinary instance that received the old note. The narrowed
    # review must get a new container even though this one is idle.
    selected = [endpoint("minutes", "p0"), endpoint("minutes", "p1")]
    block = endpoint("narrow-review", "finding")
    routes = [["block_input", ref, spool] for ref in selected]
    routes.extend([["preview", spool, "provenance"], ["submit_review", block, workspace]])
    policy = host.home / "review-policy.json"
    policy.write_text(json.dumps(routes))
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    narrow = {**node, "id":"narrow-review", "argv":["python3","-c",NARROW_GUEST],
              "review_blocks":{"minutes":selected}}
    denied = {**narrow, "id":"denied-block", "review_blocks":{"minutes":[selected[0],endpoint("minutes","p3")]}}
    host.submit("denied-block", [denied])
    failed = host.graph("state")["activity"]["denied-block"]
    assert failed["status"] == "failed" and "workspace flow" in failed["error"] and not failed.get("run"), failed
    host.submit("narrow-review",[narrow])
    state = host.wait("narrow-review")
    assert state["instance"] not in instances and state["bindings"]["minutes"]["blocks"] == selected
    mat = output("narrow-review", state, "report.txt")
    host.provenance("admit-material", material=mat)
    def report(src, relation):
        return version("narrow-review",[content("finding", lines[0], lines[0].encode(), src, relation)],
                       kind="report", file="report.txt", material=mat)
    host.provenance("commit", idempotency_key="outside", versions=[report(endpoint("minutes","p3"),"based_on")],
                    denied="Source was not bound")
    host.provenance("commit", idempotency_key="inside", versions=[report(selected[0],"quotes")])
    grant = host.provenance("grant",target=host.task,rights=[{"right":"submit_review","source":block}])
    last = host.provenance("submit-review",token=grant["token"],source=block,idempotency_key="narrow")
    assert last["follow_up"] == prior["id"]
    receipts.append(last)
    items = host.provenance("inbox")["items"]
    assert [item["text"] for item in items] == [*lines, lines[0]]
    assert [item["receipt"] for item in items] == receipts
    compare_approvals(host, workspace, narrow, selected[0], lines[0], policy, routes)
    exercise_disclosure(host, workspace, narrow, selected[0], private, policy)
    parallel_reviews(host, workspace, narrow, selected, lines, policy, routes)
    stage_six_materials.exercise(host, workspace, narrow, policy, routes, other)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    refs = []
    with tempfile.TemporaryDirectory(prefix="spool-follow-up-") as tmp:
        host = Host(Path(tmp))
        try:
            exercise(host, "an-follow-up-" + uuid.uuid4().hex, refs)
        finally:
            try:
                host.cleanup()
            finally:
                for ref in reversed(refs):
                    subprocess.run(["container","image","delete",ref],check=True)
    print("Verified pinned follow-ups, isolated two-block input, parallel isolated reviews, MCP replay and explicit retry after worker loss.")
