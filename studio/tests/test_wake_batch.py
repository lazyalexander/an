"""Replay real graph traces against the pre-switch runner and the controller batch."""
import json
import sqlite3
import subprocess
import sys

import pytest

from fixtures.runner_step4 import wake_events
from test_runner import BINARY, ROOT, Mcp, host, make_runner, rotate_policy, task, until  # noqa: F401


def cli(command, body=None):
    return json.loads(subprocess.check_output(
        [BINARY, *command], input=json.dumps(body or {}), text=True))


def draft(previous, revision, key, **kwargs):
    return dict(base_revision=revision, previous_plan_revision=previous, idempotency_key=key,
                steps=[], routes=[{"operation": "publish", "origin": "task-input:note.txt",
                                   "source": {"input": "note.txt"}, "destination": "t"}],
                nodes=[{"id": "note" + str(previous), "kind": "delivery",
                        "inputs": {"note": {"input": "note.txt"}}, "outputs": []}], **kwargs)


def review(plan, action, key):
    target = {k: plan[k] for k in ("plan_id", "plan_revision", "digest")}
    return cli(["plan", "review", "--task", "t"],
               dict(target, action=action, feedback="revise", idempotency_key=key))


def compare(read, after=0):
    state = read("state", after=after)
    expected = wake_events(state["events"], state.get("plan") or {}, state["plan_review_required"])
    batch = read("wake-batch", after=after)
    assert batch["tip"] == state["cursor"]
    assert batch["authority"] == state["authority"]
    assert batch["stop_cursor"] == state["stop_cursor"]
    if state.get("control") == "paused" and expected:
        assert batch["safe_cursor"] == expected[0]["cursor"] - 1
        expected = []
    else:
        assert batch["safe_cursor"] == state["cursor"]
    assert [item["event"] for item in batch["items"]] == expected
    reasons = {"instruction": "instruction_received", "done": "completed"}
    assert [item["reason"] for item in batch["items"]] == [
        reasons.get(e["kind"], e["kind"]) for e in expected]
    return [e["kind"] for e in expected]


def test_step4_runner_and_batch_on_review_trace(task):
    cli(["plan", "enable", "--task", "t"])
    agent = Mcp(make_runner(task).mcp["t"]["an"])
    try:
        host("instruct", revision=0, text="one")
        second = host("instruct", revision=0, text="two")["cursor"]
        assert compare(host) == ["instruction", "instruction"]
        agent.tool("an_plan_propose", draft(0, 0, "inferred"))
        assert compare(host) == ["instruction", "instruction"]
        plan = agent.tool("an_plan_propose", draft(1, 0, "explicit", instruction_cursor=second))
        assert compare(host) == []
        review(plan, "changes_requested", "feedback")
        assert compare(host) == ["review_feedback"]
        plan = agent.tool("an_plan_propose", draft(2, 0, "replacement"))
        review(plan, "run", "approve")
        assert compare(host) == ["plan_approved"]
        agent.tool("an_plan_propose", draft(3, 0, "reproposed"))
        assert compare(host) == []
    finally:
        agent.close()


@pytest.mark.parametrize("damage", ["missing", "mismatched"])
def test_approval_requires_matching_plan_state(task, damage):
    cli(["plan", "enable", "--task", "t"])
    agent = Mcp(make_runner(task).mcp["t"]["an"])
    try:
        plan = agent.tool("an_plan_propose", draft(0, 0, "draft"))
        review(plan, "run", "approve")
        assert [i["reason"] for i in host("wake-batch")["items"]] == ["plan_approved"]
        with sqlite3.connect(task / "registry.sqlite3") as db:
            if damage == "missing":
                db.execute("DELETE FROM objects WHERE kind='plan_state'")
            else:
                db.execute("""UPDATE objects SET body=json_set(body,'$.status','graph_changed')
                              WHERE kind='plan_state'""")
        with pytest.raises(subprocess.CalledProcessError) as error:
            host("wake-batch", after=plan["cursor"])
        assert "Inconsistent registry" in error.value.stderr
        with pytest.raises(RuntimeError, match="Inconsistent registry"):
            agent.tool("an_graph_wait", {"after": plan["cursor"], "timeout_seconds": 0})
    finally:
        agent.close()


