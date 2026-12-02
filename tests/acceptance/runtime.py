"""Run existing checks serially in isolated environments and retain local evidence."""
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import time
from pathlib import Path

from . import metrics
from .catalog import TOOLS


def environment():
    return {key: value for key, value in os.environ.items()
            if not key.startswith("AN_") and key not in {"PYTHONOPTIMIZE", "PYTHONPATH", "PYTHONHOME"}}


def probe(argv, root, env):
    try:
        proc = subprocess.run(argv, cwd=root, env=env, text=True, capture_output=True, timeout=20)
        return proc.stdout if proc.returncode == 0 else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def inventory(root, env):
    text = probe(["container", "list", "--all", "--format", "json"], root, env)
    if text is None:
        raise ValueError("Apple Container inventory unavailable")
    try:
        rows = json.loads(text)
        if not isinstance(rows, list):
            raise ValueError()
        ids = [row.get("id") or row.get("configuration", {}).get("id") for row in rows]
        if any(not isinstance(identifier, str) or not identifier for identifier in ids):
            raise ValueError()
        return set(ids)
    except (ValueError, TypeError, AttributeError):
        raise ValueError("Unexpected Apple Container inventory") from None


def prerequisites(check, root, env, image):
    reasons = []
    stopped = False
    if "container" in check["requires"] and shutil.which("container", path=env.get("PATH")):
        try:
            status = subprocess.run(["container", "system", "status"], cwd=root, env=env,
                                    capture_output=True, text=True, timeout=20)
            stopped = "not running" in (status.stdout + status.stderr).lower()
        except (OSError, subprocess.TimeoutExpired):
            pass
    for requirement in check["requires"]:
        if stopped and requirement == "container":
            reasons.append("Apple Container service is not running; run `container system start`")
            continue
        if stopped and (requirement == "image" or requirement.startswith("image:")):
            continue
        tool = "cargo" if requirement == "an" else requirement
        if tool in TOOLS and not shutil.which(tool, path=env.get("PATH")):
            reasons.append(f"Missing executable: {tool}")
        elif requirement == "prebuilt-an" and not os.access(root / "target/debug/an", os.X_OK):
            reasons.append("Missing target/debug/an; run cargo build --locked")
        elif requirement == "container":
            try:
                inventory(root, env)
            except ValueError as error:
                reasons.append(str(error))
        elif requirement == "image" or requirement.startswith("image:"):
            reference = image if requirement == "image" else requirement.removeprefix("image:")
            if not reference:
                reasons.append("Supply an operator-selected local image with --image")
            elif probe(["container", "image", "inspect", reference], root, env) is None:
                reasons.append(f"Local image unavailable: {reference}")
    return reasons


def revision(root, env):
    commit = probe(["git", "rev-parse", "HEAD"], root, env)
    paths = probe(["git", "ls-files", "-z", "--modified", "--others", "--exclude-standard"], root, env)
    files = {}
    for name in (paths or "").split("\0"):
        if name:
            path = root / name
            # Do not follow working-tree symlinks into private runtime directories.
            files[name] = ("symlink" if path.is_symlink() else
                           hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else "deleted")
    return {"commit": commit.strip() if commit else None, "working_tree_files": files}


