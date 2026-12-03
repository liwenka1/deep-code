"""Show available space on Cargo's configured volumes before local checks."""

import json
from pathlib import Path
import shutil
import sys


def report(metadata):
    gib = 1024**3
    volumes = set()
    for directory in dict.fromkeys((metadata["target_directory"], metadata["build_directory"])):
        path = Path(directory)
        # On a cold checkout Cargo may not have created its output path yet.
        existing = next(parent for parent in (path, *path.parents) if parent.is_dir())
        device = existing.stat().st_dev
        if device in volumes:
            continue
        volumes.add(device)
        free = shutil.disk_usage(existing).free
        label = "Low build space" if free < 5 * gib else "Build space"
        print(f"{label} for {path}: {free / gib:.1f} GiB available", file=sys.stderr)


if __name__ == "__main__":
    try:
        report(json.load(sys.stdin))
    except (ValueError, OSError, KeyError, StopIteration) as error:
        sys.exit(f"Cargo volume lookup failed: {error}")
