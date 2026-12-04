"""The agent runner wakes the agent on the person's actions, once, under controls."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

import pytest
from orchestrator import config
from an_host.controller import controller
from an_host.runner import Runner, checkpoint
from fake_agent import Mcp

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "debug" / "an"
FAKE = Path(__file__).with_name("fake_agent.py")

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="build An with cargo build")


@pytest.fixture
def task(tmp_path, monkeypatch):
    home = tmp_path / "an"
    home.mkdir()
    monkeypatch.setenv("AN_HOME", str(home))
    monkeypatch.setenv("AN_SECRET_SHOULD_NOT_LEAK", "x")
    subprocess.run([BINARY, "graph", "--task", "t", "view"], input="{}", text=True,
                   capture_output=True, check=False)
    db = sqlite3.connect(home / "registry.sqlite3")
    db.execute("CREATE TABLE IF NOT EXISTS objects (kind, id, body, PRIMARY KEY(kind,id))")
    db.execute("INSERT OR REPLACE INTO objects VALUES('revision','seed',?)",
               (json.dumps({"note.txt": "aGk="}),))
    db.execute("INSERT OR REPLACE INTO objects VALUES('task','t',?)",
               (json.dumps({"work": {}, "inputs": {"note.txt": "seed"}}),))
    db.commit()
    db.close()
    keys = json.loads(subprocess.check_output([BINARY,"permission","begin","--task","t"]))
    monkeypatch.setenv("AN_TURN", keys["turn"])
    return home


def host(route, **body):
    proc = subprocess.run([BINARY, "graph", "--task", "t", route], input=json.dumps(body),
                          text=True, capture_output=True, check=True,
                          env=os.environ)
    return json.loads(proc.stdout)


def make_runner(home, binary=BINARY, *, session_dir=True):
    settings = {**config.load()["agent"], "command": [sys.executable, str(FAKE)], "poll_ms": 50,
                "timeout_s": 30, "session_dir": session_dir}
    token = json.loads(subprocess.check_output([BINARY,"permission","delegate","--task","t"]))["agent_token"]
    mcp = {"t": {"an": {"command": str(BINARY), "args": ["mcp", "--task", "t"],
                        "env": {"AN_HOME": str(home), "AN_AGENT_TOKEN": token}}}}
    return Runner(str(binary), settings, {"t": os.environ["AN_TURN"]}, mcp)


def messages():
    events = host("state", after=0)["events"]
    return [e["data"]["text"] for e in events if e["actor"] == "agent" and e["kind"] == "message"]


def until(predicate, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.1)
    raise AssertionError("timed out")


def wakes(home):
    return sorted((json.loads(line) for path in (home / "agents/t").glob("*/wakes")
                   for line in path.read_text().splitlines()), key=lambda wake: wake["cursor"])


def session_directory(home):
    return home / "agents/t" / host("state")["authority"]


def test_instructions_wake_the_same_agent_session_once(task):
    runner = make_runner(task)
    runner.start()
    try:
        host("instruct", text="做一张秋天的海报", revision=0)
        until(lambda: len(messages()) == 1)
        until(lambda: runner.status("t")["state"] == "idle")
        host("instruct", text="暖色调一点", revision=0)
        until(lambda: len(messages()) == 2)
    finally:
        runner.close()
    first, second = messages()
    assert first.endswith("收到：做一张秋天的海报") and second.endswith("收到：暖色调一点")
    assert first.split("]")[0] == second.split("]")[0], "same agent session resumed"

    # A restarted controller never wakes the agent again for handled events.
    restarted = make_runner(task)
    for _ in range(5):
        restarted.poll("t")
    assert len(wakes(task)) == 2 and len(messages()) == 2


def test_pause_defers_and_resume_wakes_once(task):
    runner = make_runner(task)
    host("control", action="pause")
    host("instruct", text="先别动", revision=0)
    for _ in range(3):
        runner.poll("t")
    assert wakes(task) == []
    host("control", action="resume")
    runner.poll("t")
    until(lambda: runner.status("t")["state"] == "idle")
    assert [w["kinds"] for w in wakes(task)] == [["instruction", "resumed"]]
    assert len(messages()) == 1


def test_stop_ends_a_running_wake(task, monkeypatch):
    monkeypatch.setenv("FAKE_AGENT_SLEEP", "30")
    runner = make_runner(task)
    host("instruct", text="慢慢来", revision=0)
    runner.poll("t")
    assert runner.status("t")["state"] == "running"
    host("control", action="stop")
    runner.poll("t")
    until(lambda: runner.status("t")["state"] == "failed", timeout=10)
    assert messages() == []


def test_running_paginated_wake_skips_unchanged_polls_and_preserves_pending_items(task, monkeypatch):
    runner = make_runner(task)
    read = runner.an
    transferred = []

    def track_batch(task_id, action, body):
        batch = read(task_id, action, body)
        transferred.append((action, len(batch.get("items", []))))
        return batch

    monkeypatch.setattr(runner, "an", track_batch)
    for i in range(201):
        host("instruct", text=str(i), revision=0)
    host("control", action="stop")
    host("control", action="resume")
    session = session_directory(task)
    runner.command = [sys.executable, "-c", """
import json, sys, time
from pathlib import Path
wake = json.load(sys.stdin)
while not Path('release').exists(): time.sleep(.01)
with Path('handled').open('a') as log:
    print(json.dumps([e['cursor'] for e in wake['events']]), file=log)
"""]
    try:
        runner.poll("t")
        first_wake = runner.procs["t"]
        assert checkpoint(runner.directory("t"))["cursor"] == 200
        for _ in range(3):
            runner.poll("t")  # The stop at 202 was already visible at launch.
        assert transferred == [("wake-batch", 200)]
        host("instruct", text="while running", revision=0)
        for _ in range(3):
            runner.poll("t")
        assert transferred == [("wake-batch", 200), ("wake-monitor", 0)]
        assert checkpoint(runner.directory("t"))["cursor"] == 200
        (session / "release").touch()
        first_wake.finisher.join(timeout=10)  # Includes releasing the wake lease.
        assert runner.status("t")["state"] == "idle"
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        pages = [json.loads(line) for line in (session / "handled").read_text().splitlines()]
        assert pages == [list(range(1, 201)), [201, 203, 204]]
        assert transferred == [("wake-batch", 200), ("wake-monitor", 0), ("wake-batch", 3)]
        assert checkpoint(runner.directory("t"))["cursor"] == 204
    finally:
        runner.close()


def test_paused_runner_rechecks_only_changed_tip_or_authority(task, monkeypatch):
    runner = make_runner(task)
    host("control", action="pause")
    host("instruct", text="deferred", revision=0)
    commands = runner.commands
    batches = 0

    def count(command, body, turn, **kwargs):
        nonlocal batches
        if command[-1] == "wake-batch":
            batches += 1
        return commands(command, body, turn, **kwargs)

    counts = []

    def next_poll(_):
        until(lambda: not runner.workers)
        counts.append(batches)
        if len(counts) == 3:
            host("instruct", text="also deferred", revision=0)
        elif len(counts) == 5:
            rotate_policy(task)  # Same graph tip, different authority.
        elif len(counts) == 7:
            host("control", action="resume")
        elif len(counts) == 8:
            runner.stop_event.set()

    monkeypatch.setattr(runner, "commands", count)
    monkeypatch.setattr(runner.stop_event, "wait", next_poll)
    try:
        runner.loop()
        until(lambda: "t" not in runner.procs)
        assert counts == [1, 1, 1, 2, 2, 3, 3, 4]
        assert [w["kinds"] for w in wakes(task)] == [["resumed"]]
    finally:
        runner.close()


def test_without_a_command_the_runner_is_off(task):
    settings = config.load()["agent"]
    assert settings["command"] is None
    runner = Runner(str(BINARY), settings, {"t": os.environ["AN_TURN"]}, {})
    runner.start()
    assert runner.thread is None and runner.status("t") == {"state": "off"}


def test_relative_binary_is_resolved_for_the_agent(tmp_path, monkeypatch):
    monkeypatch.chdir(BINARY.parent)
    runner = Runner("./an", {**config.load()["agent"], "command": ["true"]}, {}, {})
    assert runner.binary == str(BINARY.resolve())


def test_failed_spawn_retries_original_instruction_after_restart(task):
    host("instruct", text="recover me", revision=0)
    runner = make_runner(task)
    # Start with a cursor left by an older controller.
    (runner.directory("t") / "cursor").write_text("0")
    runner.command = [str(task / "missing-agent")]
    runner.poll("t")
    assert wakes(task) == []
    assert "Could not start agent" in runner.status("t")["detail"]
    restarted = make_runner(task)
    assert restarted.status("t") == runner.status("t")
    restarted.start()
    try:
        until(lambda: len(messages()) == 1)
        until(lambda: restarted.status("t")["state"] == "idle")
        assert messages()[0].endswith("收到：recover me")
        assert len(wakes(task)) == 1
    finally:
        restarted.close()


@pytest.mark.parametrize("previous", [False, True], ids=["current", "v1"])
def test_controller_crash_during_launched_wake_does_not_replay(task, previous_studio, previous):
    host("instruct", text="first", revision=0)
    # Keep the launched harness alive across controller death, then let it exit.
    pilot = """
