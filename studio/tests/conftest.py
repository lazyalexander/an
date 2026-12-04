from contextlib import contextmanager
from pathlib import Path
from zipfile import ZipFile

import pytest


def pytest_addoption(parser):
    parser.addoption("--previous-an", type=Path, help="Run rollback against the 5ca5eb38 binary")


@pytest.fixture
def previous_an(request, tmp_path):
    import sys

    selected = request.config.getoption("--previous-an")
    if selected is not None:
        return selected.resolve(strict=True)
    # Replay the real v1 cursor and graph-state responses on source-only installs.
    fixture = Path(__file__).with_name("fixtures") / "v1-stopped.json"
    current = Path(__file__).resolve().parents[2] / "target/debug/an"
    binary = tmp_path / "an-v1"
    binary.write_text(f"""#!{sys.executable}
import json, os, sys
if sys.argv[1] == 'runner-capabilities':
    print("error: unrecognized subcommand 'runner-capabilities'", file=sys.stderr)
    sys.exit(2)
if sys.argv[-1] == 'control':
    os.execv({str(current)!r}, [{str(current)!r}, *sys.argv[1:]])
with open({str(fixture)!r}) as stream:
    print(json.dumps(json.load(stream)[sys.argv[-1]]))
""")
    binary.chmod(0o700)
    return binary


@pytest.fixture
def previous_studio(tmp_path):
    # Real detached server, client and runner from 5ca5eb38. Self-contained
    # for shallow checkouts and source distributions without Git history.
    with ZipFile(Path(__file__).with_name("fixtures") / "controller-v1.zip") as fixture:
        fixture.extractall(tmp_path / "previous")
    return tmp_path / "previous/studio"


@pytest.fixture
def isolated_controller(tmp_path, monkeypatch):
    from an_host.client import stop

    @contextmanager
    def scope(*, task=None, workspace=None):
        with monkeypatch.context() as patch:
            patch.setenv("AN_HOME", str(tmp_path / "registry"))
            patch.delenv("AN_TURN", raising=False)
            try:
                yield
            finally:
                stop(task, workspace, "studio")

    return scope


@pytest.fixture
def render_agent_state():
    import json
    import subprocess
    from orchestrator.config import load, strings

    graph_dir = Path(__file__).resolve().parents[1] / "orchestrator/macro/graph"
    assert 'id="agent-state"' in (graph_dir / "index.html").read_text()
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
    def render(view):
        return subprocess.check_output(["node", "-e", script], cwd=graph_dir, text=True,
                                       input=json.dumps({"view": view, "strings": strings(load()["locale"])["graph"]}))
    return render
