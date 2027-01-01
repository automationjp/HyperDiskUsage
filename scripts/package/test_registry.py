"""Offline tests of registry request generation; never use credentials or a network."""

import importlib.util
import io
import json
import struct
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
VERSION = "0.5.0-beta.5"
SPEC = importlib.util.spec_from_file_location(
    "prepare_registry", ROOT / "scripts/package/prepare_registry.py"
)
PREPARE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PREPARE)


def crate(path, name="hyperdu", extra="", readme=True, duplicate=False):
    manifest = (f'[package]\nname = "{name}"\nversion = "{VERSION}"\n'
                'edition = "2021"\nlicense = "MIT"\n'
                + ('readme = "README.md"\n' if readme else "") + extra)
    with tarfile.open(path, "w:gz") as archive:
        for member_name, data in [("Cargo.toml", manifest), ("README.md", "概要")]:
            entry = tarfile.TarInfo(f"{name}-{VERSION}/{member_name}")
            body = data.encode()
            entry.size = len(body)
            archive.addfile(entry, io.BytesIO(body))
            if duplicate and member_name == "Cargo.toml":
                archive.addfile(entry, io.BytesIO(body))


class RegistryTests(unittest.TestCase):
    def test_payload_preserves_normalized_metadata(self):
        extra = ('[dependencies.alias]\npackage = "original"\nversion = "1"\n'
                 'default-features = false\nfeatures = ["fast"]\noptional = true\n'
                 '[target.\'cfg(windows)\'.build-dependencies]\nwin = "2"\n')
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "test.crate"
            crate(path, extra=extra)
            data = PREPARE.make_payload(path, "hyperdu", VERSION)
            size = struct.unpack_from("<I", data)[0]
            meta = json.loads(data[4:4 + size])
            self.assertEqual(meta["readme"], "概要")
            dep = meta["deps"][0]
            self.assertEqual((dep["name"], dep["explicit_name_in_toml"]),
                             ("original", "alias"))
            self.assertFalse(dep["default_features"])
            self.assertTrue(dep["optional"])
            self.assertEqual(meta["deps"][1]["target"], "cfg(windows)")
            self.assertEqual(meta["deps"][1]["kind"], "build")
            self.assertEqual(data[8 + size:], path.read_bytes())

    def test_rejects_unreviewed_dependency_sources(self):
        for source in ("path", "git", "registry", "registry-index"):
            with self.subTest(source=source), self.assertRaises(ValueError):
                list(PREPARE.dependency_rows({"dependencies": {
                    "x": {"version": "1", source: "untrusted"}}}))

    def test_rejects_wrong_identity_and_duplicate_manifest(self):
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "test.crate"
            crate(path)
            with self.assertRaises(ValueError):
                PREPARE.make_payload(path, "hyperdu", "0.6.0")
            crate(path, duplicate=True)
            with self.assertRaises(ValueError):
                PREPARE.make_payload(path, "hyperdu", VERSION)

    def test_rejects_readme_outside_archive(self):
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "test.crate"
            crate(path, readme=False, extra='readme = "../secret"\n')
            with self.assertRaises(ValueError):
                PREPARE.make_payload(path, "hyperdu", VERSION)


if __name__ == "__main__":
    unittest.main()
