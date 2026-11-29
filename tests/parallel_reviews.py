"""Parallel graph follow-ups and recovery through the public host interfaces."""

import base64
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import time

from mcp_client import Mcp
from provenance_host import ROOT, content, endpoint, output, version


PARALLEL_GUEST = """from pathlib import Path
import sys, time
files = [p for p in Path('/input').rglob('*') if p.is_file()]
assert files == [Path('/input/minutes/1.txt')]
assert files[0].read_text() == sys.argv[1]
assert not list(Path('/work').iterdir())
out = Path('/output')
assert not list(out.iterdir())
(out/'ready').touch()
deadline = time.monotonic() + 90
while not (out/'proceed').exists():
    if time.monotonic() >= deadline:
        raise TimeoutError('other reviewer did not start')
    time.sleep(0.1)
(out/'report.txt').write_text(files[0].read_text())
"""


def read_record(host, kind, record_id):
    registry = Path(host.env["AN_HOME"]) / "registry.sqlite3"
    with sqlite3.connect(registry.as_uri() + "?mode=ro", uri=True) as db:
        (body,) = db.execute(
            "SELECT body FROM objects WHERE kind=? AND id=?", (kind, record_id)
        ).fetchone()
    return json.loads(body)


def recover_worker(host, node, run):
    pid = read_record(host, "run", run)["worker_pid"]
    cmd = subprocess.check_output(
        ["ps", "-ww", "-p", str(pid), "-o", "command="], text=True
    ).strip()
    invocation, descriptor = cmd.rsplit(" ", 1)
    if (
        invocation != f"{ROOT}/target/debug/an _worker {run}"
        or not descriptor.isdecimal()
    ):
        raise RuntimeError("unexpected worker identity")
    os.kill(pid, signal.SIGKILL)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        state = host.graph("state")["activity"][node]
        assert state["id"] == run
        if state["status"] == "unknown":
            break
        time.sleep(0.2)
    else:
        raise TimeoutError("lost worker did not become unknown")
    graph = host.graph("state")
    host.call(
        "graph",
        "--task",
        host.task,
        "submit",
        denied="Expected settled failed attempt",
        body={
            "nodes": [],
            "retry": [node],
            "base_revision": graph["revision"],
            "idempotency_key": "premature",
        },
    )
    assert host.call("cancel", "--task", host.task, run)["status"] == "cancelled"
    assert host.graph("state")["activity"][node]["status"] == "cancelled"
    host.submit("explicit-retry", [], retry=[node])


