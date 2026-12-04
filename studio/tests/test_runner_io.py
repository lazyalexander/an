"""Process, registry and filesystem boundaries of the wake supervisor."""

import fcntl
import json
import os
import signal
import socket
import shutil
import sqlite3
import subprocess
import sys
import threading
from pathlib import Path

import pytest
from an_host import runner as module
from test_runner import (
    BINARY,
    FAKE,
    ROOT,
    checkpoint,
    host,
    make_runner,
    rotate_policy,
    session_directory,
    until,
    wakes,
)
from test_runner import task as task  # noqa: PLC0414 -- re-export the fixture for pytest discovery.


def test_guard_releases_lease_if_broker_never_registers(task, monkeypatch):
    runner = make_runner(task)
    directory = runner.directory("t")
    lease_path = directory / "wake.lock"
    monkeypatch.setattr(module, "ADMISSION_TIMEOUT_S", .15)
    guard_end, broker_end = socket.socketpair()
    with broker_end:
        with guard_end, lease_path.open("a") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX)
            guard = runner.start_guard(directory, lease, guard_end)
        try:
            # The controller has closed its fds; the silent broker still has a peer.
            guard.wait(timeout=3)
            assert broker_end.recv(1) == b""
            with lease_path.open("a") as lease:
                fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert not (directory / "cursor.admitting").exists()
        finally:
            guard.kill()
            guard.wait()


def test_controller_death_during_python_startup_releases_unclaimed_wake(task):
    session = session_directory(task)
    launcher = task / "codex_agent.py"
    launcher.write_text("""
import sys
from pathlib import Path
if '--an-wake-capabilities' in sys.argv:
    print('["session-dir"]')
else:
    Path('unexpected-start').touch()
""")
    child = """
import signal, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
Path('prep-child').touch()
time.sleep(30)
"""
    # The selected interpreter loads sitecustomize before executing python-wake.
    (task / "sitecustomize.py").write_text(f"""
import os, signal, subprocess, sys, time
from pathlib import Path
if sys.argv[1:2] == ['python-wake']:
    def stop(*_):
        Path('prep-term').touch()
        os._exit(1)
    signal.signal(signal.SIGTERM, stop)
    Path('prep-group').write_text(str(os.getpgrp()))
    subprocess.Popen([sys.executable, '-I', '-S', '-c', {child!r}])
    time.sleep(30)
""")
    pilot = """
import sys
from pathlib import Path
from an_host import runner as module
from test_runner import make_runner
module.ADMISSION_TIMEOUT_S = 2
runner = make_runner(Path(sys.argv[1]))
runner.passthrough = ['PYTHONPATH']
runner.command = [sys.executable, sys.argv[2]]
runner.poll('t')
"""
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(map(str, [task, ROOT / "studio", FAKE.parent]))}
    cursor = host("instruct", revision=0, text="deliver after restart")["cursor"]
    owner = subprocess.Popen([sys.executable, "-c", pilot, str(task), str(launcher)], env=env)
    restarted = make_runner(task)
    directory = restarted.directory("t")
    group = None
    try:
        until(lambda: (session / "prep-child").exists(), timeout=5)
        group = int((session / "prep-group").read_text())
        owner.kill()
        owner.wait(timeout=5)
        with (directory / "wake.lock").open("a") as lease, pytest.raises(BlockingIOError):
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert checkpoint(directory)["cursor"] == 0 and not (directory / "cursor.admitting").exists()
        until(lambda: (session / "prep-term").exists(), timeout=5)

        def group_exited():
            try:
                os.killpg(group, 0)
            except ProcessLookupError:
                return True
            return False

        until(group_exited, timeout=4)
        assert checkpoint(directory)["cursor"] == 0 and not (directory / "cursor.admitting").exists()
        restarted.start()
        until(lambda: wakes(task) and not restarted.procs)
        assert wakes(task) == [{"cursor": cursor, "kinds": ["instruction"]}]
        assert not (session / "unexpected-start").exists()
    finally:
        owner.kill()
        owner.wait(timeout=5)
        if group is None and (session / "prep-group").exists():
            group = int((session / "prep-group").read_text())
        if group is not None:
            try:
                os.killpg(group, signal.SIGKILL)
            except ProcessLookupError:
                pass
        restarted.close()


