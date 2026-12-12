#!/usr/bin/env python3
"""Verify a release artifact before extracting and exercising its binary."""

from __future__ import annotations

import hashlib
import json
import os
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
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


def run(
    binary: Path, home: Path, cwd: Path, *args: str, expected: int = 0,
    join_grant: Path | None = None,
) -> str:
    env = os.environ.copy()
    env["HOME"] = str(home.parent)
    env["USERPROFILE"] = str(home.parent)
    env["APPDATA"] = str(home.parent / "AppData" / "Roaming")
    env["XDG_CONFIG_HOME"] = str(home.parent / ".config")
    env["ANOTHER_HOME"] = str(home)
    env.pop("ANOTHER_AGENT", None)
    env.pop("ANOTHER_LOG", None)
    env.pop("ANOTHER_CREDENTIAL", None)
    env.pop("ANOTHER_JOIN_GRANT_FILE", None)
    if join_grant is not None:
        env["ANOTHER_JOIN_GRANT_FILE"] = str(join_grant)
    result = subprocess.run(
        [str(binary), *args], cwd=cwd, env=env, text=True, capture_output=True
    )
    output = result.stdout + result.stderr
    if result.returncode != expected:
        fail(f"command failed: expected exit {expected}, got {result.returncode}")
    return output


def issue_join_grant(binary: Path, home: Path, cwd: Path, label: str) -> Path:
    """Mint a grant in the archive test home after the owner's terminal confirmation."""
    import pty

    env = os.environ.copy()
    env["HOME"] = str(home.parent)
    env["USERPROFILE"] = str(home.parent)
    env["APPDATA"] = str(home.parent / "AppData" / "Roaming")
    env["XDG_CONFIG_HOME"] = str(home.parent / ".config")
    env["ANOTHER_HOME"] = str(home)
    for key in ("ANOTHER_AGENT", "ANOTHER_LOG", "ANOTHER_CREDENTIAL", "ANOTHER_JOIN_GRANT_FILE"):
        env.pop(key, None)
    keyboard, terminal = pty.openpty()
    try:
        os.write(keyboard, (label + "\n").encode())
        with subprocess.Popen(
            [str(binary), "join", "grant", label, "--owner"], cwd=cwd, env=env,
            stdin=terminal, stderr=terminal, stdout=subprocess.PIPE, text=True,
        ) as child:
            try:
                output, _ = child.communicate(timeout=60)
            except subprocess.TimeoutExpired:
                child.terminate()
                fail("join grant command timed out")
    finally:
        os.close(terminal)
        os.close(keyboard)
    path = Path(output.strip())
    if child.returncode or not path.is_file() or home.resolve() not in path.resolve().parents:
        fail("owner did not issue a private grant in the archive test home")
    return path


def contract_event(
    binary: Path,
    home: Path,
    cwd: Path,
    request_id: str,
    operation: dict[str, object],
    *,
    expected: int = 0,
    join_grant: Path | None = None,
) -> dict[str, object]:
    env = os.environ.copy()
    env["HOME"] = str(home.parent)
    env["USERPROFILE"] = str(home.parent)
    env["APPDATA"] = str(home.parent / "AppData" / "Roaming")
    env["XDG_CONFIG_HOME"] = str(home.parent / ".config")
    env["ANOTHER_HOME"] = str(home)
    env.pop("ANOTHER_AGENT", None)
    env.pop("ANOTHER_LOG", None)
    env.pop("ANOTHER_CREDENTIAL", None)
    env.pop("ANOTHER_JOIN_GRANT_FILE", None)
    if join_grant is not None:
        env["ANOTHER_JOIN_GRANT_FILE"] = str(join_grant)
    envelope = {
        "major": 1,
        "minor": 0,
        "request_id": request_id,
        "required_features": ["leases", "exact_targets"],
        "operation": operation,
    }
    result = subprocess.run(
        [str(binary), "--json", "adapter", "event"],
        cwd=cwd,
        env=env,
        input=json.dumps(envelope),
        text=True,
        capture_output=True,
    )
    if result.returncode != expected:
        fail(f"authenticated contract operation failed: expected exit {expected}, got {result.returncode}")
    if expected:
        return {"error": (result.stdout + result.stderr)}
    try:
        response = json.loads(result.stdout)
    except json.JSONDecodeError:
        fail("authenticated contract operation returned invalid JSON")
    if response.get("request_id") != request_id:
        fail("authenticated contract response did not match its request id")
    return response


