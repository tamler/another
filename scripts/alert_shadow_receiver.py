#!/usr/bin/env python3
"""Loopback receiver for Another alert shadow delivery checks.

The receiver verifies Another's webhook signature, deduplicates on
(subscription, event_id), and records accepted alerts in a small SQLite file.
Exact replays are acknowledged with HTTP 208 so Another can drain its outbox
without paging twice. A conflicting replay with the same identity but different
body is refused with HTTP 409.
"""
from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import sqlite3
import threading
from dataclasses import dataclass
from datetime import datetime, timezone
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

SCHEMA = """
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS received (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    node TEXT NOT NULL,
    subscription TEXT NOT NULL,
    event_id TEXT NOT NULL,
    event TEXT NOT NULL,
    status TEXT,
    event_ts TEXT,
    received_at TEXT NOT NULL,
    source TEXT,
    body_sha256 TEXT NOT NULL,
    body_json TEXT NOT NULL,
    UNIQUE(subscription, event_id)
);
CREATE TABLE IF NOT EXISTS replays (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    node TEXT NOT NULL,
    subscription TEXT NOT NULL,
    event_id TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    body_sha256 TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS conflicts (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    node TEXT NOT NULL,
    subscription TEXT NOT NULL,
    event_id TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    stored_sha256 TEXT NOT NULL,
    replay_sha256 TEXT NOT NULL,
    replay_json TEXT NOT NULL
);
"""


@dataclass(frozen=True)
class RecordResult:
    accepted: bool
    replay: bool
    conflict: bool


class ReceiverStore:
    def __init__(self, db_path: Path, node: str) -> None:
        self.db_path = db_path
        self.node = node
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._conn = sqlite3.connect(self.db_path, check_same_thread=False)
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._conn.executescript(SCHEMA)
        self._conn.execute(
            "INSERT INTO meta (key, value) VALUES ('node', ?) "
            "ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (self.node,),
        )
        self._conn.commit()

    def close(self) -> None:
        self._conn.close()

    def record(self, alert: dict[str, Any], raw_body: bytes) -> RecordResult:
        subscription = required_text(alert, "subscription")
        event_id = required_text(alert, "event_id")
        event = required_text(alert, "event")
        status = optional_text(alert, "status")
        event_ts = optional_text(alert, "ts")
        source = optional_text(alert, "source")
        body_text = raw_body.decode("utf-8")
        body_sha256 = hashlib.sha256(raw_body).hexdigest()
        seen_at = utc_now()

        with self._lock:
            existing = self._conn.execute(
                "SELECT body_sha256 FROM received WHERE subscription = ? AND event_id = ?",
                (subscription, event_id),
            ).fetchone()
            if existing is None:
                self._conn.execute(
                    "INSERT INTO received "
                    "(node, subscription, event_id, event, status, event_ts, received_at, source, body_sha256, body_json) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (
                        self.node,
                        subscription,
                        event_id,
                        event,
                        status,
                        event_ts,
                        seen_at,
                        source,
                        body_sha256,
                        body_text,
                    ),
                )
                self._conn.commit()
                return RecordResult(accepted=True, replay=False, conflict=False)
            stored_sha256 = str(existing[0])
            if hmac.compare_digest(stored_sha256, body_sha256):
                self._conn.execute(
                    "INSERT INTO replays (node, subscription, event_id, seen_at, body_sha256) "
                    "VALUES (?, ?, ?, ?, ?)",
                    (self.node, subscription, event_id, seen_at, body_sha256),
                )
                self._conn.commit()
                return RecordResult(accepted=False, replay=True, conflict=False)
            self._conn.execute(
                "INSERT INTO conflicts "
                "(node, subscription, event_id, seen_at, stored_sha256, replay_sha256, replay_json) "
                "VALUES (?, ?, ?, ?, ?, ?, ?)",
                (
                    self.node,
                    subscription,
                    event_id,
                    seen_at,
                    stored_sha256,
                    body_sha256,
                    body_text,
                ),
            )
            self._conn.commit()
            return RecordResult(accepted=False, replay=False, conflict=True)

    def counts(self) -> dict[str, int]:
        with self._lock:
            received = count_rows(self._conn, "received")
            replays = count_rows(self._conn, "replays")
            conflicts = count_rows(self._conn, "conflicts")
        return {"received": received, "replays": replays, "conflicts": conflicts}


class AlertReceiverHandler(BaseHTTPRequestHandler):
    server: "AlertReceiverServer"

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length)
        signature = self.headers.get("X-Hub-Signature-256", "")
        if not verify_signature(self.server.secret, raw_body, signature):
            self.send_response(HTTPStatus.UNAUTHORIZED)
            self.end_headers()
            return
        try:
            payload = json.loads(raw_body)
        except json.JSONDecodeError:
            self.send_response(HTTPStatus.BAD_REQUEST)
            self.end_headers()
            return
        if not isinstance(payload, dict):
            self.send_response(HTTPStatus.BAD_REQUEST)
            self.end_headers()
            return
        try:
            result = self.server.store.record(payload, raw_body)
        except ValueError:
            self.send_response(HTTPStatus.BAD_REQUEST)
            self.end_headers()
            return
        if result.conflict:
            self.send_response(HTTPStatus.CONFLICT)
        elif result.replay:
            self.send_response(HTTPStatus.ALREADY_REPORTED)
        else:
            self.send_response(HTTPStatus.NO_CONTENT)
        self.end_headers()

    def log_message(self, _format: str, *_args: object) -> None:
        return


class AlertReceiverServer(ThreadingHTTPServer):
    def __init__(self, address: tuple[str, int], store: ReceiverStore, secret: bytes) -> None:
        self.store = store
        self.secret = secret
        super().__init__(address, AlertReceiverHandler)


def count_rows(conn: sqlite3.Connection, table: str) -> int:
    row = conn.execute(f"SELECT COUNT(*) FROM {table}").fetchone()
    return int(row[0]) if row is not None else 0


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def read_secret(path: Path) -> bytes:
    secret = path.read_bytes()
    if secret.endswith(b"\n"):
        secret = secret[:-1]
        if secret.endswith(b"\r"):
            secret = secret[:-1]
    return secret


def verify_signature(secret: bytes, body: bytes, header: str) -> bool:
    wanted = "sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(wanted, header or "")


def required_text(payload: dict[str, Any], key: str) -> str:
    value = payload.get(key)
    if not isinstance(value, str) or not value:
        raise ValueError(f"missing {key}")
    return value


def optional_text(payload: dict[str, Any], key: str) -> str | None:
    value = payload.get(key)
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError(f"invalid {key}")
    return value


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", required=True, help="node label recorded on accepted alerts")
    parser.add_argument(
        "--secret-file",
        required=True,
        type=Path,
        help="path to the webhook secret file Another uses for this subscription",
    )
    parser.add_argument(
        "--state",
        required=True,
        type=Path,
        help="SQLite state file for accepted alerts and replay tracking",
    )
    parser.add_argument("--host", default="127.0.0.1", help="loopback host to bind")
    parser.add_argument("--port", default=8787, type=int, help="port to bind")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    secret = read_secret(args.secret_file)
    if len(secret) < 16:
        raise SystemExit("secret file is too short")
    store = ReceiverStore(args.state, args.node)
    server = AlertReceiverServer((args.host, args.port), store, secret)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        store.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
