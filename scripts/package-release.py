#!/usr/bin/env python3
"""Build a native development package, without distribution signing or publishing.

Python 3.11+ and the pinned Rust toolchain are required. Output is a new directory
under target/packages, containing a ZIP, its SHA-256 and an unpacked staging tree.
Use release-check.sh for tests, packaging and smoke verification in one command.
Packaging itself is not release qualification.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import tempfile
import tomllib
import zipfile

from release_inventory import build_inventory

ROOT = Path(__file__).resolve().parent.parent


def run(*args):
    return subprocess.run(args, cwd=ROOT, check=True, encoding="utf-8",
                          stdout=subprocess.PIPE).stdout


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def source_identity():
    digest = hashlib.sha256()
    paths = run("git", "ls-files", "-z", "--cached", "--others", "--exclude-standard")
    for relative in sorted(set(paths.rstrip("\0").split("\0"))):
        path = ROOT / relative
        digest.update(relative.encode() + b"\0")
        digest.update(sha(path).encode() if path.is_file() else b"DELETED")
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target/packages")
    args = parser.parse_args()
    host = next(line.split(": ", 1)[1] for line in run("rustc", "-vV").splitlines()
                if line.startswith("host: "))
    system = platform.system()
    if system not in ("Darwin", "Linux", "Windows"):
        raise SystemExit(f"Unsupported package host: {system}")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    name = f"rusty-cd-ripper-{version}-{host}-development"
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    final = output / name
    if final.exists():
        raise SystemExit(f"Package already exists; choose a new --output directory: {final}")
    identity = source_identity()
    # Parse Cargo's actual artifact paths; honours CARGO_TARGET_DIR and avoids
    # packaging stale binaries from a previous build or feature configuration.
    build = run("cargo", "build", "--release", "--locked", "--target", host,
                "-p", "rcr-cli", "-p", "rcr-desktop", "--message-format=json")
    events = [json.loads(line) for line in build.splitlines()]
    metadata = json.loads(run("cargo", "metadata", "--locked", "--offline",
                              "--format-version", "1", "--filter-platform", host))
    binaries = {}
    for event in events:
        if event.get("reason") == "compiler-artifact" and event.get("executable"):
            binaries[event["target"]["name"]] = Path(event["executable"])
    if identity != source_identity():
        raise SystemExit("Source changed during build; rerun packaging against a stable worktree")
    if not {"rcr", "rcr-desktop"} <= binaries.keys():
        raise SystemExit("Cargo did not produce both required executables")
    with tempfile.TemporaryDirectory(prefix=".rcr-package-", dir=output) as temp:
        temp = Path(temp)
        tree = temp / name
        tree.mkdir()
        if system == "Darwin":
            contents = tree / "Rusty CD Ripper.app/Contents"
            bin_dir = contents / "MacOS"
            resources = contents / "Resources"
        else:
            bin_dir = tree / "bin"
            resources = tree / "share/rusty-cd-ripper"
        bin_dir.mkdir(parents=True)
        resources.mkdir(parents=True)
        runtime_dependencies = {}
        minimum_macos = []
        for binary_name, binary in sorted(binaries.items()):
            if binary_name not in ("rcr", "rcr-desktop"):
                continue
            suffix = ".exe" if system == "Windows" else ""
            shutil.copy2(binary, bin_dir / (binary_name + suffix))
            if system == "Darwin":
                deps = [line.strip().split(" (", 1)[0]
                        for line in run("otool", "-L", str(binary)).splitlines()[1:]]
                if any(not d.startswith(("/System/Library/", "/usr/lib/")) for d in deps):
                    raise SystemExit(f"Unbundled runtime library in {binary_name}: {deps}")
                runtime_dependencies[binary_name] = deps
                minimum_macos += re.findall(r"\bminos (\d+(?:\.\d+)+)",
                                            run("otool", "-l", str(binary)))
        if system == "Darwin":
            if not minimum_macos:
                raise SystemExit("Cannot determine the binaries' minimum macOS version")
            with (contents / "Info.plist").open("wb") as stream:
                plistlib.dump({
                    "CFBundleName": "Rusty CD Ripper",
                    "CFBundleDisplayName": "Rusty CD Ripper",
                    "CFBundleIdentifier": "org.rusty-cd-ripper.desktop",
                    "CFBundleExecutable": "rcr-desktop",
                    "CFBundlePackageType": "APPL",
                    "CFBundleShortVersionString": version,
                    "CFBundleVersion": version,
                    "LSMinimumSystemVersion": max(minimum_macos,
                        key=lambda v: tuple(map(int, v.split(".")))),
                    "NSHighResolutionCapable": True,
                }, stream)
        for relative in ("LICENSE", "Cargo.lock", "docs/THIRD_PARTY_NOTICES.md",
                         "docs/TROUBLESHOOTING.md", "docs/RELEASE.md"):
            destination = resources / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / relative, destination)
        dependency_info = build_inventory(ROOT, resources, metadata, events, host)
        (tree / "README.txt").write_text(
            "Rusty CD Ripper development package\n\n"
            "No Developer ID signing, notarization or public release approval.\n"
            "Physical-drive and clean-machine qualification remain required.\n"
            "See Resources/docs/ (macOS) or share/rusty-cd-ripper/docs/.\n"
            "Compiled dependency sources and notices are under third-party/.\n"
            + ("Open Rusty CD Ripper.app for the desktop. The CLI is inside\n"
               "Rusty CD Ripper.app/Contents/MacOS/rcr.\n" if system == "Darwin" else
               "Run bin/rcr-desktop for the desktop or bin/rcr for the CLI.\n"), encoding="utf-8")
        info = {
            "version": version, "target": host, "profile": "release",
            "features": "default", "distributionSigning": "not performed",
            "createdUtc": datetime.now(timezone.utc).isoformat(),
            "revision": run("git", "rev-parse", "HEAD").strip(),
            "dirty": bool(run("git", "status", "--porcelain").strip()),
            "sourceFingerprintSha256": identity,
            "cargoLockSha256": sha(ROOT / "Cargo.lock"),
            "rustc": run("rustc", "-vV").strip(),
            "runtimeDependencies": runtime_dependencies,
            "resources": resources.relative_to(tree).as_posix(),
            "thirdParty": dependency_info,
            "files": {p.relative_to(tree).as_posix(): sha(p)
                      for p in sorted(tree.rglob("*")) if p.is_file()},
        }
        (tree / "BUILD-INFO.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
        package = temp / (name + ".zip")
        with zipfile.ZipFile(package, "w", zipfile.ZIP_DEFLATED) as archive:
            for path in sorted(tree.rglob("*")):
                archive.write(path, path.relative_to(temp))
        (temp / "SHA256SUMS").write_text(f"{sha(package)}  {package.name}\n", encoding="utf-8")
        if identity != source_identity():
            raise SystemExit("Source changed during packaging; rerun against a stable worktree")
        # Reserve the output directory exclusively; never replace an existing package.
        final.mkdir()
        for path in list(temp.iterdir()):
            shutil.move(str(path), final / path.name)
    print(final)


if __name__ == "__main__":
    main()
