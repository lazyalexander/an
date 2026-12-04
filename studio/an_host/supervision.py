"""Wake lifecycle and runner caches. Only the caller performs process and graph I/O."""

from dataclasses import dataclass, replace
from enum import Enum
import re
import threading
import time


class Phase(str, Enum):
    LAUNCHING = "launching"
    RUNNING = "running"
    STOPPING = "stopping"
    KILLING = "killing"
    ENDED = "ended"


class Input(Enum):
    STARTED = "started"
    SPAWN_FAILED = "spawn failed"
    EXITED = "process group exited"
    DEADLINE = "deadline reached"
    SHUTDOWN = "controller shutdown"
    ADMISSION_UNKNOWN = "could not confirm adapter admission"
    CREDENTIAL_REVOKED = "controller credential revoked; this wake has ended"
    UNSUPPORTED = "Upgrade the selected An binary to verify wake authority and stop state"
    UNSUPPORTED_REGISTRY = "Registry version cannot verify wake authority and stop state"


@dataclass(frozen=True)
class Evidence:
    authority: str
    stop_cursor: int | None = None
    generation: str | None = None


def valid_authority(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value) is not None


def verifiable_wake(report):
    return (isinstance(report, dict) and valid_authority(report.get("authority"))
            and type(report.get("stop_cursor")) is int and report["stop_cursor"] >= 0)


def complete_batch(batch, after):
    if not (verifiable_wake(batch) and type(batch.get("tip")) is int
            and type(batch.get("safe_cursor")) is int and after <= batch["safe_cursor"] <= batch["tip"]
            and batch["stop_cursor"] <= batch["tip"] and isinstance(batch.get("items"), list)
            and type(batch.get("plan_review_required")) is bool):
        return False
    for item in batch["items"]:
        if not (isinstance(item, dict) and isinstance(item.get("reason"), str)
                and isinstance(item.get("event"), dict)):
            return False
        cursor = item["event"].get("cursor")
        if type(cursor) is not int or not after < cursor <= batch["safe_cursor"]:
            return False
        after = cursor
    return True


def cursor_evidence(row):
    # The v1 bulk route and partial rows can omit authority. Only a complete
    # modern notification establishes an authority change without a task read.
    if not (isinstance(row, dict) and "authority" in row and valid_authority(row.get("generation"))
            and complete_cursor_row(row)):
        return None
    authority = row["authority"]
    if not (valid_authority(authority) or authority is None and (row["ended"] or not row["active"])):
        return None
    if row["ended"] or not row["active"]:
        return Input.CREDENTIAL_REVOKED
    return Evidence(authority, generation=row["generation"])


def complete_cursor_row(row):
    return (isinstance(row, dict)
            and all(type(row.get(key)) is bool for key in ("active", "closed", "ended", "paused"))
            and type(row.get("cursor")) is int and row["cursor"] >= 0
            and (not row["active"] or row["closed"] or row["ended"]
                 or (valid_authority(row.get("authority")) and valid_authority(row.get("generation")))))


def monitor_evidence(report):
    if not isinstance(report, dict):
        return None
    if report.get("verifiable") is False:
        if report.get("reason") == "unsupported_registry":
            return Input.UNSUPPORTED_REGISTRY
        if report.get("reason") == "credential_revoked":
            return Input.CREDENTIAL_REVOKED
        return None
    if (report.get("verifiable") is True and verifiable_wake(report)
            and type(report.get("tip")) is int and report["tip"] >= report["stop_cursor"]):
        return Evidence(report["authority"], report["stop_cursor"])
    return None


@dataclass(frozen=True)
class Wake:
    authority: str
    stop_cursor: int
    generation: str
    phase: Phase = Phase.LAUNCHING
    reason: str = "launch batch accepted"
    deadline: float | None = None


