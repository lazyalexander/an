"""Connect presentation clients to a detached, same-user An controller."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import socket
import subprocess
import sys
import time


def controller_directory(task, workspace, harness, *, create=False):
    home = Path(os.environ.get("AN_HOME", Path.home() / ".an")).resolve()
    scope = [str(home), task, workspace, harness, os.environ.get("AN_TURN") if task else None]
    digest = hashlib.sha256(json.dumps(scope).encode()).hexdigest()[:32]
    # AF_UNIX paths are length-limited on macOS. Keep the socket path short.
    directory = Path("/tmp") / f"an-{os.getuid()}-{digest}"
    if create:
        directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("Unsafe controller directory")
    return home, directory


def call(directory, message):
    with socket.socket(socket.AF_UNIX) as stream:
        stream.connect(str(directory / "socket"))
        stream.sendall(json.dumps(message).encode() + b"\n")
        with stream.makefile("rb") as reply:
            response = json.load(reply)
    if "error" in response:
        raise ValueError(response["error"])
    return response["result"]


def stop(task, workspace, harness):
    try:
        _, directory = controller_directory(task, workspace, harness)
        call(directory, {"action": "host-stop"})
    except (FileNotFoundError, ConnectionRefusedError):
        pass  # No controller is listening.


def connect(binary, task, workspace, harness, agent):
    home, directory = controller_directory(task, workspace, harness, create=True)
    # Pre-upgrade servers compare the wire options for exact equality.
    agent = dict(agent)
    if agent.get("plan_review_required") is False:
        del agent["plan_review_required"]
    options = dict(binary=str(Path(shutil.which(binary) or binary).resolve()), task=task,
                   workspace=workspace, harness=harness, agent=agent)
    def handshake():
        try:
            call(directory, dict(action="connect", options=options))
        except ValueError as exc:
            # Some running controllers already stored the explicit default.
            if "plan_review_required" in agent or not str(exc).startswith("Controller configuration changed"):
                raise
            explicit = {**options, "agent": {**agent, "plan_review_required": False}}
            call(directory, dict(action="connect", options=explicit))

    try:
        handshake()
    except (FileNotFoundError, ConnectionRefusedError):
        with (directory / "controller.log").open("ab") as log:
            process = subprocess.Popen([sys.executable, "-m", "an_host.server", str(directory)],
                                       cwd=Path(__file__).resolve().parents[1], stdin=subprocess.PIPE,
                                       stdout=log, stderr=log, start_new_session=True,
                                       env={**os.environ, "AN_HOME": str(home)})
            # A competing launcher may win the lock and close stdin first.
            try:
                with process.stdin:
                    process.stdin.write(json.dumps(options).encode())
            except BrokenPipeError:
                pass
        for _ in range(100):
            try:
                handshake()
                break
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.05)
        else:
            raise OSError(f"Controller failed to start; see {directory / 'controller.log'}")

    def request(action, current, body):
        return call(directory, dict(action=action, task=current, body=body))

    return request