@pytest.mark.parametrize("actions", [("pause",), ("stop",), ("stop", "resume")])
def test_control_committed_after_batch_blocks_claim_without_a_monitor_poll(task, monkeypatch, actions):
    runner = make_runner(task)
    cursor = host("instruct", revision=0, text="keep this instruction")["cursor"]
    read = runner.an

    def control_after_projection(key, action, body):
        batch = read(key, action, body)
        if action == "wake-batch":
            for control in actions:
                host("control", action=control)
        return batch

    try:
        with monkeypatch.context() as patch:
            patch.setattr(runner, "an", control_after_projection)
            runner.poll("t")
        until(lambda: not runner.procs)
        assert not wakes(task) and checkpoint(runner.directory("t"))["cursor"] < cursor
        if actions[-1] != "resume":
            host("control", action="resume")
        runner.poll("t")
        until(lambda: not runner.procs)
        assert [wake["kinds"] for wake in wakes(task)] == [["instruction", "resumed"]]
    finally:
        runner.close()


def test_rotated_authority_cannot_read_adapter_stderr_or_legacy_detail(task):
    from an_host.task_view import task_view

    runner = make_runner(task)
    directory = runner.directory("t")
    session = session_directory(task)
    runner.command = [sys.executable, "-c", "raise SystemExit('first-session-only')"]
    host("instruct", revision=0, text="fail once")
    try:
        runner.poll("t")
        until(lambda: not runner.procs)
        assert "first-session-only" in (session / "last-wake.log").read_text()
        assert "first-session-only" not in (directory / "cursor").read_text()
        rotate_policy(task)
        assert session != session_directory(task)
        def view(current):
            return task_view(lambda name, body: host(name, **body), current.status("t"), current.capabilities)["agent"]
        assert view(runner) == {"state": "failed", "detail": "exit 1"}
        (directory / "cursor").write_text(json.dumps({"cursor": 1, "state": "failed", "detail": "legacy-private"}))
        restarted = make_runner(task)
        try:
            restarted.poll("t")
            assert view(restarted) == {"state": "failed", "detail": "Previous agent wake failed"}
            assert "legacy-private" not in (directory / "cursor").read_text()
        finally:
            restarted.close()
    finally:
        runner.close()


@pytest.mark.parametrize("direct,stop_orphan", [(False, False), (True, True)])
def test_controller_crash_retains_lease_for_adapter_descendants(task, direct, stop_orphan):
    session = session_directory(task)
    script = task / ("codex_agent.py" if direct else "agent.py")
    child = """
import signal, time
from pathlib import Path
def stop(*_):
    Path('child-stopped').touch()
    raise SystemExit
signal.signal(signal.SIGTERM, stop)
Path('child-alive').touch()
while not Path('release-child').exists(): time.sleep(.02)
"""
    script.write_text(f"""
import subprocess, sys
if '--an-wake-capabilities' in sys.argv:
    print('["session-dir"]')
else:
    subprocess.Popen([sys.executable, '-c', {child!r}], close_fds=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
""")
    pilot = """
import sys, time
from pathlib import Path
from test_runner import make_runner, until
home = Path(sys.argv[1])
runner = make_runner(home)
runner.command = [sys.executable, sys.argv[2]]
runner.poll('t')
wake = runner.procs['t']
until(lambda: wake.proc.poll() is not None)
(home / 'leader-exited').touch()
time.sleep(30)
"""
    env = {**os.environ, "PYTHONPATH": os.pathsep.join(map(str, [ROOT / "studio", FAKE.parent]))}
    host("instruct", revision=0, text="first")
    owner = subprocess.Popen([sys.executable, "-c", pilot, str(task), str(script)], env=env)
    restarted = make_runner(task)
    try:
        until(lambda: (task / "leader-exited").exists() and (session / "child-alive").exists())
        owner.kill()
        host("instruct", revision=0, text="second")
        with (restarted.directory("t") / "wake.lock").open("a") as lease, pytest.raises(BlockingIOError):
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        restarted.poll("t")
        assert not restarted.procs and not wakes(task)
        if stop_orphan:
            host("control", action="stop")
            until(lambda: (session / "child-stopped").exists())
            host("control", action="resume")
        else:
            (session / "release-child").touch()
        restarted.start()
        until(lambda: len(wakes(task)) == 1 and not restarted.procs)
        assert wakes(task)[0]["kinds"].count("instruction") == 1
    finally:
        (session / "release-child").touch()
        owner.kill()
        owner.wait(timeout=5)
        restarted.close()


