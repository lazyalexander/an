"""Deterministic process/monitor model exercising the runner's real checkpoints and transitions."""

from collections import Counter
import errno
import fcntl
import os
import json
from pathlib import Path
import random
import signal
import subprocess
import sys
import threading
import time
from types import SimpleNamespace

import pytest

from an_host import runner as module
from an_host.wake_process import BinaryChanged, LauncherChanged, file_identity, start_claimed, verify_launcher


class Clock:
    def __init__(self):
        self.now = 100

    def tick(self, runner):
        self.now += 1
        with runner.guard:
            active = list(runner.procs.values())
        for wake in active:
            with wake.changed:
                wake.changed.notify_all()
                assert wake.changed.wait_for(lambda: wake.state.deadline is None
                                             or wake.state.deadline > self.now, timeout=1)


class Child:
    stdout = stderr = None

    def __init__(self, pid, stdin, clock, authority, stop, patience):
        self.pid = pid
        self.delivered = [e["cursor"] for e in json.load(stdin)["events"]]
        self.authority, self.stop = authority, stop
        self.clock, self.patience = clock, patience
        self.returncode = self.revoked = None
        self.signals = []
        self.done = threading.Event()

    def exit(self, code=0):
        self.returncode = code
        self.done.set()

    def poll(self):
        return self.returncode

    def receive(self, sig):
        if self.done.is_set():
            raise ProcessLookupError
        if sig:
            self.signals.append((sig, self.clock.now))
            if sig == signal.SIGKILL or not self.patience:
                self.exit(-sig)