def transition(wake, event, now, *, runtime, grace):
    """Entering stopping/killing orders TERM/KILL. Repeated inputs are idempotent."""
    if wake.phase == Phase.ENDED:
        return wake
    if event is Input.EXITED or (event is Input.SPAWN_FAILED and wake.phase == Phase.LAUNCHING):
        return replace(wake, phase=Phase.ENDED, reason=event.value, deadline=None)
    if wake.phase == Phase.LAUNCHING and event is Input.STARTED:
        return replace(wake, phase=Phase.RUNNING, reason=event.value, deadline=now + runtime)
    if event is Input.DEADLINE:
        if wake.deadline is None or now < wake.deadline:
            return wake
        if wake.phase == Phase.RUNNING:
            reason = "agent wake timed out"
        else:
            reason = "SIGTERM deadline" if wake.phase == Phase.STOPPING else "process group still present"
            return replace(wake, phase=Phase.KILLING, reason=reason, deadline=now + grace)
    elif wake.phase not in (Phase.LAUNCHING, Phase.RUNNING):
        return wake
    elif isinstance(event, Evidence):
        if (event.authority != wake.authority
                or (event.generation is not None and event.generation != wake.generation)):
            reason = "authority changed; this wake has ended"
        elif event.stop_cursor is not None and event.stop_cursor > wake.stop_cursor:
            reason = "new Stop after wake launch"
        else:
            return wake
    elif event in (Input.SHUTDOWN, Input.ADMISSION_UNKNOWN, Input.CREDENTIAL_REVOKED,
                   Input.UNSUPPORTED, Input.UNSUPPORTED_REGISTRY):
        reason = event.value
    else:
        return wake
    return replace(wake, phase=Phase.STOPPING, reason=reason, deadline=now + grace)


@dataclass
class Entry:
    key: object
    delay: float = 0
    retry_at: float = 0
    verified: bool = False


class SupervisionCache:
    """One retry policy. A changed observation bypasses the old key's deadline."""
    def __init__(self, clock=None):
        self.clock = clock or time.monotonic
        self.lock = threading.Condition()
        self.entries = {}
        self.results = {}
        self.probing = set()
        self.diagnostics = {}

    @staticmethod
    def next_delay(delay):
        return min(60, 2 * delay or 1)

    def due(self, slot, key):
        with self.lock:
            entry = self.entries.get(slot)
            return (entry is None or entry.key != key
                    or (not entry.verified and self.clock() >= entry.retry_at))

    def failure(self, slot, key):
        with self.lock:
            old = self.entries.get(slot)
            delay = self.next_delay(old.delay if old and old.key == key else 0)
            self.entries[slot] = Entry(key, delay, self.clock() + delay)

    def success(self, slot, key=None, *, remember=False):
        with self.lock:
            if remember:
                self.entries[slot] = Entry(key, verified=True)
            else:
                self.entries.pop(slot, None)

    def capability(self, key, probe, identify):
        """Coalesce concurrent probes of this identity without locking unrelated keys."""
        slot = ("probe", key)
        with self.lock:
            self.lock.wait_for(lambda: key not in self.probing)
            if key in self.results:
                return self.results[key]
            if not self.due(slot, key):
                return None
            self.probing.add(key)
        try:
            result = probe()
            if identify() != key:
                return None  # A replacement during the probe cannot speak for the old file.
            with self.lock:
                if result is None:
                    self.failure(slot, key)
                else:
                    self.success(slot)
                    self.results[key] = result
            return result
        finally:
            with self.lock:
                self.probing.remove(key)
                self.lock.notify_all()

    def invalidate_capability(self, key):
        with self.lock:
            self.results.pop(key, None)
            self.entries.pop(("probe", key), None)

    def forget_task(self, task):
        with self.lock:
            self.entries.pop(("monitor", task), None)
            self.entries.pop(("paused", task), None)
            self.diagnostics.pop(task, None)

    @staticmethod
    def spawn_retry_pending(saved, wall_time):
        return wall_time < saved.get("retry_at", 0)

    def spawn_failure(self, saved, wall_time):
        delay = self.next_delay(saved.get("retry_delay", 0))
        return {"retry_at": wall_time + delay, "retry_delay": delay}

    def diagnose(self, task, detail=None, *, state="failed"):
        with self.lock:
            if detail is None:
                self.diagnostics.pop(task, None)
            else:
                self.diagnostics[task] = {"state": state, "detail": detail}

    def diagnostic(self, task):
        with self.lock:
            return self.diagnostics.get(task)
