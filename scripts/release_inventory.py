"""Offline evidence for the external crates Cargo actually compiled.

Includes build scripts and proc macros; this is not a linked-code attribution or
a licence-compliance verdict. No third-party code is executed by this module.
"""
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import shutil
import tarfile
import tomllib


NOTICE_NAME = re.compile(
    r"^(licen[cs]e|copying|notice|unlicense|copyright|authors)(?:[._-].*)?$", re.I)
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def safe_relative(value):
    """Require one canonical, portable relative path (also when running on Unix)."""
    path = PurePosixPath(value)
    if (not value or not path.parts or path.is_absolute() or str(path) != value
            or any(p in (".", "..") or p.endswith((".", " ")) for p in path.parts)
            or any(c in value for c in '\\:\x00')):
        raise ValueError(f"Unsafe relative path: {value!r}")
    return path


def archive_files(archive, package_name):
    """Read regular source files without extracting untrusted tar members."""
    seen = set()
    with tarfile.open(archive, "r:gz") as source:
        for member in source:
            path = safe_relative(member.name.rstrip("/") if member.isdir() else member.name)
            if path.parts[0] != package_name or len(path.parts) < 2:
                if member.isdir() and str(path) == package_name:
                    continue
                raise ValueError(f"Unexpected source archive root: {member.name}")
            if member.isdir():
                continue
            if not member.isfile() or member.name in seen:
                raise ValueError(f"Unsupported or duplicate source entry: {member.name}")
            seen.add(member.name)
            with source.extractfile(member) as stream:
                yield PurePosixPath(*path.parts[1:]), stream.read()


def compiled_packages(events):
    compiled = {}
    for event in events:
        if event.get("reason") != "compiler-artifact":
            continue
        record = compiled.setdefault(event["package_id"], {"features": set(), "targetKinds": set()})
        record["features"].update(event["features"])
        record["targetKinds"].update(event["target"]["kind"])
    return compiled


