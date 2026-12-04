"""The unversioned connect request is protocol 1. Version 2 declares capabilities."""
from pathlib import Path
import hashlib
import json
import os
import shlex
import sys

from .settings import load, validate_agent

VERSION = 2
WAKE_AUTHORITY = "wake-authority"
SESSION_DIR = "session-dir"


def required_capabilities():
    return [WAKE_AUTHORITY, SESSION_DIR, "wake-claim", "supervised-admission"]


def effective(options):
    agent = {**load()["agent"], **options["agent"]}
    validate_agent(agent)
    # The allowlist is a set. The order of the command's arguments is significant.
    agent["env"] = sorted(set(agent["env"]))
    return {**options, "agent": agent}


def supported(version):
    return type(version) is int and VERSION - 1 <= version <= VERSION


class IncompatibleController(ValueError):
    pass


def scope_fingerprint(home, task, workspace, harness):
    scope = [str(home), task, workspace, harness, os.environ.get("AN_TURN") if task else None]
    return hashlib.sha256(json.dumps(scope).encode()).hexdigest()[:32]


def restart_command(options, home, config=None):
    target = ["--task", options["task"]] if options["task"] else ["--workspace", options["workspace"]]
    args = [sys.executable, "-m", "an_host", "--home", str(home), *target, "--harness", options["harness"],
            "--an", options["binary"]]
    if options["task"]:
        args.extend(["--scope", scope_fingerprint(home, options["task"], options["workspace"], options["harness"])])
    if config:
        args.extend(["--config", str(Path(config).resolve())])
    studio = shlex.quote(str(Path(__file__).resolve().parents[1]))
    return f"(cd {studio} && {shlex.join([*args, 'restart'])})"


def handshake(request, options, instance):
    version = request.get("protocol", 1)
    if not supported(version):
        raise IncompatibleController("Unsupported controller protocol")
    required = request.get("requires", [])
    if not isinstance(required, list) or any(cap not in required_capabilities() for cap in required):
        raise IncompatibleController("Unsupported controller capability")
    if effective(request["options"]) != options:
        raise IncompatibleController("Controller configuration changed")
    return {"protocol": VERSION, "capabilities": required_capabilities(), "instance": instance}
