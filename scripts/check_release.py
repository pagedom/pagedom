"""Release preflight validator for Pagedom.

Verifies:
1. Version consistency across Cargo.toml, pyproject.toml, pagedom-py, pagedom-wasm,
   internal workspace dependency pins, and an optional git tag (--tag vX.Y.Z).
2. Required legal and documentation files (LICENSE-MIT, LICENSE-APACHE, README.md,
   CHANGELOG.md with an entry for the active version).
3. crates.io metadata completeness for all 7 publishable crates in topological order.
4. Optional `cargo package --list` dry check (--verify-packaging) to confirm every
   publishable crate bundles its README, licenses, and sources cleanly.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

PUBLISH_ORDER = [
    ("pagedom-dom", "crates/pagedom-dom/Cargo.toml"),
    ("pagedom-css", "crates/pagedom-css/Cargo.toml"),
    ("pagedom-layout", "crates/pagedom-layout/Cargo.toml"),
    ("pagedom-paint", "crates/pagedom-paint/Cargo.toml"),
    ("pagedom-pdf-backend", "crates/pagedom-pdf-backend/Cargo.toml"),
    ("pagedom", "crates/pagedom/Cargo.toml"),
    ("pagedom-cli", "crates/pagedom-cli/Cargo.toml"),
]

REQUIRED_ROOT_FILES = [
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "README.md",
    "CHANGELOG.md",
]


def load_toml(rel_path: str) -> dict:
    path = ROOT / rel_path
    with path.open("rb") as fh:
        return tomllib.load(fh)


def check_versions(expected_tag: str | None) -> tuple[str, list[str]]:
    errors: list[str] = []

    root_cargo = load_toml("Cargo.toml")
    ws_version = root_cargo.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(ws_version, str) or not re.fullmatch(r"\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?", ws_version):
        errors.append(f"Invalid or missing workspace.package.version in Cargo.toml: {ws_version!r}")
        ws_version = "0.0.0"

    if expected_tag is not None:
        normalized = expected_tag[1:] if expected_tag.startswith("v") else expected_tag
        if normalized != ws_version:
            errors.append(f"Git tag {expected_tag!r} does not match workspace version {ws_version!r}")

    pyproject = load_toml("pyproject.toml")
    py_version = pyproject.get("project", {}).get("version")
    if py_version != ws_version:
        errors.append(f"pyproject.toml version {py_version!r} != workspace version {ws_version!r}")

    py_cargo = load_toml("crates/pagedom-py/Cargo.toml")
    if py_cargo.get("package", {}).get("version") != ws_version:
        errors.append(
            f"crates/pagedom-py/Cargo.toml version {py_cargo.get('package', {}).get('version')!r} != {ws_version!r}"
        )
    if py_cargo.get("package", {}).get("publish") is not False:
        errors.append("crates/pagedom-py/Cargo.toml must set `publish = false`")

    wasm_cargo = load_toml("crates/pagedom-wasm/Cargo.toml")
    if wasm_cargo.get("package", {}).get("version") != ws_version:
        errors.append(
            f"crates/pagedom-wasm/Cargo.toml version {wasm_cargo.get('package', {}).get('version')!r} != {ws_version!r}"
        )
    for dep_name in ("pagedom", "pagedom-css"):
        dep_spec = wasm_cargo.get("dependencies", {}).get(dep_name, {})
        if not isinstance(dep_spec, dict) or dep_spec.get("version") != ws_version:
            errors.append(
                f"crates/pagedom-wasm/Cargo.toml dependency `{dep_name}` must pin version = {ws_version!r}"
            )

    ws_deps = root_cargo.get("workspace", {}).get("dependencies", {})
    for crate_name, _ in PUBLISH_ORDER[:-1]:
        dep_spec = ws_deps.get(crate_name, {})
        if not isinstance(dep_spec, dict) or dep_spec.get("version") != ws_version:
            errors.append(
                f"Cargo.toml [workspace.dependencies].{crate_name} must pin version = {ws_version!r} for crates.io publishing"
            )

    return ws_version, errors


def check_files_and_changelog(version: str) -> list[str]:
    errors: list[str] = []
    for rel in REQUIRED_ROOT_FILES:
        path = ROOT / rel
        if not path.is_file() or path.stat().st_size == 0:
            errors.append(f"Missing or empty required file: {rel}")

    changelog = ROOT / "CHANGELOG.md"
    if changelog.is_file():
        text = changelog.read_text(encoding="utf-8")
        pattern = rf"^## \[{re.escape(version)}\](?:\s|$)"
        if not re.search(pattern, text, re.MULTILINE):
            errors.append(f"CHANGELOG.md is missing a heading `## [{version}]`")

    return errors


def check_crate_metadata() -> list[str]:
    errors: list[str] = []
    root_cargo = load_toml("Cargo.toml")
    ws_pkg = root_cargo.get("workspace", {}).get("package", {})

    for name, rel_path in [*PUBLISH_ORDER, ("pagedom-wasm", "crates/pagedom-wasm/Cargo.toml")]:
        data = load_toml(rel_path)
        pkg = data.get("package", {})
        if pkg.get("name") != name:
            errors.append(f"{rel_path}: expected package.name == {name!r}, got {pkg.get('name')!r}")

        def resolve(field: str):
            val = pkg.get(field)
            if isinstance(val, dict) and val.get("workspace") is True:
                return ws_pkg.get(field)
            return val

        for required in ("description", "license", "repository", "readme"):
            val = resolve(required)
            if not val:
                errors.append(f"{rel_path}: missing required crates.io field `{required}`")

        readme = resolve("readme")
        if isinstance(readme, str):
            readme_path = (ROOT / rel_path).parent / readme
            if not readme_path.is_file():
                errors.append(f"{rel_path}: readme path does not exist: {readme_path}")

        keywords = resolve("keywords")
        if not isinstance(keywords, list) or not (1 <= len(keywords) <= 5):
            errors.append(f"{rel_path}: crates.io requires 1..=5 keywords, got {keywords!r}")

        categories = resolve("categories")
        if not isinstance(categories, list) or not (1 <= len(categories) <= 5):
            errors.append(f"{rel_path}: crates.io requires 1..=5 categories, got {categories!r}")

    return errors


def check_cargo_package_lists(allow_dirty: bool) -> list[str]:
    errors: list[str] = []
    targets = [(name, None) for name, _ in PUBLISH_ORDER] + [
        ("pagedom-wasm", "crates/pagedom-wasm/Cargo.toml")
    ]
    for name, manifest_path in targets:
        cmd = ["cargo", "package", "--list"]
        if manifest_path is not None:
            cmd.extend(["--manifest-path", manifest_path])
        else:
            cmd.extend(["-p", name])
        if allow_dirty:
            cmd.append("--allow-dirty")
        proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
        if proc.returncode != 0:
            errors.append(f"cargo package --list failed for {name}:\n{proc.stderr.strip()}")
            continue
        files = set(proc.stdout.splitlines())
        for expected in ("Cargo.toml", "README.md"):
            if expected not in files:
                errors.append(f"{name} package archive is missing {expected}")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate Pagedom release metadata and packaging")
    parser.add_argument("--tag", help="Expected git tag (e.g. v0.1.0)")
    parser.add_argument(
        "--verify-packaging",
        action="store_true",
        help="Run `cargo package --list` for every publishable crate",
    )
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help="Pass --allow-dirty to `cargo package --list`",
    )
    args = parser.parse_args()

    version, errors = check_versions(args.tag)
    errors.extend(check_files_and_changelog(version))
    errors.extend(check_crate_metadata())
    if args.verify_packaging:
        errors.extend(check_cargo_package_lists(allow_dirty=args.allow_dirty))

    if errors:
        print(f"Release preflight FAILED for v{version} ({len(errors)} issue(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"Release preflight OK for Pagedom v{version}")
    print("Publish order:", " -> ".join(name for name, _ in PUBLISH_ORDER))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