def build_inventory(root, resources, metadata, events, host):
    compiled = compiled_packages(events)
    packages = {p["id"]: p for p in metadata["packages"]}
    workspace = set(metadata["workspace_members"])
    if not compiled or compiled.keys() - packages.keys():
        raise ValueError("Cargo artifacts are empty or missing from dependency metadata")
    lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    checksums = {(p["name"], p["version"], p.get("source")): p.get("checksum")
                 for p in lock["package"]}
    supplements = json.loads((root / "third-party/upstream-notices.json").read_text(encoding="utf-8"))
    if supplements["schemaVersion"] != 1:
        raise ValueError("Unsupported upstream-notice schema")
    third_party = resources / "third-party"
    third_party.mkdir()
    records = []
    for package_id in sorted(compiled.keys() - workspace):
        package = packages[package_id]
        name, version = package["name"], package["version"]
        label = f"{name}-{version}"
        safe_relative(label)
        if package["source"] != CRATES_IO:
            raise ValueError(f"Source bundling is unsupported for {package_id}")
        source_root = Path(package["manifest_path"]).parent
        cache = source_root.parents[2] / "cache" / source_root.parent.name / f"{label}.crate"
        expected = checksums.get((name, version, package["source"]))
        if not expected or not cache.is_file():
            raise ValueError(f"Missing locked source archive: {label}")
        source_relative = f"sources/{label}.crate"
        destination = third_party / source_relative
        destination.parent.mkdir(exist_ok=True)
        shutil.copyfile(cache, destination)
        if sha(destination) != expected:
            raise ValueError(f"Source archive checksum differs from Cargo.lock: {label}")
        notices = []
        source_paths = set()
        vcs_revision = None
        explicit_license = package.get("license_file")
        for relative, content in archive_files(destination, label):
            source_paths.add(str(relative))
            cached_file = source_root / str(relative)
            if (cached_file.is_symlink() or not cached_file.is_file()
                    or cached_file.read_bytes() != content):
                raise ValueError(f"Cached build source differs from locked archive: {label}/{relative}")
            if str(relative) == ".cargo_vcs_info.json":
                vcs_revision = json.loads(content).get("git", {}).get("sha1")
            if NOTICE_NAME.match(relative.name) or str(relative) == explicit_license:
                notice_path = f"licenses/{label}/{relative}"
                notice = third_party / notice_path
                notice.parent.mkdir(parents=True, exist_ok=True)
                notice.write_bytes(content)
                notices.append({"path": notice_path, "sha256": sha(notice), "origin": "crate",
                                "sourcePath": str(relative)})
        # Cargo creates these bookkeeping files itself; every other file must be
        # represented in the source archive, including build.rs inputs.
        for cached_file in source_root.rglob("*"):
            relative = cached_file.relative_to(source_root).as_posix()
            if cached_file.is_symlink() or (cached_file.is_file() and relative not in
                    source_paths | {".cargo-ok", ".cargo-checksum.json"}):
                raise ValueError(f"Unrecorded cached build source: {label}/{relative}")
        issues = []
        if not notices:
            issues.append("Published crate has no standalone licence/notice file; review source headers and upstream notices.")
        if not package.get("license"):
            issues.append("No SPDX licence expression is declared; review the supplied licence file.")
        if explicit_license and explicit_license not in source_paths:
            issues.append("Declared licence file is absent from the source archive.")
        for supplement in supplements["notices"]:
            if {"name": name, "version": version} not in supplement["packages"]:
                continue
            if (not vcs_revision or supplement["revision"] != vcs_revision
                    or supplement["repository"] != package.get("repository")):
                raise ValueError(f"Supplemental notice revision/repository mismatch: {label}")
            source = root / str(safe_relative(supplement["localPath"]))
            if source.is_symlink() or sha(source) != supplement["sha256"]:
                raise ValueError(f"Supplemental notice checksum mismatch: {label}")
            notice_path = f"upstream/{vcs_revision}/{safe_relative(supplement['upstreamPath'])}"
            notice = third_party / notice_path
            notice.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, notice)
            notices.append({"path": notice_path, "sha256": sha(notice), "origin": "upstream",
                            "url": supplement["url"], "revision": vcs_revision,
                            "gitBlobSha": supplement["gitBlobSha"]})
        records.append({
            "name": name, "version": version, "packageId": package_id,
            "source": package["source"], "repository": package.get("repository"),
            "declaredLicense": package.get("license"),
            "features": sorted(compiled[package_id]["features"]),
            "targetKinds": sorted(compiled[package_id]["targetKinds"]),
            "sourceArchive": {"path": source_relative, "sha256": expected},
            "vcsRevision": vcs_revision, "notices": notices, "reviewItems": issues,
        })
    records.sort(key=lambda p: (p["name"], p["version"]))
    inventory = {"schemaVersion": 1, "target": host,
                 "scope": "External crates reported by Cargo compiler-artifact events, including build-time dependencies. This is not a linked-code attribution or licence-compliance verdict.",
                 "packages": records}
    (third_party / "inventory.json").write_text(json.dumps(inventory, indent=2) + "\n", encoding="utf-8")
    lines = ["# Compiled dependency inventory", "", inventory["scope"], "",
             "Source archives match Cargo.lock. Cached build sources were compared byte-for-byte.",
             "Supplemental notices retain their upstream revision and URL in inventory.json.",
             "Missing standalone files remain review items even when an upstream notice is supplied.", "",
             "| Crate | Version | Declared licence | Sources | Notices | Review items |",
             "| --- | --- | --- | --- | --- | --- |"]
    for p in records:
        # Cargo descriptions are deliberately excluded; escape table punctuation.
        license_text = (p["declaredLicense"] or "unspecified").replace("|", "\\|")
        links = ", ".join(f"[{i + 1}]({n['path']})" for i, n in enumerate(p["notices"])) or "none"
        lines.append(f"| {p['name']} | {p['version']} | {license_text} | "
                     f"[crate]({p['sourceArchive']['path']}) | {links} | {' '.join(p['reviewItems'])} |")
    (third_party / "README.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return {"inventory": (third_party / "inventory.json").relative_to(resources).as_posix(),
            "compiledExternalCrates": len(records),
            "cratesWithReviewItems": sum(bool(p["reviewItems"]) for p in records)}
