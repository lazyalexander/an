"""Text and settings live in studio/config, never in code."""

import json
import re
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest
from orchestrator import config

STUDIO = Path(__file__).resolve().parent.parent
CJK = re.compile(r"[一-鿿]")
CODE = [p for root in ("orchestrator",)
        for p in (STUDIO / root).rglob("*")
        if p.suffix in {".py", ".js", ".html"} and "__pycache__" not in p.parts]


def _lookup(tree, key):
    node = tree
    for part in key.split("."):
        node = node[part]
    assert isinstance(node, str), key
    return node


def test_defaults_load_and_name_an_existing_locale():
    loaded = config.load()
    assert loaded["graph"]["poll_ms"] > 0
    assert "graph" in config.strings(loaded["locale"])


@pytest.mark.parametrize("override, message", [
    ({"graph": {"poll_msec": 5}}, "unknown setting graph.poll_msec"),
    ({"colour": "red"}, "unknown setting colour"),
    ({"graph": {"poll_ms": 0}}, "positive integer"),
    ({"graph": {"poll_ms": True}}, "positive integer"),
    ({"graph": 5}, "must be an object"),
    ({"agent": {"plan_review_required": "false"}}, "must be a boolean"),
    ({"agent": {"session_dir": "false"}}, "must be a boolean"),
    ({"locale": "xx-YY"}, "unknown locale"),
])
def test_overrides_reject_typos_and_bad_values(tmp_path, override, message):
    path = tmp_path / "studio.json"
    path.write_text(json.dumps(override))
    with pytest.raises(ValueError, match=message):
        config.load(path)


def test_override_replaces_a_known_setting(tmp_path):
    path = tmp_path / "studio.json"
    path.write_text(json.dumps({"graph": {"poll_ms": 250}}))
    loaded = config.load(path)
    assert loaded["graph"]["poll_ms"] == 250
    assert loaded["graph"]["panel_timeout_ms"] == config.load()["graph"]["panel_timeout_ms"]


def test_no_user_facing_text_is_hardcoded_in_code():
    offenders = [f"{p.relative_to(STUDIO)}:{n}"
                 for p in CODE
                 for n, line in enumerate(p.read_text(encoding="utf-8").splitlines(), 1)
                 if CJK.search(line)]
    assert offenders == []


def test_every_text_key_used_by_the_pages_and_docker_exists():
    strings = config.strings(config.load()["locale"])
    graph_dir = STUDIO / "orchestrator" / "macro" / "graph"
    script = (graph_dir / "graph.js").read_text(encoding="utf-8")
    html = (graph_dir / "index.html").read_text(encoding="utf-8")
    graph_keys = {k for k in re.findall(r'\bt\("([\w.]+)"', script) if not k.endswith(".")}
    graph_keys |= set(re.findall(r'data-t(?:-label|-placeholder)?="([\w.]+)"', html))
    graph_keys |= {f"status.{s}" for s in ("queued", "running", "waiting", "saving", "done",
                                           "failed", "unknown", "superseded",
                                           "permission_required", "cancelled")}
    graph_keys |= {f"evidence.{k}" for k in ("code", "work", "input", "log")}
    graph_keys |= {"instruction.stale", "instruction.sent"}
    graph_keys |= {f"stage.{k}" for k in ("agent", "driver", "running", "done", "failed", "stopped")}
    graph_keys |= {f"failure.{k}" for k in ("denied", "authority", "exit", "output", "budget",
                                            "declaration", "unknown", "other")}
    for key in graph_keys:
        _lookup(strings["graph"], key)

