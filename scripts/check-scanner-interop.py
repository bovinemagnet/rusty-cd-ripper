#!/usr/bin/env python3
"""Run real pinned MyMediaScanner code against a temporary synthetic archive.

Requires a local scanner git checkout with resolved Dart packages. Does not
modify that checkout, fetch dependencies, or open any library database.
"""
import argparse
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
from urllib.parse import urljoin

PIN = "10991ed209b0abf40804d31b7effdb494b87a44d"
ROOT = Path(__file__).resolve().parent.parent


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scanner", type=Path)
    parser.add_argument("--dart", default="dart", help="Dart SDK executable")
    args = parser.parse_args()
    checkout = args.scanner.resolve()
    config_path = checkout / ".dart_tool/package_config.json"
    config = json.loads(config_path.read_text())
    with tempfile.TemporaryDirectory(prefix="rcr-scanner-") as temp:
        temp = Path(temp)
        source = temp / "scanner"
        source.mkdir()
        archive = run("git", "-C", str(checkout), "archive", PIN,
                      stdout=subprocess.PIPE).stdout
        with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
            tar.extractall(source, filter="data")
        for package in config["packages"]:
            package["rootUri"] = (
                source.as_uri() + "/" if package["name"] == "mymediascanner"
                else urljoin(config_path.as_uri(), package["rootUri"])
            )
        isolated_config = temp / "package_config.json"
        isolated_config.write_text(json.dumps(config))
        print(f"MyMediaScanner source: {PIN}", flush=True)
        run(args.dart, "--version")
        # Report parser versions from the resolved cache (no pub/network access).
        for name in ("dart_cue", "dart_metaflac"):
            p = next(p for p in config["packages"] if p["name"] == name)
            print(f"{name}: {p['rootUri'].rstrip('/').rsplit('/', 1)[-1]}", flush=True)
        fixture = temp / "fixture"
        run("cargo", "run", "--locked", "-p", "rcr-app", "--example",
            "scanner_fixture", "--", str(fixture), cwd=ROOT)
        run(args.dart, f"--packages={isolated_config}",
            str(ROOT / "scripts/scanner_acceptance.dart"), str(fixture))


if __name__ == "__main__":
    main()