def write_test_join_grant(home: Path, name: str) -> Path:
    """Create the private one-use format only inside this archive test home."""
    directory = home / "join-grants"
    directory.mkdir(mode=0o700, exist_ok=True)
    if os.name != "nt":
        directory.chmod(0o700)
    identifier = secrets.token_hex(16)
    secret = secrets.token_hex(32)
    ticket = directory / f"{identifier}.ticket"
    record = directory / identifier
    _write_private(ticket, {"id": identifier, "secret": secret})
    try:
        _write_private(record, {
            "name": name,
            "expires_at": time.time_ns() // 1_000_000 + 600_000,
            "digest": hashlib.sha256(secret.encode()).hexdigest(),
        })
    except OSError:
        ticket.unlink(missing_ok=True)
        raise
    return ticket


def _write_private(path: Path, value: dict[str, object]) -> None:
    descriptor = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as output:
        json.dump(value, output)
        output.flush()
        os.fsync(output.fileno())


def register_actor(binary: Path, home: Path, project: Path, label: str) -> dict[str, object]:
    enrollment = json.loads(run(binary, home, project, "--json", "adapter", "enroll"))
    grant_path = Path(enrollment["private_grant_path"])
    if enrollment.get("contract") != "another.agent/1" or not grant_path.is_file():
        fail("private actor enrollment did not produce its local grant")
    grant = json.loads(grant_path.read_text(encoding="utf-8"))
    # Windows hosted runners lack a Unix PTY. The fixture owns this fresh home.
    join_grant = (write_test_join_grant(home, label) if os.name == "nt"
                  else issue_join_grant(binary, home, project, label))
    response = contract_event(
        binary,
        home,
        project,
        f"register-{label}-{secrets.token_hex(8)}",
        {
            "operation": "register",
            "participant": grant,
            "native_key": f"archive-e2e:{label}",
            "label": label,
            "parent": None,
        },
        join_grant=join_grant,
    )
    actor = response["result"]
    if not isinstance(actor, dict) or not isinstance(actor.get("proof"), dict):
        fail("private actor registration returned no actor capability")
    return actor


def actor_event(
    binary: Path,
    home: Path,
    project: Path,
    actor: dict[str, object],
    operation: dict[str, object],
    request_prefix: str,
) -> dict[str, object]:
    response = contract_event(
        binary,
        home,
        project,
        f"{request_prefix}-{secrets.token_hex(8)}",
        {"actor": actor["proof"], **operation},
    )
    result = response.get("result")
    if not isinstance(result, dict):
        fail("authenticated contract response has no typed result")
    return result


def edit_begin(
    binary: Path, home: Path, project: Path, actor: dict[str, object], path: Path, label: str
) -> dict[str, object]:
    return actor_event(
        binary,
        home,
        project,
        actor,
        {"operation": "edit_begin", "targets": [str(path)], "ttl_seconds": 300},
        f"{label}-edit-begin",
    )


def edit_complete(
    binary: Path,
    home: Path,
    project: Path,
    actor: dict[str, object],
    receipt: dict[str, object],
    label: str,
) -> None:
    actor_event(
        binary,
        home,
        project,
        actor,
        {
            "operation": "edit_complete",
            "call_id": receipt["call_id"],
            "outcome": "success",
        },
        f"{label}-edit-complete",
    )


def release_target(
    binary: Path,
    home: Path,
    project: Path,
    actor: dict[str, object],
    receipt: dict[str, object],
    label: str,
) -> None:
    targets = receipt.get("targets")
    if not isinstance(targets, list) or len(targets) != 1 or not isinstance(targets[0], dict):
        fail("edit admission returned no unique target lease")
    lease = targets[0]
    actor_event(
        binary,
        home,
        project,
        actor,
        {"operation": "release", "lease": {"lease_id": lease["lease_id"], "generation": lease["generation"]}},
        f"{label}-release",
    )