def _free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def test_task_page_serves_text_and_timing_from_config(isolated_controller):
    port = _free_port()
    with isolated_controller(task="t"):
        proc = subprocess.Popen(
            [sys.executable, "-m", "orchestrator", "--task", "t", "--an", "/usr/bin/false",
             "--port", str(port)], cwd=STUDIO, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            for _ in range(100):
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/config.json", timeout=1) as r:
                        served = json.loads(r.read())
                    break
                except OSError:
                    time.sleep(0.05)
            else:
                raise AssertionError("task page did not start")
        finally:
            proc.terminate()
            proc.wait(timeout=5)
    loaded = config.load()
    assert served["locale"] == loaded["locale"]
    assert served["settings"] == {"poll_ms": loaded["graph"]["poll_ms"],
                                  "panel_timeout_ms": loaded["graph"]["panel_timeout_ms"]}
    assert served["strings"] == config.strings(loaded["locale"])["graph"]
    assert "max_body_bytes" not in served["settings"]


def test_boot_rejects_a_misspelled_override(tmp_path, isolated_controller):
    bad = tmp_path / "studio.json"
    bad.write_text(json.dumps({"graph": {"poll": 5}}))
    with isolated_controller(task="example"):
        proc = subprocess.run([sys.executable, "-m", "orchestrator", "--task", "example",
                               "--config", str(bad)], cwd=STUDIO, capture_output=True,
                              text=True, timeout=30, check=False)
    assert proc.returncode == 2
    assert "unknown setting graph.poll" in proc.stderr


def test_task_page_labels_statuses_only_through_config():
    # Regression: a leftover hardcoded label table left `labels` undefined,
    # which stopped rendering before any panel could mount.
    script = (STUDIO / "orchestrator" / "macro" / "graph" / "graph.js").read_text(encoding="utf-8")
    assert "labels[" not in script
    assert "statusLabel(s.status)" in script


def test_workspace_studio_exposes_start_without_leaking_the_turn(isolated_controller):
    port = _free_port()
    with isolated_controller(workspace="w"):
        proc = subprocess.Popen(
            [sys.executable, "-m", "orchestrator", "--workspace", "w", "--an", "/usr/bin/false",
             "--port", str(port)], cwd=STUDIO, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True)
        try:
            url = proc.stdout.readline().strip().split("macro UI: ")[1]
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/config.json", timeout=2) as r:
                served = json.loads(r.read())
            assert served["workspace"] is True and served["task"] is None
            key = url.split("#", 1)[1]
            request = urllib.request.Request(
                f"http://127.0.0.1:{port}/api/view", data=b"{}", method="POST",
                headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"})
            try:
                urllib.request.urlopen(request, timeout=2)
                raise AssertionError("view without a task must fail")
            except urllib.error.HTTPError as exc:
                assert exc.code == 409 and b"Unknown task" in exc.read()
        finally:
            proc.terminate()
            proc.wait(timeout=5)
    assert "AN_TURN" not in json.dumps(served)


def test_headless_settings_do_not_require_locale_assets(tmp_path):
    from an_host.settings import load

    override = tmp_path / "headless.toml"
    override.write_text('locale = "uninstalled"\n[agent]\npoll_ms = 750\n')
    assert load(override)["agent"]["poll_ms"] == 750
    with pytest.raises(ValueError, match="unknown locale"):
        config.load(override)


def test_http_fixture_stops_only_its_own_controller(isolated_controller, previous_studio,
                                                   tmp_path, monkeypatch):
    from an_host.client import call, connect, controller_directory, stop

    # Leave the previous release at the default registry throughout the scoped startup.
    monkeypatch.setenv("HOME", str(tmp_path / "user"))
    monkeypatch.delenv("AN_HOME", raising=False)
    target = (None, "w", "studio")
    subprocess.run([sys.executable, "-m", "an_host", "--workspace", "w", "--an",
                    "/usr/bin/false", "serve"], cwd=previous_studio, check=True, timeout=10)
    _, original = controller_directory(*target)
    previous_options = dict(binary="/usr/bin/false", task=None, workspace="w", harness="studio",
                            agent=json.loads((previous_studio / "config/studio.json").read_text())["agent"])
    try:
        with isolated_controller(workspace="w"):
            connect("/usr/bin/false", *target, config.load()["agent"])
            _, isolated = controller_directory(*target)
            assert isolated != original
        with pytest.raises((FileNotFoundError, ConnectionRefusedError)):
            call(isolated, {"action": "connect"})
        assert call(original, {"action": "connect", "options": previous_options}) == {}
    finally:
        stop(*target)