class World:
    grace = 3

    def __init__(self, root, rng, patch):
        self.patch = patch
        self.brokers = []
        self.cut = lambda point: None
        self.claimed = set()
        self.swap_on_delegate = False
        self.rejection = None
        self.covered = set()
        self.rng = rng
        self.clock = Clock()
        self.events, self.children = [], []
        self.epoch = self.stop = self.batches = self.finished_batches = 0
        self.paused = self.spawn_failure = self.probe_failure = False
        self.monitor = "success"
        self.patience = 10
        self.probes = []
        self.binary = root / "an"
        self.launcher = root / "codex_agent.py"
        self.images = {}
        for label in ("good", "v1", "upgrade"):
            file = root / label
            file.touch(mode=0o700)
            self.images[label] = file
        self.select(self.binary, "good")
        self.select(self.launcher, "good")
        self.runner = self.controller(root / "agents")
        self.directory = self.runner.directory("t")
        patch.setattr(module, "time", SimpleNamespace(monotonic=lambda: self.clock.now,
                                                      time=lambda: self.clock.now, sleep=time.sleep))
        patch.setattr(module, "WAKE_EXIT_GRACE_S", self.grace)
        patch.setattr(module, "ADMISSION_TIMEOUT_S", .02)
        patch.setattr(module, "probe_capabilities", lambda _: self.probe(self.binary))
        patch.setattr(module, "probe_launcher", lambda *_: self.probe(self.launcher))
        patch.setattr(module.subprocess, "Popen", self.spawn)
        patch.setattr(module.os, "killpg", lambda pid, sig: self.brokers[pid].receive(sig))

    def controller(self, root):
        runner = module.Runner(str(self.binary), {
            "command": [sys.executable, str(self.launcher)], "timeout_s": 9999,
            "poll_ms": 50, "session_dir": False, "env": [],
        }, {"t": "test"}, {"t": {"an": {"env": {}}}}, root=root)
        runner.commands = self.command
        runner.start_guard = lambda *_: None  # The model performs the guarded claim in spawn().
        return runner

    @staticmethod
    def select(path, label):
        link = path.with_suffix(".new")
        link.symlink_to(path.parent / label)
        link.replace(path)

    @property
    def authority(self):
        return f"{self.epoch:064x}"

    def child(self):
        return self.children[-1] if self.children and not self.children[-1].done.is_set() else None

    def evidence(self):
        child = self.child()
        if child and child.revoked is None:
            child.revoked = self.clock.now

    def probe(self, path):
        label = path.readlink().name
        result = (module.REQUIRED if label != "v1" else set()) if path == self.binary else label != "v1"
        if self.probe_failure:
            self.probe_failure = False
            result = None
        self.probes.append((path.name, label, self.clock.now, result is not None))
        return result

    def command(self, argv, body, turn, *, timeout=None):
        if argv[-1] == "wake-monitor":
            assert timeout is not None
            if self.monitor in ("credential-revoked", "unsupported-registry"):
                self.evidence()
                self.covered.add(self.monitor)
                return {"verifiable": False, "reason": self.monitor.replace("-", "_")}
            if self.monitor == "partial":
                return {"authority": "f" * 64, "stop_cursor": 999, "verifiable": True}
            if self.monitor == "failure":
                raise ValueError("unavailable")
            if self.monitor == "timeout":
                raise subprocess.TimeoutExpired(["wake-monitor"], timeout)
            child = self.child()
            if child and (child.authority != self.authority or self.stop > child.stop):
                self.evidence()
            return {"authority": self.authority, "stop_cursor": self.stop,
                    "tip": len(self.events), "verifiable": True}
        if argv[:2] == ["permission", "delegate"]:
            if self.swap_on_delegate and argv[-1] == "t":
                label = self.launcher.readlink().name
                self.select(self.launcher, "v1")
                self.probes.append((self.launcher.name, label, self.clock.now, "invalidated"))
                self.swap_on_delegate = False
            return {"authority": self.authority, "agent_token": "test"}
        if argv[2] != "t":
            assert argv[-1] == "wake-batch" and body["after"] == 0
            return {"authority": self.authority, "stop_cursor": 0, "tip": 1, "safe_cursor": 1,
                    "items": [{"event": {"cursor": 1}, "reason": "instruction_received"}],
                    "plan_review_required": False}
        assert argv[-1] == "wake-batch" and self.child() is None
        self.batches += 1
        assert timeout is None, "scheduler received an interruptible deadline"
        after = body["after"]
        unread = [i for i,k in enumerate(self.events, 1) if k == "instruction" and i > after]
        size = 0 if self.paused else self.rng.randint(1, 3)
        items = [{"event": {"cursor": c}, "reason": "instruction_received"} for c in unread[:size]]
        end = unread[size] - 1 if len(unread) > size else len(self.events)
        self.finished_batches += 1
        return {"authority": self.authority, "stop_cursor": self.stop, "safe_cursor": end,
                "items": items, "plan_review_required": False, "tip": len(self.events)}

    def spawn(self, argv, *, stdin, start_new_session, **kwargs):
        assert start_new_session
        directory = Path(argv[6])
        broker = Child(len(self.brokers), stdin, self.clock, self.authority, self.stop, self.patience)
        self.brokers.append(broker)
        if directory.name != "t":
            # The broker holds the lease and reply pipe but never acknowledges.
            (directory / "cursor.launch").replace(directory / "cursor.admitting")
            self.claimed.add(broker.pid)
            self.assert_supervised(directory)
            self.held_fd = os.dup(int(argv[5]))
            broker.patience = 0
            return broker

        self.assert_supervised(directory)
        self.cut("before-claim")
        try:
            verify_launcher(argv[10:], kwargs["cwd"], argv[7])
            if self.spawn_failure:
                number, self.spawn_failure = self.spawn_failure, False
                raise OSError(number, "fixture")
        except (OSError, LauncherChanged) as exc:
            if isinstance(exc, LauncherChanged):
                self.rejection = "launcher changed"
                reply = b"changed"
                self.covered.add("delegate-swap")
            else:
                reply = f"errno:{exc.errno}".encode("ascii")
                if exc.errno in (errno.ENOENT, errno.EACCES):
                    self.rejection = ("launcher or interpreter not found" if exc.errno == errno.ENOENT
                                      else "launcher is not executable")
                    self.covered.add("spawn-enoent" if exc.errno == errno.ENOENT else "spawn-eacces")
            os.write(int(argv[5]), reply)
            broker.exit(1)
            return broker

        def start():
            self.claimed.add(broker.pid)
            self.assert_supervised(directory)
            self.cut("after-claim")
            assert all(i > module.checkpoint(directory)["cursor"] for i in broker.delivered)
            self.children.append(broker)
            self.cut("after-adapter-start")
            return broker

        try:
            binary = tuple(json.loads(argv[8]))
            if file_identity(binary[0]) != binary:
                raise BinaryChanged()
            claim = (directory / "cursor.launch").replace(directory / "cursor.admitting")
            start_claimed(claim, start)
            self.cut("after-publication")
        except BinaryChanged:
            os.write(int(argv[5]), b"binary-changed")
            broker.exit(1)
        except (OSError, BrokerDied):
            broker.exit(1)
        return broker

    def assert_supervised(self, directory):
        wake = self.runner.procs[directory.name]
        assert wake.timer.is_alive() and wake.finisher.is_alive()
        with (directory / "wake.lock").open("a") as lease:
            with pytest.raises(BlockingIOError):
                fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def stalled_admission(self, shutdown=False):
        # Keep the ambiguous task held while the main task continues through the trace.
        if not self.runner.wakes_enabled or self.launcher.readlink().name == "v1":
            return
        task = f"pending-{len(self.brokers)}"
        self.runner.turns[task] = "test"
        self.runner.mcp[task] = self.runner.mcp["t"]
        row = dict(cursor=1, authority=self.authority, generation="a" * 64,
                   active=True, closed=False, ended=False, paused=False)
        self.held_fd = None
        closer = threading.Thread(target=self.runner.close)
        def shutdown_before_reply(selector, timeout):
            # Inject shutdown precisely when the registered broker is waiting for its reply.
            running = self.child()
            assert running is not None
            running.patience = 0
            self.evidence()
            closer.start()
            assert running.done.wait(timeout=1) and self.brokers[-1].done.wait(timeout=1)
            return []

        try:
            with self.patch.context() as patch:
                if shutdown:
                    patch.setattr(module.selectors.DefaultSelector, "select", shutdown_before_reply)
                self.runner.poll(task, row)
            if self.held_fd is None:
                return  # Indeterminate launcher probe.
            broker = self.brokers[-1]
            assert broker.signals == [(signal.SIGTERM, self.clock.now)]
            wake = self.runner.procs.get(task)
            if wake:
                wake.finisher.join(timeout=1)
            directory = self.runner.directory(task)
            assert module.checkpoint(directory)["cursor"] == 0 and (directory / "cursor.admitting").exists()
            self.runner.poll(task, row)
            assert self.brokers[-1] is broker and "held" in self.runner.status(task)["detail"]
            self.covered.add("shutdown-pending" if shutdown else "admission-stall")
        finally:
            if closer.ident is not None:
                closer.join(timeout=2)
                assert not closer.is_alive()
            if self.held_fd is not None:
                os.close(self.held_fd)

    def saturate_workers(self):
        starts = []
        start = threading.Thread.start
        def record(worker):
            starts.append(worker)
            start(worker)
        tasks = [f"idle-{i}" for i in range(module.POLL_WORKERS * 3)]
        with self.patch.context() as patch:
            patch.setattr(threading.Thread, "start", record)
            for task in tasks:
                self.runner.dispatch_poll(task, {}, None)
        deadline = time.monotonic() + 2
        while self.runner.workers and time.monotonic() < deadline:
            time.sleep(.001)
        assert not self.runner.workers and len(starts) <= module.POLL_WORKERS
        assert all(self.runner.cache.diagnostic(task) for task in tasks)
        self.covered.add("worker-saturation")

    def settle(self):
        wake = self.runner.procs.get("t")
        if wake and wake.handoff.is_set() and (wake.proc is None or wake.proc.done.is_set()):
            wake.finisher.join(timeout=1)
            assert not wake.finisher.is_alive()

    def step(self, op):
        self.clock.tick(self.runner)
        self.settle()
        child = self.child()
        if child and child.signals and self.clock.now - child.signals[0][1] >= child.patience:
            child.exit()
        if op == "log-write-failure" and child and not child.done.is_set():
            log = self.directory / child.authority / "last-wake.log"
            log.unlink(missing_ok=True)
            log.mkdir()
            child.exit()
            self.settle()
            status = self.runner.status_by_task["t"]
            assert status["state"] != "running" and status["log_error"]
            log.rmdir()
            self.covered.add(op)
        if op == "exit" and child:
            child.exit()
        self.settle()
        if op in ("instruction", "tip", "stop", "pause", "resume"):
            self.events.append(op)
        if op in ("stop", "pause", "resume"):
            self.paused = op != "resume"
        if op == "stop":
            self.stop = len(self.events)
        if op == "rotate":
            self.epoch += 1
        if op in ("partial", "failure", "timeout", "success", "credential-revoked", "unsupported-registry"):
            self.monitor = op
        if op.startswith(("binary-", "launcher-")):
            path, label = op.split("-")
            self.select(self.binary if path == "binary" else self.launcher, label)
        if op in ("spawn-failure", "spawn-enoent", "spawn-eacces"):
            self.spawn_failure = {"spawn-failure": errno.EAGAIN, "spawn-enoent": errno.ENOENT,
                                  "spawn-eacces": errno.EACCES}[op]
        if op == "delegate-swap":
            self.swap_on_delegate = True
        if op in ("admission-stall", "shutdown-pending"):
            self.stalled_admission(shutdown=op == "shutdown-pending")
        if op == "worker-saturation":
            self.saturate_workers()
        if op == "worker-start-failure":
            def unavailable(_):
                raise RuntimeError("worker unavailable")
            with self.patch.context() as patch:
                patch.setattr(threading.Thread, "start", unavailable)
                self.runner.dispatch_poll("neighbor", {}, observed=object())
            assert (True, "neighbor") not in self.runner.workers
            assert "Retrying" in self.runner.cache.diagnostic("neighbor")["detail"]
            self.covered.add(op)
        if op == "probe-failure":
            self.probe_failure = True
        if op == "ignore":
            self.patience = self.rng.randint(1, 8)
        child = self.child()
        if op != "no-poll":
            missing = op in ("bulk-failure", "credential-revoked", "unsupported-registry")
            row = {} if missing else {"cursor": len(self.events), "authority": self.authority,
                    "generation": "a" * 64, "active": True, "closed": False, "ended": False, "paused": self.paused}
            if op == "generation-missing":
                del row["generation"]
            if op in ("row-ended", "row-revoked"):
                row.update(ended=op == "row-ended", active=op == "row-ended", authority=None)
                if child:
                    self.evidence()
                    self.covered.add(op)
            if child and not missing and op != "generation-missing" and self.authority != child.authority:
                self.evidence()
            before = len(self.brokers)
            previous = module.checkpoint(self.directory)["cursor"]
            self.rejection = None
            self.runner.poll("t", row)
            if self.rejection:
                assert self.rejection in self.runner.status("t")["detail"]
                assert module.checkpoint(self.directory)["cursor"] == previous
                assert not (self.directory / "cursor.admitting").exists()
            if op == "generation-missing":
                assert len(self.brokers) == before
                self.covered.add(op)
            if child and self.binary.readlink().name == "v1" and any(
                path == "an" and image == "v1" and definite for path,image,_,definite in self.probes
            ):
                if child.revoked is None:
                    child.revoked = self.clock.now
        self.settle()
        self.check()

    def check(self):
        if self.child():
            self.assert_supervised(self.directory)
        if (self.directory / "cursor.admitting").exists():
            assert self.brokers[-1].pid in self.claimed
        counts = Counter(i for child in self.children for i in child.delivered)
        cursor = module.checkpoint(self.directory)["cursor"]
        assert counts == Counter(i for i,k in enumerate(self.events[:cursor], 1) if k == "instruction")
        assert self.batches == self.finished_batches
        for child in self.children:
            if child.revoked is None:
                assert not child.signals, "signal without positive evidence"
                continue
            assert child.signals[0] == (signal.SIGTERM, child.revoked)
            if len(child.signals) > 1:
                assert child.signals == [(signal.SIGTERM, child.revoked),
                                         (signal.SIGKILL, child.revoked + self.grace)]
            if self.clock.now >= child.revoked + self.grace:
                assert child.done.is_set(), "revoked group outlived its deadline"
        last = {}
        for path, image, tick, definite in self.probes:
            key = (path, image)
            if definite == "invalidated":
                last.pop(key, None)
                continue
            if key in last:
                previous, known, delay = last[key]
                assert not known and tick >= previous + delay, "duplicate probe before invalidation"
                delay = min(60, 2 * delay)
            else:
                delay = 1
            last[key] = tick, definite, delay