def assert_conflict(
    binary: Path,
    home: Path,
    project: Path,
    actor: dict[str, object],
    holder_id: str,
    path: Path,
    label: str,
) -> None:
    receipt = contract_event(
        binary,
        home,
        project,
        f"{label}-conflict-{secrets.token_hex(8)}",
        {
            "operation": "edit_begin",
            "actor": actor["proof"],
            "targets": [str(path)],
            "ttl_seconds": 300,
        },
        expected=3,
    )
    if f"subject held by actor {holder_id} " not in receipt.get("error", ""):
        fail(f"{label} did not receive the expected held-subject conflict")


def verify_sidecar(archive: Path) -> str:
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
    return digest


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
    demo = "try-another.mjs"
    feedback = "tester-feedback.mjs"
    expected = {
        f"{root}/{item}"
        for item in (filename, "LICENSE", "NOTICE", "README.md", "START-HERE.md", demo, feedback)
    }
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
            for name in (filename, demo, feedback):
                with bundle.open(f"{root}/{name}") as source, (destination / name).open("wb") as sink:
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
            for name in (filename, demo, feedback):
                source = bundle.extractfile(f"{root}/{name}")
                if source is None:
                    fail(f"verified archive is missing {name}")
                with source, (destination / name).open("wb") as sink:
                    shutil.copyfileobj(source, sink)

    if target != "x86_64-pc-windows-msvc":
        binary_path.chmod(binary_path.stat().st_mode | stat.S_IXUSR)
    print("PASS: archive contents; extracted binary and tester scripts")
    return binary_path


def use_contract_mail() -> bool:
    """Windows has no joined-credential agent CLI (join needs Unix owner-only files), so
    its mail check uses the cross-platform actor contract. Set
    ANOTHER_ARCHIVE_E2E_CONTRACT_MAIL=1 to force that branch on Unix (test hook)."""
    return os.name == "nt" or os.environ.get("ANOTHER_ARCHIVE_E2E_CONTRACT_MAIL") == "1"


def contract_mail(binary: Path, home: Path, project: Path) -> tuple[dict[str, object], dict[str, object]]:
    alice = register_actor(binary, home, project, "alice")
    bob = register_actor(binary, home, project, "bob")
    alice_name = alice["actor"]["name"]
    bob_name = bob["actor"]["name"]

    def compat(actor: dict[str, object], prefix: str, action: dict[str, object]) -> dict[str, object]:
        result = actor_event(binary, home, project, actor, {"operation": "compatibility", "action": action}, prefix)
        projection = result.get("projection", {})
        return projection if isinstance(projection, dict) else {}

    def inbox(actor: dict[str, object], prefix: str) -> dict[str, object]:
        return actor_event(binary, home, project, actor, {"operation": "inbox"}, prefix)

    sent = compat(alice, "alice-send", {
        "action": "send", "to": [bob_name], "subject": "archive e2e",
        "body": "verified archive", "create_request": False, "due_in_seconds": None,
    })
    message_id = sent.get("message_id")
    if not message_id:
        fail("authenticated send returned no message id")
    got = inbox(bob, "bob-inbox").get("message")
    if not isinstance(got, dict) or got.get("message_id") != message_id or got.get("from") != alice_name:
        fail("bob did not receive the sent message")
    if inbox(alice, "alice-inbox").get("message"):
        fail("alice's inbox holds mail she was not sent")
    reply = compat(bob, "bob-reply", {"action": "reply", "message_id": message_id, "body": "verified reply"})
    reply_id = reply.get("message_id")
    if not reply_id or reply.get("reply_to") != message_id or reply.get("to") != [alice_name]:
        fail("authenticated reply did not reach the sender")
    ack = compat(bob, "bob-ack", {"action": "acknowledge", "message_id": message_id})
    if message_id not in ack.get("updated", []):
        fail("bob's acknowledgement was not recorded")
    if inbox(bob, "bob-inbox-after").get("message"):
        fail("acknowledged mail is still unread")
    back = inbox(alice, "alice-inbox-after").get("message")
    if not isinstance(back, dict) or back.get("message_id") != reply_id:
        fail("alice did not receive the reply")
    print("PASS: init, registered actors, and authenticated send, inbox, reply and ack (contract)")
    return alice, bob