def test_step4_runner_and_batch_on_delivery_and_rotation_trace(task):
    first = host("instruct", revision=0, text="publish")["cursor"]
    host("submit", base_revision=0, instruction_cursor=first, idempotency_key="submit",
         nodes=draft(0, 0, "draft")["nodes"])
    pending, = host("requests")
    cli(["permission", "decide", "--task", "t", "--request-id", pending["id"], "--decision", "once"])
    host("instruct", revision=1, text="follow up")
    assert compare(host) == ["done", "instruction"]
    delivery = host("wake-batch")["items"][0]["event"]["cursor"]
    host("say", purpose="result", delivery_cursor=delivery, text="published", idempotency_key="reported")
    assert compare(host) == ["instruction"]
    host("control", action="pause")
    assert compare(host) == []
    host("control", action="resume")
    assert compare(host) == ["instruction", "resumed"]
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    try:
        launched = host("wake-batch")
        runner.poll("t")
        assert runner.status("t")["state"] == "running"
        host("instruct", revision=1, text="unconsumed")
        host("control", action="stop")
        paused = host("wake-batch", after=launched["safe_cursor"])
        assert paused["safe_cursor"] == launched["safe_cursor"] < paused["stop_cursor"]
        rotate_policy(task)
        host("instruct", revision=1, text="new authority")
        assert compare(host, launched["safe_cursor"]) == []
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        host("control", action="resume")
        assert compare(host, launched["safe_cursor"]) == ["instruction", "resumed"]
    finally:
        runner.close()


@pytest.mark.parametrize("name", ["v1-reviewed", "v1-unreviewed"])
def test_step4_runner_and_batch_on_recorded_registry(task, monkeypatch, name):
    fixture = json.loads((ROOT / "tests/native_core/fixtures" / (name + ".json")).read_text())
    with sqlite3.connect(task / "registry.sqlite3") as db:
        db.executemany("INSERT OR REPLACE INTO objects VALUES(?,?,?)",
                       [(k, i, json.dumps(v)) for k, i, v in fixture["objects"]])
        for table in ("pv_point", "pv_node", "pv_node_history"):
            for row in fixture[table]:
                db.execute(f"INSERT OR REPLACE INTO {table} VALUES ({','.join('?' for _ in row)})", row)
        db.execute("""INSERT INTO objects VALUES('turn','task','"active"')""")
    monkeypatch.setenv("AN_TURN", "active")
    def read(action, **body):
        return cli(["graph", "--task", "task", action], body)
    assert compare(read) == ["instruction"]


@pytest.mark.parametrize("action", ["wake-batch", "wake-monitor"])
def test_only_controller_can_request_runner_graph_reads(task, action):
    import os
    agent = make_runner(task).mcp["t"]["an"]
    delegated = {**os.environ, **agent["env"]}
    delegated.pop("AN_TURN", None)
    denied = subprocess.run([BINARY, "graph", "--task", "t", action], input="{}",
                            env=delegated, text=True, capture_output=True)
    assert denied.returncode and "controller credential required" in denied.stderr
    for limit in (0, 201, -1):
        bad = subprocess.run([BINARY, "graph", "--task", "t", "wake-batch"],
                             input=json.dumps({"limit": limit}), text=True, capture_output=True)
        assert bad.returncode


