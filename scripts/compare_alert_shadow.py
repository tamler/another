#!/usr/bin/env python3
"""Compare Another's shadow-delivered alerts with a watcher event list.

The watcher file is JSON Lines: one compact JSON object per line. Blank lines and
lines starting with # are ignored. Each watcher row must include `node` and `event`.
Rows may also include `lane`, `pr`, `head_sha`, `status`, `ts`, and `identity`.

Receiver input comes from one or more SQLite files created by scripts/alert_shadow_receiver.py.
Optional sender-side alerts databases add backlog and drained-outbox checks.
"""
from __future__ import annotations

import argparse
import json
import sqlite3
from collections import Counter, defaultdict
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

BACKLOG_QUERY = "SELECT COUNT(*), MIN(created_at) FROM outbox WHERE state = 'pending'"


@dataclass(frozen=True)
class EventRule:
    canonical_event: str
    required_fields: tuple[str, ...]
    actionable_statuses: frozenset[str] | None = None


@dataclass(frozen=True)
class NormalizedEvent:
    node: str
    event: str
    identity: str
    status: str | None
    ts: str | None
    origin: str
    raw: dict[str, Any]


PARITY_RULES: dict[str, EventRule] = {
    "lane.done": EventRule("lane.done", ("lane",)),
    "lane.blocked": EventRule("lane.blocked", ("lane",)),
    "lane.needs_input": EventRule("lane.needs_input", ("lane",)),
    "review.verdict": EventRule("review.verdict", ("pr", "head_sha", "status")),
    "pr.ci_changed": EventRule("pr.ci_changed", ("pr", "head_sha", "status")),
    "pr.mergeable": EventRule(
        "pr.mergeable",
        ("pr", "head_sha", "status"),
        actionable_statuses=frozenset({"merged"}),
    ),
}

WATCHER_ALIASES = {
    "pr.ci_change": "pr.ci_changed",
    "pr.merged": "pr.mergeable",
}

ROUTINE_STATUSES = {
    "cleared",
    "ended",
    "gone",
    "handoff",
    "progress",
    "rejected",
    "released",
}


class CompareError(RuntimeError):
    pass


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--receiver-db",
        action="append",
        default=[],
        type=Path,
        help="receiver SQLite file written by alert_shadow_receiver.py; repeat for more than one node",
    )
    parser.add_argument(
        "--watcher",
        required=True,
        type=Path,
        help="watcher JSONL file with one page event per line",
    )
    parser.add_argument(
        "--alerts-db",
        action="append",
        default=[],
        metavar="NODE=PATH",
        help="sender-side alerts.db, or a home directory that contains alerts/alerts.db",
    )
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    return parser


def parse_json_line(path: Path, line_number: int, line: str) -> dict[str, Any]:
    try:
        value = json.loads(line)
    except json.JSONDecodeError as exc:
        raise CompareError(f"{path}:{line_number}: invalid JSON: {exc.msg}") from exc
    if not isinstance(value, dict):
        raise CompareError(f"{path}:{line_number}: each row must be a JSON object")
    return value


def load_watcher_events(path: Path) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    actionable: list[dict[str, Any]] = []
    routine: list[dict[str, Any]] = []
    for line_number, raw_line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        row = parse_json_line(path, line_number, line)
        if "node" not in row or not isinstance(row["node"], str) or not row["node"]:
            raise CompareError(f"{path}:{line_number}: watcher row needs a non-empty node")
        event = row.get("event")
        if not isinstance(event, str) or not event:
            raise CompareError(f"{path}:{line_number}: watcher row needs a non-empty event")
        aliased = WATCHER_ALIASES.get(event, event)
        row["event"] = aliased
        if aliased == "watcher.overflow":
            continue
        normalized = normalize_event(row, origin="watcher")
        if normalized is None:
            routine.append({
                "node": row["node"],
                "event": row["event"],
                "status": row.get("status"),
                "origin": "watcher",
                "reason": classify_reason(row),
            })
            continue
        actionable.append(to_report_event(normalized))
    return actionable, routine


