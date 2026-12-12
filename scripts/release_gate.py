#!/usr/bin/env python3
"""Check a committed live matrix receipt before publishing a tag."""

import argparse
import json
import re
import subprocess
import sys

HARNESSES = ("claude", "codex", "grok", "agy")
TERMINALS = ("herdr", "cmux", "tmux", "plain")
CELLS = tuple(f"{h}/{t}" for h in HARNESSES for t in TERMINALS)
WAKE_CELLS = tuple(f"{h}/wake" for h in HARNESSES)
PASS_REASONS = ("recipient acknowledged", "recipient replied with token")


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def record_path(version, sha):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9.+-]+)?", version):
        raise ValueError("invalid release version")
    return f"release-gate/{version}-{sha[:12]}.json"


def unique_fields(pairs):
    fields = {}
    for key, value in pairs:
        if key in fields:
            raise ValueError("duplicate field in release record")
        fields[key] = value
    return fields


def validate(record, version, sha):
    if record.get("preset", "full") != "full":
        raise ValueError("a diagnostic run cannot gate a release")
    if (type(record["schema"]) is not int or record["schema"] != 1 or record["kind"] != "live"
            or record["commit"] != sha or record["version"] != version):
        raise ValueError("record schema, kind, commit or version does not match")
    if record["host"]["system"] != "Darwin" or not record["host"]["machine"]:
        raise ValueError("the full matrix must run on macOS")
    versions = record["tools"]
    for tool in ("another", "git", *HARNESSES, "herdr", "cmux", "tmux"):
        if not isinstance(versions[tool], str) or not versions[tool].strip():
            raise ValueError(f"missing tool version for {tool}")
    if version not in versions["another"].split():
        raise ValueError("record was made with a different another version than the tag")
    if record.get("dirty_tree") is not False:
        raise ValueError("record was made from a dirty tree")
    cells = record["cells"]
    if not set(CELLS) <= set(cells):
        raise ValueError("record must contain all 16 required cells")
    if set(cells) - set(CELLS) - set(WAKE_CELLS):
        raise ValueError("record has unknown cells")
    for cell in WAKE_CELLS:
        if cell in cells:
            result = cells[cell]
            if result["status"] not in ("pass", "skip"):
                raise ValueError(f"{cell} did not pass or skip")
            if result["status"] == "pass" and result["reason"] not in PASS_REASONS:
                raise ValueError(f"{cell} has no valid pass reason")
    for cell in CELLS:
        result = cells[cell]
        if result["status"] != "pass" or result["reason"] not in PASS_REASONS:
            raise ValueError(f"{cell} has no passing receipt")


def check_tag(tag):
    if not tag.startswith("v"):
        raise ValueError("expected a version tag")
    version = tag[1:]
    record_path(version, "0" * 12)
    tagged = git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}")
    revisions = git("rev-list", "--parents", "-n", "1", tagged).split()
    if len(revisions) != 2:
        raise ValueError("tag must point to a receipt commit with one tested parent")
    tested = revisions[1]
    path = record_path(version, tested)
    if git("diff-tree", "--no-commit-id", "--name-status", "-r", tested, tagged) != f"A\t{path}":
        raise ValueError("tagged commit must only add its release gate record")
    entry = git("ls-tree", tagged, "--", path)
    if not entry.startswith("100644 blob "):
        raise ValueError("release gate record must be a regular JSON file")
    validate(json.loads(git("show", f"{tagged}:{path}"), object_pairs_hook=unique_fields), version, tested)


def check_override(tag, text):
    """An owner override names the tag and a person: `vX.Y.Z by NAME: reason`."""
    m = re.fullmatch(re.escape(tag) + r" by ([A-Za-z0-9_.-]+): ([^\x00-\x1f\x7f]{8,})", (text or "").strip())
    if not m:
        raise ValueError("override must read: <tag> by <owner>: <reason of 8 or more characters>")
    return m.group(1), m.group(2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("--override", default="", help="owner override text; logged, never silent")
    opts = parser.parse_args()
    if opts.override.strip():
        try:
            who, why = check_override(opts.tag, opts.override)
        except ValueError as error:
            sys.exit(f"Release gate rejected: {error}")
        print(f"::warning::Release gate skipped by owner override: {who}: {why}")
        sys.exit(0)
    try:
        check_tag(opts.tag)
    except (ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"Release gate rejected: {error}")
    print("Release gate verified all 16 cells against the tagged source tree.")