from pathlib import Path
import sys, time
from test_runner import make_runner
runner = make_runner(Path(sys.argv[1]))
runner.command = [sys.executable, "-c", sys.argv[2]]
runner.poll("t")
time.sleep(20)
"""
    child = """
from pathlib import Path
import json, sys, time
wake = json.load(sys.stdin)
Path("received").write_text(str(wake["cursor"]))
end = time.monotonic() + 15
while not Path("settle").exists() and time.monotonic() < end:
    time.sleep(.02)
"""
    directory = task / "agents" / "t"
    directory = directory if previous else session_directory(task)
    install = previous_studio if previous else ROOT / "studio"
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(map(str, [install, ROOT / "studio", FAKE.parent]))}
    proc = subprocess.Popen([sys.executable, "-c", pilot, str(task), child], env=env, cwd=install)
    try:
        until(lambda: (directory / "received").exists())
        proc.kill()
        proc.wait(timeout=5)
        restarted = make_runner(task)
        assert "unknown" in restarted.status("t")["detail"]
        restarted.poll("t")
        host("instruct", text="next", revision=0)
        restarted.poll("t")
        assert not wakes(task), "a surviving harness still holds the wake lease"
        (directory / "settle").touch()
        restarted.start()
        try:
            until(lambda: len(messages()) == 1)
            assert messages()[0].endswith("收到：next")
            assert len(wakes(task)) == 1
        finally:
            restarted.close()
    finally:
        proc.kill()
        proc.wait()
        (directory / "settle").touch()


@pytest.mark.parametrize("sequence", ["wait", "submit_first", "submit_later", "instruct_first", "instruct_later"])
def test_scope_decision_resumes_only_unsubmitted_work_after_restart(task, sequence):
    settings = {**config.load()["agent"], "command": [sys.executable, str(FAKE)], "poll_ms": 50, "session_dir": True}
    options = dict(binary=str(BINARY), workspace=None, harness="studio", task="t", agent=settings)
    scope = task / "scope"
    with controller(scope, options) as (request, servers):
        cursor = request("instruct", "t", {"text": "deliver note", "revision": 0})["cursor"]
        until(lambda: len(wakes(task)) == 1 and request("view", "t", {})["agent"]["state"] == "idle")
        agent = Mcp(servers["t"]["an"])
        try:
            route = {"operation": "publish", "source": {"input": "note.txt"},
                     "origin": "task-input:note.txt", "destination": "t"}
            card = agent.tool("an_scope_propose", {"routes": [route], "instruction_cursor": cursor})
        finally:
            agent.close()

    # Handle the person's decision while the harness is offline. In the
    # racing case, the original agent submits after the decision was recorded.
    with controller(scope, {**options, "agent": {**settings, "command": None}}) as (request, servers):
        assert request("view", "t", {})["intent"]["status"] == "pending"
        agent = Mcp(servers["t"]["an"])
        def submit():
            return agent.tool("an_graph_submit", {"base_revision": 0, "instruction_cursor": cursor,
                              "idempotency_key": "deliver-note", "nodes": [{"id": "note", "kind": "delivery",
                              "inputs": {"note": {"input": "note.txt"}}, "outputs": []}]})
        try:
            if sequence == "submit_first":
                submit()
            if sequence == "instruct_first":
                request("instruct", "t", {"text": "change goal", "revision": 0})
            for _ in range(2):
                request("intent-decide", "t", {"id": card["id"], "decisions": ["allow"]})
            if sequence == "submit_later":
                submit()
            if sequence == "instruct_later":
                request("instruct", "t", {"text": "change goal", "revision": 0})
        finally:
            agent.close()
    graph = host("state")
    decisions = [e for e in graph["events"] if e["kind"] == "intent_decided"]
    assert len(decisions) == int(sequence not in ("submit_first", "instruct_first"))
    if decisions:
        instruction = next(e for e in graph["events"] if e["cursor"] == cursor)
        assert decisions[0]["data"] == {"authority": instruction["data"]["authority"], "intent": card["id"], "decisions": ["allow"],
                                        "instruction_cursor": cursor}
    with controller(scope, options) as (request, _):
        directory = task / "agents" / "t"
        until(lambda: checkpoint(directory)["cursor"] >= graph["cursor"]
              and request("view", "t", {})["agent"]["state"] == "idle")
    expected = [["instruction"]]
    if sequence == "wait":
        expected.append(["intent_decided"])
    if sequence.startswith("submit"):
        expected.append(["done"])
    if sequence.startswith("instruct"):
        expected.append(["instruction"])
    assert [w["kinds"] for w in wakes(task)] == expected


def test_launched_command_failure_preserves_log_and_never_replays(task):
    runner = make_runner(task)
    cursor = host("instruct", text="first", revision=0)["cursor"]
    runner.command = [sys.executable, "-c",
                      "import sys; print('started'); sys.stderr.buffer.write(b'bad \\xff bytes'); sys.exit(9)"]
    runner.poll("t")
    until(lambda: runner.status("t")["state"] == "failed")
    restarted = make_runner(task)
    assert restarted.status("t")["detail"] == "exit 9"
    directory = restarted.directory("t")
    assert (session_directory(task) / "last-wake.log").read_text() == "started\n\n--- stderr ---\nbad \ufffd bytes"
    restarted.poll("t")
    assert not wakes(task) and checkpoint(directory)["cursor"] == cursor


@pytest.mark.parametrize("rollback", [False, True], ids=["current", "binary_rollback"])
def test_stop_terminates_the_harness_child_process(task, rollback):
    selected = task / "an"
    forward = f"os.execv({str(BINARY)!r}, [{str(BINARY)!r}, *sys.argv[1:]])\n"
    header = f"#!{sys.executable}\nimport os, sys\n"
    selected.write_text(header + forward)
    selected.chmod(0o700)
    runner = make_runner(task, selected)
    child = """
import signal, sys, time
from pathlib import Path
def stop(*_):
    Path("child-stopped").touch()
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
Path("child-ready").touch()
time.sleep(10)
"""
    adapter = "import subprocess,sys; subprocess.run([sys.executable, '-c', sys.argv[1]])"
    runner.command = [sys.executable, "-c", adapter, child]
    directory = session_directory(task)
    host("instruct", text="start", revision=0)
    runner.poll("t")
    try:
        until(lambda: (directory / "child-ready").exists())
        if rollback:
            selected.write_text(header + 'if sys.argv[1:] == ["runner-capabilities"]: sys.exit(2)\n' + forward)
        host("control", action="stop")
        runner.poll("t")
        until(lambda: (directory / "child-stopped").exists(), timeout=3)
        until(lambda: "t" not in runner.procs)
        if rollback:
            host("control", action="resume")
            host("instruct", text="later", revision=0)
            cursor = checkpoint(runner.directory("t"))["cursor"]
            runner.poll("t")
            assert checkpoint(runner.directory("t"))["cursor"] == cursor
            assert "t" not in runner.procs
        else:
            assert runner.status("t")["state"] == "failed"
    finally:
        runner.close()


@pytest.mark.parametrize("modern_cursors", [False, True], ids=["v1", "v1-state-fallback"])
def test_v1_binary_rollback_ends_process_group_and_polls_other_tasks(task, previous_an, modern_cursors):
    selected = task / "selected"
    selected.symlink_to(BINARY)
    runner = make_runner(task, selected)
    directory = session_directory(task)
    child = """
import os, signal, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
Path('child-pid').write_text(str(os.getpid()))
time.sleep(30)
"""
    runner.command = [sys.executable, "-c",
                      "import subprocess, sys; subprocess.run([sys.executable, '-c', sys.argv[1]])", child]
    host("instruct", text="start", revision=0)
    runner.poll("t")
    wake = runner.procs["t"]
    try:
        until(lambda: (directory / "child-pid").exists())
        child_pid = int((directory / "child-pid").read_text())
        with sqlite3.connect(task / "registry.sqlite3") as db:
            db.execute("""INSERT INTO objects VALUES('task','z','{"work":{},"inputs":{}}')""")
        retired = []
        runner.retire = retired.append
        runner.turns["z"] = "ended"
        if modern_cursors:
            # Switch the binary between task-cursors and its graph-state fallback.
            from an_host.commands import Commands
            selected_commands = runner.commands
            def commands(argv, body, turn, **kwargs):
                cli = Commands(str(BINARY)) if argv == ["task-cursors"] else selected_commands
                return cli(argv, body, turn, **kwargs)
            runner.commands = commands
        replacement = task / "replacement"
        replacement.symlink_to(previous_an)
        replacement.replace(selected)
        runner.an("t", "control", {"action": "stop"})
        runner.start()
        wake.finisher.join(timeout=3)
        assert not wake.finisher.is_alive()
        with pytest.raises(ProcessLookupError):
            os.kill(child_pid, 0)
        assert "Upgrade" in checkpoint(runner.directory("t"))["detail"]
        assert "Upgrade" in runner.status("t")["detail"]
        until(lambda: "z" in retired, timeout=3)
    finally:
        runner.close()


def test_new_process_replays_message_after_response_is_discarded(task):
    """A transport observes a committed reply that its caller never receives."""
    runner = make_runner(task)
    directory = task / "reconnect"
    directory.mkdir()
    server = runner.mcp["t"]["an"]
    request = {"text": "durable reply", "purpose": "progress",
               "idempotency_key": "lost-message"}
    # The transport subprocess owns MCP; its stdout is the caller-facing
    # channel. First invocation discards the result after recording commitment.
    transport = """
