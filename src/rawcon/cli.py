"""RawCon CLI: stage commands (scan / convert / organize / assemble).

All commands print a single JSON object to stdout and return 0 on success.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Optional

from .core.light_scanner import scan_light
from .core.volume_registry import list_connected_volumes


def _print_json(data: dict) -> None:
    print(json.dumps(data, indent=2, ensure_ascii=False))


def _cmd_drives(args) -> int:
    vols = []
    for v in list_connected_volumes():
        vols.append(
            {
                "volume_id": v.volume_id,
                "mount_point": v.mount_point,
                "label": v.label,
                "filesystem": v.filesystem,
                "volume_guid": v.volume_guid,
                "volume_serial": v.volume_serial,
                "capacity_bytes": v.capacity_bytes,
                "free_bytes": v.free_bytes,
                "status": v.status,
            }
        )
    _print_json({"volumes": vols})
    return 0


def _cmd_scan(args) -> int:
    result = scan_light(Path(args.source), gap_minutes=args.gap_minutes)
    _print_json(
        {
            "source": str(result.source_root),
            "files": len(result.files),
            "rejected_jpgs": result.rejected_jpgs,
            "excluded": result.excluded_files,
            "access_errors": result.access_errors,
            "cameras": [
                {"make": c.make, "model": c.model, "counts": c.counts, "shoots_estimate": c.shoots_estimate}
                for c in result.camera_summaries()
            ],
            "raw_tree": result.raw_tree.to_dict() if result.raw_tree else None,
        }
    )
    return 0


def _cmd_convert(args) -> int:
    from .engines.scheduler import AdaptiveScheduler, SchedulerConfig
    from .services.conversion_service import ConversionService

    result = scan_light(Path(args.source), gap_minutes=args.gap_minutes)
    wanted_dirs = [d.strip("/") for d in (args.dir or [])]
    files = []
    for lf in result.files:
        if wanted_dirs and not any(
            lf.rel_path == d or lf.rel_path.startswith(d + "/") or d == "." for d in wanted_dirs
        ):
            continue
        files.append(lf.path)
    scheduler = AdaptiveScheduler(
        SchedulerConfig(mode=args.mode, max_workers=args.workers, min_free_gb=args.min_free_gb)
    )
    svc = ConversionService(Path(args.source))
    stats = svc.convert_files(
        files, profile_id=args.profile, quality=args.quality,
        long_edge_px=args.long_edge, scheduler=scheduler,
    )
    _print_json({"source": str(Path(args.source).resolve()), "profile": args.profile, **stats})
    return 0 if stats["errors"] == 0 else 1


def _cmd_organize(args) -> int:
    from .services.organizer_service import OrganizerService

    svc = OrganizerService(Path(args.source), target_root=Path(args.target) if args.target else None, gap_minutes=args.gap_minutes)
    plan = svc.build_plan()
    _print_json({"plan": plan.to_dict(), "persisted": True})
    if args.plan_only:
        return 0
    result = svc.execute_plan(plan.plan_id)
    _print_json({"result": result})
    return 0 if result["errors"] == 0 else 1


def _cmd_organize_resume(args) -> int:
    from .services.organizer_service import OrganizerService

    svc = OrganizerService(Path(args.source), target_root=Path(args.target) if args.target else None, gap_minutes=args.gap_minutes)
    result = svc.resume()
    _print_json({"result": result})
    return 0 if result["errors"] == 0 else 1


def _cmd_assemble(args) -> int:
    from .services.assembler_service import AssemblerService

    svc = AssemblerService(gap_minutes=args.gap_minutes)
    stats = svc.assemble(
        Path(args.source), Path(args.target),
        profile_id=args.profile, convert_missing=args.convert_missing,
    )
    _print_json(stats)
    return 0 if stats["errors"] == 0 else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="rawcon", description="RawCon CLI (Stages 1-3)")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("drives", help="list connected volumes")
    p.set_defaults(fn=_cmd_drives)

    p = sub.add_parser("scan", help="Stage-1 light scan (no SHA-256)")
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--gap-minutes", type=int, default=90)
    p.set_defaults(fn=_cmd_scan)

    p = sub.add_parser("convert", help="Stage-1 selective conversion into .photon_out/Img")
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--dir", action="append", default=[], help="relative dir to convert (repeatable; default: all)")
    p.add_argument("--profile", default="BALANCED")
    p.add_argument("--quality", type=int, default=None)
    p.add_argument("--long-edge", type=int, default=None)
    p.add_argument("--mode", default="AUTO", choices=["AUTO", "CPU_ONLY", "HYBRID", "BACKGROUND"])
    p.add_argument("--workers", type=int, default=0)
    p.add_argument("--min-free-gb", type=float, default=5.0)
    p.add_argument("--gap-minutes", type=int, default=90)
    p.set_defaults(fn=_cmd_convert)

    p = sub.add_parser("organize", help="Stage-2: build+execute move plan")
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--target", type=Path, default=None, help="target root (default: source root, same volume)")
    p.add_argument("--gap-minutes", type=int, default=90)
    p.add_argument("--plan-only", action="store_true")
    p.set_defaults(fn=_cmd_organize)

    p = sub.add_parser("organize-resume", help="Stage-2: replay pending rows of the unfinished plan")
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--target", type=Path, default=None)
    p.add_argument("--gap-minutes", type=int, default=90)
    p.set_defaults(fn=_cmd_organize_resume)

    p = sub.add_parser("assemble", help="Stage-3: build/update portable PHOTON node")
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--target", type=Path, required=True)
    p.add_argument("--profile", default="BALANCED")
    p.add_argument("--gap-minutes", type=int, default=90)
    p.add_argument("--convert-missing", action="store_true", help="convert RAW without Img first (Stage-1 style)")
    p.set_defaults(fn=_cmd_assemble)
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.fn(args))


if __name__ == "__main__":
    raise SystemExit(main())
