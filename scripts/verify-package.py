#!/usr/bin/env python3
"""Verify a development ZIP and its sibling SHA256SUMS; --smoke runs its native CLI.

Checks integrity, not publisher authenticity. Only smoke-test packages you trust.
Python 3.11+, no external Python dependencies or Rust installation required.
"""
import argparse
import json
import os
from pathlib import Path
import platform
import plistlib
import shutil
import stat
import subprocess
import tempfile
import tomllib
import zipfile

from release_inventory import safe_relative, sha


def require(condition, message):
    if not condition:
        raise ValueError(message)


def extract_checked(archive, destination):
    """Validate the entire ZIP before writing files; never materialize links."""
    seen = set()
    checked = []
    with zipfile.ZipFile(archive) as source:
        require(sum(e.file_size for e in source.infolist()) <= 4 * 1024**3,
                "Package expands beyond the 4 GiB verification limit")
        for entry in source.infolist():
            # The raw name: zipfile rewrites backslashes in `filename` on Windows.
            relative = entry.orig_filename[:-1] if entry.is_dir() else entry.orig_filename
            path = safe_relative(relative)
            # A Unicode-path extra field can also override the validated name.
            require(entry.filename == entry.orig_filename, f"Ambiguous ZIP entry name: {relative}")
            require(path.parts[0] == archive.stem, f"Unexpected ZIP root: {relative}")
            key = str(path).casefold()
            require(key not in seen, f"Duplicate ZIP path: {relative}")
            seen.add(key)
            mode = entry.external_attr >> 16
            kind = stat.S_IFMT(mode)
            require(kind in (0, stat.S_IFDIR if entry.is_dir() else stat.S_IFREG),
                    f"Non-regular ZIP entry: {relative}")
            checked.append((entry, destination / path))
        for entry, path in checked:
            if entry.is_dir():
                path.mkdir(parents=True, exist_ok=True)
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                with source.open(entry) as input_stream, path.open("xb") as output_stream:
                    shutil.copyfileobj(input_stream, output_stream)
                permissions = (entry.external_attr >> 16) & 0o777
                if permissions:
                    path.chmod(permissions)
    return destination / archive.stem


def verify_inventory(resources, info):
    details = info["thirdParty"]
    inventory_path = resources / str(safe_relative(details["inventory"]))
    third_party = inventory_path.parent
    inventory = json.loads(inventory_path.read_text(encoding="utf-8"))
    require(inventory["schemaVersion"] == 1, "Unsupported inventory schema")
    require(inventory["target"] == info["target"], "Inventory target mismatch")
    packages = inventory["packages"]
    require(len(packages) == details["compiledExternalCrates"], "Dependency count mismatch")
    require(sum(bool(p["reviewItems"]) for p in packages) == details["cratesWithReviewItems"],
            "Dependency review count mismatch")
    lock = tomllib.loads((resources / "Cargo.lock").read_text(encoding="utf-8"))
    checksums = {(p["name"], p["version"], p.get("source")): p.get("checksum")
                 for p in lock["package"]}
    seen = set()
    referenced = set()
    for package in packages:
        key = (package["name"], package["version"], package["source"])
        require(key not in seen, f"Duplicate inventory package: {key}")
        seen.add(key)
        archive = package["sourceArchive"]
        require(archive["sha256"] == checksums.get(key), f"Source checksum not in Cargo.lock: {key}")
        for record in [archive, *package["notices"]]:
            relative = str(safe_relative(record["path"]))
            referenced.add(relative)
            require(sha(third_party / relative) == record["sha256"],
                    f"Dependency evidence checksum mismatch: {relative}")
    actual = {p.relative_to(third_party).as_posix() for p in third_party.rglob("*") if p.is_file()}
    require(actual == referenced | {"inventory.json", "README.md"},
            "Dependency evidence contains missing or unlisted files")


