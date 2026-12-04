"""Register the broker with the lease guard before preparing and claiming an adapter."""

import errno
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
from pathlib import Path
from types import ModuleType


def file_identity(path):
    # Preserve the selected symlink spelling, stat the executable behind it.
    path = Path(path).absolute()
    try:
        stat = path.stat()
    except OSError:
        return (str(path), None)
    return (str(path), stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns)


def script_identity(path, stream, source):
    stat = os.fstat(stream.fileno())
    return (str(path.absolute()), stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns,
            hashlib.sha256(source).hexdigest())


def launcher_key(command, directory):
    directory = directory.resolve()
    program = command[0]
    search = os.pathsep.join(str(directory / p) for p in os.get_exec_path())
    executable = directory / program if os.path.dirname(program) else shutil.which(program, path=search)
    identity = file_identity(executable) if executable is not None else (program, None)
    direct = (len(command) == 2 and not command[1].startswith("-")
              and Path(command[1]).name == "codex_agent.py"
              and identity[1] is not None and identity[1:3] == file_identity(sys.executable)[1:3])
    adapter = None
    if direct:
        script = directory / command[1]
        try:
            with script.open("rb") as stream:
                adapter = script_identity(script, stream, stream.read())
        except OSError:
            adapter = (str(script), None)
    return ("launcher", tuple(command), identity, adapter)


class LauncherChanged(Exception):
    pass


class BinaryChanged(Exception):
    pass


def launcher_digest(key):
    return hashlib.sha256(json.dumps(key).encode("ascii")).hexdigest()


def verify_launcher(command, directory, expected):
    key = launcher_key(command, directory)
    if launcher_digest(key) != expected:
        raise LauncherChanged()
    return key


def spawn_error_detail(number):
    # Report only the OS category. Command arguments and exception text can be private.
    if number == errno.ENOENT:
        return "launcher or interpreter not found"
    if number in (errno.EACCES, errno.ENOEXEC, errno.EPERM):
        return "launcher is not executable"
    return os.strerror(number) if number else "launcher could not be executed"


def load_script(command, directory, expected):
    # Read in the interpreter that will execute these bytes. Verify the open
    # file (including its content) and recheck the selected path before claim.
    key = verify_launcher(command, directory, expected)
    path = directory / command[1]
    with path.open("rb") as stream:
        source = stream.read()
        if script_identity(path, stream, source) != key[-1]:
            raise LauncherChanged()
    code = compile(source, str(path), "exec")
    verify_launcher(command, directory, expected)
    return code


def execute_script(command, code, args):
    script = Path(command[1]).absolute()
    sys.argv = [command[1], *args]
    if not sys.flags.safe_path:
        sys.path[0] = str(script.resolve().parent)
    main = ModuleType("__main__")
    main.__file__ = str(script)
    sys.modules["__main__"] = main
    exec(code, main.__dict__)


class ClaimDeferred(Exception):
    pass


def claim_launch(directory, binary, channel_fd):
    if file_identity(binary[0]) != binary:
        raise BinaryChanged()
    with socket.socket(fileno=channel_fd) as channel:
        channel.sendall(b"C")
        reply = channel.recv(1)
    if reply == b"-":
        raise ClaimDeferred()
    if reply != b"+":
        raise OSError("Missing wake claim receipt")
    return directory / "cursor.admitting"


def start_claimed(claim, start):
    try:
        adapter = start()
    except (OSError, ValueError):
        claim.replace(claim.with_name("cursor"))
        raise
    claim.replace(claim.with_name("cursor"))
    return adapter


def main():
    if sys.argv[1] == "probe":
        command = sys.argv[3:]
        code = load_script(command, Path.cwd(), sys.argv[2])
        execute_script(command, code, ["--an-wake-capabilities"])
        return 0

    mode, ready_fd, path, expected, identity, guard_fd, *command = sys.argv[1:]
    direct = mode == "python-wake"
    ready, channel_fd = int(ready_fd), int(guard_fd)
    directory, binary = Path(path), tuple(json.loads(identity))
    try:
        if direct:
            code = load_script(command, Path.cwd(), expected)
        else:
            # The isolated bootstrap performs no launcher I/O until the guard
            # acknowledges this group. Keep the original fd across Python exec.
            if mode != "prepare":
                raise ValueError("Unknown wake mode")
            with socket.socket(fileno=os.dup(channel_fd)) as channel:
                channel.sendall(os.getpgrp().to_bytes(4, "big"))
                if channel.recv(1) != b"R":
                    return 1
            key = verify_launcher(command, Path.cwd(), expected)
            if key[2][1] is None and not os.path.dirname(command[0]):
                raise FileNotFoundError(errno.ENOENT, "launcher not found")
            program = Path(key[2][0])
            program.stat()
            if not program.is_file() or not os.access(program, os.X_OK):
                raise PermissionError(errno.EACCES, "launcher is not executable")
            if key[-1] is not None:
                # Re-enter the selected Python with its usual imports and the
                # same supervised group and claim channel.
                os.execv(program, [command[0], __file__, "python-wake", *sys.argv[2:]])
    except (OSError, ValueError, SyntaxError, LauncherChanged) as exc:
        reply = "changed" if isinstance(exc, LauncherChanged) else f"errno:{getattr(exc, 'errno', 0) or 0}"
        os.write(ready, reply.encode("ascii"))
        return 1

    try:
        claim = claim_launch(directory, binary, channel_fd)
        if direct:
            # The adapter interpreter already has the verified code in memory.
            claim.replace(directory / "cursor")
        else:
            adapter = start_claimed(claim, lambda: subprocess.Popen(command))
    except ClaimDeferred:
        os.write(ready, b"deferred")
        return 1
    except BinaryChanged:
        os.write(ready, b"binary-changed")
        return 1
    except (OSError, ValueError):
        return 1
    os.close(ready)
    if direct:
        execute_script(command, code, [])
        return 0
    code = adapter.wait()
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(main())
