"""Local work journal on the processed disk: ``.photon_work.sqlite``.

New RawCon component (concept §2 "Локальный журнал состояния"):

- Stage-1 conversions: ``(relative_path, size, mtime_ns, profile_id) -> DONE``.
  Written only after the output was verified and atomically replaced, so a
  rerun can skip unchanged inputs without re-hashing or re-converting.
- Stage-2 moves: a persisted ``move_plan`` written *before* the first move;
  each successful ``os.replace`` flips one row to ``MOVED``. On resume the
  pending rows are replayed as-is — SHOOT ids are never rebuilt for the
  remainder of a half-organized shoot.
"""

from __future__ import annotations

import sqlite3
import uuid
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Iterator, Optional


def _now() -> str:
    return datetime.now(timezone.utc).isoformat()


WORK_DB_FILENAME = ".photon_work.sqlite"


def work_journal_path(root: Path) -> Path:
    return Path(root) / WORK_DB_FILENAME


class WorkJournal:
    def __init__(self, db_path: Path):
        self.db_path = Path(db_path)
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        with self._tx() as conn:
            conn.executescript(
                """
                CREATE TABLE IF NOT EXISTS conversions (
                    relative_path TEXT NOT NULL,
                    size INTEGER NOT NULL,
                    mtime_ns INTEGER NOT NULL,
                    profile_id TEXT NOT NULL,
                    output_rel_path TEXT,
                    output_sha256 TEXT,
                    status TEXT NOT NULL DEFAULT 'DONE',
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (relative_path, size, mtime_ns, profile_id)
                );
                CREATE TABLE IF NOT EXISTS move_plan (
                    plan_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    src_path TEXT NOT NULL,
                    dst_path TEXT NOT NULL,
                    kind TEXT NOT NULL DEFAULT 'raw',
                    status TEXT NOT NULL DEFAULT 'PENDING',
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (plan_id, seq)
                );
                CREATE INDEX IF NOT EXISTS idx_move_status ON move_plan(status);
                """
            )

    @contextmanager
    def _tx(self) -> Iterator[sqlite3.Connection]:
        conn = sqlite3.connect(str(self.db_path), timeout=30.0)
        conn.row_factory = sqlite3.Row
        try:
            yield conn
            conn.commit()
        except Exception:
            conn.rollback()
            raise
        finally:
            conn.close()

    # -- Stage-1 conversions -------------------------------------------------

    def is_conversion_done(
        self, relative_path: str, size: int, mtime_ns: int, profile_id: str
    ) -> Optional[dict]:
        with self._tx() as conn:
            row = conn.execute(
                """
                SELECT output_rel_path, output_sha256 FROM conversions
                WHERE relative_path = ? AND size = ? AND mtime_ns = ? AND profile_id = ?
                  AND status = 'DONE'
                """,
                (relative_path, size, mtime_ns, profile_id),
            ).fetchone()
        return dict(row) if row else None

    def mark_conversion_done(
        self,
        relative_path: str,
        size: int,
        mtime_ns: int,
        profile_id: str,
        output_rel_path: str,
        output_sha256: Optional[str] = None,
    ) -> None:
        with self._tx() as conn:
            conn.execute(
                """
                INSERT INTO conversions
                (relative_path, size, mtime_ns, profile_id, output_rel_path, output_sha256, status, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, 'DONE', ?)
                ON CONFLICT(relative_path, size, mtime_ns, profile_id) DO UPDATE SET
                    output_rel_path = excluded.output_rel_path,
                    output_sha256 = excluded.output_sha256,
                    status = 'DONE',
                    updated_at = excluded.updated_at
                """,
                (relative_path, size, mtime_ns, profile_id, output_rel_path, output_sha256, _now()),
            )

    def conversion_output(self, output_rel_path: str) -> Optional[dict]:
        """Look up a conversion by its output path (used by the assembler)."""
        with self._tx() as conn:
            row = conn.execute(
                "SELECT * FROM conversions WHERE output_rel_path = ? ORDER BY updated_at DESC LIMIT 1",
                (output_rel_path,),
            ).fetchone()
        return dict(row) if row else None

    # -- Stage-2 move plan ----------------------------------------------------

    @staticmethod
    def new_plan_id() -> str:
        return "ORG_" + uuid.uuid4().hex[:12].upper()

    def create_move_plan(self, plan_id: str, items: list[tuple[str, str, str]]) -> None:
        """Persist (src, dst, kind) rows as PENDING *before* any move happens."""
        now = _now()
        with self._tx() as conn:
            conn.execute("DELETE FROM move_plan WHERE plan_id = ?", (plan_id,))
            conn.executemany(
                "INSERT INTO move_plan (plan_id, seq, src_path, dst_path, kind, status, updated_at) VALUES (?, ?, ?, ?, ?, 'PENDING', ?)",
                [(plan_id, i, src, dst, kind, now) for i, (src, dst, kind) in enumerate(items)],
            )

    def list_plan(self, plan_id: str) -> list[dict]:
        with self._tx() as conn:
            rows = conn.execute(
                "SELECT * FROM move_plan WHERE plan_id = ? ORDER BY seq", (plan_id,)
            ).fetchall()
        return [dict(r) for r in rows]

    def pending_rows(self, plan_id: Optional[str] = None) -> list[dict]:
        with self._tx() as conn:
            if plan_id:
                rows = conn.execute(
                    "SELECT * FROM move_plan WHERE plan_id = ? AND status = 'PENDING' ORDER BY seq",
                    (plan_id,),
                ).fetchall()
            else:
                rows = conn.execute(
                    "SELECT * FROM move_plan WHERE status = 'PENDING' ORDER BY plan_id, seq"
                ).fetchall()
        return [dict(r) for r in rows]

    def unfinished_plan_id(self) -> Optional[str]:
        """Latest plan that still has PENDING rows (resume target), or None."""
        with self._tx() as conn:
            row = conn.execute(
                """
                SELECT plan_id FROM move_plan WHERE status = 'PENDING'
                GROUP BY plan_id ORDER BY MAX(updated_at) DESC LIMIT 1
                """
            ).fetchone()
        return row["plan_id"] if row else None

    def mark_moved(self, plan_id: str, seq: int) -> None:
        with self._tx() as conn:
            conn.execute(
                "UPDATE move_plan SET status = 'MOVED', updated_at = ? WHERE plan_id = ? AND seq = ?",
                (_now(), plan_id, seq),
            )

    def plan_stats(self, plan_id: str) -> dict:
        with self._tx() as conn:
            total = conn.execute(
                "SELECT COUNT(*) FROM move_plan WHERE plan_id = ?", (plan_id,)
            ).fetchone()[0]
            moved = conn.execute(
                "SELECT COUNT(*) FROM move_plan WHERE plan_id = ? AND status = 'MOVED'", (plan_id,)
            ).fetchone()[0]
        return {"plan_id": plan_id, "total": total, "moved": moved, "pending": total - moved}
