"""A workspace keeps handling instructions after its Studio process exits."""
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import time
from urllib.request import Request, urlopen

import pytest

from an_host.client import call, connect, controller_directory
from orchestrator.config import load

STUDIO = Path(__file__).resolve().parents[1]
BINARY = STUDIO.parent / "target/debug/an"


def setup_workspace(tmp_path):
    with sqlite3.connect(tmp_path / "registry.sqlite3") as db:
        db.execute("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")
        db.execute("INSERT INTO objects VALUES('image','demo','\"demo\"')")
    workspace = json.loads(subprocess.check_output(
        [BINARY, "workspace", "create", "--spool", "demo"]))["workspace"]
    config = tmp_path / "runner.toml"
    config.write_text("[agent]\npoll_ms = 1000\ncommand = " +
                      json.dumps([sys.executable, str(STUDIO / "tests/fake_agent.py")]))
    return workspace, config


def test_workspace_controller_runs_with_only_headless_files(tmp_path, monkeypatch):
    monkeypatch.setenv("AN_HOME", str(tmp_path))
    monkeypatch.delenv("PYTHONPATH", raising=False)
    workspace, _ = setup_workspace(tmp_path)
    install = tmp_path / "headless"
    shutil.copytree(STUDIO / "an_host", install / "an_host",
                    ignore=shutil.ignore_patterns("__pycache__"))
    (install / "config").mkdir()
    shutil.copyfile(STUDIO / "config/studio.json", install / "config/studio.json")

    cli = [sys.executable, "-m", "an_host", "--an", str(BINARY), "--workspace", workspace]
    try:
        task = json.loads(subprocess.check_output([*cli, "start", "headless review"],
                                                  cwd=install, timeout=15))["task"]
        with sqlite3.connect(tmp_path / "registry.sqlite3") as db:
            graph = json.loads(db.execute("SELECT body FROM objects WHERE kind='graph' AND id=?",
                                          [task]).fetchone()[0])
        assert graph["events"][0]["data"]["text"] == "headless review"
    finally:
        subprocess.run([*cli, "stop"], cwd=install, check=True, timeout=10)


@pytest.mark.parametrize("scope", ["task", "workspace"])
@pytest.mark.parametrize("explicit_default", [False, True], ids=["legacy", "explicit-off"])
def test_legacy_detached_controller_reconnect_and_stop(tmp_path, monkeypatch, scope, explicit_default):
    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, _ = setup_workspace(tmp_path)
    if scope == "task":
        selector = ["--harness", "studio", "--session", "legacy"]
        subprocess.run([BINARY, "workspace", "bind", workspace, *selector], capture_output=True, check=True)
        task = json.loads(subprocess.check_output([BINARY, "task", "new", *selector]))["task"]
        turn = json.loads(subprocess.check_output([BINARY, "permission", "begin", "--task", task]))["controller"]
        monkeypatch.setenv("AN_TURN", turn)
        workspace = None
    else:
        task = None
    target = ["--task", task] if task else ["--workspace", workspace]
    agent = load()["agent"]
    stored = dict(agent)
    if not explicit_default:
        del stored["plan_review_required"]
    _, directory = controller_directory(task, workspace, "studio", create=True)
    options = dict(binary=str(BINARY.resolve()), task=task, workspace=workspace, harness="studio", agent=stored)
    # Start the real exact-comparison server with the persisted option shape,
    # independently of the new client's handshake and launcher.
    server = subprocess.Popen([sys.executable, "-m", "an_host.server", str(directory)], cwd=STUDIO,
                              stdin=subprocess.PIPE, text=True, start_new_session=True)
    config = tmp_path / "enabled.toml"
    config.write_text("[agent]\nplan_review_required = true\n")
    try:
        with server.stdin:
            json.dump(options, server.stdin)
        deadline = time.monotonic() + 5
        while True:
            try:
                call(directory, dict(action="connect", options=options))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                pass
            if server.poll() is not None or time.monotonic() >= deadline:
                pytest.fail("Detached controller did not start")
            time.sleep(.02)
        reconnected = connect(str(BINARY), task, workspace, "studio", agent)
        current = task or reconnected("start", None, {"text": "legacy workspace"})["task"]
        assert reconnected("view", current, {})["authorized"]
        with pytest.raises(ValueError, match="Controller configuration changed"):
            connect(str(BINARY), task, workspace, "studio", load(config)["agent"])
        subprocess.run([sys.executable, "-m", "an_host", *target, "--config", str(config), "stop"],
                       cwd=STUDIO, capture_output=True, check=True, timeout=10)
        assert server.wait(timeout=5) == 0
    finally:
        if server.poll() is None:
            server.terminate()
            server.wait(timeout=5)


