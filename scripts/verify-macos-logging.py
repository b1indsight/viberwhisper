"""Check a release bundle's logging mode without using the tester's configuration."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("mode", choices=["ordinary", "diagnostic"])
    args = parser.parse_args()
    binary = args.bundle / "Contents/MacOS/viberwhisper"
    with tempfile.TemporaryDirectory() as home:
        subprocess.run(
            [binary, "--help"],
            env={**os.environ, "HOME": home},
            stdout=subprocess.DEVNULL,
            check=True,
        )
        config = Path(home) / "Library/Application Support/com.b1indsight.viberwhisper"
        logs = list(config.glob("viberwhisper.*.jsonl"))
        if args.mode == "ordinary":
            if logs:
                raise SystemExit("Ordinary package created diagnostic logs")
        elif not any(
            json.loads(line)["level"] == "DEBUG"
            for log in logs
            for line in log.read_text(encoding="utf-8").splitlines()
        ):
            raise SystemExit("Diagnostic package produced no DEBUG record")


if __name__ == "__main__":
    main()