import json, os, sys
from pathlib import Path
from mcp_client import Mcp
server, request, directory, discard = json.load(sys.stdin)
client = Mcp(server)
try:
    receipt = client.tool('an_graph_say', request)
    Path(directory, 'observed-' + str(os.getpid())).write_text(json.dumps(receipt))
    if not discard:
        print(json.dumps(receipt), flush=True)
finally:
    client.close()
"""
    env = {k: v for k, v in os.environ.items()
           if k not in ("AN_TURN", "AN_AGENT_TOKEN", "AN_PROVENANCE_TOKEN")}
    env["PYTHONPATH"] = str(ROOT / "tests")
    def invoke(discard):
        return subprocess.run([sys.executable, "-c", transport],
            input=json.dumps([server, request, str(directory), discard]),
            text=True, capture_output=True, env=env, timeout=20, check=True)
    first = invoke(True)
    assert first.stdout == ""
    observed, = directory.glob("observed-*")
    expected = json.loads(observed.read_text())
    second = invoke(False)
    assert json.loads(second.stdout) == expected
    assert len(list(directory.glob("observed-*"))) == 2
    assert messages() == ["durable reply"]


@pytest.mark.parametrize("waiting", [False, True], ids=["exited", "waiting"])
def test_review_cycle_survives_restart(task, waiting):
    subprocess.run([BINARY, "plan", "enable", "--task", "t"], check=True)
    command = [sys.executable, str(FAKE), "--review"] + (["--wait"] if waiting else [])
    options = dict(binary=str(BINARY), workspace=None, harness="studio", task="t",
                   agent={**config.load()["agent"], "command": command, "poll_ms": 30, "session_dir": True})
    scope = task / "scope"
    with controller(scope, options) as (request, _):
        cursor = request("instruct", "t", {"text": "deliver my note", "revision": 0})["cursor"]
        for revision, action in enumerate(["changes_requested", "rejected", "run"], 1):
            def pending():
                plan = request("plan-show", "t", {})
                return plan and plan["plan_revision"] == revision and plan["status"] == "pending"
            until(pending)
            plan = request("plan-show", "t", {})
            assert plan["instruction_cursor"] == cursor
            body = {k: plan[k] for k in ("plan_id", "plan_revision", "digest")}
            request("plan-review", "t", {**body, "action": action, "feedback": "revise" if revision == 1 else "",
                                        "idempotency_key": f"review-{revision}"})
        until(lambda: request("plan-show", "t", {})["status"] == "consumed")
        until(lambda: request("view", "t", {})["agent"]["state"] == "idle")
        history = request("plan-history", "t", {})["items"]
        assert [r.get("action") for r in history] == [None, "changes_requested", None, "rejected", None, "run"]
        assert history[1]["feedback"] == "revise"
        assert len(wakes(task)) == (1 if waiting else 4)
        permission = request("view", "t", {})["permissions"][0]
        request("decide", "t", {"request": permission["id"], "decision": "once"})
        until(lambda: "Delivered my note." in messages())
        until(lambda: request("view", "t", {})["agent"]["state"] == "idle")
    with controller(scope, options) as (request, _):
        page = request("plan-history", "t", {"limit": 2})
        assert page["items"] + request("plan-history", "t", {"after": page["next"]})["items"] == history
        assert request("conversation", "t", {})["items"][0]["text"] == "deliver my note"
        state = host("state")
        until(lambda: checkpoint(task / "agents/t")["cursor"] >= state["cursor"])
        assert sum(e["kind"] == "submitted" for e in state["events"]) == 1
        assert len(wakes(task)) == (2 if waiting else 5)


@pytest.mark.parametrize("change", ["supersede", "instruct"])
def test_runner_skips_obsolete_plan_approval(task, change):
    subprocess.run([BINARY, "plan", "enable", "--task", "t"], check=True)
    runner = make_runner(task)
    agent = Mcp(runner.mcp["t"]["an"])
    draft = {"base_revision": 0, "previous_plan_revision": 0, "idempotency_key": "draft",
             "steps": [], "nodes": [{"kind": "delivery", "id": "note",
             "inputs": {"note": {"input": "note.txt"}}, "outputs": []}],
             "routes": [{"operation": "publish", "origin": "task-input:note.txt",
                         "source": {"input": "note.txt"}, "destination": "t"}]}
    try:
        receipt = agent.tool("an_plan_propose", draft)
        review = {k: receipt[k] for k in ("plan_id", "plan_revision", "digest")}
        subprocess.run([BINARY, "plan", "review", "--task", "t"], text=True, check=True,
                       input=json.dumps({**review, "action": "run", "idempotency_key": "approve"}))
        if change == "supersede":
            agent.tool("an_plan_propose", {**draft, "previous_plan_revision": 1, "idempotency_key": "new"})
        else:
            host("instruct", revision=0, text="new instruction")
    finally:
        agent.close()
    runner.poll("t")
    until(lambda: runner.status("t")["state"] == "idle")
    assert [w["kinds"] for w in wakes(task)] == ([] if change == "supersede" else [["instruction"]])
    assert checkpoint(runner.directory("t"))["cursor"] >= receipt["cursor"] + 2


@pytest.mark.parametrize("receive", [False, True], ids=["inferred", "acknowledged"])
def test_instruction_arriving_during_draft_requires_explicit_ack(task, receive):
    subprocess.run([BINARY, "plan", "enable", "--task", "t"], capture_output=True, check=True)
    runner = make_runner(task)
    directory = session_directory(task)
    runner.command.extend(["--review", "--draft-gate"])
    if receive:
        runner.command.append("--receive")
    try:
        host("instruct", revision=0, text="first draft")
        runner.poll("t")
        until(lambda: (directory / "drafting").exists())
        second = host("instruct", revision=0, text="changed draft")["cursor"]
        (directory / "release-draft").touch()
        until(lambda: runner.status("t")["state"] == "idle")
        proposal, = [e["data"] for e in host("state")["events"] if e["kind"] == "plan_proposed"]
        assert proposal["instruction_cursor"] == second
        restarted = make_runner(task)
        try:
            restarted.poll("t")
            until(lambda: restarted.status("t")["state"] == "idle")
            expected = [["instruction"]] if receive else [["instruction"], ["instruction"]]
            assert [w["kinds"] for w in wakes(task)] == expected
            if not receive:
                assert messages()[0].endswith("收到：changed draft")
            assert proposal["instruction_cursor_explicit"] is receive
        finally:
            restarted.close()
    finally:
        (directory / "release-draft").touch()
        runner.close()


def test_reviewed_runner_skips_older_instruction_after_explicit_proposal(task):
    subprocess.run([BINARY, "plan", "enable", "--task", "t"], capture_output=True, check=True)
    runner = make_runner(task)
    agent = Mcp(runner.mcp["t"]["an"])
    try:
        host("instruct", revision=0, text="first")
        cursor = host("instruct", revision=0, text="replacement")["cursor"]
        proposal = agent.tool("an_plan_propose", {
            "base_revision": 0, "previous_plan_revision": 0, "idempotency_key": "newest",
            "instruction_cursor": cursor, "steps": [],
            "routes": [{"operation": "publish", "origin": "task-input:note.txt",
                        "source": {"input": "note.txt"}, "destination": "t"}],
            "nodes": [{"id": "note", "kind": "delivery", "inputs": {"note": {"input": "note.txt"}}, "outputs": []}],
        })
        runner.poll("t")
        assert runner.status("t")["state"] == "idle"
        assert checkpoint(runner.directory("t"))["cursor"] == proposal["cursor"]
        assert not wakes(task)
    finally:
        agent.close()
        runner.close()


def test_runner_skips_instruction_with_durable_submission(task):
    cursor = host("instruct", text="deliver note", revision=0)["cursor"]
    host("submit", base_revision=0, instruction_cursor=cursor, idempotency_key="submitted",
         nodes=[{"id": "note", "kind": "delivery", "inputs": {"note": {"input": "note.txt"}}, "outputs": []}])
    runner = make_runner(task)
    runner.poll("t")
    assert checkpoint(runner.directory("t"))["cursor"] == host("state")["cursor"]
    assert runner.status("t")["state"] == "idle" and not wakes(task)


def test_standalone_codex_preflight_accepts_advertised_tools(task, tmp_path, monkeypatch):
    import io
    from unittest.mock import patch

    monkeypatch.syspath_prepend(str(ROOT / "examples/agents"))
    import codex_agent

    runner = make_runner(task)
    agent = Mcp(runner.mcp["t"]["an"])
    try:
        advertised = agent.tools()
    finally:
        agent.close()
    assert "an_deliveries" not in advertised
    (tmp_path / "auth.json").write_text("{}")
    monkeypatch.setattr(os, "environ", {
        "AN_BINARY": str(BINARY), "AN_HOME": str(task), "AN_AGENT_TOKEN": "preflight-fixture",
        "CODEX_HOME": str(tmp_path), "HOME": str(tmp_path),
    })
    # Feed the real standalone inventory through the session's preflight,
    # with the local CLI transport replaced by a model-inventory request.
    def probe(args, **kwargs):
        from urllib.request import urlopen
        url = next(a.split("=", 1)[1].strip('"') for a in args if a.startswith("model_providers.inventory.base_url="))
        enabled = json.loads(next(a.split("=", 1)[1] for a in args if a.startswith("mcp_servers.an.enabled_tools=")))
        tools = [{"type": "function", "name": "mcp__an__" + n} for n in set(enabled) & advertised]
        from urllib.error import HTTPError
        with pytest.raises(HTTPError):
            urlopen(url, json.dumps({"tools": tools}).encode(), timeout=5)
        return subprocess.CompletedProcess(args, 1, b"", b"")

    session_dir = task / ("a" * 64)
    session_dir.mkdir()
    wake = {"task": "t", "session_dir": str(session_dir), "cursor": 17, "authority": "a" * 64,
            "events": [{"kind": "done", "cursor": 16, "data": {"delivery": "d"}}]}
    monkeypatch.setattr(sys, "stdin", io.StringIO(json.dumps(wake)))
    with patch("codex_session.restricted_exec", return_value=[]), patch("codex_session.subprocess.run", probe), \
            patch.object(codex_agent.Session, "turn", autospec=True) as turn:
        codex_agent.main()
    assert "an_graph_wait after cursor 15" in turn.call_args.args[1]
    assert "mcp__an__an_graph_wait" in json.loads((task / ("a" * 64) / "tools.json").read_text())


def rotate_policy(directory):
    policy = directory / "policy.json"
    policy.write_text(json.dumps({"default": "ask", "effects": []}))
    subprocess.run([BINARY, "permission", "policy", "--task", "t", "--file", policy],
                   check=True, capture_output=True)


@pytest.fixture
def recording_codex(task, monkeypatch):
    runner = make_runner(task)
    # Keep the real adapter and session/resume arguments. Replace only the CLI
    # and its inventory probe with a local process that reports a thread ID.
    cli = task / "model.py"
    cli.write_text("""