@pytest.mark.parametrize("window,replacement", [
    ("delegate", "new-adapter"), ("delegate", "step4"), ("delegate", "command"), ("broker", "new-adapter"),
])
def test_launcher_change_between_probe_and_spawn_holds_cursor(task, monkeypatch, window, replacement):
    runner = make_runner(task)
    launcher = task / "examples/agents/codex_agent.py"
    launcher.parent.mkdir(parents=True)
    support = task / "examples/markdown_review"
    support.mkdir()
    # The unmodified Step 4 entry point can run its full directory-selection path.
    (support / "codex_session.py").write_text("""
class Session:
    def __init__(self, directory, *args, **kwargs):
        self.session_file = directory / 'thread'
    def turn(self, *args):
        self.session_file.touch()
""")
    launcher.write_text("""
import sys
from pathlib import Path
if '--an-wake-capabilities' in sys.argv:
    print('["session-dir"]')
else:
    Path('handled').touch()
""")
    runner.command = [sys.executable, str(launcher)]
    session = session_directory(task)
    original = task / "original"
    commands = runner.commands
    probes = []
    probe = module.probe_launcher

    def counted(*args):
        probes.append(1)
        return probe(*args)

    def replace_launcher():
        if replacement == "command":
            runner.command = [*runner.command, "--another-mode"]
            return
        launcher.rename(original)
        if replacement == "step4":
            shutil.copyfile(FAKE.parent / "fixtures/codex_agent_step4.py", launcher)
        else:
            launcher.write_text("from pathlib import Path\nPath('wrong-adapter').touch()\n")

    def replace_at_delegate(argv, *args, **kwargs):
        result = commands(argv, *args, **kwargs)
        if argv[:2] == ["permission", "delegate"]:
            replace_launcher()
        return result

    popen = subprocess.Popen
    def replace_at_broker(argv, *args, **kwargs):
        if len(argv) > 3 and str(argv[3]).endswith("wake_process.py"):
            replace_launcher()
        return popen(argv, *args, **kwargs)

    monkeypatch.setattr(module, "probe_launcher", counted)
    cursor = host("instruct", revision=0, text="one wake")["cursor"]
    try:
        with monkeypatch.context() as patch:
            if window == "delegate":
                patch.setattr(runner, "commands", replace_at_delegate)
            else:
                patch.setattr(subprocess, "Popen", replace_at_broker)
            runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert checkpoint(runner.directory("t"))["cursor"] == 0
        assert "changed before spawn" in runner.status("t")["detail"]
        assert not (session / "wrong-adapter").exists() and not (session / session.name).exists()
        # Restore the exact old key. The broker rejection must invalidate its verdict.
        if replacement == "command":
            runner.command = [sys.executable, str(launcher)]
        else:
            original.replace(launcher)
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert len(probes) == 2 and (session / "handled").exists()
        assert checkpoint(runner.directory("t"))["cursor"] == cursor
    finally:
        runner.close()


def sleeping_runner(task):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "import time; time.sleep(30)"]
    host("instruct", revision=0, text="one")
    return runner


def test_missing_bulk_row_monitors_ended_credential(task):
    runner = sleeping_runner(task)
    try:
        runner.poll("t")
        wake = runner.procs["t"]
        subprocess.run([BINARY, "permission", "end", "--task", "t"], check=True, capture_output=True)
        runner.poll("t", {})
        wake.finisher.join(timeout=3)
        assert not wake.finisher.is_alive()
        assert "credential revoked" in runner.status("t")["detail"]
    finally:
        runner.close()


@pytest.mark.parametrize("generation", [None, 0, "invalid"])
def test_admission_requires_valid_generation(task, generation):
    runner = sleeping_runner(task)
    row = runner.cursor_rows(runner.turns)["t"]
    if generation is None:
        del row["generation"]
    else:
        row["generation"] = generation
    try:
        runner.poll("t", row)
        assert "t" not in runner.procs
        assert checkpoint(runner.directory("t"))["cursor"] == 0
        assert "verify the task cursor" in runner.status("t")["detail"]
    finally:
        runner.close()