def load_receiver_events(paths: list[Path]) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    actionable: list[dict[str, Any]] = []
    routine: list[dict[str, Any]] = []
    for path in paths:
        conn = sqlite3.connect(path)
        try:
            rows = conn.execute(
                "SELECT node, received_at, body_json FROM received ORDER BY seq"
            ).fetchall()
        except sqlite3.DatabaseError as exc:
            raise CompareError(f"{path}: cannot read receiver database: {exc}") from exc
        finally:
            conn.close()
        for node, received_at, body_json in rows:
            payload = parse_json_line(path, 0, body_json)
            payload.setdefault("node", node)
            payload.setdefault("received_at", received_at)
            normalized = normalize_event(payload, origin="another")
            if normalized is None:
                routine.append({
                    "node": payload.get("node"),
                    "event": payload.get("event"),
                    "status": payload.get("status"),
                    "origin": "another",
                    "reason": classify_reason(payload),
                    "event_id": payload.get("event_id"),
                })
                continue
            actionable.append(to_report_event(normalized))
    return actionable, routine


def normalize_event(payload: dict[str, Any], origin: str) -> NormalizedEvent | None:
    node = required_field(payload, "node")
    event = required_field(payload, "event")
    rule = PARITY_RULES.get(event)
    if rule is None:
        return None
    status = text_field(payload, "status")
    if rule.actionable_statuses is not None and status not in rule.actionable_statuses:
        return None
    if status in ROUTINE_STATUSES:
        return None
    identity = text_field(payload, "identity") or build_identity(payload, rule)
    ts = text_field(payload, "ts") or text_field(payload, "received_at")
    return NormalizedEvent(
        node=node,
        event=rule.canonical_event,
        identity=identity,
        status=status,
        ts=ts,
        origin=origin,
        raw=dict(payload),
    )


def classify_reason(payload: dict[str, Any]) -> str:
    event = payload.get("event")
    status = payload.get("status")
    if event == "queue.done" and status == "rejected":
        return "rejected queue closure"
    if isinstance(status, str) and status in ROUTINE_STATUSES:
        return f"recovery or routine status {status}"
    if event == "process.duplicate":
        return "duplicate notice"
    return "not part of watcher parity"


def build_identity(payload: dict[str, Any], rule: EventRule) -> str:
    values: list[str] = []
    for field_name in rule.required_fields:
        value = text_field(payload, field_name)
        if not value:
            raise CompareError(
                f"{payload.get('event', '<unknown>')} on node {payload.get('node', '<unknown>')} "
                f"needs {field_name} to compare parity"
            )
        values.append(value)
    return "|".join([rule.canonical_event, *values])


def to_report_event(event: NormalizedEvent) -> dict[str, Any]:
    return {
        "node": event.node,
        "event": event.event,
        "identity": event.identity,
        "status": event.status,
        "ts": event.ts,
        "origin": event.origin,
    }


def required_field(payload: dict[str, Any], key: str) -> str:
    value = text_field(payload, key)
    if not value:
        raise CompareError(f"row missing required field {key}")
    return value


def text_field(payload: dict[str, Any], key: str) -> str | None:
    value = payload.get(key)
    if value is None:
        return None
    if not isinstance(value, str):
        raise CompareError(f"field {key} must be a string when present")
    return value


def parse_alerts_db_arg(raw: str) -> tuple[str, Path]:
    node, sep, path_text = raw.partition("=")
    if not sep or not node or not path_text:
        raise CompareError("--alerts-db must be NODE=PATH")
    path = Path(path_text)
    db_path = path / "alerts" / "alerts.db" if path.is_dir() else path
    return node, db_path


def inspect_backlog(db_path: Path) -> dict[str, Any]:
    conn = sqlite3.connect(db_path)
    try:
        pending, oldest = conn.execute(BACKLOG_QUERY).fetchone()
    except sqlite3.DatabaseError as exc:
        raise CompareError(f"{db_path}: cannot read alerts outbox: {exc}") from exc
    finally:
        conn.close()
    result: dict[str, Any] = {
        "pending": int(pending),
        "drained": int(pending) == 0,
        "oldest_pending": None,
    }
    if oldest is not None:
        result["oldest_pending"] = format_ms(int(oldest))
    return result


def format_ms(ms: int) -> str:
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat(timespec="seconds").replace(
        "+00:00", "Z"
    )