import json, sys, time, uuid
from pathlib import Path
sys.path.insert(0, sys.argv[2])
from mcp_client import Mcp
agent = Mcp({"command": sys.argv[3], "args": ["mcp", "--task", "t"]})
state = agent.tool("an_graph_state", {})
resume = sys.argv[sys.argv.index("resume") + 1] if "resume" in sys.argv else None
thread = resume or uuid.uuid4().hex
with Path(sys.argv[1]).open("a") as file:
    print(json.dumps([resume, thread, sys.argv[-1]]), file=file)
if sys.argv[-1].endswith("hold this wake"):
    try:
        agent.tool("an_graph_wait", {"after": state["cursor"], "timeout_seconds": 60})
    except RuntimeError as exc:
        if str(exc) == "authority changed; this wake has ended":
            Path(sys.argv[1]).with_suffix(".revoked").touch()
        else:
            raise
    # The runner must also end an adapter which stays alive after its wait.
    time.sleep(30)
agent.close()
print(json.dumps({"type":"thread.started", "thread_id":thread}))
""")
    calls = task / "model-calls"
    adapter = """
import sys
sys.path.insert(0, sys.argv[1])
import codex_agent, codex_session
codex_session.restricted_exec = lambda *_: [sys.executable, *sys.argv[2:]]
codex_session.Session.check_tools = lambda *_: None
codex_agent.main()
"""
    (task / "auth.json").write_text("{}")
    monkeypatch.setenv("CODEX_HOME", str(task))
    runner.passthrough = ["CODEX_HOME"]
    runner.command = [sys.executable, "-c", adapter, str(ROOT / "examples/agents"), str(cli), str(calls),
                      str(ROOT / "tests"), str(BINARY)]
    legacy_thread = FAKE.parent / "fixtures/v1-thread"
    (runner.directory("t") / "thread").write_bytes(legacy_thread.read_bytes())
    try:
        yield runner, calls
    finally:
        runner.close()


def test_step4_adapter_upgrade_preserves_unread_wake_and_scoped_thread(task, monkeypatch):
    runner = make_runner(task)
    installed = task / "examples/agents/codex_agent.py"
    installed.parent.mkdir(parents=True)
    # Unmodified adapter from 10dc630, the release that scoped state_dir itself.
    shutil.copyfile(FAKE.parent / "fixtures/codex_agent_step4.py", installed)
    # Both real entry points use the directory they pass to Session for resume.
    support = task / "examples/markdown_review"
    support.mkdir()
    (support / "codex_session.py").write_text("""
class Session:
    def __init__(self, directory, *args, **kwargs):
        self.session_file = directory / 'thread'
    def turn(self, prompt, label):
        thread = self.session_file.read_text() if self.session_file.exists() else 'fresh'
        self.session_file.with_name('resumed').write_text(thread)