def test_restart_studio(tmp_path, monkeypatch):
    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, config = setup_workspace(tmp_path)
    args = [sys.executable, "-m", "orchestrator", "--workspace", workspace, "--an", str(BINARY),
            "--port", "0", "--config", str(config)]

    def launch():
        process = subprocess.Popen(args, cwd=STUDIO, stdout=subprocess.PIPE, text=True)
        line = process.stdout.readline()
        assert line.startswith("macro UI: "), line
        url, key = line.strip().split()[-1].split("#")

        def api(action, body, task=""):
            req = Request(url.replace("/ui", "/api/") + action, json.dumps(body).encode(),
                          {"Authorization": "Bearer " + key, "X-An-Task": task})
            with urlopen(req, timeout=10) as reply:
                return json.load(reply)

        return process, api

    request = connect(str(BINARY), None, workspace, "studio", load(config)["agent"])
    proc = None
    try:
        proc, api = launch()
        task = api("start", {"text": "first"})["task"]
        proc.terminate()
        proc.wait(timeout=5)
        request("instruct", task, {"text": "while offline", "revision": 0})
        wait_for_reply(request, task, "while offline")
        proc, api = launch()
        assert api("view", {}, task)["authorized"]
    finally:
        if proc is not None:
            proc.terminate()
            proc.wait(timeout=5)
        request("host-stop", None, {})


def test_host_restores_task_and_keeps_runner_cursor(tmp_path, monkeypatch):
    from an_host.controller import controller

    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, config = setup_workspace(tmp_path)
    options = dict(binary=str(BINARY), workspace=workspace, harness="studio", task=None,
                   agent=load(config)["agent"])
    directory = tmp_path / "scope"
    with controller(directory, options) as (request, _):
        task = request("start", None, {"text": "first"})["task"]
        wait_for_reply(request, task, "first")
    with controller(directory, options) as (request, _):
        assert request("view", task, {})["authorized"]
        request("instruct", task, {"text": "second", "revision": 0})
        wait_for_reply(request, task, "second")
    wakes = (tmp_path / "agents" / task / "wakes").read_text().splitlines()
    assert len(wakes) == 2


def wait_for_reply(request, task, text):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        view = request("view", task, {})
        if "收到：" + text in json.dumps(view, ensure_ascii=False):
            return
        time.sleep(0.1)
    raise AssertionError(view)


def test_presentation_import_boundary():
    import ast
    import tomllib

    rules = tomllib.loads((STUDIO / "architecture.toml").read_text())["architecture"]
    module = ast.parse((STUDIO / rules["presentation"]).read_text())
    imports = set()
    for node in ast.walk(module):
        if isinstance(node, ast.Import):
            imports.update(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom):
            if node.module:
                imports.add(node.module)
                imports.update(f"{node.module}.{alias.name}" for alias in node.names)
            elif node.level:
                imports.update(f"orchestrator.{alias.name}" for alias in node.names)
    for name in imports:
        assert not any(name == root or name.startswith(root + ".")
                       for root in rules["forbidden_imports"]), name
        if name == "an_host" or name.startswith("an_host."):
            assert any(name == root or name.startswith(root + ".")
                       for root in rules["host_imports"]), name


def test_ended_turn_retires_even_without_agent(tmp_path, monkeypatch):
    from an_host.controller import controller

    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, _ = setup_workspace(tmp_path)
    options = dict(binary=str(BINARY), workspace=workspace, harness="studio", task=None,
                   agent={**load()["agent"], "command": None})
    with controller(tmp_path / "scope", options) as (request, servers):
        task = request("start", None, {"text": "retire"})["task"]
        turn = json.loads((tmp_path / "controllers/scope/tasks.json").read_text())[task]["owner"]
        subprocess.run([BINARY, "permission", "end", "--task", task],
                       env={**os.environ, "AN_TURN": turn}, check=True)
        file = tmp_path / "controllers/scope/tasks.json"
        deadline = time.monotonic() + 5
        while task in json.loads(file.read_text()) and time.monotonic() < deadline:
            time.sleep(.05)
        credentials_retired = task not in servers and turn not in file.read_text()
        assert credentials_retired
        assert not request("view", task, {})["authorized"]


@pytest.mark.parametrize("opt_in", [False, True], ids=["default", "enabled"])
def test_workspace_task_plan_review_is_opt_in(tmp_path, monkeypatch, opt_in):
    from an_host.controller import controller
    from fake_agent import Mcp

    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, _ = setup_workspace(tmp_path)
    override = None
    if opt_in:
        override = tmp_path / "studio.toml"
        override.write_text("[agent]\nplan_review_required = true\n")
    options = dict(binary=str(BINARY), workspace=workspace, harness="studio", task=None,
                   agent=load(override)["agent"])
    with controller(tmp_path / "scope", options) as (request, servers):
        task = request("start", None, {"text": "review the draft"})["task"]
        agent = Mcp(servers[task]["an"])
        try:
            tools = agent.tools()
            assert ("an_plan_propose" in tools) == opt_in
            assert ("an_scope_propose" in tools) != opt_in
            assert agent.tool("an_graph_state", {})["plan_review_required"] == opt_in
            assert not any("review" in name or "decide" in name for name in tools)
            if not opt_in:
                spool = next(iter(agent.tool("an_state", {})["spools"]))
                route = {"operation": "publish", "origin": spool, "source": {"producer_port": "subgraph.json"},
                         "destination": "graph-metadata", "producer_argv": ["generate"]}
                card = agent.tool("an_scope_propose", {"routes": [route]})
                assert card["status"] == "pending"
                assert request("view", task, {})["intent"]["id"] == card["id"]
                assert request("intent-decide", task, {"id": card["id"], "decisions": ["allow"]})["status"] == "decided"
            conversation = request("conversation", task, {"limit": 1})
            assert conversation["items"][0]["text"] == "review the draft"
            assert conversation["next"] is None
            assert request("catalog", task, {}) == {"items": [], "next": None}
            assert request("plan-history", task, {}) == {"items": [], "next": None}
        finally:
            agent.close()


