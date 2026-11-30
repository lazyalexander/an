"""Run existing capacity and storage acceptance with runner-owned temporary roots."""
from pathlib import Path
import sys
import tempfile

import apple_capacity_smoke
import apple_instance_capacity_smoke
import apple_storage_smoke


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    image = sys.argv[1]
    for name, exercise in (
        ("execution capacity", apple_capacity_smoke.exercise),
        ("instance capacity", apple_instance_capacity_smoke.exercise),
        ("storage cleanup", apple_storage_smoke.exercise),
    ):
        with tempfile.TemporaryDirectory(prefix="instance-lifecycle-") as folder:
            exercise(Path(folder), image)
        print(f"Verified {name}", flush=True)