""")
    session = session_directory(task)
    session.mkdir(parents=True)
    (session / "thread").write_text("prior-thread")
    runner.command = [sys.executable, str(installed)]
    from an_host import runner as module
    probe = module.probe_launcher
    read = runner.an
    probes, batches = [], []
    def counted_probe(*args):
        probes.append(True)
        return probe(*args)
    def counted_read(task_id, action, body):
        batches.append(action)
        return read(task_id, action, body)
    monkeypatch.setattr(module, "probe_launcher", counted_probe)
    monkeypatch.setattr(runner, "an", counted_read)
    cursor = host("instruct", text="continue", revision=0)["cursor"]
    try:
        for _ in range(4):
            runner.poll("t")
        assert len(probes) == 1 and not batches
        assert "Upgrade" in runner.status("t").get("detail", "")
        assert checkpoint(runner.directory("t"))["cursor"] == 0
        assert not (session / session.name).exists()
        shutil.copyfile(ROOT / "examples/agents/codex_agent.py", installed)
        runner.poll("t")
        until(lambda: runner.status("t")["state"] == "idle")
        assert len(probes) == 2 and batches == ["wake-batch"]
        assert (session / "resumed").read_text() == "prior-thread"
        assert checkpoint(runner.directory("t"))["cursor"] == cursor
    finally:
        runner.close()


def test_previous_controller_payload_resumes_only_scoped_codex_thread(task, recording_codex):
    runner, calls = recording_codex
    directory = runner.directory("t")
    authority = host("state")["authority"]
    wake = {"task": "t", "state_dir": str(directory), "authority": authority, "cursor": 1,
            "events": [{"cursor": 1, "kind": "instruction", "data": {"text": "legacy wake"}}]}
    env = {**os.environ, **runner.mcp["t"]["an"]["env"], "AN_BINARY": str(BINARY)}
    env.pop("AN_TURN", None)

    def launch(payload):
        return subprocess.run(runner.command, cwd=directory, env=env, input=json.dumps(payload),
                              text=True, capture_output=True, timeout=15).returncode

    root_thread = (directory / "thread").read_text()
    assert launch(wake) == 0
    assert launch(wake) == 0
    fresh, resumed = map(json.loads, calls.read_text().splitlines())
    assert fresh[0] is None and resumed[0] == fresh[1]
    assert (directory / authority / "thread").read_text() == fresh[1]
    assert (directory / "thread").read_text() == root_thread
    assert launch({**wake, "authority": ".."}) != 0
    assert len(calls.read_text().splitlines()) == 2


@pytest.mark.parametrize("rotation", ["policy", "turn"])
def test_codex_thread_resumes_only_within_wake_authority(task, monkeypatch, rotation, recording_codex):
    runner, calls = recording_codex

    def wake(text):
        host("instruct", text=text, revision=0)
        runner.poll("t")
        until(lambda: runner.status("t")["state"] in ("idle", "failed"))
        assert runner.status("t")["state"] == "idle"

    wake("withheld instruction")
    wake("same context")
    if rotation == "policy":
        rotate_policy(task)
    else:
        keys = json.loads(subprocess.check_output([BINARY, "permission", "begin", "--task", "t"]))
        monkeypatch.setenv("AN_TURN", keys["turn"])
        runner.turns["t"] = keys["turn"]
        runner.mcp = make_runner(task).mcp
    wake("new context")
    first, second, third = [json.loads(line) for line in calls.read_text().splitlines()]
    assert first[0] is None and "withheld instruction" in first[2]
    assert second[0] == first[1] and "You are the agent" not in second[2]
    assert third[0] is None and third[1] != first[1]
    assert "You are the agent" in third[2] and "withheld instruction" not in third[2]


@pytest.mark.parametrize("already_pending", [True, False])
def test_runner_relaunches_fresh_codex_session_after_mid_wake_rotation(task, recording_codex, already_pending):
    runner, calls = recording_codex
    host("instruct", text="prior context", revision=0)
    runner.poll("t")
    until(lambda: calls.exists() and runner.status("t")["state"] == "idle")
    host("instruct", text="hold this wake", revision=0)
    runner.poll("t")
    until(lambda: len(calls.read_text().splitlines()) == 2)
    rotate_policy(task)
    if already_pending:
        host("instruct", text="pending work", revision=0)
    runner.start()
    if not already_pending:
        # Rotation alone ends the wake, even while the graph cursor is unchanged.
        until(lambda: runner.status("t")["state"] == "failed", timeout=5)
        host("instruct", text="pending work", revision=0)
    until(lambda: len(calls.read_text().splitlines()) == 3 and runner.status("t")["state"] == "idle")
    # The group receives TERM as soon as rotation is observed. The credential
    # must fail independently of whether the interrupted adapter got its reply.
    old = Mcp(runner.mcp["t"]["an"])
    try:
        with pytest.raises(RuntimeError, match="authority changed"):
            old.tool("an_graph_state", {})
    finally:
        old.close()
    first, held, fresh = map(json.loads, calls.read_text().splitlines())
    assert held[0] == first[1]
    assert fresh[0] is None and fresh[1] != held[1]
    assert "pending work" in fresh[2] and "hold this wake" not in fresh[2]


def test_rotation_between_projection_and_delegation_retries_unread_events(task, monkeypatch):
    runner = make_runner(task)
    commands = runner.commands

    def rotate_before_delegate(command, body, turn, **kwargs):
        if command[:2] == ["permission", "delegate"]:
            rotate_policy(task)
            host("instruct", text="new instruction", revision=0)
        return commands(command, body, turn, **kwargs)

    try:
        host("instruct", text="old instruction", revision=0)
        with monkeypatch.context() as patch:
            patch.setattr(runner, "commands", rotate_before_delegate)
            runner.poll("t")
        assert checkpoint(runner.directory("t"))["cursor"] == 0
        runner.poll("t")
        until(lambda: runner.status("t")["state"] == "idle")
        reply, = messages()
        assert reply.endswith("收到：new instruction") and len(wakes(task)) == 1
    finally:
        runner.close()


def test_policy_rotation_preserves_stop_signal_for_running_wake(task):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    try:
        cursor = host("instruct", text="start", revision=0)["cursor"]
        runner.poll("t")
        assert runner.status("t")["state"] == "running"
        with sqlite3.connect(task / "registry.sqlite3") as db:
            epoch, = db.execute("SELECT json_extract(body,'$') FROM objects WHERE kind='turn' AND id='t'").fetchone()
            run = {"id": "private-run", "task": "t", "status": "running", "input_stamp": [epoch, "legacy", "legacy"]}
            db.execute("INSERT INTO objects VALUES('run','private-run',?)", (json.dumps(run),))
        host("control", action="stop")
        before = host("state", after=cursor)
        stop, = [e for e in before["events"] if e["kind"] == "stopped"]
        assert stop["data"]["cancelling"] == ["private-run"]
        rotate_policy(task)
        state = host("state", after=cursor)
        assert state["stop_cursor"] == stop["cursor"]
        assert all(e["kind"] != "stopped" for e in state["events"])
        assert "private-run" not in json.dumps(state)
        runner.poll("t")
        until(lambda: runner.status("t")["state"] == "failed", timeout=3)
    finally:
        runner.close()


def test_submission_rechecks_dependency_that_failed_during_review(task):
    subprocess.run([BINARY, "plan", "enable", "--task", "t"], capture_output=True, check=True)
    draft = {"base_revision": 1, "previous_plan_revision": 0, "idempotency_key": "draft", "steps": [],
             "nodes": [{"id": "publish", "kind": "delivery", "after": ["producer"],
                        "inputs": {"note": {"input": "note.txt"}}, "outputs": []}],
             "routes": [{"operation": "publish", "origin": "task-input:note.txt",
                         "source": {"input": "note.txt"}, "destination": "t"}]}
    graph = {"revision": 1, "control": "paused", "nodes": {"producer": {"id": "producer", "kind": "run", "outputs": []}},
             "activity": {"producer": {"id": "attempt", "status": "queued"}}, "events": []}
    with sqlite3.connect(task / "registry.sqlite3") as db:
        db.execute("INSERT OR REPLACE INTO objects VALUES('graph','t',?)", (json.dumps(graph),))
    runner = make_runner(task)
    agent = Mcp(runner.mcp["t"]["an"])
    try:
        receipt = agent.tool("an_plan_propose", draft)
        with sqlite3.connect(task / "registry.sqlite3") as db:
            db.execute("UPDATE objects SET body=json_set(body,'$.activity.producer.status','failed') "
                       "WHERE kind='graph' AND id='t'")
        target = {k: receipt[k] for k in ("plan_id", "plan_revision", "digest")}
        subprocess.run([BINARY, "plan", "review", "--task", "t"], check=True, capture_output=True,
                       text=True, input=json.dumps({**target, "action": "run", "idempotency_key": "approve"}))
        result = subprocess.run([BINARY, "graph", "--task", "t", "submit"], text=True, capture_output=True,
                                input=json.dumps({**target, "nodes": draft["nodes"], "base_revision": 1,
                                                  "idempotency_key": "submit"}))
        assert result.returncode != 0
        assert 'Replace dependencies on unavailable nodes {"producer"}' in result.stderr
        assert agent.tool("an_plan_get", {})["status"] == "approved"
        assert "publish" not in host("view")["nodes"]
    finally:
        agent.close()
        runner.close()


@pytest.mark.parametrize("rotation", ["turn", "flow", "host"])
def test_dual_registry_wake_payload(task, tmp_path, monkeypatch, rotation):
    # Read the actual adapter stdin. Transport configuration contains the fresh
    # per-wake credential and filesystem path, and must never enter test logs.
    probe = """
import json, sys
from pathlib import Path
payload = json.load(sys.stdin)
assert Path(payload['session_dir']) == Path.cwd() == Path(payload['state_dir'])
del payload['mcp_servers'], payload['state_dir'], payload['session_dir']
Path('observation.json').write_text(json.dumps(payload))
"""
    observations = []
    for private in ("saffron", "indigo"):
        home = tmp_path / private
        home.mkdir()
        with sqlite3.connect(task / "registry.sqlite3") as original, sqlite3.connect(home / "registry.sqlite3") as db:
            original.backup(db)
        monkeypatch.setenv("AN_HOME", str(home))
        old = host("instruct", text=private, revision=0)
        assert host("conversation")["items"][0]["text"] == private
        with sqlite3.connect(home / "registry.sqlite3") as db:
            if rotation == "turn":
                db.execute("UPDATE objects SET body=? WHERE kind='turn' AND id='t'", (json.dumps("next"),))
            elif rotation == "host":
                epoch, = db.execute("SELECT json_extract(body,'$') FROM objects WHERE kind='turn' AND id='t'").fetchone()
                db.execute("INSERT OR REPLACE INTO objects VALUES('host_policy',?,?)",
                           (epoch, json.dumps({"default": "ask", "effects": [], "revision": "next"})))
            else:
                db.execute("UPDATE objects SET body=json_set(body,'$.workspace','w') WHERE kind='task' AND id='t'")
                db.execute("""INSERT OR REPLACE INTO objects VALUES('workspace','w','{"policy":{"revision":"next"}}')""")
        new = host("instruct", text="continue", revision=0)
        assert old["authority"] != new["authority"]
        with sqlite3.connect(home / "registry.sqlite3") as db:
            db.execute("""UPDATE objects SET body=json_set(body,'$.events[1].time_ms',123,
                       '$.events[1].data.future_private',?) WHERE kind='graph' AND id='t'""", (private,))
        runner = make_runner(home)
        runner.command = [sys.executable, "-c", probe]
        try:
            runner.poll("t")
            until(lambda: runner.status("t")["state"] in ("failed", "idle"))
            assert runner.status("t")["state"] == "idle"
            observation = json.loads((session_directory(home) / "observation.json").read_text())
            assert [e["data"]["text"] for e in observation["events"]] == ["continue"]
            assert private not in json.dumps(observation)
            observations.append(observation)
        finally:
            runner.close()
    assert observations[0] == observations[1]


def test_runner_caches_probe_across_polls_until_upgrade_or_rollback(task, monkeypatch):
    import an_host.runner as runner_module

    probes = []
    probe = runner_module.probe_capabilities

    def counted_probe(binary):
        probes.append(binary)
        return probe(binary)

    monkeypatch.setattr(runner_module, "probe_capabilities", counted_probe)
    cursor = host("instruct", text="already handled", revision=0)["cursor"]
    host("submit", base_revision=0, instruction_cursor=cursor, idempotency_key="done",
         nodes=[{"id": "note", "kind": "delivery", "inputs": {"note": {"input": "note.txt"}}, "outputs": []}])
    # Proxy the selected CLI with the legacy wire shape and no capability verb.
    legacy = task / "an-v1"
    legacy.write_text(f"""#!{sys.executable}