def verify_tree(tree):
    info = json.loads((tree / "BUILD-INFO.json").read_text(encoding="utf-8"))
    actual = {p.relative_to(tree).as_posix() for p in tree.rglob("*") if p.is_file()}
    require(actual == set(info["files"]) | {"BUILD-INFO.json"},
            "Package contains missing or unlisted payload files")
    require("BUILD-INFO.json" not in info["files"], "Build manifest cannot hash itself")
    for relative, expected in info["files"].items():
        path = tree / str(safe_relative(relative))
        require(sha(path) == expected, f"Payload checksum mismatch: {relative}")
    require(info["profile"] == "release" and info["features"] == "default",
            "Unexpected package profile/features")
    resources = tree / str(safe_relative(info["resources"]))
    require(sha(resources / "Cargo.lock") == info["cargoLockSha256"], "Cargo.lock checksum mismatch")
    verify_inventory(resources, info)
    target = info["target"]
    if "apple-darwin" in target:
        contents = tree / "Rusty CD Ripper.app/Contents"
        plist = plistlib.loads((contents / "Info.plist").read_bytes())
        require(plist["CFBundleExecutable"] == "rcr-desktop", "Unexpected app executable")
        require(plist["CFBundleShortVersionString"] == info["version"], "App version mismatch")
        bin_dir = contents / "MacOS"
    else:
        bin_dir = tree / "bin"
    suffix = ".exe" if "windows" in target else ""
    for name in ("rcr", "rcr-desktop"):
        binary = bin_dir / (name + suffix)
        require(binary.is_file(), f"Missing executable: {name}")
        if os.name != "nt" and not suffix:
            require(binary.stat().st_mode & 0o111, f"Executable bit missing: {name}")
    return info, bin_dir / ("rcr" + suffix)


def smoke(cli, info, work):
    os_tag = {"Darwin": "apple-darwin", "Linux": "linux", "Windows": "windows"}.get(platform.system())
    machine = {"arm64": "aarch64", "amd64": "x86_64"}.get(platform.machine().lower(), platform.machine().lower())
    require(os_tag and os_tag in info["target"] and info["target"].startswith(machine + "-"),
            "Smoke test requires a native host package")

    def run(*args):
        result = subprocess.run([str(cli), *map(str, args)], cwd=work, encoding="utf-8",
                                capture_output=True, timeout=180)
        require(result.returncode == 0, f"Packaged CLI failed: {result.stderr}")
        return result.stdout

    require(info["version"] in run("--version"), "CLI version mismatch")
    original = json.loads(run("rip", "--drive", "sim:golden", "--mode", "secure", "--format", "flac",
                              "--output", work / "original", "--disc-number", "2", "--disc-total", "2",
                              "--db", work / "journal.sqlite", "--offline", "--json"))
    require(original["completeLosslessArchive"], "Synthetic rip did not complete")
    manifest = next((work / "original").rglob("album.rip.json"))
    exported = json.loads(run("export-archive", manifest, "--output", work / "copy", "--json"))
    require(exported["receipt"]["status"] == "verified_export", "Export was not verified")
    copied = work / "copy/album.rip.json"
    require(copied.read_bytes() == manifest.read_bytes(), "Export changed the original manifest")
    verified = json.loads(run("verify", copied, "--offline", "--json"))
    require(verified["allPassed"], "Export failed offline verification")
    image = json.loads(run("image", manifest, "--output", work / "image", "--json"))
    require(image["combinedPcmSha256"] == "1c346d94ac19833ffabd0403ff2edb42af214fcf1a90377b8888f496f4bc9249",
            "Single-image PCM differs from golden fixture")
    cue = (work / "image/album.image.cue").read_text(encoding="utf-8")
    for expected in ("REM DISCNUMBER 2", "REM TOTALDISCS 2", "INDEX 01 00:00:00", "INDEX 01 00:06:00"):
        require(expected in cue, f"Missing image CUE field: {expected}")


def verify_package(archive, run_smoke=False):
    archive = archive.resolve()
    expected, filename = (archive.parent / "SHA256SUMS").read_text(encoding="utf-8").strip().split("  ", 1)
    require(filename == archive.name and sha(archive) == expected, "ZIP checksum mismatch")
    with tempfile.TemporaryDirectory(prefix="rcr-package-check-") as directory:
        temporary = Path(directory)
        tree = extract_checked(archive, temporary)
        info, cli = verify_tree(tree)
        if run_smoke:
            work = temporary / "smoke"
            work.mkdir()
            smoke(cli, info, work)
    return info


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--smoke", action="store_true", help="Execute the packaged CLI on synthetic audio")
    args = parser.parse_args()
    try:
        info = verify_package(args.archive, args.smoke)
    except (ValueError, OSError, KeyError, zipfile.BadZipFile, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"Package verification failed: {error}") from error
    print(f"Verified {len(info['files'])} payload files and {info['thirdParty']['compiledExternalCrates']} compiled external crates ({info['target']}).")
    print(f"Crates with licence review items: {info['thirdParty']['cratesWithReviewItems']}.")
    if args.smoke:
        print("Packaged CLI rip/export/verify/image smoke test passed.")


if __name__ == "__main__":
    main()