@pytest.mark.parametrize("ended,active", [(True, True), (False, False)])
def test_confirmed_revocation_stops_same_generation(task, monkeypatch, ended, active):
    runner = sleeping_runner(task)
    row = runner.cursor_rows(runner.turns)["t"]
    try:
        runner.poll("t", row)
        wake = runner.procs["t"]
        monkeypatch.setattr(runner, "an", lambda *_: pytest.fail("read after definitive revocation"))
        runner.poll("t", dict(row, authority=None, ended=ended, active=active))
        wake.finisher.join(timeout=3)
        assert not wake.finisher.is_alive()
        assert "credential revoked" in runner.status("t")["detail"]
    finally:
        runner.close()


def stalled_broker(task, monkeypatch, claim):
    helper = task / "stalled.py"
    helper.write_text(f"""
from pathlib import Path
import signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
directory = Path(sys.argv[3])
if {claim!r}:
    (directory / 'cursor.launch').replace(directory / 'cursor.admitting')
(directory / 'broker-ready').touch()
time.sleep(30)
""")
    popen = subprocess.Popen

    def spawn(argv, *args, **kwargs):
        if len(argv) > 6 and str(argv[3]).endswith("wake_process.py") and Path(argv[6]).name == "slow":
            argv = [*argv[:3], str(helper), *argv[4:]]
        return popen(argv, *args, **kwargs)

    monkeypatch.setattr(subprocess, "Popen", spawn)


@pytest.mark.parametrize("shutdown", [True, False])
@pytest.mark.parametrize("claim", [True, False])
def test_stalled_admission_is_bounded_and_does_not_delay_shutdown(task, monkeypatch, shutdown, claim):
    runner = sleeping_runner(task)
    with sqlite3.connect(task / "registry.sqlite3") as db:
        db.execute("""INSERT INTO objects VALUES('task','slow','{"work":{},"inputs":{}}')""")
    keys = json.loads(subprocess.check_output([BINARY, "permission", "begin", "--task", "slow"]))
    runner.turns["slow"] = keys["turn"]
    runner.mcp["slow"] = runner.mcp["t"]
    runner.an("slow", "instruct", {"revision": 0, "text": "pending"})
    original_spawn = subprocess.Popen
    stalled_broker(task, monkeypatch, claim)
    monkeypatch.setattr(module, "ADMISSION_TIMEOUT_S", 8 if shutdown else .4)
    directory = runner.directory("slow")
    worker = threading.Thread(target=runner.poll, args=("slow",))
    try:
        runner.poll("t")
        running = runner.procs["t"]
        worker.start()
        until(lambda: (directory / "broker-ready").exists())
        pending = runner.procs["slow"]
        assert pending.state.phase == module.Phase.LAUNCHING
        if shutdown:
            closer = threading.Thread(target=runner.close)
            closer.start()
            try:
                running.finisher.join(timeout=.7)
                assert not running.finisher.is_alive()
                assert pending.state.phase == module.Phase.STOPPING
            finally:
                closer.join(timeout=5)
            assert not closer.is_alive()
        worker.join(timeout=2)
        assert not worker.is_alive()
        pending.finisher.join(timeout=3)
        assert not pending.finisher.is_alive()
        assert (directory / "cursor.admitting").is_file() == claim
        assert checkpoint(directory)["cursor"] == 0
        monkeypatch.setattr(subprocess, "Popen", original_spawn)
        restarted = make_runner(task)
        restarted.turns["slow"] = runner.turns["slow"]
        restarted.mcp["slow"] = runner.mcp["slow"]
        restarted.command = [sys.executable, "-c", "from pathlib import Path; Path('retried').touch()"]
        try:
            restarted.poll("slow")
            until(lambda: "slow" not in restarted.procs)
            if claim:
                assert "held" in restarted.status("slow")["detail"] and checkpoint(directory)["cursor"] == 0
            else:
                assert checkpoint(directory)["cursor"] == 1 and list(directory.glob("*/retried"))
        finally:
            restarted.close()
    finally:
        runner.close()