import json, os, subprocess, sys
binary = {str(BINARY)!r}
args = sys.argv[1:]
if args == ["runner-capabilities"]:
    print("error: unrecognized subcommand 'runner-capabilities'", file=sys.stderr)
    sys.exit(2)
if args[-1] == "state":
    state = json.loads(subprocess.check_output([binary, *args]))
    for event in state["events"]:
        event.pop("instruction_ack", None)
    print(json.dumps(state))
else:
    os.execv(binary, [binary, *args])
""")
    legacy.chmod(0o700)
    current = make_runner(task)
    settings = {**config.load()["agent"], "command": current.command, "session_dir": True}
    old = Runner(str(legacy), settings, current.turns, current.mcp)
    saved = old.directory("t") / "cursor"
    saved.write_text("0")
    old.poll("t")
    assert "Upgrade" in old.status("t")["detail"]
    assert saved.read_text() == "0" and not wakes(task)
    old.poll("t")
    assert len(probes) == 1
    previous = legacy.read_text()
    legacy.write_text(f"#!{sys.executable}\nimport os, sys\nos.execv({str(BINARY)!r}, [{str(BINARY)!r}, *sys.argv[1:]])\n")
    old.poll("t")
    cursor = checkpoint(saved.parent)["cursor"]
    assert cursor == host("state")["cursor"]
    assert not wakes(task)
    host("instruct", text="wake after upgrade", revision=1)
    old.poll("t")
    until(lambda: len(messages()) == 1 and old.status("t")["state"] == "idle")
    cursor = checkpoint(saved.parent)["cursor"]
    assert len(probes) == 2
    replacement = task / "rollback"
    replacement.write_text(previous)
    replacement.chmod(0o700)
    replacement.replace(legacy)
    host("instruct", text="new work", revision=1)
    old.poll("t")
    assert "Upgrade" in old.status("t")["detail"]
    assert checkpoint(saved.parent)["cursor"] == cursor
    assert len(wakes(task)) == 1
    old.poll("t")
    assert len(probes) == 3
    old.close()


@pytest.mark.parametrize("configured", [True, False], ids=["agent", "no-agent"])
def test_task_view_falls_back_after_binary_rollback(task, configured):
    selected = task / "selected"
    selected.symlink_to(BINARY)
    old = task / "previous"
    actions = task / "actions"
    old.write_text(f"""#!{sys.executable}
import os, sys
args = sys.argv[1:]
with open({str(actions)!r}, "a") as log:
    print(args[-1], file=log)
if args == ["runner-capabilities"]:
    print('["instruction_ack"]')
    sys.exit(0)
if args[-1] == "summary":
    sys.exit(2)
os.execv({str(BINARY)!r}, [{str(BINARY)!r}, *args])
""")
    old.chmod(0o700)
    host("submit", base_revision=0, idempotency_key="publish",
         nodes=[{"id": "note", "kind": "delivery", "inputs": {"note": {"input": "note.txt"}}, "outputs": []}])
    settings = {**config.load()["agent"], "command": [sys.executable, str(FAKE)] if configured else None}
    options = dict(binary=str(selected), workspace=None, harness="studio", task="t", agent=settings)
    with controller(task / "scope", options) as (request, _):
        current = request("view", "t", {})
        old.replace(selected)
        for _ in range(2):
            view = request("view", "t", {})
            assert view["authorized"] and view["revision"] == 1
            assert view["permissions"] == current["permissions"] and len(view["permissions"]) == 1
            assert view["deliveries"] == current["deliveries"]
            if configured:
                assert "Upgrade" in view["agent"]["detail"]
            else:
                assert view["agent"]["reason"] == "connection"
        subprocess.run([BINARY, "permission", "end", "--task", "t"], capture_output=True, check=True)
        until(lambda: (task / "controllers/scope/closed/t").exists())
        public = request("view", "t", {})
        assert public["authorized"] is False and public["permissions"] == []
    logged = actions.read_text().splitlines()
    assert logged.count("runner-capabilities") == 1
    assert [a for a in logged if a in {"view", "state", "requests", "deliveries", "summary"}] == (
        ["view", "state", "view", "requests", "deliveries"] * 2 + ["view", "deliveries"])


def test_transient_probe_retries_without_binary_change(task, monkeypatch):
    import an_host.runner as module
    runner = make_runner(task)
    now = 100
    calls = []
    real = subprocess.run
    def attempt(args, **kwargs):
        if args[1:] != ["runner-capabilities"]:
            return real(args, **kwargs)
        calls.append(now)
        if len(calls) == 1:
            raise subprocess.TimeoutExpired(args, 5)
        if len(calls) == 2:
            raise OSError("temporary spawn failure")
        if len(calls) == 3:
            return subprocess.CompletedProcess(args, 2, b"", b"temporarily unavailable")
        return real(args, **kwargs)
    monkeypatch.setattr(module.subprocess, "run", attempt)
    monkeypatch.setattr(module.time, "monotonic", lambda: now)
    for now in (100, 100.5, 101, 102, 103, 106):
        assert not runner.wakes_enabled
    assert calls == [100, 101, 103]
    now = 107
    assert runner.wakes_enabled and runner.wakes_enabled
    assert calls == [100, 101, 103, 107]


def test_selected_symlink_survives_connect_upgrade_and_rollback(task, monkeypatch):
    from an_host import client, protocol
    selected = task / "an-link"
    selected.symlink_to(BINARY)
    selected_options = []
    def hello(_, message):
        selected_options.append(message["options"]["binary"])
        return {"protocol": 2, "capabilities": protocol.required_capabilities(), "instance": "fixture"}
    monkeypatch.setattr(client, "call", hello)
    client.connect(str(selected), "t", None, "studio", config.load()["agent"])
    assert selected_options == [str(selected)]
    runner = make_runner(task, selected_options[0])
    assert runner.wakes_enabled
    old = task / "old"
    old.write_text(f"#!{sys.executable}\nprint('[]')\n")
    old.chmod(0o700)
    for target, expected in [(old, False), (BINARY, True)]:
        link = task / "next"
        link.symlink_to(target)
        link.replace(selected)
        assert runner.wakes_enabled is expected


def test_late_adapter_result_stays_in_its_assigned_session(task):
    runner = make_runner(task)
    old = host("instruct", revision=0, text="first")
    old_session = runner.directory("t") / old["authority"]
    command = """
