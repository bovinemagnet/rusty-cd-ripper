"""Release evidence and malformed/tampered package regression tests."""
import importlib.util
import io
import json
from pathlib import Path
import stat
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile
import zlib

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
from release_inventory import CRATES_IO, build_inventory, sha  # noqa: E402

spec = importlib.util.spec_from_file_location("verify_package", SCRIPTS / "verify-package.py")
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)


class ReleasePackageTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.source = self.root / "registry/src/test-index/example-1.0.0"
        self.cache = self.root / "registry/cache/test-index/example-1.0.0.crate"
        self.source.mkdir(parents=True)
        self.cache.parent.mkdir(parents=True)
        (self.root / "third-party").mkdir()
        (self.root / "third-party/upstream-notices.json").write_text('{"schemaVersion":1,"notices":[]}')
        self.members = {"Cargo.toml": b'[package]\nname="example"\nversion="1.0.0"\n',
                        "src/lib.rs": b"pub fn example() {}\n", "LICENSE-MIT": b"fixture notice\n"}
        self.write_source()
        self.package = {"id": CRATES_IO + "#example@1.0.0", "name": "example", "version": "1.0.0",
                        "source": CRATES_IO, "manifest_path": str(self.source / "Cargo.toml"),
                        "license": "MIT", "license_file": None, "repository": None}
        self.metadata = {"packages": [self.package, {"id": "uncompiled"}], "workspace_members": []}
        self.events = [{"reason": "compiler-artifact", "package_id": self.package["id"],
                        "features": ["default"], "target": {"kind": ["lib"]}}]
        self.tree = self.root / "test-package"
        self.resources = self.tree / "share/rusty-cd-ripper"
        self.resources.mkdir(parents=True)

    def write_source(self):
        for name, content in self.members.items():
            destination = self.source / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(content)
        with tarfile.open(self.cache, "w:gz") as archive:
            for name, content in self.members.items():
                entry = tarfile.TarInfo("example-1.0.0/" + name)
                entry.size = len(content)
                archive.addfile(entry, io.BytesIO(content))
        (self.root / "Cargo.lock").write_text(
            f'[[package]]\nname="example"\nversion="1.0.0"\nsource="{CRATES_IO}"\nchecksum="{sha(self.cache)}"\n')

    def inventory(self):
        return build_inventory(self.root, self.resources, self.metadata, self.events, "x86_64-unknown-linux-gnu")

    def package_tree(self):
        details = self.inventory()
        (self.resources / "Cargo.lock").write_bytes((self.root / "Cargo.lock").read_bytes())
        binaries = self.tree / "bin"
        binaries.mkdir()
        for name in ("rcr", "rcr-desktop"):
            binary = binaries / name
            binary.write_bytes(b"fixture executable")
            binary.chmod(0o755)
        self.info = {"profile": "release", "features": "default", "version": "1.0.0",
                     "target": "x86_64-unknown-linux-gnu", "resources": "share/rusty-cd-ripper",
                     "cargoLockSha256": sha(self.root / "Cargo.lock"), "thirdParty": details}
        self.update_manifest()

    def update_manifest(self):
        self.info["files"] = {p.relative_to(self.tree).as_posix(): sha(p)
                              for p in self.tree.rglob("*") if p.is_file() and p.name != "BUILD-INFO.json"}
        (self.tree / "BUILD-INFO.json").write_text(json.dumps(self.info))

    def zip_tree(self, extra=None):
        archive = self.root / "test-package.zip"
        with zipfile.ZipFile(archive, "w") as output:
            for path in sorted(self.tree.rglob("*")):
                output.write(path, path.relative_to(self.root).as_posix())
            if extra:
                output.writestr(*extra)
        (self.root / "SHA256SUMS").write_text(f"{sha(archive)}  {archive.name}\n")
        return archive

    def test_inventory_uses_compiled_artifacts_and_preserves_notices(self):
        result = self.inventory()
        self.assertEqual(result["compiledExternalCrates"], 1)
        self.assertEqual(result["cratesWithReviewItems"], 0)
        self.assertEqual((self.resources / "third-party/licenses/example-1.0.0/LICENSE-MIT").read_bytes(),
                         self.members["LICENSE-MIT"])
        self.assertEqual((self.resources / "third-party/sources/example-1.0.0.crate").read_bytes(), self.cache.read_bytes())

    def test_missing_notices_remain_review_items(self):
        del self.members["LICENSE-MIT"]
        (self.source / "LICENSE-MIT").unlink()
        self.write_source()
        self.assertEqual(self.inventory()["cratesWithReviewItems"], 1)

    def test_changed_source_archive_is_rejected(self):
        self.cache.write_bytes(b"corruption")
        with self.assertRaisesRegex(ValueError, "checksum differs"):
            self.inventory()

    def test_modified_cached_build_source_is_rejected(self):
        (self.source / "src/lib.rs").write_text("changed")
        with self.assertRaisesRegex(ValueError, "Cached build source differs"):
            self.inventory()

    def test_unrecorded_cached_build_input_is_rejected(self):
        (self.source / "extra.rs").write_text("untracked code")
        with self.assertRaisesRegex(ValueError, "Unrecorded cached build source"):
            self.inventory()

    def test_cargo_generated_bookkeeping_is_permitted(self):
        (self.source / ".cargo-ok").write_text("ok")
        self.inventory()

    def test_missing_source_cache_is_rejected(self):
        self.cache.unlink()
        with self.assertRaisesRegex(ValueError, "Missing locked source"):
            self.inventory()

    def test_source_archive_traversal_is_rejected_without_extraction(self):
        with tarfile.open(self.cache, "w:gz") as archive:
            entry = tarfile.TarInfo("example-1.0.0/../../escaped")
            entry.size = 1
            archive.addfile(entry, io.BytesIO(b"x"))
        lock = self.root / "Cargo.lock"
        # Update the lock checksum to ensure this exercises tar path validation.
        lines = lock.read_text().splitlines()
        lines[-1] = f'checksum="{sha(self.cache)}"'
        lock.write_text("\n".join(lines) + "\n")
        with self.assertRaisesRegex(ValueError, "Unsafe relative path"):
            self.inventory()
        self.assertFalse((self.root / "escaped").exists())

    def test_upstream_notice_revision_must_match_published_crate(self):
        (self.root / "third-party/upstream-notices.json").write_text(json.dumps({"schemaVersion": 1,
            "notices": [{"packages": [{"name": "example", "version": "1.0.0"}], "revision": "wrong"}]}))
        with self.assertRaisesRegex(ValueError, "revision/repository mismatch"):
            self.inventory()

    def test_package_round_trip(self):
        self.package_tree()
        info = verify.verify_package(self.zip_tree())
        self.assertEqual(info["thirdParty"]["compiledExternalCrates"], 1)

    def test_outer_zip_checksum_is_checked(self):
        self.package_tree()
        archive = self.zip_tree()
        with archive.open("ab") as stream:
            stream.write(b"corruption")
        with self.assertRaisesRegex(ValueError, "ZIP checksum mismatch"):
            verify.verify_package(archive)

    def test_tampered_missing_and_extra_payload_are_rejected(self):
        self.package_tree()
        binary = self.tree / "bin/rcr"
        binary.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "Payload checksum mismatch"):
            verify.verify_package(self.zip_tree())
        binary.unlink()
        with self.assertRaisesRegex(ValueError, "missing or unlisted payload"):
            verify.verify_package(self.zip_tree())
        binary.write_bytes(b"fixture executable")
        (self.tree / "unexpected").write_text("extra")
        with self.assertRaisesRegex(ValueError, "missing or unlisted payload"):
            verify.verify_package(self.zip_tree())

    def test_inventory_source_hash_is_anchored_to_bundled_lock(self):
        self.package_tree()
        source = self.resources / "third-party/sources/example-1.0.0.crate"
        source.write_bytes(b"changed")
        inventory_path = self.resources / "third-party/inventory.json"
        inventory = json.loads(inventory_path.read_text())
        inventory["packages"][0]["sourceArchive"]["sha256"] = sha(source)
        inventory_path.write_text(json.dumps(inventory))
        self.update_manifest()
        with self.assertRaisesRegex(ValueError, "Source checksum not in Cargo.lock"):
            verify.verify_package(self.zip_tree())

    def test_zip_traversal_backslashes_and_absolute_paths_are_rejected(self):
        self.package_tree()
        for path in ("test-package/../escaped", "test-package\\escaped", "/absolute", "C:/absolute"):
            with self.subTest(path=path):
                entry = zipfile.ZipInfo("placeholder")
                entry.filename = path  # ZipInfo() rewrites backslashes on Windows
                with self.assertRaisesRegex(ValueError, "Unsafe relative path"):
                    verify.verify_package(self.zip_tree((entry, b"x")))
        self.assertFalse((self.root / "escaped").exists())

    def test_zip_unicode_path_override_cannot_redirect_extraction(self):
        self.package_tree()
        name = "test-package/harmless"
        # Newer Pythons replace ZipInfo.filename with this field's path on read.
        field = struct.pack("<BL", 1, zlib.crc32(name.encode())) + b"test-package/../escaped"
        entry = zipfile.ZipInfo(name)
        entry.extra = struct.pack("<HH", 0x7075, len(field)) + field
        with self.assertRaises(ValueError):
            verify.verify_package(self.zip_tree((entry, b"x")))

    def test_zip_case_collision_is_rejected(self):
        self.package_tree()
        with self.assertRaisesRegex(ValueError, "Duplicate ZIP path"):
            verify.verify_package(self.zip_tree(("test-package/bin/RCR", b"x")))

    def test_zip_symlink_is_rejected(self):
        self.package_tree()
        link = zipfile.ZipInfo("test-package/link")
        link.create_system = 3
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        with self.assertRaisesRegex(ValueError, "Non-regular ZIP entry"):
            verify.verify_package(self.zip_tree((link, b"../../outside")))


if __name__ == "__main__":
    unittest.main()