@pytest.mark.parametrize("exit_code", [0, 19])
def test_log_write_failure_preserves_terminal_status(task, monkeypatch, exit_code):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", f"raise SystemExit({exit_code})"]
    host("instruct", revision=0, text="settle")
    entered, release = threading.Event(), threading.Event()
    write = Path.write_text

    def fail_log(path, *args, **kwargs):
        if path.name == "last-wake.log":
            entered.set()
            release.wait(timeout=3)
            raise PermissionError()
        return write(path, *args, **kwargs)

    monkeypatch.setattr(Path, "write_text", fail_log)
    try:
        runner.poll("t")
        assert entered.wait(timeout=3)
        status = runner.status("t")
        assert status["state"] == ("failed" if exit_code else "idle")
        if exit_code:
            assert status["detail"] == f"exit {exit_code}"
        release.set()
        until(lambda: "t" not in runner.procs)
        assert runner.status("t") == {**status, "log_error": "Could not write last-wake.log"}
    finally:
        release.set()
        runner.close()


def test_poll_worker_limit_and_start_failure_preserve_monitoring(task, monkeypatch):
    runner = sleeping_runner(task)
    runner.poll("t")
    wake = runner.procs["t"]
    idle = [f"idle-{n}" for n in range(40)]
    runner.turns.update(dict.fromkeys(idle, "test"))
    release = threading.Event()
    reached, threads, failed = set(), set(), []
    bulk = []
    original_start = threading.Thread.start
    poll_row = runner.poll_row

    def start(thread):
        if getattr(thread, "_target", None) == runner.poll_worker and not failed:
            failed.append(True)
            raise RuntimeError("thread unavailable")
        return original_start(thread)

    def poll(task_id, row, observed):
        if task_id in idle:
            reached.add(task_id)
            threads.add(threading.get_ident())
            release.wait(timeout=5)
            return
        poll_row(task_id, row, observed)

    def cursors(_):
        bulk.append(True)
        return {}  # Require the running wake's reserved monitor worker.

    # Fail the first idle dispatch, then fill every regular worker with blocked reads.
    monkeypatch.setattr(threading.Thread, "start", start)
    monkeypatch.setattr(runner, "poll_row", poll)
    monkeypatch.setattr(runner, "cursor_rows", cursors)
    try:
        runner.dispatch_poll(idle[0], {}, None)
        assert failed and (False, idle[0]) not in runner.workers
        runner.start()
        until(lambda: len(reached) >= module.POLL_WORKERS)
        host("control", action="stop")
        wake.finisher.join(timeout=4)
        assert not wake.finisher.is_alive() and len(reached) == module.POLL_WORKERS
        release.set()
        until(lambda: reached == set(idle))
        assert len(threads) == module.POLL_WORKERS
        until(lambda: len(bulk) >= 2)
        assert runner.thread.is_alive() and "Stop" in checkpoint(runner.directory("t"))["detail"]
    finally:
        release.set()
        runner.close()


@pytest.mark.parametrize("exists,detail", [(False, "launcher or interpreter not found"),
                                          (True, "launcher is not executable")])
def test_definite_spawn_errno_in_studio_status(task, exists, detail):
    runner = make_runner(task)
    program = task / "configured-agent"
    if exists:
        program.touch(mode=0o600)
    runner.command = [str(program)]
    host("instruct", revision=0, text="keep unread")
    try:
        runner.poll("t")
        assert runner.status("t") == {"state": "failed", "detail": f"Could not start agent: {detail}. Retrying in 1s"}
        directory = runner.directory("t")
        assert checkpoint(directory)["cursor"] == 0
        assert not (directory / "cursor.admitting").exists()
    finally:
        runner.close()