from pathlib import Path
import json, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
wake = json.load(sys.stdin)
assert Path(wake['session_dir']) == Path.cwd()
Path('started').touch()
while not Path('finish').exists(): time.sleep(.01)
Path('thread').write_text('late old result')
"""
    try:
        runner.command = [sys.executable, "-c", command]
        runner.poll("t")
        until(lambda: (old_session / "started").exists())
        rotate_policy(task)
        new = host("instruct", revision=0, text="second")
        runner.poll("t")  # revoke, then let the old adapter return during its exit grace
        (old_session / "finish").touch()
        until(lambda: "t" not in runner.procs)
        assert (old_session / "thread").read_text() == "late old result"
        runner.command = [sys.executable, "-c",
                          "from pathlib import Path; assert not Path('thread').exists(); Path('thread').write_text('new')"]
        runner.poll("t")
        until(lambda: runner.status("t")["state"] == "idle")
        assert (runner.directory("t") / new["authority"] / "thread").read_text() == "new"
        assert checkpoint(runner.directory("t"))["cursor"] == new["cursor"]
    finally:
        runner.close()


@pytest.mark.parametrize("launcher", ["wrapper", "other-interpreter", "python-options", "custom"])
def test_session_dir_probe_only_runs_the_configured_direct_adapter(task, launcher):
    runner = make_runner(task, session_dir=False)
    session = session_directory(task)
    adapter = task / "codex_agent.py"
    adapter.write_text("from pathlib import Path\nPath('ran-script').touch()\nprint('[\"session-dir\"]')\n")
    wrapper = task / "wrapper"
    wrapper.write_text(f"#!{sys.executable}\nfrom pathlib import Path\nPath('ran-launcher').touch()\n")
    wrapper.chmod(0o700)
    if launcher == "wrapper":
        command = [sys.executable, str(wrapper), str(adapter)]
    elif launcher == "other-interpreter":
        command = [str(wrapper), str(adapter)]
    elif launcher == "python-options":
        command = [sys.executable, "-I", str(adapter)]
    else:
        command = [str(wrapper)]
    runner.command = command
    cursor = host("instruct", text="only run the configured command", revision=0)["cursor"]
    try:
        runner.poll("t")
        assert not (session / "ran-script").exists()
        assert not (session / "ran-launcher").exists()
        assert "agent.session_dir" in runner.status("t").get("detail", "")
        assert checkpoint(runner.directory("t"))["cursor"] == 0
        declared = make_runner(task, session_dir=True)
        declared.command = command
        try:
            declared.poll("t")
            until(lambda: declared.status("t")["state"] == "idle")
            assert checkpoint(declared.directory("t"))["cursor"] == cursor
            assert (session / "ran-script").exists() == (launcher == "python-options")
            assert (session / "ran-launcher").exists() == (launcher != "python-options")
        finally:
            declared.close()
    finally:
        runner.close()


@pytest.mark.parametrize("bulk", ["error", "missing", "partial"])
def test_bulk_poll_failure_verifies_each_running_wake(task, monkeypatch, bulk):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    with sqlite3.connect(task / "registry.sqlite3") as db:
        db.execute("""INSERT INTO objects VALUES('task','other','{"work":{},"inputs":{}}')""")
    keys = json.loads(subprocess.check_output([BINARY, "permission", "begin", "--task", "other"]))
    runner.turns["other"] = keys["turn"]
    runner.mcp["other"] = {"an": {"command": str(BINARY), "args": ["mcp", "--task", "other"], "env": {}}}
    reads = []
    unavailable = False
    commands = runner.commands

    def read(argv, body, turn, **kwargs):
        if argv == ["task-cursors"]:
            assert 0 < kwargs["timeout"] <= 5
            if bulk == "error":
                raise ValueError("temporary read failure")
            return {} if bulk == "missing" else {"t": {"active": False}, "other": {"active": True}}
        if argv[-1] == "wake-monitor":
            reads.append(argv[2])
            assert 0 < kwargs["timeout"] <= 5
            if unavailable:
                raise subprocess.TimeoutExpired(argv, kwargs["timeout"])
        return commands(argv, body, turn, **kwargs)

    try:
        for task_id in runner.turns:
            runner.an(task_id, "instruct", {"revision": 0, "text": "start"})
            runner.poll(task_id)
        first, other = (runner.procs[t] for t in ("t", "other"))
        runner.an("other", "control", {"action": "stop"})
        monkeypatch.setattr(runner, "commands", read)
        # Exercise the actual workspace loop, including its missing-row handling.
        def finish_cycle(_):
            until(lambda: not runner.workers)
            runner.stop_event.set()
        monkeypatch.setattr(runner.stop_event, "wait", finish_cycle)
        runner.loop()
        assert sorted(reads) == ["other", "t"]
        assert first.proc.poll() is None
        other.finisher.join(timeout=3)
        assert not other.finisher.is_alive()
        assert runner.status("t")["state"] == "running"

        unavailable = True
        runner.poll("t")
        runner.poll("t")
        assert reads.count("t") == 2  # Repeated timeouts back off.
        assert first.proc.poll() is None
        assert runner.status("t")["state"] == "running"
        unavailable = False
        runner.an("t", "control", {"action": "stop"})
        def retried():
            runner.poll("t")
            return reads.count("t") == 3
        until(retried, timeout=4)
        first.finisher.join(timeout=3)
        assert not first.finisher.is_alive()
    finally:
        runner.close()


def test_workspace_cursor_read_backs_off_while_task_checks_continue(task, monkeypatch):
    from an_host import runner as module
    from types import SimpleNamespace

    runner = make_runner(task)
    ticks = iter([100, 100.5, 101, 102, 103, 103.5])
    now = next(ticks)
    reads, checks = [], []
    def bulk(_):
        reads.append(now)
        return {} if len(reads) <= 2 else {"t": {"cursor": 1}}
    def tick(_):
        nonlocal now
        now = next(ticks, None)
        if now is None:
            runner.stop_event.set()

    monkeypatch.setattr(module, "time", SimpleNamespace(monotonic=lambda: now))
    monkeypatch.setattr(runner, "cursor_rows", bulk)
    monkeypatch.setattr(runner, "dispatch_poll", lambda task_id, row, observed: checks.append(row.get("cursor")))
    monkeypatch.setattr(runner.stop_event, "wait", tick)
    runner.loop()
    assert reads == [100, 101, 103, 103.5]
    assert checks == [None, None, None, None, 1, 1]


@pytest.mark.parametrize("workspace", [False, True], ids=["one-task", "busy-neighbor"])
def test_bulk_authority_change_ends_wake_before_any_graph_read(task, monkeypatch, workspace):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    host("instruct", text="start", revision=0)
    try:
        runner.poll("t")
        wake = runner.procs["t"]
        rotate_policy(task)
        reads = []
        def blocked(task_id, action, body):
            reads.append(task_id)
            if task_id == "neighbor":
                # A slow read for the first task must not hold up a known rotation
                # later in the same workspace snapshot.
                wake.finisher.join(timeout=2)
                assert not wake.finisher.is_alive()
            raise OSError("graph unavailable")
        monkeypatch.setattr(runner, "an", blocked)
        if workspace:
            current = runner.cursor_rows(runner.turns)["t"]
            runner.turns = {"neighbor": "test", **runner.turns}
            monkeypatch.setattr(runner, "cursor_rows", lambda _: {"t": current, "neighbor": current})
            def finish_cycle(_):
                until(lambda: not runner.workers)
                runner.stop_event.set()
            monkeypatch.setattr(runner.stop_event, "wait", finish_cycle)
            runner.loop()
        else:
            runner.poll("t")
        wake.finisher.join(timeout=3)
        assert reads == (["neighbor"] if workspace else [])
        assert not wake.finisher.is_alive()
        assert "authority changed" in checkpoint(runner.directory("t"))["detail"]
    finally:
        runner.close()


@pytest.mark.parametrize("bulk_missing", [False, True])
def test_running_wake_graph_subprocess_timeout(task, monkeypatch, bulk_missing):
    from an_host import runner as module

    selected = task / "selected"
    stalled = task / "stall-read"
    selected.write_text(f"""#!{sys.executable}
import os, sys, time
from pathlib import Path
if sys.argv[-1] == "wake-monitor" and Path({str(stalled)!r}).exists():
    time.sleep(3)
os.execv({str(BINARY)!r}, [{str(BINARY)!r}, *sys.argv[1:]])
""")
    selected.chmod(0o700)
    runner = make_runner(task, selected)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    try:
        host("instruct", text="start", revision=0)
        runner.poll("t")
        wake = runner.procs["t"]
        host("instruct", text="unread", revision=0)
        stalled.touch()
        monkeypatch.setattr(module, "POLL_TIMEOUT_S", 0.3)
        runner.poll("t", {} if bulk_missing else None)
        assert wake.proc.poll() is None
        assert "Retrying" in runner.status("t").get("detail", "")
        rotate_policy(task)
        runner.poll("t")  # Bulk evidence of rotation takes priority during backoff.
        wake.finisher.join(timeout=2)
        assert not wake.finisher.is_alive()
        assert "authority changed" in checkpoint(runner.directory("t"))["detail"]
    finally:
        runner.close()


@pytest.mark.parametrize("outcome", ["idle", "failed"])
@pytest.mark.parametrize("invalid", ["cursor", "batch"])
def test_successful_idle_poll_clears_only_the_verification_error(task, monkeypatch, outcome, invalid):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "pass" if outcome == "idle" else "raise SystemExit(17)"]
    host("instruct", text="one wake", revision=0)
    try:
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        previous = runner.status("t")
        saved = checkpoint(runner.directory("t"))
        assert previous["state"] == outcome
        if invalid == "cursor":
            runner.poll("t", {})
        else:
            row = runner.cursor_rows(runner.turns)["t"]
            with monkeypatch.context() as patch:
                patch.setattr(runner, "an", lambda *_: {})
                runner.poll("t", {**row, "cursor": saved["cursor"] + 1})
            assert "Retrying" in runner.status("t")["detail"]
        assert runner.status("t") != previous
        runner.poll("t")
        assert runner.status("t") == previous
        assert checkpoint(runner.directory("t")) == saved
    finally:
        runner.close()


@pytest.mark.parametrize("fault", ["timeout", "partial", "error"])
def test_new_tip_bypasses_monitor_retry_and_stop_escalates_without_polls(task, monkeypatch, fault):
    from an_host import runner as module
    from an_host.supervision import Phase

    monkeypatch.setattr(module, "WAKE_EXIT_GRACE_S", 0.25)
    runner = make_runner(task)
    session = session_directory(task)
    runner.command = [sys.executable, "-c", """
