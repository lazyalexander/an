"""Connect presentation clients to a detached, same-user An controller."""
import fcntl
import json
import os
from pathlib import Path
import shutil
import stat
import socket
import subprocess
import sys
import time

from . import protocol
from .task_registry import check_version


def controller_directory(task, workspace, harness, *, create=False):
    home = Path(os.environ.get("AN_HOME", Path.home() / ".an")).resolve()
    digest = protocol.scope_fingerprint(home, task, workspace, harness)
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
    if response.get("code") == "incompatible_controller":
        raise protocol.IncompatibleController(response["error"])
    if "error" in response:
        raise ValueError(response["error"])
    return response["result"]


def stop(task, workspace, harness):
    try:
        _, directory = controller_directory(task, workspace, harness)
        socket_id = (directory / "socket").stat().st_ino
        call(directory, {"action": "host-stop"})
        with (directory / "lock").open("a") as lock:
            for _ in range(200):
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    return
                except BlockingIOError:
                    if (directory / "socket").stat().st_ino != socket_id:
                        return  # Another client already launched the next controller.
                    time.sleep(0.05)
            raise TimeoutError("Controller still stopping. Retry the restart command")
    except (FileNotFoundError, ConnectionRefusedError):
        pass  # No controller is listening.


def connect(binary, task, workspace, harness, agent, config=None):
    home, directory = controller_directory(task, workspace, harness, create=True)
    options = dict(binary=str(Path(shutil.which(binary) or binary).absolute()), task=task,
                   workspace=workspace, harness=harness, agent=agent)

    def handshake():
        recovery = "Restart the controller with " + protocol.restart_command(options, home, config)
        try:
            result = call(directory, dict(action="connect", protocol=protocol.VERSION,
                                          requires=protocol.required_capabilities(), options=options))
        except protocol.IncompatibleController as exc:
            raise ValueError(f"{exc}. {recovery}") from None
        except ValueError as exc:
            # An exact-match v1 server may reject the configuration before replying.
            if str(exc) == "Controller configuration changed; restart the host controller":
                raise ValueError(f"Controller lacks wake-authority. {recovery}") from None
            if str(exc) == "Controller configuration changed":
                raise ValueError(f"Controller configuration changed. {recovery}") from None
            raise
        if not isinstance(result, dict) or not protocol.supported(result.get("protocol", 1)):
            raise ValueError(f"Unsupported controller protocol. {recovery}")
        capabilities = result.get("capabilities")
        for required in protocol.required_capabilities():
            if not isinstance(capabilities, list) or required not in capabilities:
                raise ValueError(f"Controller lacks {required}. {recovery}")

        instance = result.get("instance")
        if not isinstance(instance, str) or not instance:
            raise ValueError(f"Controller lacks instance binding. {recovery}")
        return instance

    try:
        instance = handshake()
    except (FileNotFoundError, ConnectionRefusedError):
        check_version(home / "controllers" / directory.name)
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
                instance = handshake()
                break
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.05)
        else:
            raise OSError(f"Controller failed to start; see {directory / 'controller.log'}")

    def request(action, current, body):
        return call(directory, dict(action="controller-request", instance=instance, operation=action,
                                    task=current, body=body))

    return request