@pytest.mark.parametrize("change", ["replace", "overwrite"])
def test_python_interpreter_rejects_changed_entry_before_claim(tmp_path, monkeypatch, change):
    from an_host import wake_process as broker

    script = tmp_path / "codex_agent.py"
    marker = tmp_path / "wrong-adapter"
    source = "from pathlib import Path\nPath(%r).touch()\n" % str(marker)
    script.write_text("pass".ljust(len(source)))
    command = [sys.executable, str(script)]
    key = broker.launcher_digest(broker.launcher_key(command, tmp_path))
    verify = broker.verify_launcher

    def switch_between_verification_and_open(*args):
        result = verify(*args)
        if change == "replace":
            copy = tmp_path / "new"
            copy.write_text(source)
            copy.replace(script)
        else:
            stamp = script.stat()
            script.write_text(source)
            os.utime(script, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        return result

    monkeypatch.setattr(broker, "verify_launcher", switch_between_verification_and_open)
    module.save_checkpoint(tmp_path, {"cursor": 7}, name="cursor.launch")
    reader, writer = os.pipe()
    with os.fdopen(reader, "rb") as reply, os.fdopen(writer, "wb") as ready:
        monkeypatch.setattr(sys, "argv", [broker.__file__, "python-wake", str(ready.fileno()),
                                          str(tmp_path), key, json.dumps(broker.file_identity(BINARY)), "-1", *command])
        assert broker.main() == 1
        assert os.read(reply.fileno(), 64) == b"changed"
    assert not marker.exists() and not (tmp_path / "cursor.admitting").exists()
    assert (tmp_path / "cursor.launch").is_file() and checkpoint(tmp_path)["cursor"] == 0


def test_checkpoint_write_failure_reports_terminal_error_without_replay(task, monkeypatch, render_agent_state):
    runner = make_runner(task)
    runner.command = [sys.executable, "-c", "from pathlib import Path; Path('once').touch()"]
    cursor = host("instruct", revision=0, text="settle")["cursor"]
    save = module.save_checkpoint

    def fail_settlement(directory, value, name="cursor"):
        if name == "cursor":
            raise OSError("fixture failure")
        save(directory, value, name)

    monkeypatch.setattr(module, "save_checkpoint", fail_settlement)
    try:
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert runner.status("t") == {"state": "failed", "detail": "Could not persist the terminal wake checkpoint."}
        assert runner.status("t")["detail"] in render_agent_state({"agent": runner.status("t")})
        assert (session_directory(task) / "once").exists()
        assert checkpoint(runner.directory("t"))["cursor"] == cursor
        for controller in (runner, make_runner(task)):
            monkeypatch.setattr(controller, "wake", lambda *_: pytest.fail("replayed admitted wake"))
            controller.poll("t")
    finally:
        runner.close()


def test_running_supervision_diagnostic_renders_and_clears(task, monkeypatch, render_agent_state):
    from an_host.task_view import task_view

    runner = sleeping_runner(task)

    def rendered():
        view = task_view(lambda route, body: host(route, **body), runner.status("t"), runner.capabilities)
        return render_agent_state(view)

    try:
        runner.poll("t")
        verified = rendered()
        assert verified == "Agent 工作中…"
        with monkeypatch.context() as patch:
            patch.setattr(runner, "an", lambda *_: {})
            runner.poll("t", {})
        assert rendered() == verified + " · Could not verify stop state or authority for the running wake. Retrying."
        host("instruct", revision=0, text="recheck")
        runner.poll("t")
        assert rendered() == verified
    finally:
        runner.close()


@pytest.mark.parametrize("resource", ["watch_deadline", "finish"])
def test_supervisor_start_failure_retries_unread_wake(task, monkeypatch, resource):
    import fcntl

    runner = make_runner(task)
    directory = runner.directory("t")
    runner.command = [sys.executable, "-c", "from pathlib import Path; Path('delivered').touch()"]
    cursor = host("instruct", revision=0, text="retry")["cursor"]
    started = []
    start = threading.Thread.start

    def fail(thread):
        if thread._target == getattr(runner, resource):
            raise RuntimeError("thread unavailable")
        start(thread)
        started.append(thread)

    try:
        with monkeypatch.context() as patch:
            patch.setattr(threading.Thread, "start", fail)
            runner.poll("t")
        for thread in started:
            thread.join(timeout=1)
            assert not thread.is_alive()
        assert not runner.procs and not list(directory.glob("*/delivered"))
        assert not (directory / "cursor.launch").exists() and not (directory / "cursor.admitting").exists()
        assert checkpoint(directory)["cursor"] == 0
        with (directory / "wake.lock").open("a") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        def retry():
            runner.poll("t")
            return checkpoint(directory)["cursor"] == cursor
        until(retry)
        until(lambda: "t" not in runner.procs)
        assert list(directory.glob("*/delivered"))
    finally:
        runner.close()


def test_postclaim_exec_failure_requires_a_new_instruction_after_repair(task):
    runner = make_runner(task)
    program = task / "invalid-executable"
    program.write_text("invalid executable format")
    program.chmod(0o700)
    runner.command = [str(program)]
    cursor = host("instruct", revision=0, text="claimed")["cursor"]
    directory = runner.directory("t")
    try:
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert runner.status("t")["state"] == "failed"
        assert checkpoint(directory)["cursor"] == cursor and not (directory / "cursor.admitting").exists()
        runner.close()
        runner = make_runner(task)
        runner.command = [sys.executable, "-c", """
import json, sys
from pathlib import Path
Path('next').write_text(json.dumps([event['cursor'] for event in json.load(sys.stdin)['events']]))
"""]
        runner.poll("t")
        assert not list(directory.glob("*/next")) and not runner.procs
        next_cursor = host("instruct", revision=0, text="next")["cursor"]
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert json.loads((session_directory(task) / "next").read_text()) == [next_cursor]
        assert checkpoint(directory)["cursor"] == next_cursor
    finally:
        runner.close()


@pytest.mark.parametrize("claimed", [False, True], ids=["preclaim", "postclaim"])
def test_stop_during_admission_reaches_launching_wake(task, monkeypatch, claimed):
    runner = make_runner(task)
    directory = runner.directory("t")
    session = session_directory(task)
    runner.command = [sys.executable, "-c", """
import time
from pathlib import Path
Path('started').touch()
time.sleep(30)
Path('handled').touch()
"""]
    cursor = host("instruct", revision=0, text="stop during admission")["cursor"]
    held, release = threading.Event(), threading.Event()
    popen = subprocess.Popen

    def hold_handoff(argv, *args, **kwargs):
        if len(argv) <= 3 or not str(argv[3]).endswith("wake_process.py"):
            return popen(argv, *args, **kwargs)
        proc = popen(argv, *args, **kwargs) if claimed else None
        held.set()
        release.wait(timeout=8)
        return proc if claimed else popen(argv, *args, **kwargs)

    monkeypatch.setattr(subprocess, "Popen", hold_handoff)
    try:
        row = runner.cursor_rows(runner.turns)["t"]
        runner.dispatch_poll("t", row, None)
        assert held.wait(timeout=3)
        wake = runner.procs["t"]
        if claimed:
            until(lambda: (session / "started").exists(), timeout=3)
        for _ in range(2):
            runner.dispatch_poll("t", row, wake)
            until(lambda: (True, "t") not in runner.workers, timeout=2)
        assert wake.state.phase == module.Phase.LAUNCHING
        host("control", action="stop")
        runner.dispatch_poll("t", runner.cursor_rows(runner.turns)["t"], wake)
        with wake.changed:
            assert wake.changed.wait_for(lambda: wake.state.phase == module.Phase.STOPPING, timeout=2)
        release.set()
        wake.finisher.join(timeout=3)
        assert not wake.finisher.is_alive()
        assert checkpoint(directory)["cursor"] == (cursor if claimed else 0)
        assert not (directory / "cursor.admitting").exists()
        assert (session / "started").exists() == claimed and not (session / "handled").exists()
    finally:
        release.set()
        runner.close()


@pytest.mark.parametrize("shutdown", [False, True], ids=["finish", "close"])
def test_group_exit_finishes_with_detached_pipe_holder(task, shutdown):
    runner = make_runner(task)
    session = session_directory(task)
    helper = """
from pathlib import Path
import time
Path('holding').touch()
end = time.monotonic() + 10
while not Path('release').exists() and time.monotonic() < end:
    time.sleep(.02)
Path('released').touch()
"""
    adapter = """
import subprocess, sys, time
subprocess.Popen([sys.executable, '-c', sys.argv[1]], start_new_session=True)
print('adapter output', flush=True)
print('adapter diagnostic', file=sys.stderr, flush=True)
time.sleep(float(sys.argv[2]))
"""
    runner.command = [sys.executable, "-c", adapter, helper, "30" if shutdown else "0"]
    directory = runner.directory("t")
    host("instruct", revision=0, text="detach")
    try:
        runner.poll("t")
        until(lambda: (session / "holding").exists(), timeout=2)
        if shutdown:
            closer = threading.Thread(target=runner.close)
            closer.start()
            closer.join(timeout=3)
            assert not closer.is_alive()
        else:
            until(lambda: "t" not in runner.procs, timeout=3)
        saved = checkpoint(directory)
        assert saved["state"] == ("failed" if shutdown else "idle")
        assert saved["output_truncated"] and not (session / "released").exists()
        assert make_runner(task).status("t")["output_truncated"]
        log = (session / "last-wake.log").read_text()
        assert "adapter output" in log and "adapter diagnostic" in log and "wake output truncated" in log
    finally:
        (session / "release").touch()
        runner.close()
        until(lambda: (session / "released").exists(), timeout=2)


def test_wake_log_retains_bounded_tails_for_both_streams(task, monkeypatch):
    runner = make_runner(task)
    monkeypatch.setattr(module, "OUTPUT_LIMIT", 32)
    runner.command = [sys.executable, "-c", """
import sys
for stream, tail in ((sys.stdout, 'stdout'), (sys.stderr, 'stderr')):
    stream.write('x' * 100000 + tail)
"""]
    host("instruct", revision=0, text="log tails")
    try:
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert runner.status("t") == {"state": "idle", "output_truncated": True}
        log = (session_directory(task) / "last-wake.log").read_text()
        assert log == "x" * 26 + "stdout\n--- stderr ---\n" + "x" * 26 + "stderr\n--- wake output truncated ---\n"
    finally:
        runner.close()


@pytest.mark.parametrize("explicit", [False, True], ids=["bare-name", "relative-path"])
def test_session_executable_requires_path_lookup_or_explicit_path(task, monkeypatch, explicit):
    runner = make_runner(task)
    directory = runner.directory("t")
    session = session_directory(task)
    session.mkdir()
    program = session / "session-adapter"
    program.write_text("#!/bin/sh\ntouch handled\n")
    program.chmod(0o700)
    monkeypatch.setenv("PATH", "/usr/bin:/bin")
    runner.command = ["./session-adapter" if explicit else "session-adapter"]
    cursor = host("instruct", revision=0, text="verify lookup")["cursor"]
    try:
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert (session / "handled").exists() == explicit
        assert checkpoint(directory)["cursor"] == (cursor if explicit else 0)
        if not explicit:
            assert "launcher or interpreter not found" in runner.status("t")["detail"]
            assert not (directory / "cursor.admitting").exists()
    finally:
        runner.close()


def test_direct_probe_imports_configured_module_without_credentials(task, monkeypatch):
    runner = make_runner(task)
    library = task / "library"
    library.mkdir()
    (library / "adapter_support.py").write_text("supported = True\n")
    monkeypatch.setenv("PYTHONPATH", str(library))
    runner.passthrough = ["PYTHONPATH", "AN_TURN", "AN_AGENT_TOKEN", "AN_PROVENANCE_TOKEN"]
    script = task / "codex_agent.py"
    script.write_text("""
import os, sys
from pathlib import Path
from adapter_support import supported
if '--an-wake-capabilities' in sys.argv:
    if not supported or any(name in os.environ for name in ('AN_TURN', 'AN_AGENT_TOKEN', 'AN_PROVENANCE_TOKEN')):
        sys.exit(1)
    Path('probed').touch()
    print('["session-dir"]')
else:
    Path('handled').touch()
""")
    runner.command = [sys.executable, str(script)]
    host("instruct", revision=0, text="check imports")
    session = session_directory(task)
    try:
        runner.directory("t")
        with monkeypatch.context() as ambient:
            ambient.setenv("AN_AGENT_TOKEN", "fixture")
            ambient.setenv("AN_PROVENANCE_TOKEN", "fixture")
            assert runner.launcher_ready("t", session)
        runner.poll("t")
        until(lambda: "t" not in runner.procs)
        assert (session / "probed").exists() and (session / "handled").exists()
    finally:
        runner.close()