import signal, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
Path('ready').touch()
time.sleep(30)
"""]
    try:
        host("instruct", revision=0, text="hold")
        runner.poll("t")
        wake = runner.procs["t"]
        until(lambda: (session / "ready").exists())
        host("instruct", revision=0, text="next")
        reads = []
        real = runner.an
        def observe(task_id, action, body):
            assert action == "wake-monitor"
            reads.append(action)
            if len(reads) == 1:
                if fault == "timeout":
                    raise subprocess.TimeoutExpired([action], 5)
                if fault == "error":
                    raise ValueError("unavailable")
                return {"verifiable": True, "stop_cursor": 100, "authority": "0" * 64}
            return real(task_id, action, body)
        monkeypatch.setattr(runner, "an", observe)
        runner.poll("t")
        runner.poll("t")
        assert len(reads) == 1 and wake.state.phase == Phase.RUNNING
        host("control", action="stop")
        runner.poll("t")  # This tip has never failed.
        assert len(reads) == 2
        wake.finisher.join(timeout=2)
        assert not wake.finisher.is_alive()
        saved = checkpoint(runner.directory("t"))
        assert [phase for phase, _ in saved["transitions"]] == [
            "launching", "running", "stopping", "killing", "ended"]
        assert saved["cursor"] == 1 and "Stop" in saved["detail"]
    finally:
        runner.close()


def test_blocked_scheduler_finishes_while_neighbor_is_supervised(task, monkeypatch):
    from an_host import runner as module

    selected = task / "selected"
    entered, release, completed = (task / name for name in ("entered", "release", "completed"))
    selected.write_text(f"""#!{sys.executable}
import os, sys, subprocess, time
from pathlib import Path
args = sys.argv[1:]
if args == ["graph", "--task", "slow", "wake-batch"]:
    Path({str(entered)!r}).touch()
    while not Path({str(release)!r}).exists(): time.sleep(.01)
    code = subprocess.call([{str(BINARY)!r}, *args])
    Path({str(completed)!r}).touch()
    sys.exit(code)
os.execv({str(BINARY)!r}, [{str(BINARY)!r}, *args])
""")
    selected.chmod(0o700)
    runner = make_runner(task, selected)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    try:
        host("instruct", revision=0, text="start")
        runner.poll("t")
        wake = runner.procs["t"]
        with sqlite3.connect(task / "registry.sqlite3") as db:
            db.execute("""INSERT INTO objects VALUES('task','slow','{"work":{},"inputs":{}}')""")
        keys = json.loads(subprocess.check_output([BINARY, "permission", "begin", "--task", "slow"]))
        runner.turns["slow"] = keys["turn"]
        runner.mcp["slow"] = runner.mcp["t"]
        runner.an("slow", "instruct", {"revision": 0, "text": "pending"})
        monkeypatch.setattr(module, "POLL_TIMEOUT_S", .75)
        runner.start()
        until(entered.exists)
        host("control", action="stop")
        wake.finisher.join(timeout=3)
        assert not wake.finisher.is_alive() and not completed.exists()
        # Even closing the controller lets the scheduler complete naturally.
        runner.close()
        time.sleep(.8)
        release.touch()
        until(completed.exists)
        until(lambda: not runner.workers)
        assert checkpoint(runner.directory("slow"))["cursor"] == 0
    finally:
        release.touch()
        runner.close()


@pytest.mark.parametrize("boundary", ["before", "during"])
def test_controller_exit_during_admission_preserves_delivery(task, boundary):
    # Freeze only the controller side of the handoff. The admission process,
    # when started, must publish its own receipt and survive the controller.
    pilot = """
import sys, time
from pathlib import Path
from test_runner import make_runner
from an_host import runner as module
home, boundary = Path(sys.argv[1]), sys.argv[2]
runner = make_runner(home)
popen = module.subprocess.Popen
def freeze():
    (home / "boundary").touch()
    time.sleep(30)
def spawn(args, *a, **kw):
    is_broker = len(args) > 3 and str(args[3]).endswith("wake_process.py")
    if is_broker and boundary == "before":
        freeze()
    child = popen(args, *a, **kw)
    if is_broker and boundary == "during":
        freeze()
    return child
module.subprocess.Popen = spawn
runner.poll("t")
"""
    cursor = host("instruct", revision=0, text="one handoff")["cursor"]
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(map(str, [ROOT / "studio", FAKE.parent]))}
    proc = subprocess.Popen([sys.executable, "-c", pilot, str(task), boundary], env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        until(lambda: (task / "boundary").exists())
    finally:
        proc.kill()
        proc.wait(timeout=5)
    directory = task / "agents/t"
    if boundary == "before":
        assert checkpoint(directory)["cursor"] == 0
    else:
        until(lambda: checkpoint(directory)["cursor"] == cursor)
    restarted = make_runner(task)
    restarted.start()
    try:
        until(lambda: len(messages()) == 1)
        second = host("instruct", revision=0, text="next")["cursor"]
        until(lambda: len(messages()) == 2 and restarted.status("t")["state"] == "idle")
        assert [w["cursor"] for w in wakes(task)] == [cursor, second]
        assert checkpoint(directory)["cursor"] >= second
        assert [m.split("收到：")[-1] for m in messages()] == ["one handoff", "next"]
    finally:
        restarted.close()


def test_replacement_during_probe_cannot_cache_a_verdict_for_the_old_file(task, monkeypatch):
    from an_host import runner as module

    selected = task / "selected"
    selected.symlink_to(BINARY)
    old = task / "old"
    old.touch(mode=0o700)
    runner = make_runner(task, selected)
    calls = []
    def probe(_):
        calls.append(True)
        if len(calls) == 1:
            link = task / "replacement"
            link.symlink_to(old)
            link.replace(selected)
            return frozenset()
        return module.REQUIRED
    monkeypatch.setattr(module, "probe_capabilities", probe)
    assert runner.capabilities is None
    selected.unlink()
    selected.symlink_to(BINARY)
    assert runner.wakes_enabled and len(calls) == 2


def test_lost_admission_proof_holds_unread_cursor(task, monkeypatch):
    from an_host import wake_process
    from an_host.runner import save_checkpoint

    runner = make_runner(task)
    cursor = host("instruct", revision=0, text="one")
    directory = runner.directory("t")
    save_checkpoint(directory, {"cursor": cursor["cursor"]}, name="cursor.launch")
    def crashed():
        raise SystemExit  # Broker death, ambiguous whether exec succeeded.
    claim = (directory / "cursor.launch").replace(directory / "cursor.admitting")
    with pytest.raises(SystemExit):
        wake_process.start_claimed(claim, crashed)
    monkeypatch.setattr(runner, "an", lambda *_: pytest.fail("replayed an uncertain admission"))
    for _ in range(2):
        runner.poll("t")
    assert checkpoint(directory)["cursor"] == 0 and "held" in runner.status("t")["detail"]


@pytest.mark.parametrize("direct", [False, True], ids=["command", "direct-python"])
def test_binary_replacement_before_claim_retries_unread_batch(task, monkeypatch, direct):
    from an_host import runner as module

    selected = task / "selected"
    selected.symlink_to(BINARY)
    runner = make_runner(task, selected)
    script = task / ("codex_agent.py" if direct else "agent.py")
    script.write_text("""
import sys
from pathlib import Path
if '--an-wake-capabilities' in sys.argv:
    print('["session-dir"]')
else:
    Path('handled').touch()
""")
    runner.command = [sys.executable, str(script)]
    updated = task / "updated"
    updated.touch(mode=0o700)
    probes = []
    probe = module.probe_capabilities
    def count_probe(path):
        probes.append(1)
        return probe(path)

    popen = subprocess.Popen
    def replace_at_broker(argv, *args, **kwargs):
        if len(argv) > 3 and str(argv[3]).endswith("wake_process.py"):
            link = task / "next"
            link.symlink_to(updated)
            link.replace(selected)
        return popen(argv, *args, **kwargs)

    monkeypatch.setattr(module, "probe_capabilities", count_probe)
    directory = runner.directory("t")
    session = session_directory(task)
    cursor = host("instruct", revision=0, text="retry on original binary")["cursor"]
    try:
        with monkeypatch.context() as patch:
            patch.setattr(subprocess, "Popen", replace_at_broker)
            runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert checkpoint(directory)["cursor"] == 0 and not (directory / "cursor.admitting").exists()
        assert "binary changed before claim" in checkpoint(directory)["detail"]
        assert not (session / "handled").exists()
        selected.unlink()
        selected.symlink_to(BINARY)
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert len(probes) == 2 and checkpoint(directory)["cursor"] == cursor
        assert (session / "handled").exists()
    finally:
        runner.close()
