"""SQLite Archive Registry with WAL mode, migrations, and Backup API.

Rebuilt from photon/core/database.py (schema v3 preserved). Migration
strategy is simplified to an idempotent "bring to v3" pass: final DDL with
IF NOT EXISTS plus missing-column ALTERs, so both fresh and v1/v2 databases
converge to the same schema.
"""

from __future__ import annotations

import json
import sqlite3
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Iterator


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


SCHEMA_SQL = """
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL,
    description TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS volumes (
    volume_id TEXT PRIMARY KEY,
    volume_guid TEXT,
    volume_serial TEXT,
    device_serial TEXT,
    label TEXT,
    filesystem TEXT,
    mount_point TEXT,
    capacity_bytes INTEGER,
    free_bytes INTEGER,
    status TEXT NOT NULL DEFAULT 'UNKNOWN',
    last_seen_at TEXT NOT NULL,
    notes TEXT
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    short_id TEXT NOT NULL UNIQUE,
    session_fingerprint TEXT NOT NULL UNIQUE,
    current_boundary_fingerprint TEXT NOT NULL,
    first_frame_sha256 TEXT NOT NULL,
    last_frame_sha256 TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    photo_count INTEGER NOT NULL DEFAULT 0,
    date_folder TEXT NOT NULL,
    relative_dir TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'ACTIVE',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completeness_status TEXT NOT NULL DEFAULT 'COMPLETE_FOR_SCANNED_SOURCES',
    raw_count INTEGER NOT NULL DEFAULT 0,
    jpeg_count INTEGER NOT NULL DEFAULT 0,
    jxl_count INTEGER NOT NULL DEFAULT 0,
    camera_model TEXT
);

CREATE TABLE IF NOT EXISTS session_aliases (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    old_session_id TEXT NOT NULL,
    new_session_id TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY (new_session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS photos (
    photo_id TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL UNIQUE,
    file_size INTEGER NOT NULL,
    capture_time TEXT,
    capture_time_source TEXT NOT NULL,
    capture_time_confidence TEXT NOT NULL,
    camera_make TEXT,
    camera_model TEXT,
    camera_serial TEXT,
    lens_model TEXT,
    iso INTEGER,
    exposure_time TEXT,
    f_number REAL,
    orientation INTEGER DEFAULT 1,
    session_id TEXT,
    frame_seq INTEGER,
    created_at TEXT NOT NULL,
    frame_id TEXT,
    asset_id TEXT,
    FOREIGN KEY (session_id) REFERENCES sessions(session_id) ON DELETE SET NULL
);

CREATE TABLE IF NOT EXISTS original_locations (
    location_id INTEGER PRIMARY KEY AUTOINCREMENT,
    photo_id TEXT NOT NULL,
    volume_id TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    original_filename TEXT NOT NULL,
    current_filename TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    sidecars_json TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL DEFAULT 'ONLINE',
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    last_verified_scan_id TEXT,
    UNIQUE (volume_id, relative_path),
    FOREIGN KEY (photo_id) REFERENCES photos(photo_id) ON DELETE CASCADE,
    FOREIGN KEY (volume_id) REFERENCES volumes(volume_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS conversion_profiles (
    profile_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    format TEXT NOT NULL,
    long_edge_px INTEGER,
    quality INTEGER,
    subsampling TEXT,
    backend_pref TEXT NOT NULL,
    version TEXT NOT NULL,
    params_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS derivatives (
    derivative_id INTEGER PRIMARY KEY AUTOINCREMENT,
    photo_id TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    relative_path TEXT NOT NULL UNIQUE,
    format TEXT NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    file_size INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    has_exif INTEGER NOT NULL DEFAULT 1,
    has_icc INTEGER NOT NULL DEFAULT 1,
    verified_at TEXT NOT NULL,
    UNIQUE (photo_id, profile_id),
    FOREIGN KEY (photo_id) REFERENCES photos(photo_id) ON DELETE CASCADE,
    FOREIGN KEY (profile_id) REFERENCES conversion_profiles(profile_id)
);

CREATE TABLE IF NOT EXISTS scan_runs (
    scan_id TEXT PRIMARY KEY,
    volume_id TEXT NOT NULL,
    source_path TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    files_found INTEGER NOT NULL DEFAULT 0,
    new_photos INTEGER NOT NULL DEFAULT 0,
    duplicates INTEGER NOT NULL DEFAULT 0,
    errors INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    FOREIGN KEY (volume_id) REFERENCES volumes(volume_id)
);

CREATE TABLE IF NOT EXISTS import_jobs (
    job_id TEXT PRIMARY KEY,
    photo_id TEXT,
    source_volume_id TEXT NOT NULL,
    source_rel_path TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    state TEXT NOT NULL,
    temp_path TEXT,
    target_rel_path TEXT,
    error_message TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS operation_journal (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp TEXT NOT NULL,
    operation TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    details_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS rename_plans (
    plan_id TEXT PRIMARY KEY,
    created_at TEXT NOT NULL,
    total_items INTEGER NOT NULL,
    conflicts_count INTEGER NOT NULL,
    plan_json_path TEXT NOT NULL,
    plan_csv_path TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'DRY_RUN'
);

CREATE TABLE IF NOT EXISTS discovery_candidates (
    candidate_id TEXT PRIMARY KEY,
    scan_id TEXT NOT NULL,
    volume_id TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    filename TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    sha256 TEXT,
    ext TEXT NOT NULL,
    classification TEXT NOT NULL,
    reason TEXT NOT NULL,
    capture_time TEXT,
    camera_make TEXT,
    camera_model TEXT,
    camera_serial TEXT,
    frame_number INTEGER,
    paired_photo_id TEXT,
    status TEXT NOT NULL DEFAULT 'PENDING',
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS raw_jpeg_associations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    raw_photo_id TEXT NOT NULL,
    jpeg_photo_id TEXT NOT NULL,
    association_type TEXT NOT NULL,
    confidence REAL NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (raw_photo_id, jpeg_photo_id)
);

CREATE TABLE IF NOT EXISTS frames (
    frame_id TEXT PRIMARY KEY,
    session_id TEXT,
    capture_time TEXT,
    camera_model TEXT,
    camera_serial TEXT,
    frame_number INTEGER,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS assets (
    asset_id TEXT PRIMARY KEY,
    frame_id TEXT NOT NULL,
    photo_id TEXT,
    asset_role TEXT NOT NULL,
    format TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    is_derivative INTEGER NOT NULL DEFAULT 0,
    relative_path TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY (frame_id) REFERENCES frames(frame_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_photos_sha256 ON photos(sha256);
CREATE INDEX IF NOT EXISTS idx_photos_capture_time ON photos(capture_time);
CREATE INDEX IF NOT EXISTS idx_photos_session_id ON photos(session_id);
CREATE INDEX IF NOT EXISTS idx_orig_photo_id ON original_locations(photo_id);
CREATE INDEX IF NOT EXISTS idx_orig_volume_status ON original_locations(volume_id, status);
CREATE INDEX IF NOT EXISTS idx_jobs_state ON import_jobs(state);
CREATE INDEX IF NOT EXISTS idx_cand_scan ON discovery_candidates(scan_id);
CREATE INDEX IF NOT EXISTS idx_cand_class ON discovery_candidates(classification, status);
CREATE INDEX IF NOT EXISTS idx_assoc_raw ON raw_jpeg_associations(raw_photo_id);
CREATE INDEX IF NOT EXISTS idx_assets_frame ON assets(frame_id);
CREATE INDEX IF NOT EXISTS idx_assets_sha ON assets(sha256);
CREATE INDEX IF NOT EXISTS idx_assets_photo ON assets(photo_id);
"""