def agent_cli_mail(binary: Path, home: Path, project: Path) -> None:
    # Mail goes through the agent CLI with a joined credential (Unix only).
    joined = {}
    for label in ("alice", "bob"):
        join_grant = issue_join_grant(binary, home, project, label)
        info = json.loads(run(
            binary, home, project, "--json", "join", "--name", label,
            join_grant=join_grant,
        ))
        credential = info.get("credential_path")
        if not credential or not Path(credential).is_file() or not info["actor"]["name"].startswith(label + "@"):
            fail(f"join did not return a credential for {label}")
        joined[label] = (info["actor"]["name"], credential)
    alice_name, alice_cred = joined["alice"]
    bob_name, bob_cred = joined["bob"]

    def agent(credential: str, *args: str) -> dict[str, object]:
        return json.loads(run(binary, home, project, "--json", "--credential", credential, *args))

    sent = agent(alice_cred, "send", bob_name, "archive e2e", "verified archive")
    message_id = sent.get("message_id")
    if not message_id or sent.get("from") != alice_name or sent.get("to") != [bob_name]:
        fail("authenticated send did not name its sender and recipient")
    inbox = agent(bob_cred, "inbox", "--unread")
    if not any(
        item.get("id") == message_id and item.get("from") == alice_name
        for item in inbox.get("messages", [])
    ):
        fail("bob did not receive the sent message")
    if agent(alice_cred, "inbox", "--unread").get("messages"):
        fail("alice's inbox holds mail she was not sent")
    reply = agent(bob_cred, "reply", str(message_id), "verified reply")
    if reply.get("reply_to") != message_id or reply.get("to") != [alice_name]:
        fail("authenticated reply did not reach the sender")
    if message_id not in agent(bob_cred, "ack", str(message_id)).get("updated", []):
        fail("bob's acknowledgement was not recorded")
    if agent(bob_cred, "inbox", "--unread").get("messages"):
        fail("acknowledged mail is still unread")
    back = agent(alice_cred, "inbox", "--unread")
    if not any(i.get("id") == reply.get("message_id") for i in back.get("messages", [])):
        fail("alice did not receive the reply")
    print("PASS: init, joined actors, and authenticated send, inbox, reply and ack")


def exercise(binary: Path, home: Path, project: Path, version: str) -> None:
    output = run(binary, home, project, "--version")
    if output.strip() != f"another {version}":
        fail(f"unexpected --version output: {output.strip()!r}")
    print("PASS: packaged binary --version")

    run(binary, home, project, "init")
    if use_contract_mail():
        alice, bob = contract_mail(binary, home, project)
    else:
        agent_cli_mail(binary, home, project)
        alice = register_actor(binary, home, project, "alice")
        bob = register_actor(binary, home, project, "bob")

    target = project / "shared.txt"
    target.write_text("baseline\n", encoding="utf-8")
    alice_admission = edit_begin(binary, home, project, alice, target, "alice")
    if len(alice_admission.get("targets", [])) != 1:
        fail("Alice did not receive exact-target edit admission")
    assert_conflict(binary, home, project, bob, alice["actor"]["actor_id"], target, "bob")
    target.write_text("alice wrote after admission\n", encoding="utf-8")
    edit_complete(binary, home, project, alice, alice_admission, "alice")
    release_target(binary, home, project, alice, alice_admission, "alice")

    bob_admission = edit_begin(binary, home, project, bob, target, "bob")
    target.write_text("bob wrote after admission\n", encoding="utf-8")
    edit_complete(binary, home, project, bob, bob_admission, "bob")
    if target.read_text(encoding="utf-8") != "bob wrote after admission\n":
        fail("file contents did not reflect Bob's post-admission write")
    assert_conflict(binary, home, project, alice, bob["actor"]["actor_id"], target, "alice-reciprocal")
    release_target(binary, home, project, bob, bob_admission, "bob")
    actor_event(binary, home, project, alice, {"operation": "session_end"}, "alice-session-end")
    actor_event(binary, home, project, bob, {"operation": "session_end"}, "bob-session-end")
    print("PASS: exact edit admission, reciprocal conflict, file writes, and release")


