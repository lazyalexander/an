"""Open historical registry rows and exercise the shipped CLI across restarts."""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile


def seed(db, destination):
    # Captured from the retired runtime. Only the disposable export path and
    # the legacy grant key that covers it need relocating.
    rows = json.loads(Path(__file__).with_name("fixtures").joinpath("legacy-export.json").read_text())
    db.execute("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")
    for kind, key, body in rows:
        if kind == "request":
            def scope_key():
                fields = [body[name] for name in ("revisions", "task", "operation", "scope")]
                return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()

            assert body["scope_key"] == scope_key()
            body["scope"][-1] = str(destination)
            body["scope_key"] = scope_key()
        db.execute("INSERT INTO objects VALUES(?,?,?)", (kind, key, json.dumps(body, sort_keys=True)))


def main():
    with tempfile.TemporaryDirectory() as tmp:
        registry = Path(tmp) / "registry.sqlite3"
        destination = Path(tmp).resolve() / "交付"
        with sqlite3.connect(registry) as db:
            seed(db, destination)

        def cli(*args):
            env = {**os.environ, "AN_HOME": tmp, "AN_TURN": "legacy-turn", "AN_PYTHON": "/missing"}
            return json.loads(subprocess.check_output(["target/debug/an", *args], env=env, text=True))

        req = "legacy-request"
        assert cli("permission", "pending", "--task", "legacy-task")[0]["id"] == req
        cli("permission", "decide", "--task", "legacy-task", "--request-id", req, "--decision", "once")
        export = ["export", "--request-id", req, "legacy-run", str(destination)]
        receipt = cli(*export)
        assert (destination / "报告.txt").read_bytes() == b"previous revision"
        with sqlite3.connect(registry) as db:
            state, = db.execute("SELECT json_extract(body,'$.state') FROM objects WHERE kind='request' AND id=?", (req,)).fetchone()
            assert state == "used"
        destination.rename(destination.with_suffix(".saved"))
        assert cli(*export) == receipt
        assert not destination.exists()


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run acceptance with assertions enabled")
    main()
