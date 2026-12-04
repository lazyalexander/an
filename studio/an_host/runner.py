"""Harness-neutral agent runner.

The runner lives in the controller process that holds task turns. It watches
each task's events and wakes the configured agent command when the person
does something the agent must react to: an instruction, an answered surface,
resuming a paused task, or deciding an intent whose graph still needs submitting.

Contract with an agent command (any harness):

- It is started with the working directory set to the task and authority's private session
  directory, which persists across wakes so the agent can resume a session.
- Its stdin is one JSON object: ``task``, ``cursor`` (last event covered by
  this wake), ``authority`` (the stamp used to project the events), ``events`` (the triggering events), ``mcp_servers`` (An MCP
  configuration for this task, including its delegated credential) and ``session_dir`` (also supplied as ``state_dir``).
- Its environment holds only ``HOME``, ``PATH``, ``TMPDIR``, the names listed
  in ``agent.env``, and ``AN_HOME``/``AN_AGENT_TOKEN``/``AN_TASK``/``AN_BINARY``.
- It acts only through An MCP. Exit 0 means the wake was handled.

The An lease guard claims the prepared cursor for the broker. Preclaim failures
leave the delivery unread. After the claim, the receipt prevents replay and
the reserved supervisor tracks the process group through exit.
"""

import fcntl
import json
import os
import selectors
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from collections import OrderedDict
from dataclasses import dataclass, field
from pathlib import Path

from .commands import Commands
from .supervision import (
    Evidence,
    Input,
    Phase,
    SupervisionCache,
    Wake,
    complete_batch,
    complete_cursor_row,
    cursor_evidence,
    monitor_evidence,
    transition,
)
from .wake_process import (
    BinaryChanged,
    LauncherChanged,
    file_identity,
    launcher_digest,
    launcher_key,
    spawn_error_detail,
)

BASE_ENV = ("HOME", "PATH", "TMPDIR")
WAKE_EXIT_GRACE_S = 1
OUTPUT_DRAIN_S = 0.25
OUTPUT_LIMIT = 1024 * 1024  # Keep the tail of each stream for the wake log.
POLL_TIMEOUT_S = 5
ADMISSION_TIMEOUT_S = 5
POLL_WORKERS = 4
MONITOR_WORKERS = 2
REQUIRED = frozenset(("wake_batch", "wake_monitor", "wake_claim_v2"))
UNKNOWN_ADMISSION = "Could not confirm adapter admission. The claimed wake is held to prevent replay."


def state_root() -> Path:
    home = os.environ.get("AN_HOME")
    return (Path(home) if home else Path.home() / ".an") / "agents"


def checkpoint(directory):
    try:
        value = json.loads((directory / "cursor").read_text())
    except FileNotFoundError:
        value = 0
    # Legacy runners wrote only the integer event cursor.
    if isinstance(value, int):
        return {"cursor": value, "state": "idle"}
    if "detail" in value and value.get("status_version") != 2:
        # Older terminal checkpoints could contain arbitrary adapter stderr.
        unknown = f"Outcome of agent wake through event {value['cursor']} is unknown"
        if value["detail"] != unknown:
            public = {**value, "detail": "Previous agent wake failed"}
            try:
                with (directory / "wake.lock").open("a") as lease:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if json.loads((directory / "cursor").read_text()) == value:
                        save_checkpoint(directory, public)
            except OSError:
                pass  # Return safe text immediately; an idle poll retries migration.
            return public
    return value


def save_checkpoint(directory, value, name="cursor"):
    temp = directory / "cursor.tmp"
    with temp.open("w") as stream:
        json.dump({**value, "status_version": 2}, stream)
        stream.flush()
        os.fsync(stream.fileno())
    temp.replace(directory / name)


def signal_wake(proc, sig=signal.SIGTERM):
    # The adapter and its CLI/MCP children belong to the session we created.
    # Either the command or the entire group may already have exited.
    try:
        os.killpg(proc.pid, sig)
    except (ProcessLookupError, PermissionError):
        # A reaped leader can leave a briefly unsignalable, exiting group.
        # The deadline remains armed while any group member is observable.
        pass


