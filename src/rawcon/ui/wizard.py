"""RawCon main window (replaces the former QWizard).

Four tabs in one QMainWindow (1200x800, Fusion dark palette):
  1. Disk & conversion  — light scan, camera stats, RAW tree with cascading
     checkboxes, selective conversion into Img/ with Pause/Stop.
  2. Organize           — leave as-is or Год/Месяц/Съёмка move plan, plan
     preview table, resume of an unfinished plan.
  3. Portable assembly  — build/update the central photon.db node.
  4. Archive search     — filters, session list, derivative thumbnails
     (incl. JXL/AVIF via Pillow) and "open original" in Explorer.

PySide6 is imported lazily/guarded so the package stays importable (and
the core testable) without the UI stack.
"""

from __future__ import annotations

import subprocess
import threading
from collections import OrderedDict
from pathlib import Path
from typing import Callable, Optional

try:
    from PySide6.QtCore import QSize, Qt, QThread, Signal
    from PySide6.QtGui import QIcon, QImage, QPixmap
    from PySide6.QtWidgets import (
        QCheckBox,
        QComboBox,
        QDialog,
        QFileDialog,
        QHBoxLayout,
        QHeaderView,
        QLabel,
        QLineEdit,
        QListWidget,
        QListWidgetItem,
        QMainWindow,
        QMessageBox,
        QProgressBar,
        QPushButton,
        QRadioButton,
        QSpinBox,
        QSplitter,
        QTableWidget,
        QTableWidgetItem,
        QTabWidget,
        QTreeWidget,
        QTreeWidgetItem,
        QVBoxLayout,
        QWidget,
    )

    _HAS_QT = True
except Exception:  # pragma: no cover - exercised only without PySide6
    _HAS_QT = False


