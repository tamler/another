#!/usr/bin/env python3
"""Verify a release artifact before extracting and exercising its binary."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path, PurePosixPath


TARGETS = {
    "x86_64-unknown-linux-musl": (".tar.gz", "another"),
    "x86_64-pc-windows-msvc": (".zip", "another.exe"),
    "aarch64-apple-darwin": (".tar.gz", "another"),
    "x86_64-apple-darwin": (".tar.gz", "another"),
    "aarch64-unknown-linux-musl": (".tar.gz", "another"),
}


def fail(message: str) -> None:
    raise SystemExit(f"archive e2e: FAIL: {message}")


def run(binary: Path, home: Path, cwd: Path, *args: str, expected: int = 0) -> str:
    env = os.environ.copy()
    env["HOME"] = str(home.parent)
    env["USERPROFILE"] = str(home.parent)
    env["APPDATA"] = str(home.parent / "AppData" / "Roaming")
    env["XDG_CONFIG_HOME"] = str(home.parent / ".config")
    env["ANOTHER_HOME"] = str(home)
    env.pop("ANOTHER_AGENT", None)
    env.pop("ANOTHER_LOG", None)
    result = subprocess.run(
        [str(binary), *args], cwd=cwd, env=env, text=True, capture_output=True
    )
    output = result.stdout + result.stderr
    if result.returncode != expected:
        fail(f"{args!r}: expected exit {expected}, got {result.returncode}: {output}")
    return output


def verify_sidecar(archive: Path) -> None:
    sidecar = archive.with_name(archive.name + ".sha256")
    try:
        lines = sidecar.read_text(encoding="ascii").splitlines()
    except (OSError, UnicodeError) as exc:
        fail(f"cannot read checksum sidecar {sidecar.name}: {exc}")
    if len(lines) != 1:
        fail("checksum sidecar must contain exactly one line")
    match = re.fullmatch(r"([0-9a-fA-F]{64})  ([^\s]+)", lines[0])
    if not match or match.group(2) != archive.name:
        fail("checksum sidecar must contain the exact archive filename and SHA-256")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if digest.lower() != match.group(1).lower():
        fail("archive SHA-256 does not match its sidecar")
    print("PASS: exact sidecar and SHA-256")


def safe_member(name: str, root: str, filename: str) -> bool:
    path = PurePosixPath(name)
    return (
        not path.is_absolute()
        and ".." not in path.parts
        and len(path.parts) == 2
        and path.parts[0] == root
        and path.parts[1] == filename
    )


def extract_verified(archive: Path, target: str, filename: str, destination: Path) -> Path:
    root = archive.name.removesuffix(".tar.gz").removesuffix(".zip")
    expected = {f"{root}/{item}" for item in (filename, "LICENSE", "NOTICE", "README.md")}
    binary_path = destination / filename

    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as bundle:
            files = set()
            for entry in bundle.infolist():
                if entry.filename == f"{root}/":
                    mode = entry.external_attr >> 16
                    if not entry.is_dir() or stat.S_IFMT(mode) not in (0, stat.S_IFDIR):
                        fail("archive root entry is not a directory")
                    continue
                if not safe_member(entry.filename, root, PurePosixPath(entry.filename).name):
                    fail(f"unsafe archive entry {entry.filename!r}")
                mode = entry.external_attr >> 16
                if stat.S_ISLNK(mode):
                    fail(f"archive contains symbolic link {entry.filename!r}")
                if stat.S_IFMT(mode) not in (0, stat.S_IFREG):
                    fail(f"archive entry is not a regular file: {entry.filename!r}")
                if entry.filename in files:
                    fail(f"archive contains duplicate entry {entry.filename!r}")
                files.add(entry.filename)
            if files != expected:
                fail(f"unexpected archive entries: {sorted(files)}")
            with bundle.open(f"{root}/{filename}") as source, binary_path.open("wb") as sink:
                shutil.copyfileobj(source, sink)
    else:
        with tarfile.open(archive, "r:gz") as bundle:
            files = set()
            for entry in bundle.getmembers():
                if entry.name in (root, f"{root}/") and entry.isdir():
                    continue
                if not safe_member(entry.name, root, PurePosixPath(entry.name).name):
                    fail(f"unsafe archive entry {entry.name!r}")
                if not entry.isfile():
                    fail(f"archive entry is not a regular file: {entry.name!r}")
                if entry.name == f"{root}/{filename}" and not (entry.mode & stat.S_IXUSR):
                    fail("archived binary is missing its owner execute permission")
                if entry.name in files:
                    fail(f"archive contains duplicate entry {entry.name!r}")
                files.add(entry.name)
            if files != expected:
                fail(f"unexpected archive entries: {sorted(files)}")
            source = bundle.extractfile(f"{root}/{filename}")
            if source is None:
                fail("verified archive is missing its binary")
            with source, binary_path.open("wb") as sink:
                shutil.copyfileobj(source, sink)

    if target != "x86_64-pc-windows-msvc":
        binary_path.chmod(binary_path.stat().st_mode | stat.S_IXUSR)
    print("PASS: archive contents; extracted only binary")
    return binary_path


def exercise(binary: Path, home: Path, project: Path, version: str) -> None:
    output = run(binary, home, project, "--version")
    if output.strip() != f"another {version}":
        fail(f"unexpected --version output: {output.strip()!r}")
    print("PASS: packaged binary --version")

    run(binary, home, project, "init")
    run(
        binary,
        home,
        project,
        "agent",
        "register",
        "alice",
        "--program",
        "other",
        "--project",
        str(project),
    )
    run(
        binary,
        home,
        project,
        "agent",
        "register",
        "bob",
        "--program",
        "other",
        "--project",
        str(project),
    )
    sent = json.loads(run(
        binary,
        home,
        project,
        "--json",
        "send",
        "--from",
        "alice",
        "--to",
        "bob",
        "--subject",
        "archive e2e",
        "--body",
        "verified archive",
    ))
    inbox = json.loads(
        run(binary, home, project, "--json", "inbox", "--agent", "bob", "--unread")
    )
    message_id = sent.get("message_id")
    recipient = inbox.get("agent")
    received = any(
        item.get("message_id") == message_id
        and item.get("role") == "to"
        and recipient in item.get("to", [])
        for item in inbox.get("messages", [])
    )
    if not message_id or not recipient or not received:
        fail("bob did not receive the sent message as a direct recipient")
    print("PASS: init, two agents, and mail delivery")

    run(
        binary,
        home,
        project,
        "hold",
        "acquire",
        "--agent",
        "alice",
        "--project",
        str(project),
        "README.md",
    )
    conflict = run(
        binary, home, project, "hold", "check", "--agent", "bob", "README.md", expected=3
    )
    if "alice" not in conflict:
        fail(f"hold conflict did not identify alice: {conflict}")
    run(
        binary,
        home,
        project,
        "hold",
        "release",
        "--agent",
        "alice",
        "--project",
        str(project),
        "README.md",
    )
    clear = run(binary, home, project, "hold", "check", "--agent", "bob", "README.md")
    if "no conflicts" not in clear.lower():
        fail(f"released hold still conflicts: {clear}")
    print("PASS: hold conflict and release")


def main() -> None:
    if len(sys.argv) != 3 or sys.argv[1] not in TARGETS:
        fail("usage: e2e-release-archive.py TARGET DIST_DIR")
    target = sys.argv[1]
    extension, binary_name = TARGETS[target]
    ref = os.environ.get("GITHUB_REF", "")
    version = (
        os.environ.get("GITHUB_REF_NAME", "") if ref.startswith("refs/tags/v") else "dev"
    )
    if ref.startswith("refs/tags/v"):
        version = version.removeprefix("v")
    if not version or "/" in version or "\\" in version:
        fail(f"invalid artifact version {version!r}")
    archive = Path(sys.argv[2]) / f"another-{version}-{target}{extension}"
    if not archive.is_file():
        fail(f"expected artifact is missing: {archive.name}")
    with Path("Cargo.toml").open("rb") as manifest:
        crate_version = tomllib.load(manifest)["workspace"]["package"]["version"]
    verify_sidecar(archive)
    with tempfile.TemporaryDirectory(prefix="another-archive-e2e-") as temp:
        scratch = Path(temp)
        binary = extract_verified(archive, target, binary_name, scratch).resolve()
        home = scratch / "home"
        project = scratch / "project"
        project.mkdir()
        subprocess.run(["git", "init", "--quiet", str(project)], check=True)
        exercise(binary, home, project, crate_version)
    print("PASS: packaged archive consumption")


if __name__ == "__main__":
    main()