MIGRATIONS = (
    (1, "Initial PHOTON M1 Archive Registry schema"),
    (2, "PHOTON M2 Smart Discovery, RAW+JPEG Associations, and Session Completeness"),
    (3, "PHOTON M2-R1 Frame/Asset/Location separation and volume-relative resolver"),
)

# Columns added by v2/v3 ALTERs in the original migration chain; ensured
# idempotently here so an old v1 database converges to v3.
_ADDED_COLUMNS = {
    "sessions": [
        ("completeness_status", "TEXT NOT NULL DEFAULT 'COMPLETE_FOR_SCANNED_SOURCES'"),
        ("raw_count", "INTEGER NOT NULL DEFAULT 0"),
        ("jpeg_count", "INTEGER NOT NULL DEFAULT 0"),
        ("jxl_count", "INTEGER NOT NULL DEFAULT 0"),
        ("camera_model", "TEXT"),
    ],
    "original_locations": [("last_verified_scan_id", "TEXT")],
    "photos": [("frame_id", "TEXT"), ("asset_id", "TEXT")],
}

DEFAULT_PROFILES = (
    ("COMPACT", "Compact JXL", "JXL", 2560, 75, "4:4:4", "CPU", "1.0", {"effort": 3}),
    ("BALANCED", "Balanced JXL", "JXL", 2560, 85, "4:4:4", "CPU", "1.0", {"effort": 3}),
    ("UNIVERSAL", "Universal JPEG", "JPEG", 2560, 85, "4:2:0", "AUTO", "1.0", {"subsampling": 2}),
    ("QUALITY", "Quality JPEG 4:4:4", "JPEG", 2560, 85, "4:4:4", "CPU", "1.0", {"subsampling": 0}),
    ("ALTERNATIVE", "Alternative AVIF", "AVIF", 2560, 60, "4:2:0", "CPU", "1.0", {"speed": 6}),
    ("INSTANT", "Instant Embedded JPEG", "JPEG", None, None, "4:2:0", "CPU", "1.0", {"embedded": True}),
)