if _HAS_QT:

    def decode_image_to_qpixmap(path: Path, max_dim: Optional[int] = None) -> QPixmap:
        """Decode JPEG/JXL/AVIF/WebP internally via Pillow into a QPixmap."""
        from PIL import Image

        with Image.open(path) as im:
            rgb = im.convert("RGB")
            if max_dim:
                rgb.thumbnail((max_dim, max_dim), Image.Resampling.BILINEAR)
            data = rgb.tobytes()
            w, h = rgb.size
        qimg = QImage(data, w, h, w * 3, QImage.Format.Format_RGB888).copy()
        return QPixmap.fromImage(qimg)

    class _Worker(QThread):
        progress_obj = Signal(object)
        finished_work = Signal(dict)
        failed_work = Signal(str)

        def __init__(self, fn: Callable[[Callable[[dict], None]], dict]):
            super().__init__()
            self._fn = fn

        def run(self):  # noqa: D102
            try:
                result = self._fn(self.progress_obj.emit)
                self.finished_work.emit(result or {})
            except Exception as e:  # noqa: BLE001
                self.failed_work.emit(str(e))

    # ------------------------------------------------------------------ Stage 1
    class Stage1Tab(QWidget):
        def __init__(self, window: "RawConMainWindow"):
            super().__init__()
            self.window = window
            layout = QVBoxLayout(self)

            row = QHBoxLayout()
            row.addWidget(QLabel("Диск:"))
            self.cmb_drives = QComboBox()
            self.cmb_drives.currentIndexChanged.connect(self._on_drive_changed)
            row.addWidget(self.cmb_drives, 1)
            self.btn_refresh_drives = QPushButton("Обновить")
            self.btn_refresh_drives.clicked.connect(self._fill_drives)
            row.addWidget(self.btn_refresh_drives)
            layout.addLayout(row)
            self._fill_drives()

            row2 = QHBoxLayout()
            self.edit_source = QLineEdit()
            self.edit_source.setText(self.window._state.get("source", ""))
            if not self.edit_source.text() and self.cmb_drives.currentData():
                self.edit_source.setText(self.cmb_drives.currentData())
            btn_browse = QPushButton("Выбрать папку…")
            btn_browse.clicked.connect(self._browse)
            row2.addWidget(QLabel("Источник:"))
            row2.addWidget(self.edit_source, 1)
            row2.addWidget(btn_browse)
            layout.addLayout(row2)

            self.btn_scan = QPushButton("Сканировать (лёгкий, без хэширования)")
            self.btn_scan.clicked.connect(self._start_scan)
            layout.addWidget(self.btn_scan)

            self._scheduler = None
            self._scan_stop = None
            self._scan_pause = None
            self._paused = False
            self._running = False
            ctl = QHBoxLayout()
            self.btn_pause = QPushButton("Пауза")
            self.btn_pause.setEnabled(False)
            self.btn_pause.clicked.connect(self._toggle_pause)
            self.btn_stop = QPushButton("Стоп")
            self.btn_stop.setEnabled(False)
            self.btn_stop.clicked.connect(self._stop_work)
            ctl.addWidget(self.btn_pause)
            ctl.addWidget(self.btn_stop)
            ctl.addStretch(1)
            layout.addLayout(ctl)

            self.lbl_summary = QLabel("Скан ещё не выполнен.")
            self.lbl_summary.setWordWrap(True)
            layout.addWidget(self.lbl_summary)

            # Camera statistics table.
            self.cam_table = QTableWidget(0, 6)
            self.cam_table.setHorizontalHeaderLabels(
                ["Камера", "Съёмок (оценка)", "ARW", "CR2", "Другие RAW", "JPG (EXIF)"]
            )
            self.cam_table.horizontalHeader().setSectionResizeMode(QHeaderView.ResizeMode.Stretch)
            self.cam_table.setMaximumHeight(150)
            layout.addWidget(self.cam_table)

            self.tree = QTreeWidget()
            self.tree.setHeaderLabels(["Папка", "Своих RAW", "Всего RAW", "Объём МБ"])
            self.tree.itemChanged.connect(self._on_item_changed)
            self._cascading = False
            layout.addWidget(self.tree, 1)

            self.lbl_selected = QLabel("Выбрано: —")
            layout.addWidget(self.lbl_selected)

            row3 = QHBoxLayout()
            from ..engines.base import PROFILES

            self.cmb_profile = QComboBox()
            self.cmb_profile.addItems(list(PROFILES.keys()))
            self.cmb_profile.setCurrentText("BALANCED")
            self.btn_convert = QPushButton("Конвертировать выбранные RAW в Img/")
            self.btn_convert.clicked.connect(self._start_convert)
            row3.addWidget(QLabel("Профиль:"))
            row3.addWidget(self.cmb_profile)
            row3.addWidget(self.btn_convert, 1)
            layout.addLayout(row3)

            self.progress_bar = QProgressBar()
            self.progress_bar.setMaximum(1)
            self.progress_bar.setValue(0)
            layout.addWidget(self.progress_bar)
            self.lbl_progress = QLabel("")
            self.lbl_progress.setWordWrap(True)
            layout.addWidget(self.lbl_progress)

        # -- drives ---------------------------------------------------------
        def _fill_drives(self) -> None:
            try:
                from ..core.volume_registry import list_connected_volumes

                vols = list_connected_volumes()
            except Exception:
                vols = []
            self.cmb_drives.clear()
            for v in vols:
                self.cmb_drives.addItem(
                    f"{v.mount_point}  {v.label or ''}  (свободно {v.free_bytes // 1073741824} / {v.capacity_bytes // 1073741824} GB)"
                )
                self.cmb_drives.setItemData(self.cmb_drives.count() - 1, v.mount_point)
            if not vols:
                self.cmb_drives.addItem("C:\\")
            elif getattr(self, "edit_source", None) is not None and not self.edit_source.text():
                self.edit_source.setText(self.cmb_drives.currentData() or "")

        def _on_drive_changed(self) -> None:
            mp = self.cmb_drives.currentData()
            if mp:
                self.edit_source.setText(mp)

        def _browse(self) -> None:
            d = QFileDialog.getExistingDirectory(self, "Выберите диск или директорию")
            if d:
                self.edit_source.setText(d)

        def _source(self) -> Path:
            return Path((self.edit_source.text() or "").strip())

        # -- running state / pause-stop --------------------------------------
        def _set_running(self, running: bool) -> None:
            self._running = running
            self.btn_scan.setEnabled(not running)
            self.btn_convert.setEnabled(not running)
            self.btn_refresh_drives.setEnabled(not running)
            self.btn_pause.setEnabled(running)
            self.btn_stop.setEnabled(running)
            if not running:
                self.btn_pause.setText("Пауза")
                self._paused = False
                self._scheduler = None
                self._scan_stop = None
                self._scan_pause = None

        def _toggle_pause(self) -> None:
            if self._scheduler is not None:
                if self._paused:
                    self._scheduler.resume()
                    self._paused = False
                    self.btn_pause.setText("Пауза")
                else:
                    self._scheduler.pause()
                    self._paused = True
                    self.btn_pause.setText("Продолжить")
            elif self._scan_pause is not None:
                if self._paused:
                    self._scan_pause.set()
                    self._paused = False
                    self.btn_pause.setText("Пауза")
                else:
                    self._scan_pause.clear()
                    self._paused = True
                    self.btn_pause.setText("Продолжить")

        def _stop_work(self) -> None:
            if self._scheduler is not None:
                self._scheduler.stop()
            if self._scan_stop is not None:
                self._scan_stop.set()
            if self._scan_pause is not None:
                self._scan_pause.set()

        # -- scan -------------------------------------------------------------
        def _start_scan(self) -> None:
            if self._running:
                return
            src = self._source()
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", f"Путь не найден: {src}")
                return
            self.window._state["source"] = str(src)
            from ..core.light_scanner import scan_light

            stop_event = threading.Event()
            pause_event = threading.Event()
            pause_event.set()
            self._scan_stop = stop_event
            self._scan_pause = pause_event
            self._scheduler = None

            def work(progress):
                result = scan_light(
                    src, progress_cb=progress,
                    stop_event=stop_event, pause_event=pause_event,
                )
                self.window._state["scan"] = result
                return {"files": len(result.files)}

            self._run(work, self._on_scan_done)

        def _on_scan_done(self, _res: dict) -> None:
            result = self.window._state.get("scan")
            if result is None:
                return
            self.lbl_summary.setText(
                f"Файлов-кандидатов: {len(result.files)} | "
                f"Отклонено JPG без камерного EXIF: {result.rejected_jpgs} | "
                f"Ошибок доступа: {result.access_errors}"
            )
            self.cam_table.setRowCount(0)
            for cs in result.camera_summaries():
                r = self.cam_table.rowCount()
                self.cam_table.insertRow(r)
                vals = [
                    f"{cs.make or '?'} {cs.model or ''}".strip(),
                    str(cs.shoots_estimate),
                    str(cs.counts.get("ARW", 0)),
                    str(cs.counts.get("CR2", 0)),
                    str(cs.counts.get("OTHER_RAW", 0)),
                    str(cs.counts.get("JPG", 0)),
                ]
                for c, v in enumerate(vals):
                    self.cam_table.setItem(r, c, QTableWidgetItem(v))
            self._fill_tree(result.raw_tree)
            stage3 = self.window._state.get("stage3_tab")
            if stage3 is not None:
                stage3.sync_default(str(self._source()))

        def _fill_tree(self, node) -> None:
            self.tree.clear()
            if node is None:
                return

            def add(parent: Optional[QTreeWidgetItem], n) -> QTreeWidgetItem:
                texts = [
                    n.rel_path,
                    str(n.own_raw_count),
                    str(n.recursive_raw_count),
                    f"{n.recursive_raw_bytes / 1048576:.1f}",
                ]
                if parent is None:
                    item = QTreeWidgetItem(texts)
                    self.tree.addTopLevelItem(item)
                else:
                    item = QTreeWidgetItem(parent, texts)
                item.setFlags(item.flags() | Qt.ItemFlag.ItemIsUserCheckable)
                item.setCheckState(0, Qt.CheckState.Unchecked)
                item.setData(0, Qt.ItemDataRole.UserRole, n.rel_path)
                for ch in n.children:
                    add(item, ch)
                return item

            if node.own_raw_count > 0 or not node.children:
                add(None, node)
            else:
                for ch in node.children:
                    add(None, ch)
            self.tree.expandToDepth(0)
            self._update_selected_counter()

        # -- cascading checkboxes ---------------------------------------------
        def _cascade(self, item: QTreeWidgetItem, state) -> None:
            for i in range(item.childCount()):
                child = item.child(i)
                child.setCheckState(0, state)
                self._cascade(child, state)

        def _on_item_changed(self, item: QTreeWidgetItem, _column: int) -> None:
            if self._cascading:
                return
            self._cascading = True
            try:
                state = item.checkState(0)
                if state in (Qt.CheckState.Checked, Qt.CheckState.Unchecked):
                    self._cascade(item, state)
                parent = item.parent()
                while parent is not None:
                    states = [parent.child(i).checkState(0) for i in range(parent.childCount())]
                    if all(s == Qt.CheckState.Checked for s in states):
                        parent.setCheckState(0, Qt.CheckState.Checked)
                    elif all(s == Qt.CheckState.Unchecked for s in states):
                        parent.setCheckState(0, Qt.CheckState.Unchecked)
                    else:
                        parent.setCheckState(0, Qt.CheckState.PartiallyChecked)
                    parent = parent.parent()
            finally:
                self._cascading = False
            self._update_selected_counter()

        def _checked_rel_dirs(self) -> list[str]:
            out: list[str] = []

            def walk(item: QTreeWidgetItem) -> None:
                if item.checkState(0) == Qt.CheckState.Checked:
                    out.append(str(item.data(0, Qt.ItemDataRole.UserRole)))
                for i in range(item.childCount()):
                    walk(item.child(i))

            for i in range(self.tree.topLevelItemCount()):
                walk(self.tree.topLevelItem(i))
            return out

        def _selected_raw_files(self) -> list:
            result = self.window._state.get("scan")
            if result is None:
                return []
            checked = self._checked_rel_dirs()
            if not checked:
                return []

            def under_checked(lf) -> bool:
                rel = lf.rel_path
                return any(rel == c or rel.startswith(c.rstrip("/") + "/") or c == "." for c in checked)

            return [
                lf for lf in result.files
                if (lf.kind == "RAW" or str(lf.kind).endswith("Raw")) and under_checked(lf)
            ]

        def _update_selected_counter(self) -> None:
            files = self._selected_raw_files()
            total_bytes = sum(f.size for f in files)
            self.lbl_selected.setText(
                f"Выбрано RAW: {len(files)} файлов · {total_bytes / 1073741824:.2f} ГБ"
            )

        # -- conversion ---------------------------------------------------------
        def _start_convert(self) -> None:
            if self._running:
                return
            result = self.window._state.get("scan")
            if result is None:
                QMessageBox.warning(self, "Сначала скан", "Выполните сканирование Стадии 1.")
                return
            files = [lf.path for lf in self._selected_raw_files()]
            if not files:
                QMessageBox.warning(self, "Ничего не выбрано", "Отметьте папки с RAW в дереве.")
                return
            profile = self.cmb_profile.currentText()
            src_root = self._source()

            from ..engines.scheduler import AdaptiveScheduler, SchedulerConfig

            scheduler = AdaptiveScheduler(SchedulerConfig(mode="AUTO", max_workers=0))
            scheduler.reset()
            self._scheduler = scheduler
            self._scan_stop = None
            self._scan_pause = None

            def work(progress):
                from ..services.conversion_service import ConversionService

                return ConversionService(src_root).convert_files(
                    files, profile_id=profile, progress_cb=progress, scheduler=scheduler
                )

            self._run(work, self._on_convert_done)

        def _on_convert_done(self, res: dict) -> None:
            self.lbl_progress.setText(
                f"Готово: сконвертировано {res.get('converted', 0)}, пропущено по журналу {res.get('skipped_done', 0)}, "
                f"ошибок {res.get('errors', 0)}, low-res превью {res.get('low_res_previews', 0)}."
            )

        def _run(self, fn, on_done) -> None:
            self._set_running(True)
            worker = _Worker(fn)
            self.window._state["_worker1"] = worker

            def _progress(p):
                if isinstance(p, dict):
                    total = int(p.get("total") or 0)
                    done = int(p.get("done") or 0)
                    self.progress_bar.setMaximum(max(total, 1))
                    self.progress_bar.setValue(done)
                    self.lbl_progress.setText(
                        f"{p.get('stage', '')}: {done}/{total} "
                        f"converted={p.get('converted', '')} errors={p.get('errors', '')}"
                    )
                else:
                    self.lbl_progress.setText(str(p))

            def _done(res):
                self._set_running(False)
                on_done(res)

            def _failed(err):
                self._set_running(False)
                QMessageBox.critical(self, "Ошибка", err)

            worker.progress_obj.connect(_progress)
            worker.finished_work.connect(_done)
            worker.failed_work.connect(_failed)
            worker.start()

    # ------------------------------------------------------------------ Stage 2
    class Stage2Tab(QWidget):
        def __init__(self, window: "RawConMainWindow"):
            super().__init__()
            self.window = window
            layout = QVBoxLayout(self)
            self.rb_leave = QRadioButton("Оставить как есть (Img/ уже рядом с RAW)")
            self.rb_leave.setChecked(True)
            self.rb_organize = QRadioButton("Навести порядок: Год/Месяц/Съёмка/Оригиналы + Img")
            layout.addWidget(self.rb_leave)
            layout.addWidget(self.rb_organize)
            row = QHBoxLayout()
            row.addWidget(QLabel("Порог съёмки (мин):"))
            self.sp_gap = QSpinBox()
            self.sp_gap.setRange(5, 720)
            self.sp_gap.setValue(90)
            row.addWidget(self.sp_gap)
            layout.addLayout(row)
            lbl = QLabel(
                "Только RAW едут в Оригиналы/ (без XMP). Перенос — атомарный os.replace "
                "по сохранённому плану: повторный запуск доиграет остаток, не строя новые SHOOT_ID."
            )
            lbl.setWordWrap(True)
            layout.addWidget(lbl)

            self.banner = QLabel("")
            self.banner.setWordWrap(True)
            self.banner.setStyleSheet(
                "background:#3a3312; color:#ffd97a; border:1px solid #8a6d1f; border-radius:6px; padding:8px;"
            )
            self.banner.setVisible(False)
            layout.addWidget(self.banner)

            self.btn_preview = QPushButton("Показать план (предпросмотр папок)")
            self.btn_preview.clicked.connect(self._preview)
            layout.addWidget(self.btn_preview)

            self.tbl_plan = QTableWidget(0, 5)
            self.tbl_plan.setHorizontalHeaderLabels(["Съёмка", "RAW", "JPG", "Img", "Папка"])
            self.tbl_plan.horizontalHeader().setSectionResizeMode(QHeaderView.ResizeMode.Stretch)
            layout.addWidget(self.tbl_plan, 1)

            row2 = QHBoxLayout()
            self.btn = QPushButton("Выполнить Стадию 2")
            self.btn.clicked.connect(self._execute)
            row2.addWidget(self.btn)
            self.btn_resume = QPushButton("Продолжить незавершённый перенос")
            self.btn_resume.setEnabled(False)
            self.btn_resume.clicked.connect(self._resume)
            row2.addWidget(self.btn_resume)
            layout.addLayout(row2)

            self.progress_bar = QProgressBar()
            self.progress_bar.setMaximum(1)
            layout.addWidget(self.progress_bar)
            self.lbl = QLabel("")
            self.lbl.setWordWrap(True)
            layout.addWidget(self.lbl)
            self._unfinished = None

        def _source(self) -> Path:
            return Path(self.window._state.get("source", ""))

        def refresh_pending(self) -> None:
            src = self._source()
            self._unfinished = None
            if not src.exists():
                self.banner.setVisible(False)
                self.btn_resume.setEnabled(False)
                return
            try:
                from ..services.organizer_service import OrganizerService

                svc = OrganizerService(src, gap_minutes=self.sp_gap.value())
                unfinished = svc.unfinished_plan()
            except Exception:
                unfinished = None
            if unfinished:
                self._unfinished = unfinished
                self.banner.setText(
                    f"Незавершённый план {unfinished['plan_id']}: осталось {unfinished['pending']} из {unfinished['total']} файлов."
                )
                self.banner.setVisible(True)
                self.btn_resume.setEnabled(True)
            else:
                self.banner.setVisible(False)
                self.btn_resume.setEnabled(False)

        def _preview(self) -> None:
            src = self._source()
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", "Сначала укажите источник на Стадии 1.")
                return
            gap = self.sp_gap.value()

            def work(progress):
                from ..services.organizer_service import OrganizerService

                svc = OrganizerService(src, gap_minutes=gap)
                plan = svc.build_plan(persist=False)
                return {
                    "shoots": [
                        {"session_id": s.session_id, "rel_dir": s.rel_dir,
                         "started_at": s.started_at, "ended_at": s.ended_at}
                        for s in plan.shoots
                    ],
                    "items": [
                        {"dst": str(i.dst), "kind": i.kind} for i in plan.items
                    ],
                }

            worker = _Worker(work)
            self.window._state["_worker2p"] = worker
            self.btn_preview.setEnabled(False)

            def _done(r):
                self.btn_preview.setEnabled(True)
                self.tbl_plan.setRowCount(0)
                items = r.get("items", [])
                for s in r.get("shoots", []):
                    rel = s["rel_dir"]
                    kinds = [i["kind"] for i in items if rel.split("/")[-1] in i["dst"]]
                    row = self.tbl_plan.rowCount()
                    self.tbl_plan.insertRow(row)
                    vals = [
                        s["session_id"],
                        str(kinds.count("raw")),
                        str(kinds.count("jpg")),
                        str(kinds.count("img")),
                        rel,
                    ]
                    for c, v in enumerate(vals):
                        self.tbl_plan.setItem(row, c, QTableWidgetItem(v))

            def _failed(e):
                self.btn_preview.setEnabled(True)
                QMessageBox.critical(self, "Ошибка предпросмотра", e)

            worker.finished_work.connect(_done)
            worker.failed_work.connect(_failed)
            worker.start()

        def _run_with(self, resume: bool) -> None:
            if resume:
                work_plan = None
            src = self._source()
            gap = self.sp_gap.value()

            def work(progress):
                from ..services.organizer_service import OrganizerService

                svc = OrganizerService(src, gap_minutes=gap)
                if resume:
                    return svc.resume(progress_cb=progress)
                plan = svc.build_plan()
                self.window._state["organize_plan"] = plan
                return svc.execute_plan(plan.plan_id, progress_cb=progress)

            worker = _Worker(work)
            self.window._state["_worker2"] = worker

            def _progress(p):
                if isinstance(p, dict):
                    total = int(p.get("total") or 0)
                    done = int(p.get("done") or 0)
                    self.progress_bar.setMaximum(max(total, 1))
                    self.progress_bar.setValue(done)
                    self.lbl.setText(
                        f"{p.get('stage', '')}: {done}/{total} moved={p.get('moved', '')}"
                    )

            def _done(r):
                self.btn.setEnabled(True)
                self.btn_resume.setEnabled(True)
                self.lbl.setText(
                    f"Стадия 2: moved={r.get('moved')} already={r.get('already_moved')} "
                    f"errors={r.get('errors')} pending={r.get('pending_remaining')} (plan {r.get('plan_id')})"
                )
                self.refresh_pending()

            def _failed(e):
                self.btn.setEnabled(True)
                QMessageBox.critical(self, "Ошибка", e)

            self.btn.setEnabled(False)
            self.btn_resume.setEnabled(False)
            worker.progress_obj.connect(_progress)
            worker.finished_work.connect(_done)
            worker.failed_work.connect(_failed)
            worker.start()

        def _execute(self) -> None:
            src = self._source()
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", "Сначала укажите источник на Стадии 1.")
                return
            if not self.rb_organize.isChecked():
                self.lbl.setText("Выбрано «Оставить как есть».")
                return
            if self._unfinished:
                ans = QMessageBox.question(
                    self, "Незавершённый план",
                    f"Есть незавершённый план {self._unfinished['plan_id']}: "
                    f"{self._unfinished['pending']}/{self._unfinished['total']} осталось. Продолжить его?",
                )
                if ans == QMessageBox.StandardButton.Yes:
                    self._run_with(resume=True)
                    return
            self._run_with(resume=False)

        def _resume(self) -> None:
            src = self._source()
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", "Сначала укажите источник на Стадии 1.")
                return
            self._run_with(resume=True)

    # ------------------------------------------------------------------ Stage 3
    class Stage3Tab(QWidget):
        def __init__(self, window: "RawConMainWindow"):
            super().__init__()
            self.window = window
            layout = QVBoxLayout(self)
            row = QHBoxLayout()
            self.edit_target = QLineEdit()
            btn = QPushButton("Выбрать папку…")
            btn.clicked.connect(self._browse)
            row.addWidget(QLabel("Целевой узел:"))
            row.addWidget(self.edit_target, 1)
            row.addWidget(btn)
            layout.addLayout(row)
            lbl = QLabel(
                "В PHOTO/ копируются только Img; RAW остаются на исходных томах. "
                "Повторный запуск идемпотентен по stat-идентичности (том+путь+размер+mtime)."
            )
            lbl.setWordWrap(True)
            layout.addWidget(lbl)
            self.chk_deploy = QCheckBox("Скопировать RawCon.exe и runtime рядом с базой")
            self.chk_deploy.setChecked(True)
            layout.addWidget(self.chk_deploy)
            self.btn = QPushButton("Собрать / обновить базу")
            self.btn.clicked.connect(self._execute)
            layout.addWidget(self.btn)
            self.progress_bar = QProgressBar()
            self.progress_bar.setMaximum(1)
            layout.addWidget(self.progress_bar)
            self.lbl = QLabel("")
            self.lbl.setWordWrap(True)
            layout.addWidget(self.lbl)

        def _browse(self) -> None:
            d = QFileDialog.getExistingDirectory(self, "Целевой диск/папка узла RawCon")
            if d:
                self.edit_target.setText(d)

        def sync_default(self, source: str = "") -> None:
            src = source or self.window._state.get("source", "")
            if src and not self.edit_target.text():
                anchor = Path(src).anchor or "C:\\"
                self.edit_target.setText(str(Path(anchor) / "RawCon"))

        def _execute(self) -> None:
            src = Path(self.window._state.get("source", ""))
            target = Path((self.edit_target.text() or "").strip())
            if not src.exists() or not str(target):
                QMessageBox.warning(self, "Ошибка", "Укажите источник и целевой узел.")
                return
            deploy_flag = self.chk_deploy.isChecked()

            def work(progress):
                from ..services.assembler_service import AssemblerService

                return AssemblerService().assemble(src, target, progress_cb=progress, deploy=deploy_flag)

            worker = _Worker(work)
            self.window._state["_worker3"] = worker

            def _progress(p):
                if isinstance(p, dict):
                    total = int(p.get("total") or 0)
                    done = int(p.get("done") or 0)
                    self.progress_bar.setMaximum(max(total, 1))
                    self.progress_bar.setValue(done)
                    self.lbl.setText(f"{p.get('stage', '')}: {done}/{total} copied={p.get('copied', '')} errors={p.get('errors', '')}")

            def _done(r):
                self.btn.setEnabled(True)
                self.lbl.setText(
                    "Сборка завершена: "
                    f"новых фото {r.get('photos_new')}, локаций добавлено {r.get('locations_added')}, "
                    f"Img скопировано {r.get('derivatives_copied')}, уже было {r.get('derivatives_registered_existing')}, "
                    f"без дериватива {r.get('derivatives_skipped')}, ошибок {r.get('errors')}. "
                    f"Портативный exe рядом с базой: {r.get('deployed_portable')}."
                )
                search = self.window._state.get("search_tab")
                if search is not None:
                    search.set_db_root(str(target))
                    search.refresh_cameras()
                    search.do_search()

            def _failed(e):
                self.btn.setEnabled(True)
                QMessageBox.critical(self, "Ошибка сборки", e)

            self.btn.setEnabled(False)
            worker.progress_obj.connect(_progress)
            worker.finished_work.connect(_done)
            worker.failed_work.connect(_failed)
            worker.start()

    # ------------------------------------------------------------------ Search
    class SearchTab(QWidget):
        """Archive search & browser (the Python counterpart of the Rust Web UI tab)."""

        def __init__(self, window: "RawConMainWindow"):
            super().__init__()
            self.window = window
            self._thumb_cache: "OrderedDict[str, QPixmap]" = OrderedDict()
            self._max_cache = 120
            self._photos: list[dict] = []
            layout = QVBoxLayout(self)

            row = QHBoxLayout()
            self.edit_dbroot = QLineEdit()
            self.edit_dbroot.setText(self._default_db_root())
            btn_browse = QPushButton("Папка узла…")
            btn_browse.clicked.connect(self._browse_db)
            row.addWidget(QLabel("База (папка узла):"))
            row.addWidget(self.edit_dbroot, 1)
            row.addWidget(btn_browse)
            layout.addLayout(row)

            row2 = QHBoxLayout()
            row2.addWidget(QLabel("Камера:"))
            self.cmb_camera = QComboBox()
            self.cmb_camera.addItem("Все", "")
            row2.addWidget(self.cmb_camera)
            row2.addWidget(QLabel("Год:"))
            self.edit_year = QLineEdit()
            self.edit_year.setFixedWidth(60)
            row2.addWidget(self.edit_year)
            row2.addWidget(QLabel("Месяц:"))
            self.edit_month = QLineEdit()
            self.edit_month.setFixedWidth(44)
            row2.addWidget(self.edit_month)
            row2.addWidget(QLabel("Поиск:"))
            self.edit_q = QLineEdit()
            self.edit_q.setPlaceholderText("имя файла / SHOOT id")
            row2.addWidget(self.edit_q, 1)
            self.btn_search = QPushButton("Найти")
            self.btn_search.clicked.connect(self.do_search)
            row2.addWidget(self.btn_search)
            layout.addLayout(row2)

            splitter = QSplitter(Qt.Orientation.Horizontal)
            self.lst_sessions = QListWidget()
            self.lst_sessions.setMaximumWidth(340)
            self.lst_sessions.currentItemChanged.connect(lambda cur, _p: self._on_session_changed(cur))
            splitter.addWidget(self.lst_sessions)

            right = QWidget()
            rlay = QVBoxLayout(right)
            self.lbl_meta = QLabel("Выберите съёмку")
            self.lbl_meta.setWordWrap(True)
            rlay.addWidget(self.lbl_meta)
            self.thumbs = QListWidget()
            self.thumbs.setViewMode(QListWidget.ViewMode.IconMode)
            self.thumbs.setIconSize(QSize(168, 124))
            self.thumbs.setResizeMode(QListWidget.ResizeMode.Adjust)
            self.thumbs.currentItemChanged.connect(lambda cur, _p: self._on_photo_current(cur))
            self.thumbs.itemDoubleClicked.connect(lambda it: self._show_full(it))
            rlay.addWidget(self.thumbs, 1)
            self.btn_open = QPushButton("Открыть оригинал в Проводнике")
            self.btn_open.setEnabled(False)
            self.btn_open.clicked.connect(self._open_original)
            rlay.addWidget(self.btn_open)
            splitter.addWidget(right)
            splitter.setSizes([300, 700])
            layout.addWidget(splitter, 1)
            self.lbl_info = QLabel("")
            layout.addWidget(self.lbl_info)

        # -- helpers ---------------------------------------------------------
        def _default_db_root(self) -> str:
            try:
                from ..core.portable import resolve_archive_root

                return str(resolve_archive_root())
            except Exception:
                return ""

        def set_db_root(self, root: str) -> None:
            if root:
                self.edit_dbroot.setText(root)

        def _db_path(self) -> Path:
            return Path(self.edit_dbroot.text().strip()) / ".photon" / "photon.db"

        def _connect(self):
            import sqlite3

            db = self._db_path()
            if not db.exists():
                return None
            conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            return conn

        def has_sessions(self) -> bool:
            conn = self._connect()
            if conn is None:
                return False
            try:
                n = conn.execute(
                    "SELECT COUNT(*) FROM sessions WHERE status='ACTIVE'"
                ).fetchone()[0]
                return n > 0
            except Exception:
                return False
            finally:
                conn.close()

        def _browse_db(self) -> None:
            d = QFileDialog.getExistingDirectory(self, "Папка портативного узла (с .photon/photon.db)")
            if d:
                self.edit_dbroot.setText(d)
                self.refresh_cameras()
                self.do_search()

        def refresh_cameras(self) -> None:
            conn = self._connect()
            if conn is None:
                return
            try:
                rows = conn.execute(
                    "SELECT DISTINCT camera_model FROM photos WHERE camera_model IS NOT NULL AND camera_model<>'' ORDER BY 1"
                ).fetchall()
                cur = self.cmb_camera.currentData() or ""
                self.cmb_camera.clear()
                self.cmb_camera.addItem("Все", "")
                for r in rows:
                    self.cmb_camera.addItem(str(r[0]), str(r[0]))
                idx = self.cmb_camera.findData(cur)
                if idx >= 0:
                    self.cmb_camera.setCurrentIndex(idx)
            except Exception:
                pass
            finally:
                conn.close()

        def do_search(self) -> None:
            conn = self._connect()
            if conn is None:
                self.lbl_info.setText("База не найдена: укажите папку узла с .photon/photon.db")
                self.lst_sessions.clear()
                self.thumbs.clear()
                return
            camera = self.cmb_camera.currentData() or ""
            year = self.edit_year.text().strip()
            month = self.edit_month.text().strip()
            q = self.edit_q.text().strip()
            sql = (
                "SELECT s.session_id, s.short_id, s.date_folder, s.started_at, "
                "s.camera_model, s.photo_count, s.completeness_status, s.relative_dir "
                "FROM sessions s WHERE s.status='ACTIVE'"
            )
            params: list = []
            if camera:
                sql += " AND EXISTS (SELECT 1 FROM photos p WHERE p.session_id=s.session_id AND p.camera_model=?)"
                params.append(camera)
            if year:
                sql += " AND substr(s.date_folder,1,4)=?"
                params.append(year)
            if month:
                sql += " AND substr(s.date_folder,6,2)=?"
                params.append(month.rjust(2, "0"))
            if q:
                like = f"%{q}%"
                sql += (
                    " AND (s.session_id LIKE ? OR s.short_id LIKE ? OR EXISTS "
                    "(SELECT 1 FROM original_locations ol WHERE ol.photo_id IN "
                    "(SELECT photo_id FROM photos p2 WHERE p2.session_id=s.session_id) "
                    "AND ol.original_filename LIKE ?))"
                )
                params.extend([like, like, like])
            sql += " ORDER BY s.started_at DESC"
            try:
                rows = conn.execute(sql, params).fetchall()
            except Exception as e:
                self.lbl_info.setText(f"Ошибка запроса: {e}")
                conn.close()
                return
            conn.close()
            self.lst_sessions.clear()
            for r in rows:
                label = (
                    f"{r['session_id']} · {r['date_folder']} · {r['camera_model'] or '?'} · "
                    f"{r['photo_count']} кадров"
                )
                item = QListWidgetItem(label)
                item.setData(Qt.ItemDataRole.UserRole, dict(r))
                self.lst_sessions.addItem(item)
            self.lbl_info.setText(f"Съёмок найдено: {len(rows)}")
            if rows:
                self.lst_sessions.setCurrentRow(0)
                self._on_session_changed(self.lst_sessions.currentItem())

        def _on_session_changed(self, item) -> None:
            self.thumbs.clear()
            self._photos = []
            self.btn_open.setEnabled(False)
            if item is None:
                return
            sess = item.data(Qt.ItemDataRole.UserRole) or {}
            sid = sess.get("session_id")
            self.lbl_meta.setText(
                f"{sid} · {sess.get('date_folder', '')} · {sess.get('camera_model') or '?'} · "
                f"статус: {sess.get('completeness_status', '')}"
            )
            conn = self._connect()
            if conn is None or not sid:
                return
            try:
                rows = conn.execute(
                    """
                    SELECT p.photo_id, p.capture_time, p.camera_model, p.iso,
                           p.exposure_time, p.f_number, p.frame_seq,
                           (SELECT ol.original_filename FROM original_locations ol
                             WHERE ol.photo_id=p.photo_id LIMIT 1) AS filename,
                           (SELECT d.relative_path FROM derivatives d
                             WHERE d.photo_id=p.photo_id ORDER BY d.derivative_id LIMIT 1) AS deriv
                    FROM photos p WHERE p.session_id=? ORDER BY p.frame_seq
                    """,
                    (sid,),
                ).fetchall()
            except Exception:
                rows = []
            finally:
                conn.close()
            root = Path(self.edit_dbroot.text().strip())
            for r in rows:
                ph = dict(r)
                self._photos.append(ph)
                if not ph.get("deriv"):
                    continue
                full = root / ph["deriv"]
                if not full.exists():
                    continue
                pix = self._thumb(full)
                if pix.isNull():
                    continue
                item_th = QListWidgetItem(QIcon(pix), ph.get("filename") or ph["photo_id"])
                item_th.setData(Qt.ItemDataRole.UserRole, ph)
                self.thumbs.addItem(item_th)

        def _thumb(self, full: Path) -> QPixmap:
            key = str(full)
            if key in self._thumb_cache:
                self._thumb_cache.move_to_end(key)
                return self._thumb_cache[key]
            try:
                pix = decode_image_to_qpixmap(full, max_dim=320)
            except Exception:
                return QPixmap()
            self._thumb_cache[key] = pix
            while len(self._thumb_cache) > self._max_cache:
                self._thumb_cache.popitem(last=False)
            return pix

        def _current_photo(self) -> Optional[dict]:
            item = self.thumbs.currentItem()
            if item is None:
                return None
            return item.data(Qt.ItemDataRole.UserRole)

        def _on_photo_current(self, item) -> None:
            ph = self._current_photo()
            if not ph:
                self.btn_open.setEnabled(False)
                return
            self.lbl_meta.setText(
                f"{ph.get('filename') or ph['photo_id']} · {ph.get('capture_time') or ''} · "
                f"{ph.get('camera_model') or ''} · ISO {ph.get('iso') or '—'} · "
                f"{ph.get('exposure_time') or ''} f/{ph.get('f_number') or '—'}"
            )
            self.btn_open.setEnabled(True)

        def _show_full(self, item: QListWidgetItem) -> None:
            ph = item.data(Qt.ItemDataRole.UserRole) or {}
            rel = ph.get("deriv")
            if not rel:
                return
            full = Path(self.edit_dbroot.text().strip()) / rel
            try:
                pix = decode_image_to_qpixmap(full)
            except Exception as e:
                QMessageBox.warning(self, "Ошибка", str(e))
                return
            dlg = QDialog(self)
            dlg.setWindowTitle(ph.get("filename") or ph.get("photo_id", ""))
            lay = QVBoxLayout(dlg)
            lbl = QLabel()
            lbl.setPixmap(pix.scaled(1000, 800, Qt.AspectRatioMode.KeepAspectRatio,
                                     Qt.TransformationMode.SmoothTransformation))
            lay.addWidget(lbl)
            dlg.exec()

        def _open_original(self) -> None:
            ph = self._current_photo()
            if not ph:
                return
            conn = self._connect()
            path = None
            if conn is not None:
                try:
                    rows = conn.execute(
                        """
                        SELECT v.mount_point, ol.relative_path, v.status AS vol_status, ol.status AS loc_status
                        FROM original_locations ol JOIN volumes v ON v.volume_id=ol.volume_id
                        WHERE ol.photo_id=?
                        """,
                        (ph["photo_id"],),
                    ).fetchall()
                    for r in rows:
                        cand = Path(r["mount_point"]) / r["relative_path"]
                        if r["vol_status"] == "ONLINE" and cand.exists():
                            path = cand
                            break
                except Exception:
                    path = None
                finally:
                    conn.close()
            if path is None:
                QMessageBox.information(
                    self, "Оригинал недоступен",
                    "Исходный том отключён (OFFLINE) или файл не найден.",
                )
                return
            subprocess.Popen(["explorer", f"/select,{path}"])

    # ------------------------------------------------------------------ Main
    class RawConMainWindow(QMainWindow):
        def __init__(self):
            super().__init__()
            self._state: dict = {}
            self.setWindowTitle("RawCon — трёхстадийный конвейер")
            self.resize(1200, 800)
            central = QWidget()
            layout = QVBoxLayout(central)
            self.tabs = QTabWidget()
            self.stage1 = Stage1Tab(self)
            self.stage2 = Stage2Tab(self)
            self.stage3 = Stage3Tab(self)
            self.search_tab = SearchTab(self)
            self._state["stage3_tab"] = self.stage3
            self._state["search_tab"] = self.search_tab
            self.tabs.addTab(self.stage1, "1. Диск и конвертация")
            self.tabs.addTab(self.stage2, "2. Наведение порядка")
            self.tabs.addTab(self.stage3, "3. Сборка портативной базы")
            self.tabs.addTab(self.search_tab, "4. Поиск и просмотр архива")
            self.tabs.currentChanged.connect(self._on_tab_changed)
            layout.addWidget(self.tabs)
            self.setCentralWidget(central)
            self.statusBar().showMessage("Готово")
            # Startup logic: open Search immediately when a populated DB sits
            # next to the executable; otherwise start at Stage 1.
            try:
                self.search_tab.refresh_cameras()
                if self.search_tab.has_sessions():
                    self.tabs.setCurrentWidget(self.search_tab)
                    self.search_tab.do_search()
            except Exception:
                pass

        def _on_tab_changed(self, idx: int) -> None:
            w = self.tabs.widget(idx)
            if w is self.stage2:
                self.stage2.refresh_pending()
            elif w is self.stage3:
                self.stage3.sync_default()
            elif w is self.search_tab:
                self.search_tab.refresh_cameras()
                self.search_tab.do_search()

    # Backwards-compatible alias (former wizard name).
    RawConWizard = RawConMainWindow


