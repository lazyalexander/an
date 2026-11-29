#!/usr/bin/env python3
"""Run the capability inventory; raw reports stay in ignored target/acceptance."""
import argparse
from datetime import datetime, timezone
import os
from pathlib import Path
import sys
import uuid

from acceptance.catalog import GROUPS, load, select
from acceptance.runtime import Runner

ROOT = Path(__file__).resolve().parents[1]


def main():
    if not __debug__ or os.environ.get("PYTHONOPTIMIZE", "") not in ("", "0"):
        raise SystemExit("Acceptance requires assertions; unset PYTHONOPTIMIZE and do not use -O")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--group", choices=GROUPS, action="append", default=[])
    parser.add_argument("--check", action="append", default=[])
    parser.add_argument("--capability", action="append", default=[])
    parser.add_argument("--rounds", type=int, default=5, help="Serial rounds per selected benchmark")
    parser.add_argument("--image", help="Existing local image for explicitly selected runtime cases")
    parser.add_argument("--list", action="store_true", help="List the inventory without executing")
    args = parser.parse_args()
    try:
        checks, capabilities = load(ROOT / "capabilities.toml")
        if args.list:
            for check in checks:
                print(f"{check['id']:<24} {check['group']:<12} {', '.join(check['requires'])}")
            return 0
        if args.rounds < 1:
            raise ValueError("--rounds must be positive")
        selected = select(checks, capabilities, args.group, args.check, args.capability)
    except (ValueError, KeyError) as error:
        parser.error(str(error))
    os.umask(0o077)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    output = ROOT / "target" / "acceptance" / f"{stamp}-{uuid.uuid4().hex[:8]}"
    print(f"Local report: {output / 'report.json'}", flush=True)
    return Runner(ROOT, output, args.rounds, args.image).run(checks, selected)


if __name__ == "__main__":
    sys.exit(main())