def test_agent_token_and_rotation(tmp_path, monkeypatch):
    from an_host.controller import controller
    from fake_agent import Mcp

    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, _ = setup_workspace(tmp_path)
    options = dict(binary=str(BINARY), workspace=workspace, harness="studio", task=None,
                   agent={**load()["agent"], "command": None, "poll_ms": 30})
    with controller(tmp_path / "scope", options) as (request, servers):
        task = request("start", None, {"text": "first"})["task"]
        server = servers[task]["an"]
        controller_absent = "AN_TURN" not in server["env"]
        assert controller_absent
        token = server["env"]["AN_AGENT_TOKEN"]
        for action in ("begin", "end", "delegate", "decide", "intent-decide", "policy"):
            # A caller can rename its own token. The host must verify the role.
            proc = subprocess.run([BINARY, "permission", action, "--task", task],
                                  env={**os.environ, "AN_TURN": token, "AN_AGENT_TOKEN": token},
                                  capture_output=True)
            assert proc.returncode and b"required" in proc.stderr, (action, proc.stderr)
        owner = json.loads((tmp_path / "controllers/scope/tasks.json").read_text())[task]["owner"]
        # A delegated client launched by the controller must still lose access on rotation.
        monkeypatch.setenv("AN_TURN", owner)
        stale = Mcp(server)
        try:
            subprocess.run([BINARY, "permission", "begin", "--task", task],
                           env={**os.environ, "AN_TURN": owner}, check=True, capture_output=True)
            import pytest
            with pytest.raises(RuntimeError, match="authority changed; this wake has ended"):
                stale.tool("an_state", {})
            deadline = time.monotonic() + 5
            while servers[task]["an"]["env"]["AN_AGENT_TOKEN"] == token and time.monotonic() < deadline:
                time.sleep(.03)
            fresh = Mcp(servers[task]["an"])
            try:
                fresh.tool("an_state", {})
                assert request("view", task, {})["authorized"]
            finally:
                fresh.close()
        finally:
            stale.close()


def test_disabled_agent_renders_waiting_for_connection(tmp_path, monkeypatch):
    from an_host.controller import controller
    from orchestrator.config import strings

    monkeypatch.setenv("AN_HOME", str(tmp_path))
    workspace, _ = setup_workspace(tmp_path)
    options = dict(binary=str(BINARY), workspace=workspace, harness="studio", task=None, agent=load()["agent"])
    with controller(tmp_path / "scope", options) as (request, _):
        task = request("start", None, {"text": "wait for agent"})["task"]
        view = request("view", task, {})
    graph_dir = STUDIO / "orchestrator/macro/graph"
    assert 'id="agent-state"' in (graph_dir / "index.html").read_text()
    # Execute the page's renderControls against its actual controller response.
    script = """
const fs = require("node:fs"), vm = require("node:vm");
const input = JSON.parse(fs.readFileSync(0, "utf8"));
const elements = {};
const context = {document: {
    getElementById: id => elements[id] ??= {replaceChildren() {}},
    createElement: () => ({})
}, location: {hash: ""}, sessionStorage: {getItem() {}}, fetch: () => new Promise(() => {}), input};
vm.runInNewContext(fs.readFileSync("graph.js", "utf8") +
    "\\nview = input.view; strings = input.strings; renderControls();", context);
process.stdout.write(elements["agent-state"].textContent);
"""
    output = subprocess.check_output(["node", "-e", script], cwd=graph_dir, text=True,
                                     input=json.dumps({"view": view, "strings": strings(load()["locale"])["graph"]}))
    assert output == "等待 Agent 连接"


def test_evidence_request_label_includes_selected_delivery_and_public_source():
    graph_dir = STUDIO / "orchestrator/macro/graph"
    script = """
const fs = require("node:fs"), vm = require("node:vm");
const context = {location: {hash: ""}, document: {getElementById: () => ({})},
    sessionStorage: {getItem() {}}, fetch: () => new Promise(() => {})};
vm.runInNewContext(fs.readFileSync("graph.js", "utf8"), context);
process.stdout.write(context.permissionScope({operation:"preview", evidence_type:"output",
    source:"editor", delivery:"selected"}));
"""
    label = subprocess.check_output(["node", "-e", script], cwd=graph_dir, text=True)
    assert label == "selected / editor / output"