def parallel_reviews(host, workspace, template, refs, lines, policy, routes):
    nodes = []
    for index, ref in enumerate(refs):
        name = f"parallel-{index}"
        nodes.append(
            {
                **template,
                "id": name,
                "review_blocks": {"minutes": [ref]},
                "argv": ["python3", "-c", PARALLEL_GUEST, lines[index]],
            }
        )
        routes.append(["submit_review", endpoint(name, "finding"), workspace])
    recovery = {**nodes[1], "id": "recovery-review"}
    routes.append(["submit_review", endpoint(recovery["id"], "finding"), workspace])
    policy.write_text(json.dumps(routes))
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    host.submit("parallel", nodes)
    ready = wait_ready(host, nodes)
    assert len({directory for _, directory in ready}) == len(nodes)
    for _, directory in ready:
        release(directory)

    completed = []
    for index, node in enumerate(nodes):
        name = node["id"]
        state = host.wait(name)
        assert state["evidence"]["run"] == ready[index][0]
        report = state["outputs"]["report.txt"]
        assert report["run"] == ready[index][0]
        files = read_record(host, "revision", report["revision"])
        assert set(files) == {"report.txt"}
        assert (
            base64.b64decode(files["report.txt"], validate=True)
            == lines[index].encode()
        )
        completed.append(
            record_review(
                host, name, state, refs[index], lines[index], template["follow_up"]
            )
        )

    right = dict(
        right="provide_review",
        node=recovery["id"],
        follow_up=recovery["follow_up"],
        review_blocks=recovery["review_blocks"],
        preapprove=dict(
            spool=recovery["spool"],
            argv=recovery["argv"],
            port="report.txt",
            source=endpoint(recovery["id"], "finding"),
        ),
    )
    recovery["review_grant"] = host.provenance(
        "grant", target=host.task, rights=[right]
    )["grant"]
    host.submit("worker-loss", [recovery])
    ((previous, directory),) = wait_ready(host, [recovery])
    name = recovery["id"]
    recover_worker(host, name, previous)
    queued = host.graph("state")["activity"][name]
    assert queued["status"] == "permission_required" and not queued.get("run"), queued
    request = queued["requests"]["minutes"]
    original = read_record(host, "run", previous)["review_provision"]["approval"]
    assert read_record(host, "request", request)["disclosure"] == {
        "retry_attempt": queued["id"],
        "previous_approval": original,
    }
    host.approve(request)
    ((replacement, fresh_directory),) = wait_ready(host, [recovery])
    assert previous != replacement and directory != fresh_directory
    proof = read_record(host, "run", replacement)["review_provision"]
    assert proof["retry_approvals"] == [request] and "approval" not in proof
    release(fresh_directory)
    state = host.wait(name)
    assert state["evidence"]["run"] == replacement
    completed.append(
        record_review(host, name, state, refs[1], lines[1], template["follow_up"])
    )
    revocation_cases(host, workspace, nodes[0], refs[0], lines[0], policy, routes)
    inbox = [item["receipt"] for item in host.provenance("inbox")["items"]]
    assert all(inbox.count(receipt) == 1 for receipt in completed)
    assert host.call("status", "--task", host.task, previous)["status"] == "cancelled"


def revocation_cases(host, workspace, template, ref, text, policy, routes):
    nodes = [
        {**template, "id": "revoke-" + phase} for phase in ("before", "during", "after")
    ]
    routes.extend(
        ["submit_review", endpoint(n["id"], "finding"), workspace] for n in nodes
    )
    policy.write_text(json.dumps(routes))
    host.call("workspace", "policy", "set", workspace, "--file", policy)
    config = Path(host.env["AN_HOME"]) / "config.json"
    settings = json.loads(config.read_text()) if config.exists() else {}
    config.write_text(json.dumps({**settings, "max_concurrent_runs": 1}))
    for node in nodes:
        right = {
            "right": "provide_review",
            "node": node["id"],
            "preapprove": {
                "argv": node["argv"],
                "spool": node["spool"],
                "port": "report.txt",
                "source": endpoint(node["id"], "finding"),
            },
            "follow_up": node["follow_up"],
            "review_blocks": node["review_blocks"],
        }
        node["review_grant"] = host.provenance(
            "grant", target=host.task, rights=[right]
        )["grant"]
    before, during, after = nodes
    host.submit("during", [during])
    ((attempt, directory),) = wait_ready(host, [during])
    host.submit("before", [before])
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        state = host.graph("state")["activity"][before["id"]]
        for request in host.graph("requests"):
            host.approve(request["id"])
        if (
            state.get("run")
            and host.call("status", "--task", host.task, state["run"])
            .get("waiting", {})
            .get("reason")
            == "execution_capacity"
        ):
            break
        time.sleep(0.2)
    else:
        raise TimeoutError("queued review")
    for node in (before, during):
        host.provenance("revoke", grant=node["review_grant"])
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        failed = host.graph("state")["activity"][before["id"]]
        if failed["status"] == "failed":
            break
        time.sleep(0.2)
    assert "Inactive delegation" in failed["error"]
    assert "review_provision" not in read_record(host, "run", failed["id"])
    assert read_record(host, "instance", failed["instance"])["status"] == "unloaded"
    registry = Path(host.env["AN_HOME"]) / "registry.sqlite3"
    with sqlite3.connect(registry.as_uri() + "?mode=ro", uri=True) as db:
        tickets = dict(db.execute("SELECT run, admitted FROM execution_queue"))
    assert tickets.get(attempt) == 1 and failed["id"] not in tickets
    release(directory)
    done = host.wait(during["id"])
    provision = read_record(host, "run", attempt)["review_provision"]
    assert provision["status"] == "provided" and provision["inputs"]["minutes"][
        "blocks"
    ] == [ref]
    revoked_at = read_record(host, "provenance_grant", during["review_grant"])[
        "revoked_at"
    ]
    assert isinstance(revoked_at, float) and provision["provided_at"] <= revoked_at
    block = register_report(host, during["id"], done, ref, text)
    host.provenance(
        "grant",
        target=host.task,
        rights=[{"right": "submit_review", "source": block}],
        denied="Inactive delegation",
    )
    host.submit("after", [after])
    ((_, directory),) = wait_ready(host, [after])
    release(directory)
    state = host.wait(after["id"])
    block = register_report(host, after["id"], state, ref, text)
    grant = host.provenance(
        "grant", target=host.task, rights=[{"right": "submit_review", "source": block}]
    )
    receipt = hand_in(host, grant["token"], after["id"], block)
    assert receipt["review_grant"] == after["review_grant"]
    host.provenance("revoke", grant=after["review_grant"])
    host.provenance(
        "submit-review",
        token=grant["token"],
        source=block,
        idempotency_key=after["id"],
        denied="Inactive delegation",
    )
    receipts = [i["receipt"] for i in host.provenance("inbox")["items"]]
    assert receipts.count(receipt) == 1
    assert not any(r["attempt"] in (attempt, failed["id"]) for r in receipts)