RESERVATIONS = ("lease", "candidate", "lease-dup", "tracking", "deadline", "finisher", "pipe", "broker")
SHUTDOWN_CUTS = ("before-lease", "after-lease", "after-candidate", "after-lease-dup", "after-tracking",
                 "after-deadline", "after-finisher", "after-pipe", "before-claim", "after-claim",
                 "after-adapter-start", "after-publication", "running")


class BrokerDied(Exception):
    """The model broker lost its group before it could publish."""


def admission_boundary(world, event):
    runner, patch = world.runner, world.patch
    closer = threading.Thread(target=runner.close)
    supervisors = []
    reached = []
    world.events.append("instruction")
    world.patience = 0
    row = dict(cursor=1, authority=world.authority, generation="a" * 64,
               active=True, closed=False, ended=False, paused=False)

    def cut(point):
        if event == "binary-change-before-claim" and point == "before-claim":
            reached.append(point)
            world.select(world.binary, "upgrade")
            return
        if event == "stop-" + point:
            reached.append(point)
            world.events.append("stop")
            world.stop = len(world.events)
            world.evidence()
            runner.poll("t", dict(row, cursor=world.stop, paused=True))
            assert runner.procs["t"].state.phase == module.Phase.STOPPING
            return
        if event == "reserve-" + point + "-failure":
            reached.append(point)
            raise OSError(errno.EAGAIN, "reservation unavailable")
        if event != "shutdown-" + point:
            return
        reached.append(point)
        closer.start()
        assert runner.stop_event.wait(1)
        if point in ("before-claim", "after-claim", "after-adapter-start", "after-publication"):
            wake = runner.procs["t"]
            with wake.changed:
                assert wake.changed.wait_for(lambda: wake.state.phase == module.Phase.STOPPING, timeout=1)
            world.assert_supervised(world.directory)
        if point in ("after-claim", "after-adapter-start"):
            raise BrokerDied()

    def wrap(original, resource):
        def call(*args, **kwargs):
            cut(resource)
            cut("before-" + resource)
            result = original(*args, **kwargs)
            cut("after-" + resource)
            return result
        return call

    class Tracking(dict):
        def __setitem__(self, key, value):
            wrap(super().__setitem__, "tracking")(key, value)

    def save(directory, value, name="cursor"):
        fn = wrap(save_checkpoint, "candidate") if name == "cursor.launch" else save_checkpoint
        return fn(directory, value, name)

    def start(thread):
        target = thread._target
        if target in (runner.watch_deadline, runner.finish):
            supervisors.append(thread)
            return wrap(thread_start, "deadline" if target == runner.watch_deadline else "finisher")(thread)
        return thread_start(thread)

    save_checkpoint, thread_start = module.save_checkpoint, threading.Thread.start
    runner.procs = Tracking()
    world.cut = cut
    try:
        with patch.context() as fault:
            fault.setattr(fcntl, "flock", wrap(fcntl.flock, "lease"))
            fault.setattr(module, "save_checkpoint", save)
            fault.setattr(os, "dup", wrap(os.dup, "lease-dup"))
            fault.setattr(threading.Thread, "start", start)
            fault.setattr(os, "pipe", wrap(os.pipe, "pipe"))
            fault.setattr(module.subprocess, "Popen", wrap(world.spawn, "broker"))
            runner.poll("t", row)
            cut("running")
        if closer.ident is not None:
            closer.join(timeout=3)
            assert not closer.is_alive()
        world.settle()
        assert len(reached) == 1
        assert not runner.procs
        for thread in supervisors:
            if thread.ident is not None:
                thread.join(timeout=1)
                assert not thread.is_alive()
        for name in ("cursor.launch", "cursor.admitting"):
            assert (world.directory / name).exists() == (name == "cursor.admitting" and event in
                    ("shutdown-after-claim", "shutdown-after-adapter-start"))
        with (world.directory / "wake.lock").open("a") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)

        # Restart with fresh controller state and the same durable directory.
        claimed = bool(world.claimed)
        world.runner = runner = world.controller(runner.root)
        world.cut = lambda point: None
        world.clock.now += 61
        before = len(world.children)
        runner.poll("t", row)
        if claimed:
            assert len(world.children) == before and not runner.procs
            assert (world.directory / "cursor.admitting").exists() or module.checkpoint(world.directory)["cursor"] == 1
        else:
            assert before == 0 and world.child().delivered == [1]
            world.assert_supervised(world.directory)
        world.covered.add(event)
    finally:
        if world.child():
            world.child().exit()
        world.settle()
        runner.close()