@pytest.mark.parametrize("seed", [51337, 72919, 90481])
def test_randomized_actionable_interleavings(task, seed):
    import random

    rng = random.Random(seed)
    agent = Mcp(make_runner(task).mcp["t"]["an"])
    # Reference state is driven by successful operations and their recorded positions.
    # Re-reading a subscription from zero checks even work an adapter has already seen.
    pending = {}
    latest = None
    previous = revision = tip = 0
    paused = False
    plan_status = None
    requests = []
    prefix = []
    coverage = set()
    subscribers = [{"cursor": 0, "seen": set()} for _ in range(2)]

    def discard(kinds):
        for c in [c for c, k in pending.items() if k in kinds]:
            del pending[c]

    def page(after, limit):
        batch = host("wake-batch", after=after, limit=limit)
        eligible = sorted(c for c in pending if c > after)
        expected = [] if paused else eligible[:limit]
        actual = [item["event"]["cursor"] for item in batch["items"]]
        assert actual == expected, (seed, prefix, after, limit, actual, expected)
        assert [item["event"]["kind"] for item in batch["items"]] == [pending[c] for c in expected]
        remaining = eligible[len(expected):]
        assert batch["safe_cursor"] == (remaining[0] - 1 if remaining else tip), (seed, prefix)
        return actual, batch["safe_cursor"]

    def poll(subscriber, limit):
        while True:
            cursors, end = page(subscriber["cursor"], limit)
            assert subscriber["seen"].isdisjoint(cursors), (seed, prefix)
            subscriber["seen"].update(cursors)
            subscriber["cursor"] = end
            if paused or end == tip:
                break

    def drain():
        poll(subscribers[0], rng.randint(1, 3))
        poll(subscribers[1], rng.randint(4, 12))
        assert subscribers[0]["seen"] == subscribers[1]["seen"], (seed, prefix)

    # Enable review after an ordinary Ack. Then acknowledge two pending instructions
    # via a reviewed submission with an inferred proposal, and another pair via a proposal.
    # The remaining operations use the currently enabled transitions.
    start = ["instruct", "instruct", "ordinary_submit", "deliver", "enable_review",
             "instruct", "instruct", "propose", "approve", "submit", "deliver", "report",
             "instruct", "instruct", "propose", "review", "propose",
             "pause", "instruct", "poll", "resume", "rotate"]
    try:
        for n in range(65):
            choices = ["instruct"] * 3 + ["propose"] * 3 + ["poll", "rotate", "resume" if paused else "pause"]
            if plan_status == "pending":
                choices.extend(["review", "approve", "approve"])
            if plan_status == "approved":
                choices.extend(["submit"] * 4)
            if requests and not paused:
                choices.extend(["deliver"] * 3)
            if "done" in pending.values():
                choices.append("report")
            op = start[n] if n < len(start) else rng.choice(choices)
            # Subscribers may collect different batches between writes. Give both the
            # same opportunity before a write can withdraw or suspend pending work.
            if (op in ("pause", "rotate", "report", "propose", "submit", "ordinary_submit")
                    or op == "instruct" and plan_status in ("approved", "changes_requested", "rejected")):
                drain()
            prefix.append(op)
            coverage.add(op)
            key = f"s{n}"
            ack = None
            receipt = None
            if op == "instruct":
                latest = host("instruct", revision=revision, text=key)["cursor"]
                pending[latest] = "instruction"
                discard({"review_feedback", "plan_approved"})
                plan_status = None
            elif op == "ordinary_submit":
                ack = latest
                receipt = host("submit", base_revision=revision, idempotency_key=key, instruction_cursor=ack,
                               nodes=[{"kind": "delivery", "id": "ordinary", "outputs": [],
                                       "inputs": {"note": {"input": "note.txt"}}}])
                revision += 1
            elif op == "enable_review":
                cli(["plan", "enable", "--task", "t"])
            elif op == "propose":
                if latest and (previous == 1 or previous > 1 and rng.choice([True, False])):
                    ack = latest
                proposal = draft(previous, revision, key, **({"instruction_cursor": ack} if ack else {}))
                plan = agent.tool("an_plan_propose", proposal)
                receipt = plan
                previous += 1
                discard({"review_feedback", "plan_approved"})
                plan_status = "pending"
            elif op in ("review", "approve"):
                action = "run" if op == "approve" else rng.choice(["changes_requested", "rejected"])
                result = review(plan, action, key)
                pending[result["cursor"]] = "plan_approved" if op == "approve" else "review_feedback"
                plan_status = "approved" if op == "approve" else action
            elif op == "submit":
                if latest and (previous == 1 or rng.choice([True, False])):
                    ack = latest
                target = {k: plan[k] for k in ("plan_id", "plan_revision", "digest")}
                receipt = host("submit", base_revision=revision, idempotency_key=key, nodes=proposal["nodes"],
                               **target, **({"instruction_cursor": ack} if ack else {}))
                discard({"plan_approved"})
                revision += 1
                plan_status = "consumed"
            elif op == "deliver":
                cli(["permission", "decide", "--task", "t", "--request-id", requests[0]["id"], "--decision", "once"])
            elif op == "report":
                c = rng.choice([c for c, kind in pending.items() if kind == "done"])
                host("say", purpose="result", text=key, delivery_cursor=c, idempotency_key=key)
                del pending[c]
            elif op in ("pause", "resume"):
                paused = op == "pause"
                host("control", action=op)
            elif op == "rotate":
                old = agent
                rotate_policy(task)
                try:
                    with pytest.raises(RuntimeError, match="authority changed"):
                        old.tool("an_graph_wait", {"after": tip, "timeout_seconds": 0})
                finally:
                    old.close()
                agent = Mcp(make_runner(task).mcp["t"]["an"])
                pending.clear()
                latest = plan_status = None

            # The scheduler assigns these positions during advance.
            recorded = host("state", after=tip)
            tip = recorded["cursor"]
            for event in recorded["events"]:
                if event["kind"] == "resumed" or event["kind"] == "done" and event["data"].get("delivery"):
                    pending[event["cursor"]] = event["kind"]
            requests = host("requests")
            if receipt is not None:
                event, = [e for e in recorded["events"] if e["cursor"] == receipt["cursor"]]
                assert event.get("instruction_ack") == ack, (seed, prefix)
                if op == "ordinary_submit":
                    del pending[ack]
                elif ack is not None:
                    for c in [c for c in pending if c <= ack and pending[c] == "instruction"]:
                        del pending[c]
            cursors, _ = page(0, 200)
            # Randomly repaginate exactly this snapshot, checking every cursor and item.
            sliced = []
            after = 0
            while True:
                part, after = page(after, rng.randint(1, 4))
                sliced.extend(part)
                if paused or after == tip:
                    break
            assert sliced == cursors, (seed, prefix)
            actionable = [c for c in cursors if pending[c] != "resumed"]
            if actionable:
                response = agent.tool("an_graph_wait", {"after": 0, "timeout_seconds": 0})
                assert response["cursor"] == actionable[0], (seed, prefix)
            poll(subscribers[0], rng.randint(1, 3))
            if op == "poll":
                drain()
        drain()
        assert coverage >= set(start)
    except Exception as exc:
        exc.add_note(f"seed {seed}, first failing prefix: {' '.join(prefix)}")
        raise
    finally:
        agent.close()