def wait_ready(host, nodes):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        activity = host.graph("state")["activity"]
        for request in host.graph("requests"):
            host.approve(request["id"])
        ready = []
        for node in nodes:
            state = activity[node["id"]]
            assert state["status"] != "failed", state
            if state.get("instance"):
                directory = (
                    Path(host.env["AN_HOME"])
                    / "instances"
                    / state["instance"]
                    / "data/output"
                )
                if (directory / "ready").is_file():
                    ready.append((state["id"], directory))
        if len(ready) == len(nodes):
            return ready
        time.sleep(0.2)
    raise TimeoutError([node["id"] for node in nodes])


def release(directory):
    with (directory / "proceed").open("xb"):
        pass


def hand_in(host, token, name, block):
    client = Mcp(
        {
            "command": str(ROOT / "target/debug/an"),
            "args": ["mcp", "--task", host.task],
            "env": {
                **host.env,
                "AN_TURN": "",
                "AN_AGENT_TOKEN": "",
                "AN_PROVENANCE_TOKEN": token,
            },
        }
    )
    try:
        return client.tool(
            "an_provenance",
            {
                "action": "submit-review",
                "payload": {"source": block, "idempotency_key": name},
            },
        )
    finally:
        client.close()


def register_report(host, name, state, ref, text):
    material = output(name, state, "report.txt")
    host.provenance("admit-material", material=material)
    host.provenance(
        "commit",
        idempotency_key=name,
        reported_participant=name,
        versions=[
            version(
                name,
                [content("finding", text, text.encode(), ref)],
                kind="report",
                file="report.txt",
                material=material,
            )
        ],
    )
    return endpoint(name, "finding")


def record_review(host, name, state, ref, text, original):
    block = register_report(host, name, state, ref, text)
    grant = host.provenance(
        "grant",
        target=host.task,
        rights=[{"right": "submit_review", "source": block}],
    )

    receipt = hand_in(host, grant["token"], name, block)
    assert hand_in(host, grant["token"], name, block) == receipt
    assert receipt["attempt"] == state["evidence"]["run"]
    assert receipt["follow_up"] == original
    assert [i["receipt"] for i in host.provenance("inbox")["items"]].count(receipt) == 1
    assert (
        host.provenance("sources", **block)["blocks"][0]["reported_participant"] == name
    )
    return receipt