def run_wizard() -> int:
    if not _HAS_QT:  # pragma: no cover
        raise RuntimeError("PySide6 is not installed: pip install PySide6 (or use `app.py cli ...`)")
    import sys

    from PySide6.QtGui import QColor, QPalette
    from PySide6.QtWidgets import QApplication, QMessageBox

    from ..core.portable import ArchiveLock, resolve_archive_root

    app = QApplication(sys.argv)
    app.setStyle("Fusion")
    # Dark modern palette.
    pal = QPalette()
    try:
        from PySide6.QtGui import QPalette as _Pal

        R = _Pal.ColorRole
        pal.setColor(R.Window, QColor(27, 30, 36))
        pal.setColor(R.WindowText, QColor(230, 233, 238))
        pal.setColor(R.Base, QColor(18, 20, 24))
        pal.setColor(R.AlternateBase, QColor(32, 37, 44))
        pal.setColor(R.Text, QColor(230, 233, 238))
        pal.setColor(R.Button, QColor(38, 43, 52))
        pal.setColor(R.ButtonText, QColor(230, 233, 238))
        pal.setColor(R.Highlight, QColor(10, 100, 216))
        pal.setColor(R.HighlightedText, QColor(255, 255, 255))
        pal.setColor(R.ToolTipBase, QColor(18, 20, 24))
        pal.setColor(R.ToolTipText, QColor(230, 233, 238))
    except Exception:
        try:
            pal.setColor(QPalette.Window, QColor(27, 30, 36))
            pal.setColor(QPalette.WindowText, QColor(230, 233, 238))
            pal.setColor(QPalette.Base, QColor(18, 20, 24))
            pal.setColor(QPalette.Text, QColor(230, 233, 238))
            pal.setColor(QPalette.Button, QColor(38, 43, 52))
            pal.setColor(QPalette.ButtonText, QColor(230, 233, 238))
            pal.setColor(QPalette.Highlight, QColor(10, 100, 216))
        except Exception:
            pass
    app.setPalette(pal)

    lock = ArchiveLock(resolve_archive_root())
    try:
        lock.acquire()
    except RuntimeError as e:
        QMessageBox.critical(None, "RawCon уже запущен", str(e))
        return 2
    window = RawConMainWindow()
    app.aboutToQuit.connect(lock.release)
    window.show()
    try:
        return int(app.exec())
    finally:
        lock.release()
