"""Reopen a handed-in report's execution after its disposable image tag moves."""
from pathlib import Path
import subprocess
import tempfile
import uuid

from provenance_host import Host, content, endpoint, output, version


GUEST = """from pathlib import Path
import sys
files = [p for p in Path('/input').rglob('*') if p.is_file()]
assert len(files) == 1, files
lines = files[0].read_text().splitlines()
Path('/output/report.txt').write_text(lines[int(sys.argv[1])])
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
    host.call("workspace", "create", "--spool", spool, *selector)
    source = host.home / "minutes.txt"
    lines = ["Opening confirmed", "Room confirmed", "Time confirmed"]
    source.write_text("\n".join(lines))
    other = host.home / "other.txt"
    other.write_text("Not part of the review")
    host.begin(host.call("task", "new", *selector, "--input", source, "--input", other)["task"])
    mat = {"kind": "input", "name": source.name}
    host.provenance("admit-material", material=mat)
    host.provenance("commit", idempotency_key="register-minutes", versions=[
        version("minutes", [content(f"p{i}", line, source.read_bytes()) for i, line in enumerate(lines)],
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
    items = host.provenance("inbox")["items"]
    assert [item["text"] for item in items] == lines
    assert [item["receipt"] for item in items] == receipts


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
    print("Verified two follow-ups after unload and retag, with stable report lineage.")