def test_studio_summary_advances_once_and_reads_one_snapshot(task, monkeypatch):
    from an_host.task_view import task_view
    host("instruct", revision=0, text="publish")
    host("submit", base_revision=0, idempotency_key="note", nodes=draft(0, 0, "note")["nodes"])
    pending, = host("summary")["permissions"]
    cli(["permission", "decide", "--task", "t", "--request-id", pending["id"], "--decision", "once"])
    calls = []
    def read(name, args):
        calls.append(name)
        return host(name, **args)
    view = task_view(read, {"state": "off"}, make_runner(task).capabilities)
    assert calls == ["summary"]
    assert view["activity"]["note0"]["status"] == "done" and view["permissions"] == []
    published, = view["deliveries"]
    assert any(e.get("delivery") == published["id"] for e in view["timeline"])
    monkeypatch.delenv("AN_TURN")
    public = host("summary")
    assert public["authorized"] is False and public["permissions"] == [] and public["timeline"] == []
    assert public["deliveries"] == [published]


def test_waking_for_delivery_requires_publication_authority(task):
    host("submit", base_revision=0, idempotency_key="publish", nodes=draft(0, 0, "note")["nodes"])
    request, = host("requests")
    cli(["permission", "decide", "--task", "t", "--request-id", request["id"], "--decision", "once"])
    assert compare(host) == ["done"]
    # A legacy or inconsistent checkpoint can name a publication owned by a different authority.
    with sqlite3.connect(task / "registry.sqlite3") as db:
        db.execute("""UPDATE objects SET body=json_set(body,'$.authority','different') WHERE kind='graph_delivery'""")
    state = host("state")
    assert [e["kind"] for e in wake_events(state["events"], {}, False)] == ["done"]
    assert host("wake-batch")["items"] == []
    agent = Mcp(make_runner(task).mcp["t"]["an"])
    try:
        settled = agent.tool("an_graph_wait", {"after": 0, "timeout_seconds": 0})
        assert settled["reason"] == "completed" and settled["deliveries"] == []
    finally:
        agent.close()