class Runner:
    def __init__(self, root, output, rounds=5, image=None):
        self.root, self.output = Path(root), Path(output)
        self.rounds, self.image = rounds, image
        self.env = environment()
        self.report = {"schema_version": 1, **revision(self.root, self.env),
                       "environment": {"system": platform.system(), "release": platform.release(),
                                       "architecture": platform.machine(), "python": sys.version.split()[0]},
                       "checks": [], "measurements": []}
        for name, argv in {"rust": ["rustc", "--version"], "container": ["container", "--version"],
                           "hardware": ["sysctl", "-n", "hw.model"],
                           "memory_bytes": ["sysctl", "-n", "hw.memsize"]}.items():
            value = probe(argv, self.root, self.env)
            self.report["environment"][name] = value.strip() if value else None
        self.output.mkdir(parents=True, mode=0o700)
        self.save()

    def save(self):
        pending = self.output / "report.tmp"
        pending.write_text(json.dumps(self.report, indent=2, ensure_ascii=False) + "\n")
        pending.replace(self.output / "report.json")

    def record(self, row):
        self.report["checks"].append(row)
        self.save()
        print(f"{row['id']}: {row['status']}" + (f" ({row['reason']})" if row.get("reason") else ""), flush=True)

    def execute(self, check, iteration):
        name = f"{check['id']}-{iteration}"
        case = self.output / name
        case.mkdir(mode=0o700)
        tmp = case / "tmp"
        tmp.mkdir()
        env = {**self.env, "TMPDIR": str(tmp), "TMP": str(tmp), "TEMP": str(tmp),
               "AN_HOME": str(case / "registry")}
        argv = [arg.replace("{image}", self.image or "") for arg in check["argv"]]
        log = case / "output.log"
        row = {"id": check["id"], "iteration": iteration, "argv": argv,
               "log": str(log.relative_to(self.output)), "exit_code": None}
        before = None
        if "container" in check["requires"]:
            try:
                before = inventory(self.root, self.env)
            except ValueError as error:
                return {**row, "status": "blocked", "reason": str(error)}
        start = time.monotonic()
        interrupted = False
        with log.open("w") as stream:
            try:
                # Inherit the terminal's process group so Ctrl-C also reaches the case.
                child = subprocess.Popen(argv, cwd=self.root, env=env, stdout=stream, stderr=subprocess.STDOUT)
                try:
                    row["exit_code"] = child.wait()
                except KeyboardInterrupt:
                    interrupted = True
                    try:
                        child.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        child.terminate()
                        try:
                            child.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            child.kill()
                            child.wait()
                    row["exit_code"] = child.returncode
            except OSError:
                row["reason"] = "Unable to launch check; see prerequisites"
        row["seconds"] = round(time.monotonic() - start, 3)
        row["status"] = "passed" if row["exit_code"] == 0 and not interrupted else "failed"
        if interrupted:
            row["reason"] = "Interrupted; descendants and guest cleanup may require inspection"
            row["interrupted"] = True
        cleanup = {"temporary_entries_remaining": len(list(tmp.iterdir()))}
        if before is not None:
            try:
                after = inventory(self.root, self.env)
                cleanup["new_containers_remaining"] = len(after - before)
                cleanup["scope"] = "inventory delta; concurrent unrelated activity cannot be attributed"
            except ValueError as error:
                cleanup["error"] = str(error)
        cleanup["status"] = ("failed" if cleanup.get("error") or cleanup["temporary_entries_remaining"]
                             or cleanup.get("new_containers_remaining", 0) else "passed")
        row["cleanup"] = cleanup
        if cleanup["status"] != "passed":
            row["status"] = "failed"
            row["reason"] = "Cleanup not confirmed; local case directory retained"
        if row["status"] == "passed" and check["group"] == "benchmark":
            try:
                measured = metrics.parse(check["id"], log.read_text())
                if not measured:
                    raise ValueError("No measurement parser registered for this benchmark")
                self.report["measurements"].extend(
                    {"check": check["id"], "iteration": iteration, **item} for item in measured)
            except ValueError as error:
                row["status"], row["reason"] = "failed", str(error)
        return row

    def run(self, checks, selected):
        build_ok = None
        interrupted = False
        for check in checks:
            if check["id"] not in selected or check["group"] == "manual":
                self.record({"id": check["id"], "status": "skipped", "reason":
                             "Manual procedure; not executed" if check["group"] == "manual" else "Not selected"})
                continue
            if interrupted:
                self.record({"id": check["id"], "status": "blocked", "reason": "Run interrupted"})
                continue
            reasons = prerequisites(check, self.root, self.env, self.image)
            if reasons:
                self.record({"id": check["id"], "status": "blocked", "reason": "; ".join(reasons)})
                continue
            if "an" in check["requires"]:
                if build_ok is None:
                    build = self.execute({"id": "build", "argv": ["cargo", "build", "--offline"],
                                          "requires": [], "group": "quick"}, 1)
                    self.record(build)
                    build_ok = build["status"] == "passed"
                    interrupted = build.get("interrupted", False)
                if not build_ok:
                    self.record({"id": check["id"], "status": "blocked", "reason": "Build failed"})
                    continue
            for iteration in range(1, (self.rounds if check["group"] == "benchmark" else 1) + 1):
                row = self.execute(check, iteration)
                self.record(row)
                interrupted = row.get("interrupted", False)
                if row["status"] != "passed":
                    break
        self.report["finished"] = True
        self.save()
        return 1 if any(row["status"] in {"failed", "blocked"} for row in self.report["checks"]) else 0
