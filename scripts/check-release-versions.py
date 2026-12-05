"""Reject mixed CLI, crate, PyPI, npm, and Go release versions."""

import json
import os
import re
from pathlib import Path

import tomllib


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    versions = {}
    for manifest in [
        root / "Cargo.toml",
        *sorted((root / "crates").glob("*/Cargo.toml")),
        root / "sdk/python/Cargo.toml",
        root / "sdk/node/Cargo.toml",
    ]:
        with manifest.open("rb") as source:
            package = tomllib.load(source)["package"]
        versions[package["name"]] = package["version"]
    with (root / "sdk/python/pyproject.toml").open("rb") as source:
        versions["pypi:termtrace"] = tomllib.load(source)["project"]["version"]
    node = root / "sdk/node"
    for manifest in [
        node / "package.json",
        *sorted((node / "npm").glob("*/package.json")),
    ]:
        package = json.loads(manifest.read_text())
        versions[f"npm:{package['name']}"] = package["version"]
    go_version = re.search(
        r'^const Version = "([^"]+)"$',
        (root / "sdk/go/version_gen.go").read_text(),
        re.MULTILINE,
    )
    if go_version is None:
        raise SystemExit("sdk/go/version_gen.go does not declare Version")
    versions["go:github.com/zigai/termtrace/sdk/go"] = go_version.group(1)
    expected = versions["termtrace"]
    mismatched = {name: value for name, value in versions.items() if value != expected}
    if mismatched:
        raise SystemExit(f"release versions differ from {expected}: {mismatched}")
    if (
        os.environ.get("GITHUB_REF_TYPE") == "tag"
        and os.environ.get("GITHUB_REF_NAME") != f"v{expected}"
    ):
        raise SystemExit(f"release tag must be v{expected}")


if __name__ == "__main__":
    main()
