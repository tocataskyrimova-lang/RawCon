"""Adaptive Scheduler with bounded queues, pause/resume/stop, and resource limits.

Rebuilt from photon/engines/scheduler.py (effective_workers and bounded
in-flight submission preserved; the unused hdd_read_concurrency field is
kept for config compatibility but, as upstream, does not drive behaviour).
"""

from __future__ import annotations

import os
import shutil
import threading
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Iterable, TypeVar

T = TypeVar("T")
R = TypeVar("R")


@dataclass
class SchedulerConfig:
    mode: str = "AUTO"
    max_workers: int = 0
    min_free_gb: float = 5.0
    hdd_read_concurrency: int = 2

    def effective_workers(self) -> int:
        if self.max_workers > 0:
            return self.max_workers
        cores = os.cpu_count() or 4
        if self.mode == "BACKGROUND":
            return max(1, cores // 4)
        return max(1, min(8, cores))


class AdaptiveScheduler:
    """Controls concurrency, pause/resume/stop events, and free disk space checks."""

    def __init__(self, config: SchedulerConfig | None = None):
        self.config = config or SchedulerConfig()
        self._pause_event = threading.Event()
        self._pause_event.set()
        self._stop_event = threading.Event()

    def pause(self) -> None:
        self._pause_event.clear()

    def resume(self) -> None:
        self._pause_event.set()

    def stop(self) -> None:
        self._stop_event.set()
        self._pause_event.set()

    def reset(self) -> None:
        self._stop_event.clear()
        self._pause_event.set()

    @property
    def is_stopped(self) -> bool:
        return self._stop_event.is_set()

    def wait_if_paused(self) -> None:
        self._pause_event.wait()

    def check_free_space(self, target_dir: Path) -> float:
        usage = shutil.disk_usage(target_dir)
        free_gb = usage.free / 1073741824
        if free_gb < self.config.min_free_gb:
            raise RuntimeError(
                f"Low disk space on {target_dir}: {free_gb:.2f} GB < {self.config.min_free_gb} GB"
            )
        return free_gb

    def run_bounded(
        self,
        items: Iterable[T],
        worker_fn: Callable[[T], R],
        on_result: Callable[[R], None] | None = None,
    ) -> list[R]:
        os.environ.setdefault("OMP_NUM_THREADS", "1")
        workers = self.config.effective_workers()
        results: list[R] = []
        items_list = list(items)
        max_in_flight = workers * 2
        with ThreadPoolExecutor(max_workers=workers) as ex:
            idx = 0
            pending = set()
            while idx < len(items_list) or pending:
                if self._stop_event.is_set():
                    break
                self._pause_event.wait()
                if self._stop_event.is_set():
                    break
                while (
                    idx < len(items_list)
                    and len(pending) < max_in_flight
                    and not self._stop_event.is_set()
                ):
                    fut = ex.submit(worker_fn, items_list[idx])
                    pending.add(fut)
                    idx += 1
                if not pending:
                    continue
                done_iter = as_completed(pending)
                fut = next(done_iter)
                pending.remove(fut)
                res = fut.result()
                results.append(res)
                if on_result is not None:
                    on_result(res)
        return results