def compare(
    receiver_events: list[dict[str, Any]],
    watcher_events: list[dict[str, Any]],
    routine_events: list[dict[str, Any]],
    backlog_by_node: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    nodes = sorted(
        {
            *(event["node"] for event in receiver_events),
            *(event["node"] for event in watcher_events),
            *(event["node"] for event in routine_events),
            *backlog_by_node.keys(),
        }
    )
    report: dict[str, Any] = {"nodes": {}, "ok": True}
    for node in nodes:
        node_receiver = [event for event in receiver_events if event["node"] == node]
        node_watcher = [event for event in watcher_events if event["node"] == node]
        node_routine = [event for event in routine_events if event["node"] == node]
        receiver_counts = Counter(event["identity"] for event in node_receiver)
        watcher_counts = Counter(event["identity"] for event in node_watcher)
        identities = sorted(set(receiver_counts) | set(watcher_counts))
        matched = 0
        missed: list[dict[str, Any]] = []
        duplicates: list[dict[str, Any]] = []
        receiver_first = first_by_identity(node_receiver)
        watcher_first = first_by_identity(node_watcher)
        for identity in identities:
            receiver_count = receiver_counts[identity]
            watcher_count = watcher_counts[identity]
            matched += min(receiver_count, watcher_count)
            if receiver_count == 0:
                missed.append(
                    {
                        "identity": identity,
                        "missing_from": "another",
                        "expected": watcher_first[identity],
                    }
                )
            elif watcher_count == 0:
                missed.append(
                    {
                        "identity": identity,
                        "missing_from": "watcher",
                        "expected": receiver_first[identity],
                    }
                )
            if receiver_count > 1:
                duplicates.append(
                    {
                        "identity": identity,
                        "origin": "another",
                        "count": receiver_count,
                        "sample": receiver_first[identity],
                    }
                )
            if watcher_count > 1:
                duplicates.append(
                    {
                        "identity": identity,
                        "origin": "watcher",
                        "count": watcher_count,
                        "sample": watcher_first[identity],
                    }
                )
        backlog = backlog_by_node.get(node, {"pending": None, "drained": None, "oldest_pending": None})
        rollback_ok = (
            not missed
            and not duplicates
            and not node_routine
            and backlog.get("drained") is True
        )
        node_report = {
            "matched": matched,
            "missed_actionable_facts": missed,
            "duplicate_pages": duplicates,
            "routine_wakes": node_routine,
            "backlog": backlog,
            "single_sender_rollback_check": {
                "ok": rollback_ok,
                "reason": rollback_reason(missed, duplicates, node_routine, backlog),
            },
        }
        report["nodes"][node] = node_report
        if not rollback_ok:
            report["ok"] = False
    return report


def first_by_identity(events: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    first: dict[str, dict[str, Any]] = {}
    for event in events:
        first.setdefault(event["identity"], event)
    return first


def rollback_reason(
    missed: list[dict[str, Any]],
    duplicates: list[dict[str, Any]],
    routine: list[dict[str, Any]],
    backlog: dict[str, Any],
) -> str:
    if missed:
        return "actionable facts differ between watcher and Another"
    if duplicates:
        return "one sender would have paged more than once"
    if routine:
        return "shadow subscription woke on routine traffic"
    if backlog.get("drained") is not True:
        return "sender outbox is not drained"
    return "clean"


def render_text(report: dict[str, Any]) -> str:
    lines: list[str] = []
    for node, node_report in sorted(report["nodes"].items()):
        lines.append(f"{node}:")
        lines.append(f"  matched: {node_report['matched']}")
        lines.append(
            f"  missed actionable facts: {len(node_report['missed_actionable_facts'])}"
        )
        lines.append(f"  duplicate pages: {len(node_report['duplicate_pages'])}")
        lines.append(f"  routine wakes: {len(node_report['routine_wakes'])}")
        backlog = node_report["backlog"]
        if backlog["pending"] is None:
            lines.append("  backlog: unknown")
        else:
            drained = "drained" if backlog["drained"] else "not drained"
            detail = f"{backlog['pending']} pending, {drained}"
            if backlog["oldest_pending"] is not None:
                detail += f", oldest {backlog['oldest_pending']}"
            lines.append(f"  backlog: {detail}")
        rollback = node_report["single_sender_rollback_check"]
        status = "ok" if rollback["ok"] else "fail"
        lines.append(f"  single-sender rollback: {status} ({rollback['reason']})")
    lines.append("clean" if report["ok"] else "fail")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if not args.receiver_db:
        raise SystemExit("at least one --receiver-db is required")
    try:
        watcher_events, watcher_routine = load_watcher_events(args.watcher)
        receiver_events, receiver_routine = load_receiver_events(args.receiver_db)
        backlog_by_node = {
            node: inspect_backlog(path)
            for node, path in (parse_alerts_db_arg(item) for item in args.alerts_db)
        }
        report = compare(
            receiver_events=receiver_events,
            watcher_events=watcher_events,
            routine_events=receiver_routine + watcher_routine,
            backlog_by_node=backlog_by_node,
        )
    except CompareError as exc:
        raise SystemExit(str(exc)) from exc
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(render_text(report))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