def main() -> None:
    if len(sys.argv) != 3 or sys.argv[1] not in TARGETS:
        fail("usage: e2e-release-archive.py TARGET DIST_DIR")
    target = sys.argv[1]
    extension, binary_name = TARGETS[target]
    with Path("Cargo.toml").open("rb") as manifest:
        crate_version = tomllib.load(manifest)["workspace"]["package"]["version"]
    archive = Path(sys.argv[2]) / f"another-{crate_version}-{target}{extension}"
    if not archive.is_file():
        fail(f"expected artifact is missing: {archive.name}")
    digest = verify_sidecar(archive)
    with tempfile.TemporaryDirectory(prefix="another-archive-e2e-") as temp:
        scratch = Path(temp)
        binary = extract_verified(archive, target, binary_name, scratch).resolve()
        home = scratch / "home"
        project = scratch / "project"
        project.mkdir()
        subprocess.run(["git", "init", "--quiet", str(project)], check=True)
        exercise(binary, home, project, crate_version)
        demo = scratch / "try-another.mjs"
        trial_temp = scratch / "temporary tester files"
        trial_temp.mkdir()
        env = dict(os.environ, TMPDIR=str(trial_temp), TMP=str(trial_temp), TEMP=str(trial_temp))
        command = ["node", str(demo)]
        success = "Handoff verified. Both agents received the expected message."
        result = subprocess.run(command, cwd=project, env=env, capture_output=True, text=True, timeout=60)
        if result.returncode or success not in result.stdout.splitlines():
            fail(f"packaged tester handoff failed: {result.stderr.strip()} {result.stdout.strip()}")
        if any(trial_temp.iterdir()):
            fail("tester handoff left temporary data after a successful run")
        feedback = [
            "node", str(scratch / "tester-feedback.mjs"), "--no-prompt", "--run",
            "--stuck", f"nowhere, files under {project}",
        ]
        result = subprocess.run(feedback, cwd=project, env=env, capture_output=True, text=True, timeout=120)
        report = result.stdout
        if (
            result.returncode
            or f"- Another: another {crate_version}\n" not in report
            or "- try-another result: verified reply seen, exit 0 (run by this report)\n" not in report
            or not re.search(r"^- Executable SHA-256: [0-9a-f]{64}$", report, re.MULTILINE)
            or "Nothing was sent." not in result.stderr
        ):
            fail(f"packaged feedback report is incomplete: {result.stderr.strip()} {report.strip()}")
        if str(scratch) in report or str(project) in report or str(trial_temp) in report:
            fail("packaged feedback report kept a local path")
        if any(trial_temp.iterdir()):
            fail("feedback report run left temporary data")
        print("PASS: packaged feedback report with a real tester handoff and redacted paths")
        binary.unlink()
        result = subprocess.run(command, cwd=project, env=env, capture_output=True, text=True, timeout=60)
        if result.returncode != 1 or success in result.stdout or not result.stderr.strip():
            fail("tester handoff did not report a clean failure without its packaged binary")
        if any(trial_temp.iterdir()):
            fail("tester handoff left temporary data after an unsuccessful run")
        print("PASS: tester handoff and missing-binary failure")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with Path(summary).open("a", encoding="utf-8") as output:
            output.write(f"Verified archive SHA-256\n\n```text\n{digest}  {archive.name}\n```\n")
    print("PASS: packaged archive consumption")


if __name__ == "__main__":
    main()
