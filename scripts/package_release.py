#!/usr/bin/env python3
"""Package a built offload-mcp or a pinned source snapshot for GitHub Releases.

The default binary profile is cp. This does not publish to crates.io or qualify
optional engines. Every archive records its source and carries the scope report.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGETS = ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin")
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\Z")


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def add_bytes(archive, name, data, timestamp, mode=0o644):
    member = tarfile.TarInfo(name)
    member.size = len(data)
    member.mode = mode
    member.mtime = timestamp
    archive.addfile(member, io.BytesIO(data))


def scope_report(directory):
    baseline = subprocess.run(
        ["git", "describe", "--tags", "--match", "v[0-9]*", "--abbrev=0", "HEAD^"],
        cwd=ROOT, capture_output=True, text=True, check=False,
    )
    command = ["python3", "-B", str(ROOT / "scripts/release_scope.py")]
    baseline_ref = None
    if baseline.returncode == 0:
        baseline_ref = baseline.stdout.strip()
        previous = subprocess.check_output(
            ["git", "show", f"{baseline_ref}:docs/requirements.json"], cwd=ROOT
        )
        path = directory / "prior-requirements.json"
        path.write_bytes(previous)
        command.extend(["--baseline", str(path)])
    path = directory / "release-scope.txt"
    subprocess.run(command + ["--output", str(path)], cwd=ROOT, check=True)
    return path.read_bytes(), baseline_ref


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--source", action="store_true")
    mode.add_argument("--binary", type=Path)
    parser.add_argument("--target", choices=TARGETS)
    parser.add_argument("--version", help="Defaults to the pushed tag or a commit-specific development version")
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    args = parser.parse_args()
    if bool(args.binary) != bool(args.target):
        parser.error("--binary and --target must be supplied together")
    if args.binary and not args.binary.is_file():
        parser.error(f"binary not found: {args.binary}")
    subprocess.run(["git", "diff", "--exit-code", "--quiet", "HEAD", "--"], cwd=ROOT, check=True)
    package = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]
    commit = git("rev-parse", "HEAD")
    timestamp = int(git("show", "-s", "--format=%ct", "HEAD"))
    version = args.version
    if version is None and os.environ.get("GITHUB_REF_TYPE") == "tag":
        tag = os.environ["GITHUB_REF_NAME"]
        if not tag.startswith("v"):
            parser.error("release tags must begin with v")
        version = tag[1:]
    if version is None:
        version = f"{package['version']}-dev.{os.environ.get('GITHUB_RUN_NUMBER', '0')}.g{commit[:12]}"
    if not VERSION.fullmatch(version) or version.split("-")[0].split("+")[0] != package["version"]:
        parser.error("release version must match Cargo.toml's package version, optionally with a prerelease suffix")
    name = f"compute-offload-{version}-{'source' if args.source else args.target}"
    args.output.mkdir(parents=True, exist_ok=True)
    archive_path = args.output / f"{name}.tar.gz"
    manifest_path = args.output / f"{name}.manifest.json"
    checksum_path = args.output / f"{name}.sha256"
    for destination in (archive_path, manifest_path, checksum_path):
        if destination.exists():
            parser.error(f"refusing to replace existing release asset: {destination}")
    repository = os.environ.get("GITHUB_REPOSITORY", "Theoremrs/compute-offload")
    run_id = os.environ.get("GITHUB_RUN_ID")
    manifest = {
        "schemaVersion": 1,
        "package": package["name"],
        "packageVersion": package["version"],
        "releaseVersion": version,
        "kind": "source" if args.source else "binary",
        "repository": f"https://github.com/{repository}",
        "sourceCommit": commit,
        "sourceTree": git("rev-parse", "HEAD^{tree}"),
        "cargoLockSha256": digest(ROOT / "Cargo.lock"),
        "target": args.target,
        "profile": None if args.source else "release",
        "features": None if args.source else ["cp"],
        "rustc": None if args.source else subprocess.check_output(["rustc", "-vV"], text=True).strip(),
        "workflowRun": f"https://github.com/{repository}/actions/runs/{run_id}" if run_id else None,
        "scopeBaseline": None,
        "binary": None,
        "limitations": [
            "Binary assets use the default cp feature; aries, relational, and query-rewrite are not enabled.",
            "External semantic workers and solver runtimes are not bundled.",
            "Source archives retain pinned Git dependencies and require network access to build.",
            "This is a development distribution, not a crates.io publication or full architecture qualification.",
        ],
    }
    with tempfile.TemporaryDirectory(prefix="compute-offload-release-") as temporary:
        scratch = Path(temporary)
        report, baseline = scope_report(scratch)
        manifest["scopeBaseline"] = baseline
        if args.binary:
            manifest["binary"] = {
                "file": "offload-mcp",
                "sha256": digest(args.binary),
                "sizeBytes": args.binary.stat().st_size,
            }
        metadata = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
        tar_path = scratch / "release.tar"
        if args.source:
            subprocess.run(
                ["git", "archive", "--format=tar", f"--prefix={name}/", f"--output={tar_path}", commit],
                cwd=ROOT, check=True,
            )
        with tarfile.open(tar_path, "a" if args.source else "w") as archive:
            if args.binary:
                add_bytes(archive, f"{name}/offload-mcp", args.binary.read_bytes(), timestamp, 0o755)
                for filename in ("README.md", "LICENSE-APACHE", "LICENSE-MIT"):
                    add_bytes(archive, f"{name}/{filename}", (ROOT / filename).read_bytes(), timestamp)
                add_bytes(archive, f"{name}/requirements.json", (ROOT / "docs/requirements.json").read_bytes(), timestamp)
            add_bytes(archive, f"{name}/release-manifest.json", metadata, timestamp)
            add_bytes(archive, f"{name}/release-scope.txt", report, timestamp)
        with archive_path.open("wb") as destination:
            with gzip.GzipFile(fileobj=destination, mode="wb", filename="", mtime=0) as compressed:
                with tar_path.open("rb") as source:
                    shutil.copyfileobj(source, compressed)
        manifest_path.write_bytes(metadata)
        checksum_path.write_text(
            "".join(f"{digest(path)}  {path.name}\n" for path in (archive_path, manifest_path))
        )
    print(json.dumps({"archive": str(archive_path), "manifest": str(manifest_path), "checksums": str(checksum_path)}))


if __name__ == "__main__":
    main()
