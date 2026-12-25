#!/usr/bin/env python3
# Copyright (c) 2026 Pagos Cube LLC
# SPDX-License-Identifier: Apache-2.0 OR MIT
"""The lock file a core build resolved is the committed one, but for VOS taken from its checkout.

    tools/release/check-resolved-lock.py <host|core> <committed lock> <resolved lock> <VOS url> <VOS rev>

deploy/docker/core.Dockerfile builds against its own VOS checkout (`cargo --config vos-patch.toml`), and
that patch makes cargo rewrite the lock file: the patched packages lose their `source`. So the first
resolution cannot be `--locked`, and without this check cargo would also add or change any other
dependency there, unseen. The image runs this between the resolution and the builds, which are then
`--locked` to the lock checked here.

What may differ, and nothing else:

- each package in PATCHED, which goes from VOS at the pinned commit to no source, and is otherwise the
  same (version, dependencies). All of them, and only them;
- `[[patch.unused]]`, which names the patches the workspace does not use (UNUSED).

If VOS adds a crate or a workspace starts using another one, name it here, in the same change.

Exit codes: 0 the same, 1 a difference, 2 the check could not run.
"""
from __future__ import annotations

import sys
import tomllib
from pathlib import Path

PATCHED = {
    # agents/Cargo.lock
    "host": {
        "vos",
        "vos-agent-sdk",
        "vos-protocol",
        "vos-pvm",
        "vos-pvm-codec",
        "vos-pvm-codec-derive",
        "vos-pvm-compiler",
        "vos-pvm-precompiles",
        "vos-pvm-program",
    },
    # agents/core/Cargo.lock
    "core": {
        "vos",
        "vos-agent-sdk",
        "vos-macros",
        "vos-protocol",
        "vos-pvm-precompiles",
        "vos-pvm-program",
    },
}
UNUSED = {"host": set(), "core": {"vos-pvm", "vos-pvm-compiler"}}


def by_name(lock: dict) -> dict[str, list[dict]]:
    """The lock's packages under their names (a graph can hold several versions of one)."""
    out: dict[str, list[dict]] = {}
    for p in lock.get("package", []):
        out.setdefault(p["name"], []).append(p)
    for versions in out.values():
        versions.sort(key=lambda p: (p["version"], p.get("source", "")))
    return out


def show(packages: list[dict]) -> str:
    return ", ".join(f"{p['version']} from {p.get('source', 'a path')}" for p in packages) or "absent"


def differences(kind: str, committed: dict, resolved: dict, url: str, rev: str) -> list[str]:
    """Every difference between the two lock files that the patch of VOS does not explain."""
    errors = []
    pinned = f"git+{url}?rev={rev}#{rev}"
    before, after = by_name(committed), by_name(resolved)
    for name in sorted(PATCHED[kind]):
        packages = before.get(name, [])
        if [p.get("source") for p in packages] != [pinned]:
            errors.append(f"{name}: the committed lock must hold it once, from {pinned}; it has: {show(packages)}")
        # What the patch does to it.
        before[name] = [{k: v for k, v in p.items() if k != "source"} for p in packages]
    for name in sorted(before.keys() | after.keys()):
        a, b = before.get(name, []), after.get(name, [])
        if a == b:
            continue
        what = f"committed: {show(a)}; resolved: {show(b)}"
        if show(a) == show(b):
            deps = lambda ps: {d for p in ps for d in p.get("dependencies", [])}  # noqa: E731
            what = f"dependencies only committed: {sorted(deps(a) - deps(b))}; only resolved: {sorted(deps(b) - deps(a))}"
            if deps(a) == deps(b):
                what = "the same version, source and dependencies, but another field differs (the checksum?)"
        errors.append(f"{name}: {what}")
    unused = {p["name"] for p in resolved.get("patch", {}).get("unused", [])}
    if unused != UNUSED[kind]:
        errors.append(f"[[patch.unused]]: expected {sorted(UNUSED[kind])}, resolved {sorted(unused)}")
    for key in sorted((committed.keys() | resolved.keys()) - {"package", "patch"}):
        if committed.get(key) != resolved.get(key):
            errors.append(f"{key}: committed {committed.get(key)!r}, resolved {resolved.get(key)!r}")
    if "patch" in committed:
        errors.append("the committed lock holds a [patch] section: it was committed after a patched build")
    return errors


def main(argv: list[str]) -> int:
    if len(argv) != 5 or argv[0] not in PATCHED:
        print("usage: check-resolved-lock.py <host|core> <committed lock> <resolved lock> <VOS url> <VOS rev>", file=sys.stderr)
        return 2
    kind, url, rev = argv[0], argv[3], argv[4]
    try:
        committed, resolved = (tomllib.loads(Path(p).read_text()) for p in argv[1:3])
    except (OSError, tomllib.TOMLDecodeError) as e:
        print(f"check-resolved-lock: {e}", file=sys.stderr)
        return 2
    errors = differences(kind, committed, resolved, url, rev)
    for e in errors:
        print(f"check-resolved-lock: {kind}: {e}", file=sys.stderr)
    if errors:
        print(
            "check-resolved-lock: the build resolved other dependencies than the committed lock file's. "
            "Refresh that file (cargo metadata in its workspace, without the patch) and review the change.",
            file=sys.stderr,
        )
        return 1
    print(f"check-resolved-lock: {kind}: the committed lock, with {len(PATCHED[kind])} VOS packages from the checkout")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
