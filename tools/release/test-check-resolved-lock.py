#!/usr/bin/env python3
# Copyright (c) 2026 Pagos Cube LLC
# SPDX-License-Identifier: Apache-2.0 OR MIT
"""Tests of tools/release/check-resolved-lock.py: which lock files a core build may go on with.

    python3 tools/release/test-check-resolved-lock.py

Synthetic lock files, and the committed ones against the names the check lists; no network, no cargo.
"""
from __future__ import annotations

import copy
import importlib.util
import re
import tempfile
import tomllib
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
spec = importlib.util.spec_from_file_location("check_resolved_lock", HERE / "check-resolved-lock.py")
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

URL, REV = "https://example.test/vos.git", "a" * 40
PINNED = f"git+{URL}?rev={REV}#{REV}"
CRATES = "registry+https://github.com/rust-lang/crates.io-index"


def locks(kind: str = "core") -> tuple[dict, dict]:
    """A committed lock, and what cargo makes of it with the patch."""
    vos = [{"name": n, "version": "0.1.0", "dependencies": ["dep"]} for n in sorted(check.PATCHED[kind])]
    others = [
        {"name": "dep", "version": "1.2.3", "source": CRATES, "checksum": "11"},
        {"name": "ours", "version": "0.1.0", "dependencies": ["dep", "vos"]},
    ]
    committed = {"version": 4, "package": others + [{**copy.deepcopy(p), "source": PINNED} for p in vos]}
    resolved = {"version": 4, "package": copy.deepcopy(others) + vos}
    if check.UNUSED[kind]:
        resolved["patch"] = {"unused": [{"name": n, "version": "0.1.0"} for n in sorted(check.UNUSED[kind])]}
    return committed, resolved


def package(lock: dict, name: str) -> dict:
    return next(p for p in lock["package"] if p["name"] == name)


class Compare(unittest.TestCase):
    def setUp(self):
        self.committed, self.resolved = locks()

    def refused(self, *names: str):
        """Refused, with exactly these packages named."""
        errors = check.differences("core", self.committed, self.resolved, URL, REV)
        self.assertEqual({e.split(":")[0] for e in errors}, set(names), errors)

    def test_the_patch_alone_passes(self):
        for kind in check.PATCHED:
            self.assertEqual(check.differences(kind, *locks(kind), URL, REV), [])

    def test_a_dependency_missing_from_the_committed_lock(self):
        self.resolved["package"].append({"name": "new", "version": "4.6.0", "source": CRATES, "checksum": "22"})
        package(self.resolved, "ours")["dependencies"].append("new")
        self.refused("new", "ours")

    def test_a_dependency_with_a_different_version(self):
        package(self.resolved, "dep").update(version="1.2.4", checksum="33")
        self.refused("dep")

    def test_a_second_version_of_a_dependency(self):
        self.resolved["package"].append({"name": "dep", "version": "2.0.0", "source": CRATES, "checksum": "44"})
        self.refused("dep")

    def test_a_dependency_the_build_dropped(self):
        self.resolved["package"].remove(package(self.resolved, "dep"))
        self.refused("dep")

    def test_the_same_version_from_elsewhere_or_with_other_bytes(self):
        package(self.resolved, "dep")["checksum"] = "55"
        self.refused("dep")
        package(self.resolved, "dep").update(checksum="11", source="registry+https://example.test/index")
        self.refused("dep")
        del package(self.resolved, "dep")["source"]
        self.refused("dep")

    def test_a_vos_package_that_changed_otherwise(self):
        package(self.resolved, "vos")["dependencies"].append("ours")
        self.refused("vos")
        package(self.resolved, "vos").update(version="0.2.0", dependencies=["dep"])
        self.refused("vos")

    def test_a_vos_package_the_patch_missed(self):
        package(self.resolved, "vos-protocol")["source"] = PINNED
        self.refused("vos-protocol")

    def test_a_vos_package_nobody_listed(self):
        self.committed["package"].append({"name": "vos-new", "version": "0.1.0", "source": PINNED})
        self.resolved["package"].append({"name": "vos-new", "version": "0.1.0"})
        self.refused("vos-new")

    def test_a_committed_lock_at_another_vos_commit(self):
        other = "b" * 40
        package(self.committed, "vos")["source"] = f"git+{URL}?rev={other}#{other}"
        self.refused("vos")

    def test_a_listed_vos_package_the_workspace_does_not_use(self):
        for lock in (self.committed, self.resolved):
            lock["package"].remove(package(lock, "vos-macros"))
        self.refused("vos-macros")

    def test_the_unused_patches(self):
        self.resolved["patch"]["unused"].append({"name": "vos-protocol", "version": "0.1.0"})
        self.refused("[[patch.unused]]")

    def test_a_lock_committed_after_a_patched_build(self):
        self.committed = copy.deepcopy(self.resolved)
        errors = check.differences("core", self.committed, self.resolved, URL, REV)
        self.assertEqual(len(errors), len(check.PATCHED["core"]) + 1, errors)

    def test_the_format_version(self):
        self.resolved["version"] = 5
        self.refused("version")


class Command(unittest.TestCase):
    def run_it(self, *argv: str) -> int:
        with redirect_stdout(StringIO()), redirect_stderr(StringIO()):
            return check.main(list(argv))

    def test_exit_codes(self):
        with tempfile.TemporaryDirectory() as d:
            a, b = Path(d, "a.lock"), Path(d, "b.lock")
            a.write_text("version = 4\n")
            b.write_text("version = 4\n")
            self.assertEqual(self.run_it("core", str(a), str(b), URL, REV), 1)
            self.assertEqual(self.run_it("core", str(a), str(Path(d, "none")), URL, REV), 2)
            b.write_text("not a lock file")
            self.assertEqual(self.run_it("core", str(a), str(b), URL, REV), 2)
            self.assertEqual(self.run_it("other", str(a), str(b), URL, REV), 2)


class Repository(unittest.TestCase):
    def test_the_committed_locks_hold_the_listed_packages_at_the_images_pin(self):
        """A new VOS pin or crate that the list misses fails here, before an image build."""
        dockerfile = (ROOT / "deploy/docker/core.Dockerfile").read_text()
        url = re.search(r"^ARG VOS_URL=(\S+)$", dockerfile, re.M)[1]
        pins = set(re.findall(r"^ARG VOS_REV=(\S+)$", dockerfile, re.M))
        self.assertEqual(len(pins), 1, pins)
        rev = pins.pop()
        for kind, path in {"host": "agents/Cargo.lock", "core": "agents/core/Cargo.lock"}.items():
            lock = tomllib.loads((ROOT / path).read_text())
            of_vos = {p["name"]: p["source"] for p in lock["package"] if url in p.get("source", "")}
            self.assertEqual(of_vos, {n: f"git+{url}?rev={rev}#{rev}" for n in check.PATCHED[kind]}, path)


if __name__ == "__main__":
    unittest.main()