@pytest.mark.parametrize("seed", [50311, 50821, 51203, 51817, 52361, 52901, 53503])
def test_supervision_model(tmp_path, monkeypatch, seed):
    rng = random.Random(seed)
    boundaries = [f"reserve-{resource}-failure" for resource in RESERVATIONS]
    boundaries += [f"shutdown-{point}" for point in SHUTDOWN_CUTS]
    boundaries += ["stop-before-claim", "stop-after-publication", "binary-change-before-claim"]
    rng.shuffle(boundaries)
    for event in boundaries:
        root = tmp_path / event
        root.mkdir()
        with monkeypatch.context() as patch:
            boundary = World(root, rng, patch)
            try:
                admission_boundary(boundary, event)
            except Exception as exc:
                exc.add_note(f"seed {seed}, admission event {event}")
                raise
    # Preserve the existing seeded traces as well as the new boundary permutations.
    rng = random.Random(seed)
    world = World(tmp_path, rng, monkeypatch)
    # Force each boundary, then freely combine operations, including ticks with no polls.
    prefix = ["pause", "instruction", "instruction", "spawn-failure", "resume", "tip",
              "partial", "bulk-failure", "timeout", "tip", "failure", "tip", "stop", "success",
              "no-poll", "no-poll", "no-poll", "resume", "instruction", "rotate",
              "no-poll", "no-poll", "no-poll", "instruction", "binary-v1", "instruction",
              "launcher-v1", "binary-good", "tip", "probe-failure", "launcher-upgrade",
              "tip", "exit", "ignore", "binary-upgrade"]
    io_events = ["delegate-swap", "credential-revoked", "generation-missing", "row-ended", "row-revoked",
                 "admission-stall", "unsupported-registry", "log-write-failure", "worker-start-failure",
                 "worker-saturation", "spawn-enoent", "spawn-eacces"]
    # Exercise each new input in a state where it can affect the I/O contract.
    # Exit/drain between faults so backoff from one cannot mask the next.
    boundaries = ["admission-stall", "worker-saturation", "worker-start-failure", "instruction", "log-write-failure",
                  "delegate-swap", "instruction", "launcher-good", "credential-revoked", "exit", "success",
                  "instruction", "row-ended", "exit", "instruction", "row-revoked", "exit",
                  "instruction", "unsupported-registry", "exit", "success",
                  "spawn-enoent", "instruction", "spawn-eacces", "tip", "generation-missing", "exit"]
    choices = prefix + io_events + ["instruction"] * 5 + ["bulk-failure", "launcher-good", "binary-good"]
    ops = prefix + ["exit", "success", "resume", "exit"] + boundaries + [rng.choice(choices) for _ in range(220)]
    # Check after every operation: the reported prefix ends at the first failing tick.
    seen = []
    def check(op):
        seen.append(op)
        world.step(op)

    try:
        for op in ops + ["success", "binary-good", "launcher-good", "resume"]:
            check(op)
        world.swap_on_delegate = False
        check("launcher-good")
        for _ in range(len(world.events) + 10):
            check("exit")
        assert module.checkpoint(world.directory)["cursor"] == len(world.events)
        check("instruction")
        for _ in range(65):  # A definite spawn failure can leave a bounded retry delay.
            if world.child():
                break
            check("tip")
        check("shutdown-pending")
        expected = {*io_events, "shutdown-pending"}
        assert expected <= world.covered, sorted(expected - world.covered)
        assert world.batches > 0 and any(len(c.signals) == 2 for c in world.children)
    except Exception as exc:
        exc.add_note(f"seed {seed}, first failing prefix: {' '.join(seen)}")
        raise
    finally:
        if world.child():
            world.child().exit()
        world.settle()
        world.runner.close()


def test_killing_group_remains_supervised_until_confirmed_exit():
    from an_host.supervision import Evidence, Input, Phase, Wake, transition

    def step(state, event, when):
        return transition(state, event, when, runtime=10, grace=2)

    wake = step(Wake("owner", 4, "a" * 64), Input.STARTED, 0)
    assert step(wake, Evidence("owner", 4), 9) is wake
    wake = step(wake, Input.DEADLINE, 10)
    assert wake.phase == Phase.STOPPING and wake.reason == "agent wake timed out"
    assert step(wake, Evidence("different", 5), 11) is wake
    wake = step(wake, Input.DEADLINE, 12)
    assert wake.phase == Phase.KILLING and wake.deadline == 14
    wake = step(wake, Input.DEADLINE, 14)
    assert wake.phase == Phase.KILLING and wake.deadline == 16
    wake = step(wake, Input.EXITED, 15)
    assert wake.phase == Phase.ENDED and step(wake, Input.DEADLINE, 16) is wake