def group_alive(proc):
    if proc.poll() is None:
        return True
    try:
        os.killpg(proc.pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass  # An exiting group can be observable but no longer signalable.
    return True


def collect_output(proc, on_group_exit):
    streams = (proc.stdout, proc.stderr)
    tails = (bytearray(), bytearray())
    truncated = False
    drain_until = None
    try:
        with selectors.DefaultSelector() as pipes:
            for index, stream in enumerate(streams):
                if stream is not None:
                    pipes.register(stream, selectors.EVENT_READ, index)
            while True:
                if drain_until is None and not group_alive(proc):
                    on_group_exit()
                    drain_until = time.monotonic() + OUTPUT_DRAIN_S
                if drain_until is not None:
                    remaining = drain_until - time.monotonic()
                    if remaining <= 0 or not pipes.get_map():
                        truncated |= bool(pipes.get_map())
                        break
                else:
                    remaining = 0.05  # Check the group even when its pipes are silent.
                if not pipes.get_map():
                    time.sleep(remaining)
                    continue
                for key, _ in pipes.select(remaining):
                    data = os.read(key.fd, 65536)
                    if not data:
                        pipes.unregister(key.fd)
                        continue
                    tail = tails[key.data]
                    tail.extend(data)
                    if len(tail) > OUTPUT_LIMIT:
                        del tail[:-OUTPUT_LIMIT]
                        truncated = True
    except (OSError, ValueError):
        truncated = True
    finally:
        for stream in streams:
            if stream is not None:
                stream.close()
    if drain_until is None:
        # A pipe error cannot release the lease or disarm group escalation.
        while group_alive(proc):
            time.sleep(0.05)
        on_group_exit()
    return tails[0].decode(errors="replace"), tails[1].decode(errors="replace"), truncated


def probe_capabilities(binary):
    try:
        probe = subprocess.run([binary, "runner-capabilities"], stdin=subprocess.DEVNULL,
                               capture_output=True, timeout=POLL_TIMEOUT_S)
        if probe.returncode == 2 and b"unrecognized subcommand 'runner-capabilities'" in probe.stderr:
            return frozenset()
        probe.check_returncode()
        capabilities = json.loads(probe.stdout)
        if isinstance(capabilities, list) and all(isinstance(name, str) for name in capabilities):
            return frozenset(capabilities)
    except (OSError, ValueError, subprocess.SubprocessError):
        pass
    return None  # Indeterminate. Retry even if the file identity stays the same.


def adapter_env(passthrough):
    credentials = {"AN_TURN", "AN_AGENT_TOKEN", "AN_PROVENANCE_TOKEN"}
    return {k: os.environ[k] for k in (*BASE_ENV, *passthrough) if k not in credentials and k in os.environ}


def probe_launcher(command, directory, expected, passthrough):
    try:
        helper = Path(__file__).with_name("wake_process.py")
        probe = subprocess.run([command[0], str(helper), "probe", expected, *command], cwd=directory,
                               env=adapter_env(passthrough),
                               stdin=subprocess.DEVNULL, capture_output=True, timeout=POLL_TIMEOUT_S)
        # Step 4 reads stdin as a wake even when called with the capability flag.
        if (probe.returncode == 1 and b"wake = json.load(sys.stdin)" in probe.stderr
                and b"JSONDecodeError: Expecting value" in probe.stderr):
            return False
        probe.check_returncode()
        names = json.loads(probe.stdout)
        if isinstance(names, list) and all(isinstance(name, str) for name in names):
            return "session-dir" in names
    except (LauncherChanged, OSError, ValueError, subprocess.SubprocessError):
        pass
    return None


@dataclass
class RunningWake:
    state: Wake
    candidate: Path
    history: list = field(default_factory=list)
    proc: subprocess.Popen | None = None
    lease_guard: subprocess.Popen | None = None
    guard_channel: socket.socket | None = None
    finisher: threading.Thread | None = None
    timer: threading.Thread | None = None
    changed: threading.Condition = field(default_factory=threading.Condition)
    handoff: threading.Event = field(default_factory=threading.Event)
    rejected: bool = False


class Runner:
    def __init__(self, binary, settings, turns, mcp, root=None, retire=None, refresh=None):
        # The agent starts in its own directory: hand it an absolute binary path.
        found = shutil.which(binary)
        self.binary = str(Path(found).absolute()) if found else binary
        self.commands = Commands(self.binary)
        self.command = settings["command"]
        self.session_dir_declared = settings.get("session_dir") is True
        self.poll_s = settings["poll_ms"] / 1000
        self.timeout_s = settings["timeout_s"]
        self.passthrough = settings["env"]
        self.turns = turns          # task -> turn, owned by the controller
        self.mcp = mcp              # task -> MCP server config for the agent
        self.root = Path(root) if root else state_root()
        self.status_by_task = {}
        self.procs = {}
        self.workers = set()  # Coalesce per task and pool so admission can run alongside its monitor.
        self.poll_queues = {False: OrderedDict(), True: OrderedDict()}
        self.pool_sizes = {False: 0, True: 0}
        self.authorities = {}
        self.guard = threading.Lock()
        self.poll_ready = threading.Condition(self.guard)
        self.stop_event = threading.Event()
        self.thread = None
        self.retire = retire
        self.refresh = refresh
        self.cache = SupervisionCache(lambda: time.monotonic())

    def binary_key(self):
        return ("binary", file_identity(shutil.which(self.binary) or self.binary))

    @property
    def capabilities(self):
        key = self.binary_key()
        result = self.binary_capability(key)
        return result if self.binary_key() == key else None

    def binary_capability(self, key):
        return self.cache.capability(key, lambda: probe_capabilities(key[1][0]), self.binary_key)

    @property
    def wakes_enabled(self):
        return self.command is not None and REQUIRED.issubset(self.capabilities or ())

    def start(self):
        if self.command is None and self.retire is None:
            return
        self.thread = threading.Thread(target=self.loop, daemon=True)
        self.thread.start()

    def close(self):
        self.stop_event.set()
        # reserve() checks stop_event under this same lock. Every possible
        # broker now has a registered, already-started finisher in this snapshot.
        with self.poll_ready:
            self.poll_ready.notify_all()
            wakes = list(self.procs.values())
        for wake in wakes:
            self.apply(wake, Input.SHUTDOWN)
        for wake in wakes:
            wake.finisher.join()
        if self.thread:
            self.thread.join(timeout=POLL_TIMEOUT_S + 1)

    def status(self, task):
        if self.command is None:
            return {"state": "off"}
        capabilities = self.capabilities
        if not REQUIRED.issubset(capabilities or ()):
            detail = ("Upgrade the selected An binary for wake_batch, wake_monitor and wake_claim_v2 support"
                      if capabilities is not None else "Could not verify runner capabilities. Retrying.")
            with self.guard:
                state = "running" if capabilities is None and task in self.procs else "failed"
            return {"state": state, "detail": detail}
        with self.guard:
            status = self.cache.diagnostic(task) or self.status_by_task.get(task)
            if status:
                return dict(status)
        saved = checkpoint(self.root / task)
        return {k: saved[k] for k in ("state", "detail", "output_truncated") if k in saved}

    def cursor_rows(self, turns):
        try:
            rows = self.commands(["task-cursors"], turns, None, timeout=POLL_TIMEOUT_S)
            return rows if isinstance(rows, dict) else {}
        except (OSError, ValueError, subprocess.TimeoutExpired):
            return {}

    def loop(self):
        while not self.stop_event.is_set():
            snapshot = self.turns.copy()
            with self.guard:
                active = self.procs.copy()
            rows = {}
            # A membership or binary change also invalidates workspace backoff.
            key = (hash(frozenset(snapshot.items())), self.binary_key())
            if snapshot and self.cache.due("workspace", key):
                rows = self.cursor_rows(snapshot)
                if rows:
                    self.cache.success("workspace")
                else:
                    self.cache.failure("workspace", key)
            for task, wake in active.items():
                self.notify_authority(task, wake, rows.get(task))
            for task in snapshot:
                self.dispatch_poll(task, rows.get(task) or {}, active.get(task))
            self.stop_event.wait(self.poll_s)

    def dispatch_poll(self, task, row, observed):
        # Bounded, reusable daemon workers. Reserve monitor workers because a
        # scheduling read may legitimately block until its graph advance finishes.
        monitor = observed is not None
        limit = MONITOR_WORKERS if monitor else POLL_WORKERS
        with self.poll_ready:
            if self.stop_event.is_set():
                return
            queue = self.poll_queues[monitor]
            slot = (monitor, task)
            if slot in self.workers:
                if task in queue:
                    queue[task] = row, observed  # Use the latest workspace observation when dequeued.
                return
            self.workers.add(slot)
            queue[task] = row, observed
            if self.pool_sizes[monitor] < limit:
                try:
                    threading.Thread(target=self.poll_worker, args=(monitor,), daemon=True).start()
                except (RuntimeError, OSError):
                    del queue[task]
                    self.workers.remove(slot)
                    self.cache.diagnose(task, "Could not start poll worker. Retrying.",
                                        state="running" if monitor else "failed")
                    return
                self.pool_sizes[monitor] += 1
            self.poll_ready.notify_all()

    def poll_worker(self, monitor):
        queue = self.poll_queues[monitor]
        while True:
            with self.poll_ready:
                self.poll_ready.wait_for(lambda: queue or self.stop_event.is_set())
                if self.stop_event.is_set():
                    self.workers.difference_update((monitor, task) for task in queue)
                    queue.clear()
                    self.pool_sizes[monitor] -= 1
                    return
                task, (row, observed) = queue.popitem(last=False)
            try:
                self.poll_row(task, row, observed)
            except Exception:
                # Each task owns its poll failure. Keep the worker available for
                # other tasks and keep exception payloads out of diagnostics.
                self.cache.diagnose(task, "Could not poll this task. Retrying.",
                                    state="running" if monitor else "failed")
            finally:
                with self.guard:
                    self.workers.remove((monitor, task))

    def an(self, task, action, body):
        command = ["graph", "--task", task, action]
        if action == "wake-monitor":
            return self.commands(command, body, self.turns[task], timeout=POLL_TIMEOUT_S)
        return self.commands(command, body, self.turns.get(task))

    def directory(self, task):
        path = self.root / task
        path.mkdir(parents=True, exist_ok=True, mode=0o700)
        return path

    def poll(self, task, row=None):
        with self.guard:
            running = self.procs.get(task)
        if row is None:
            row = self.cursor_rows({task: self.turns[task]}).get(task, {})
        self.notify_authority(task, running, row)
        self.poll_row(task, row, running)

    def poll_row(self, task, row, running):
        with self.guard:
            if self.procs.get(task) is not running:
                return
        complete = complete_cursor_row(row)
        if running:
            tip = row["cursor"] if cursor_evidence(row) is not None else None
            self.monitor(task, running, tip)
        if not complete:
            if not running:
                self.cache.diagnose(task, "Could not verify the task cursor. Retrying.")
            return
        if row["closed"] or row["ended"]:
            if not running and self.retire:
                self.retire(task)
                self.authorities.pop(task, None)
                self.cache.forget_task(task)
                with self.guard:
                    self.status_by_task.pop(task, None)
            return
        if not row["active"]:
            if not running:
                self.cache.diagnose(task, "Controller credential required", state="waiting")
            return
        if running:
            return
        if self.refresh and self.authorities.get(task) != row["authority"]:
            self.refresh(task)
        self.authorities[task] = row["authority"]
        if not self.wakes_enabled or self.stop_event.is_set():
            return
        saved = checkpoint(self.root / task)
        if row["cursor"] <= saved["cursor"] or self.cache.spawn_retry_pending(saved, time.time()):
            self.cache.diagnose(task)
            return
        tip = (row["cursor"], row["authority"], self.binary_key())
        if row["paused"] and not self.cache.due(("paused", task), tip):
            self.cache.diagnose(task)
            return
        directory = self.directory(task)
        try:
            lease = (directory / "wake.lock").open("a")
        except OSError:
            self.cache.diagnose(task, "Could not open the wake lease. Retrying.")
            return
        with lease:
            try:
                fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return
            except OSError:
                self.cache.diagnose(task, "Could not acquire the wake lease. Retrying.")
                return
            self.launch_if_ready(task, directory, lease, row, tip)

    def notify_authority(self, task, wake, row):
        event = cursor_evidence(row)
        if wake is not None and event is not None:
            with self.guard:
                if self.procs.get(task) is wake:
                    self.apply(wake, event)

    def monitor(self, task, wake, tip):
        with self.guard:
            if self.procs.get(task) is not wake or wake.state.phase not in (Phase.LAUNCHING, Phase.RUNNING):
                return
        binary = self.binary_key()
        caps = self.binary_capability(binary)
        key = (tip, binary)
        slot = ("monitor", task)
        if caps is not None and "wake_monitor" not in caps:
            event = Input.UNSUPPORTED
        else:
            if not self.cache.due(slot, key):
                return
            try:
                report = self.an(task, "wake-monitor", {})
            except (OSError, ValueError, subprocess.TimeoutExpired):
                report = None
            event = monitor_evidence(report)
            if isinstance(event, Evidence):
                key = (report["tip"], binary)
        with self.guard:
            if self.procs.get(task) is not wake or wake.state.phase not in (Phase.LAUNCHING, Phase.RUNNING):
                return
            if binary != self.binary_key():
                return
            if event is None:
                self.cache.failure(slot, key)
                self.cache.diagnose(task, "Could not verify stop state or authority for the running wake. Retrying.", state="running")
            else:
                self.cache.success(slot, key, remember=tip is not None)
                self.cache.diagnose(task)
                self.apply(wake, event)

    def launcher_ready(self, task, session):
        key = launcher_key(self.command, session)
        if key[-1] is None:
            if self.session_dir_declared:
                return key
            detail = "Set agent.session_dir to true if this launcher supports the host-assigned session directory"
        else:
            session.mkdir(mode=0o700, exist_ok=True)
            result = self.cache.capability(
                key, lambda: probe_launcher(self.command, session, launcher_digest(key), self.passthrough),
                lambda: launcher_key(self.command, session))
            if result and key == launcher_key(self.command, session):
                return key
            detail = ("Upgrade codex_agent.py for the host-assigned session directory" if result is False
                      else "Could not verify the configured agent launcher. Retrying.")
        self.cache.diagnose(task, detail)
        return False

    def launch_if_ready(self, task, directory, lease, row, tip):
        # Holding the exclusive lease proves a surviving broker cannot still be
        # publishing this claim. A crashed broker may already have started an adapter.
        if (directory / "cursor.admitting").exists():
            self.cache.diagnose(task, UNKNOWN_ADMISSION)
            return
        saved = checkpoint(directory)
        cursor = saved["cursor"]
        if row["cursor"] <= cursor or self.cache.spawn_retry_pending(saved, time.time()):
            return
        launcher = self.launcher_ready(task, directory.absolute() / row["authority"])
        if not launcher:
            return
        batch_binary = self.binary_key()
        batch = self.an(task, "wake-batch", {"after": cursor})
        if self.binary_key() != batch_binary:
            self.cache.invalidate_capability(batch_binary)
            return
        if self.stop_event.is_set() or not self.wakes_enabled:
            return
        if not complete_batch(batch, cursor):
            self.cache.diagnose(task, "Could not verify the wake batch. Retrying.")
            return
        if batch["authority"] != row["authority"]:
            return
        new_cursor = batch["safe_cursor"]
        self.cache.diagnose(task)
        if not batch["items"]:
            if new_cursor != cursor:
                save_checkpoint(directory, {**saved, "cursor": new_cursor})
            if row["paused"]:
                self.cache.success(("paused", task), tip, remember=True)
            return
        return self.wake(task, directory, batch, saved, lease, row, batch_binary, launcher)

    def wake(self, task, directory, batch, saved, lease, row, batch_binary, launcher):
        authority = batch["authority"]
        cursor = batch["safe_cursor"]
        session = directory.absolute() / authority
        session.mkdir(mode=0o700, exist_ok=True)
        grant = self.commands(["permission", "delegate", "--task", task], {}, self.turns[task])
        if grant["authority"] != authority:
            # Rotation between event projection and delegation. Retry from the saved cursor.
            return False
        servers = self.mcp[task].copy()
        server = servers["an"]
        servers["an"] = {**server, "env": {**server["env"], "AN_AGENT_TOKEN": grant["agent_token"]}}
        env = adapter_env(self.passthrough)
        env.update(AN_TASK=task, AN_BINARY=str(self.binary),
                   AN_HOME=os.environ.get("AN_HOME", str(self.root.parent)),
                   AN_AGENT_TOKEN=grant["agent_token"])
        payload = {"task": task, "authority": authority, "plan_review_required": batch["plan_review_required"],
                   "cursor": cursor, "events": [dict(item["event"], reason=item["reason"]) for item in batch["items"]],
                   "mcp_servers": servers, "session_dir": str(session), "state_dir": str(session)}
        # The complete payload is available on stdin at spawn, even if Stop
        # arrives before a finisher thread can run. The temporary file is anonymous.
        with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as stdin:
            json.dump(payload, stdin)
            stdin.seek(0)
            wake = RunningWake(Wake(authority, batch["stop_cursor"], row["generation"]), directory / "cursor.launch")
            wake.history.append((wake.state.phase, wake.state.reason))
            reserved = False
            try:
                save_checkpoint(directory, {"task": task, "cursor": cursor, "authority": authority,
                                            "stop_cursor": batch["stop_cursor"], "state": "failed",
                                            "detail": f"Outcome of agent wake through event {cursor} is unknown"},
                                name=wake.candidate.name)
                reserved = self.reserve(task, directory, wake, cursor, session, lease, (batch["tip"], batch_binary))
                if not reserved:
                    return
                if self.stop_event.is_set():
                    self.apply(wake, Input.SHUTDOWN)
                    return
                admitted = self.admit(wake, directory, session, env, stdin, lease, cursor, launcher, batch_binary)
                if wake.rejected:  # Controls won the claim. Keep the previous cursor and status.
                    self.apply(wake, Input.SPAWN_FAILED)
                    return
            except (BinaryChanged, LauncherChanged, OSError, ValueError, RuntimeError, MemoryError) as exc:
                # A live broker may already have claimed the candidate. Only its
                # explicit preclaim rejection can authorize a retry here.
                if wake.proc is not None and not wake.rejected:
                    self.apply(wake, Input.ADMISSION_UNKNOWN)
                    return
                self.apply(wake, Input.SPAWN_FAILED if wake.proc is None else Input.ADMISSION_UNKNOWN)
                if isinstance(exc, BinaryChanged):
                    self.cache.invalidate_capability(batch_binary)
                    detail = "Selected An binary changed before claim. Retrying."
                    retry = {}
                elif isinstance(exc, LauncherChanged):
                    self.cache.invalidate_capability(launcher)
                    detail = "Agent launcher changed before spawn. Retrying."
                    retry = {}
                else:
                    retry = self.cache.spawn_failure(saved, time.time())
                    if reserved:
                        reason = spawn_error_detail(getattr(exc, "errno", None))
                        detail = f"Could not start agent: {reason}"
                    else:
                        detail = "Could not reserve wake supervision"
                    detail += f". Retrying in {retry['retry_delay']}s"
                status = {"state": "failed", "detail": detail}
                with self.guard:
                    self.cache.diagnose(task)
                    self.status_by_task[task] = status
                save_checkpoint(directory, {"cursor": saved["cursor"], **status, **retry,
                                            "transitions": wake.history})
            else:
                with self.guard:
                    self.apply(wake, Input.STARTED if admitted else Input.ADMISSION_UNKNOWN)
                    self.status_by_task[task] = {"state": "running"}
            finally:
                try:
                    wake.candidate.unlink(missing_ok=True)
                finally:
                    wake.handoff.set()

    def reserve(self, task, directory, wake, cursor, session, lease, monitor_key):
        # Keep the poller's lease through handoff and an independent reference
        # through confirmed group exit. Both descriptors share one flock.
        with self.guard:
            if self.stop_event.is_set():
                return False
            held_lease = os.dup(lease.fileno())
            try:
                self.procs[task] = wake
                wake.timer = threading.Thread(target=self.watch_deadline, args=(wake,), daemon=True)
                wake.finisher = threading.Thread(target=self.finish,
                                                 args=(task, directory, wake, cursor, session, held_lease),
                                                 daemon=True)
                wake.timer.start()
                wake.finisher.start()
                self.cache.success(("monitor", task), monitor_key, remember=True)
            except BaseException:
                self.procs.pop(task, None)
                self.apply(wake, Input.SPAWN_FAILED)
                os.close(held_lease)
                raise
        return True

    def start_guard(self, directory, lease, channel):
        task = directory.name
        return subprocess.Popen(
            [self.binary, "_wake-guard", "--task", task, str(self.timeout_s), str(lease.fileno()),
             str(max(1, int(ADMISSION_TIMEOUT_S * 1000)))],
            cwd=directory, env={**os.environ, "AN_TURN": self.turns[task]},
            stdin=channel, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            pass_fds=(lease.fileno(),), start_new_session=True)

    def admit(self, wake, directory, session, env, stdin, lease, cursor, launcher, batch_binary):
        helper = Path(__file__).with_name("wake_process.py")
        reader, writer = os.pipe()
        try:
            try:
                guard_end, broker_end = socket.socketpair()
                wake.guard_channel = broker_end
                with guard_end:
                    wake.lease_guard = self.start_guard(directory, lease, guard_end)
                    proc = subprocess.Popen(
                        [sys.executable, "-I", "-S", str(helper), "prepare", str(writer),
                         str(directory.absolute()), launcher_digest(launcher), json.dumps(batch_binary[1]),
                         str(broker_end.fileno()), *self.command],
                        cwd=session, env=env, encoding="utf-8", errors="replace", stdin=stdin,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, pass_fds=(writer, broker_end.fileno()),
                        start_new_session=True)
                with wake.changed:
                    wake.proc = proc
                    # Shutdown/evidence can precede Popen returning the group ID.
                    if wake.state.phase in (Phase.STOPPING, Phase.KILLING):
                        signal_wake(proc, signal.SIGKILL if wake.state.phase == Phase.KILLING else signal.SIGTERM)
            finally:
                os.close(writer)

            try:
                # A rejection fits in one atomic pipe write. EOF after publication is success.
                with selectors.DefaultSelector() as selector:
                    selector.register(reader, selectors.EVENT_READ)
                    ready = selector.select(ADMISSION_TIMEOUT_S)
                    result = os.read(reader, 64) if ready else None
                if result == b"" and checkpoint(directory)["cursor"] == cursor:
                    return True
            except (OSError, ValueError):
                result = None
            if result == b"deferred":
                wake.rejected = True
                return False
            if result == b"changed":
                wake.rejected = True
                raise LauncherChanged()
            if result == b"binary-changed":
                wake.rejected = True
                raise BinaryChanged()
            if result and result.startswith(b"errno:") and len(result) <= 10 and result[6:].isdigit():
                wake.rejected = True
                raise OSError(int(result[6:]), "adapter spawn failed")
            return False
        finally:
            os.close(reader)

    def watch_deadline(self, wake):
        # One reserved thread handles runtime, TERM grace and repeated KILL deadlines.
        with wake.changed:
            while wake.state.phase != Phase.ENDED:
                deadline = wake.state.deadline
                if deadline is not None and deadline <= time.monotonic():
                    self.apply(wake, Input.DEADLINE)
                else:
                    wake.changed.wait(None if deadline is None else deadline - time.monotonic())

    def apply(self, wake, event):
        with wake.changed:
            previous = wake.state
            state = transition(previous, event, time.monotonic(), runtime=self.timeout_s, grace=WAKE_EXIT_GRACE_S)
            if state is previous:
                return
            wake.state = state
            wake.history.append((state.phase, state.reason))
            wake.changed.notify_all()
            if state.phase in (Phase.STOPPING, Phase.KILLING):
                if previous.phase == Phase.LAUNCHING:
                    # Competes atomically with the An guard's claim rename.
                    try:
                        wake.candidate.unlink(missing_ok=True)
                    except OSError:
                        pass  # Signal the group and inspect its receipt after exit.
                if wake.proc is not None:
                    signal_wake(wake.proc, signal.SIGTERM if state.phase == Phase.STOPPING else signal.SIGKILL)

    def finish(self, task, directory, wake, cursor, session, lease):
        wake.handoff.wait()
        proc = wake.proc
        try:
            try:
                if proc is not None:
                    out, err, truncated = collect_output(proc, lambda: self.apply(wake, Input.EXITED))
            finally:
                if wake.guard_channel is not None:
                    wake.guard_channel.close()
                if wake.lease_guard is not None:
                    # Publish a terminal result only after both lease owners agree
                    # that the group is gone. A failed broker spawn closes its socket.
                    while proc is not None and group_alive(proc):
                        time.sleep(0.05)
                    try:
                        wake.lease_guard.wait(timeout=1)
                    except subprocess.TimeoutExpired:
                        wake.lease_guard.kill()
                        wake.lease_guard.wait()
            if proc is None:
                self.apply(wake, Input.EXITED)
                return
            if wake.rejected:
                return  # Definite rejection was already published to the controller.
            stopped = next((reason for phase, reason in wake.history if phase == Phase.STOPPING), None)
            try:
                published = checkpoint(directory)["cursor"]
                if published != cursor:
                    held = (directory / "cursor.admitting").exists()
                    cursor = published
                    status = {"state": "failed", "detail": UNKNOWN_ADMISSION if held else
                              "Broker stopped before claiming the wake. Retrying."}
                elif stopped or proc.returncode:
                    status = {"state": "failed", "detail": stopped or f"exit {proc.returncode}"}
                else:
                    status = {"state": "idle"}
                if truncated:
                    status["output_truncated"] = True
                save_checkpoint(directory, {"cursor": cursor, **status, "transitions": wake.history})
            except (OSError, ValueError):
                status = {"state": "failed", "detail": "Could not persist the terminal wake checkpoint."}
            with self.guard:
                self.cache.diagnose(task)
                self.status_by_task[task] = status
            try:
                suffix = "\n--- wake output truncated ---\n" if truncated else ""
                (session / "last-wake.log").write_text(out + "\n--- stderr ---\n" + err + suffix, encoding="utf-8")
            except OSError:
                with self.guard:
                    self.status_by_task[task] = {**status, "log_error": "Could not write last-wake.log"}
        finally:
            with self.guard:
                self.procs.pop(task, None)
                os.close(lease)
