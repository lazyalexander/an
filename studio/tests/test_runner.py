"""The agent runner wakes the agent on the person's actions, once, under controls."""

import json
import os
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


def make_runner(home, binary=BINARY):
    settings = {**config.load()["agent"], "command": [sys.executable, str(FAKE)], "poll_ms": 50,
                "timeout_s": 30}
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
    path = home / "agents" / "t" / "wakes"
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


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
    settings = {**config.load()["agent"], "command": [sys.executable, str(FAKE)], "poll_ms": 50}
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
    assert restarted.status("t")["detail"] == "bad \ufffd bytes"
    directory = restarted.directory("t")
    assert (directory / "last-wake.log").read_text() == "started\n\n--- stderr ---\nbad \ufffd bytes"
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
    directory = runner.directory("t")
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
            cursor = checkpoint(directory)["cursor"]
            runner.poll("t")
            assert checkpoint(directory)["cursor"] == cursor
            assert "t" not in runner.procs
        else:
            assert runner.status("t")["state"] == "failed"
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
                   agent={**config.load()["agent"], "command": command, "poll_ms": 30})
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
    directory = runner.directory("t")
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

    wake = {"task": "t", "state_dir": str(task), "cursor": 17, "authority": "a" * 64,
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
    assert calls.with_suffix(".revoked").exists()
    first, held, fresh = map(json.loads, calls.read_text().splitlines())
    assert held[0] == first[1]
    assert fresh[0] is None and fresh[1] != held[1]
    assert "pending work" in fresh[2] and "hold this wake" not in fresh[2]


def test_rotation_between_projection_and_delegation_retries_unread_events(task, monkeypatch):
    runner = make_runner(task)
    commands = runner.commands

    def rotate_before_delegate(command, body, turn):
        if command[:2] == ["permission", "delegate"]:
            rotate_policy(task)
            host("instruct", text="new instruction", revision=0)
        return commands(command, body, turn)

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
del payload['mcp_servers'], payload['state_dir']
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
            observation = json.loads((runner.directory("t") / "observation.json").read_text())
            assert [e["data"]["text"] for e in observation["events"]] == ["continue"]
            assert private not in json.dumps(observation)
            observations.append(observation)
        finally:
            runner.close()
    assert observations[0] == observations[1]


def test_runner_caches_probe_across_polls_until_upgrade_or_rollback(task, monkeypatch):
    import an_host.runner as runner_module

    probes = []
    probe = runner_module.supports_instruction_ack

    def counted_probe(binary):
        probes.append(binary)
        return probe(binary)

    monkeypatch.setattr(runner_module, "supports_instruction_ack", counted_probe)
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
    settings = {**config.load()["agent"], "command": current.command}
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
