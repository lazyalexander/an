"""Operate the local An controller without opening Studio."""
import argparse
import json
import os
from pathlib import Path

from .protocol import scope_fingerprint
from .settings import load
from .client import connect, stop


def main():
    parser = argparse.ArgumentParser()
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--workspace")
    target.add_argument("--task")
    parser.add_argument("--an", default="an")
    parser.add_argument("--harness", default="studio")
    parser.add_argument("--home", type=Path, help="controller registry home")
    parser.add_argument("--config", type=Path)
    parser.add_argument("--scope", help="expected controller scope for recovery")
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("serve")
    commands.add_parser("stop")
    commands.add_parser("restart")
    commands.add_parser("start").add_argument("text")
    commands.add_parser("agent").add_argument("task_id")
    args = parser.parse_args()
    if args.home is not None:
        os.environ["AN_HOME"] = str(args.home.resolve())
    if args.action == "stop":
        stop(args.task, args.workspace, args.harness)
        return
    agent = load(args.config)["agent"]
    if args.action == "restart":
        home = Path(os.environ.get("AN_HOME", Path.home() / ".an")).resolve()
        if args.scope and args.scope != scope_fingerprint(home, args.task, args.workspace, args.harness):
            parser.error("Restore the original controller credential and retry the recovery command")
        stop(args.task, args.workspace, args.harness)
    request = connect(args.an, args.task, args.workspace, args.harness, agent, args.config)
    if args.action == "start":
        print(json.dumps(request("start", None, {"text": args.text})))
    elif args.action == "agent":
        print(json.dumps(request("host-agent", args.task_id, {})))


if __name__ == "__main__":
    main()