class ArchiveDatabase:
    """Thread-safe wrapper around SQLite WAL database for RawCon archive."""

    def __init__(self, db_path: Path):
        self.db_path = Path(db_path)
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._init_schema()

    def connect(self) -> sqlite3.Connection:
        conn = sqlite3.connect(str(self.db_path), timeout=30.0, check_same_thread=False)
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA foreign_keys = ON;")
        conn.execute("PRAGMA journal_mode = WAL;")
        conn.execute("PRAGMA synchronous = NORMAL;")
        return conn

    @contextmanager
    def transaction(self) -> Iterator[sqlite3.Connection]:
        conn = self.connect()
        try:
            yield conn
            conn.commit()
        except Exception:
            conn.rollback()
            raise
        finally:
            conn.close()

    def _init_schema(self) -> None:
        with self.transaction() as conn:
            conn.executescript(SCHEMA_SQL)
            for table, cols in _ADDED_COLUMNS.items():
                existing = {r[1] for r in conn.execute(f"PRAGMA table_info({table})")}
                for name, ddl in cols:
                    if name not in existing:
                        conn.execute(f"ALTER TABLE {table} ADD COLUMN {name} {ddl}")
            now = utc_now()
            for version, description in MIGRATIONS:
                conn.execute(
                    "INSERT OR IGNORE INTO schema_migrations (version, applied_at, description) VALUES (?, ?, ?)",
                    (version, now, description),
                )
            for pid, name, fmt, le, q, sub, bp, ver, params in DEFAULT_PROFILES:
                conn.execute(
                    """
                    INSERT OR IGNORE INTO conversion_profiles
                    (profile_id, name, format, long_edge_px, quality, subsampling, backend_pref, version, params_json)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                    """,
                    (pid, name, fmt, le, q, sub, bp, ver, json.dumps(params)),
                )

    def backup_to(self, backup_path: Path) -> None:
        backup_path = Path(backup_path)
        backup_path.parent.mkdir(parents=True, exist_ok=True)
        src = self.connect()
        dst = sqlite3.connect(str(backup_path))
        try:
            src.backup(dst)
        finally:
            dst.close()
            src.close()

    def close(self) -> None:
        conn = self.connect()
        try:
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE);")
        finally:
            conn.close()

    def check_integrity(self) -> tuple[bool, str]:
        with self.transaction() as conn:
            res = conn.execute("PRAGMA integrity_check;").fetchone()[0]
            fk_issues = conn.execute("PRAGMA foreign_key_check;").fetchall()
        ok = res == "ok" and len(fk_issues) == 0
        return ok, f"integrity={res}, fk_violations={len(fk_issues)}"
