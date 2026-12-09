"""RawCon 3-step wizard (replaces the former 5-tab PHOTON UI).

Stage 1: pick disk → light scan → camera summary + RAW directory tree →
         selective conversion into Img/
Stage 2: leave as-is, or organize Год/Месяц/Съёмка/Оригиналы|Img by move plan
Stage 3: assemble the portable RawCon node (only Img into central PHOTO/)

PySide6 is imported lazily/guarded so the package stays importable (and the
core testable) without the UI stack.
"""

from __future__ import annotations

from pathlib import Path
from typing import Callable, Optional

try:
    from PySide6.QtCore import Qt, QThread, Signal
    from PySide6.QtWidgets import (
        QComboBox,
        QFileDialog,
        QHBoxLayout,
        QLabel,
        QMessageBox,
        QPushButton,
        QRadioButton,
        QSpinBox,
        QTreeWidget,
        QTreeWidgetItem,
        QVBoxLayout,
        QWidget,
        QWizard,
        QWizardPage,
    )

    _HAS_QT = True
except Exception:  # pragma: no cover - exercised only without PySide6
    _HAS_QT = False


if _HAS_QT:

    class _Worker(QThread):
        progress = Signal(object)
        finished = Signal(dict)
        failed = Signal(str)

        def __init__(self, fn: Callable[[Callable[[dict], None]], dict]):
            super().__init__()
            self._fn = fn

        def run(self):  # noqa: D102
            try:
                result = self._fn(self.progress.emit)
                self.finished.emit(result or {})
            except Exception as e:  # noqa: BLE001
                self.failed.emit(str(e))

    class Stage1Page(QWizardPage):
        def __init__(self, wizard: "RawConWizard"):
            super().__init__()
            self.wizard = wizard
            self.setTitle("Стадия 1 — диск, скан и конвертация")
            layout = QVBoxLayout(self)

            row = QHBoxLayout()
            row.addWidget(QLabel("Диск:"))
            self.cmb_drives = QComboBox()
            self.cmb_drives.currentIndexChanged.connect(self._on_drive_changed)
            row.addWidget(self.cmb_drives, 1)
            layout.addLayout(row)
            self._fill_drives()

            row2 = QHBoxLayout()
            self.edit_source = None  # set below (keeps linters quiet)
            from PySide6.QtWidgets import QLineEdit

            self.edit_source = QLineEdit()
            self.edit_source.setText(self.wizard._state.get("source", ""))
            btn_browse = QPushButton("Выбрать папку…")
            btn_browse.clicked.connect(self._browse)
            row2.addWidget(QLabel("Источник:"))
            row2.addWidget(self.edit_source, 1)
            row2.addWidget(btn_browse)
            layout.addLayout(row2)

            self.btn_scan = QPushButton("Сканировать (лёгкий, без хэширования)")
            self.btn_scan.clicked.connect(self._start_scan)
            layout.addWidget(self.btn_scan)

            # Pause/Stop controls for the running scan or conversion.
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

            self.tree = QTreeWidget()
            self.tree.setHeaderLabels(["Директория (RAW)", "Файлов RAW (своих)", "Файлов RAW (всего)", "Объём RAW (рекурсивно, MB)"])
            layout.addWidget(self.tree, 1)

            row3 = QHBoxLayout()
            from ..engines.base import PROFILES

            self.cmb_profile = QComboBox()
            self.cmb_profile.addItems(list(PROFILES.keys()))
            self.cmb_profile.setCurrentText("BALANCED")
            self.btn_convert = QPushButton("Сконвертировать RAW отмеченного в Img/")
            self.btn_convert.clicked.connect(self._start_convert)
            row3.addWidget(QLabel("Профиль:"))
            row3.addWidget(self.cmb_profile)
            row3.addWidget(self.btn_convert, 1)
            layout.addLayout(row3)
            self.lbl_progress = QLabel("")
            self.lbl_progress.setWordWrap(True)
            layout.addWidget(self.lbl_progress)

        def _fill_drives(self) -> None:
            try:
                from ..core.volume_registry import list_connected_volumes

                vols = list_connected_volumes()
            except Exception:
                vols = []
            self.cmb_drives.clear()
            for v in vols:
                self.cmb_drives.addItem(f"{v.mount_point}  {v.label or ''}  (свободно {v.free_bytes // 1073741824} GB)")
                self.cmb_drives.setItemData(self.cmb_drives.count() - 1, v.mount_point)
            if not vols:
                self.cmb_drives.addItem("C:\\")

        def _on_drive_changed(self) -> None:
            mp = self.cmb_drives.currentData()
            if mp and self.edit_source is not None:
                self.edit_source.setText(mp)

        def _browse(self) -> None:
            d = QFileDialog.getExistingDirectory(self, "Выберите диск или директорию")
            if d:
                self.edit_source.setText(d)

        def _source(self) -> Path:
            return Path((self.edit_source.text() or "").strip())

        def _set_running(self, running: bool) -> None:
            self._running = running
            self.btn_scan.setEnabled(not running)
            self.btn_convert.setEnabled(not running)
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
                self._scan_pause.set()  # unblock a paused wait

        def _start_scan(self) -> None:
            if self._running:
                return
            src = self._source()
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", f"Путь не найден: {src}")
                return
            self.wizard._state["source"] = str(src)
            import threading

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
                self.wizard._state["scan"] = result
                return {"files": len(result.files)}

            self._run(work, self._on_scan_done)

        def _on_scan_done(self, _res: dict) -> None:
            result = self.wizard._state.get("scan")
            if result is None:
                return
            lines = [
                f"Файлов-кандидатов: {len(result.files)} | Отклонено JPG без камерного EXIF: {result.rejected_jpgs} | Ошибок доступа: {result.access_errors}"
            ]
            for cs in result.camera_summaries():
                lines.append(
                    f"• {cs.make or '?'} {cs.model or '?'}: ARW {cs.counts.get('ARW', 0)}, CR2 {cs.counts.get('CR2', 0)}, OTHER_RAW {cs.counts.get('OTHER_RAW', 0)}, JPG {cs.counts.get('JPG', 0)}, съёмок ≈ {cs.shoots_estimate}"
                )
            self.lbl_summary.setText("\n".join(lines))
            self._fill_tree(result.raw_tree)

        def _fill_tree(self, node) -> None:
            self.tree.clear()
            if node is None:
                return

            def add(parent: Optional[QTreeWidgetItem], n) -> QTreeWidgetItem:
                label = n.rel_path
                item = QTreeWidgetItem(parent, [
                    label,
                    str(n.own_raw_count),
                    str(n.recursive_raw_count),
                    f"{n.recursive_raw_bytes / 1048576:.1f}",
                ])
                item.setFlags(item.flags() | Qt.ItemFlag.ItemIsUserCheckable)
                item.setCheckState(0, Qt.CheckState.Unchecked)
                item.setData(0, Qt.ItemDataRole.UserRole, n.rel_path)
                for ch in n.children:
                    add(item, ch)
                return item

            # Root fix: when RAW files sit directly in the scanned root (or
            # there are no subdirectories at all) the root node itself must
            # be shown, otherwise the tree looks empty.
            if node.own_raw_count > 0 or not node.children:
                add(None, node)
            else:
                for ch in node.children:
                    add(None, ch)
            self.tree.expandAll()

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

        def _start_convert(self) -> None:
            if self._running:
                return
            result = self.wizard._state.get("scan")
            if result is None:
                QMessageBox.warning(self, "Сначала скан", "Выполните сканирование Стадии 1.")
                return
            checked = self._checked_rel_dirs()
            if not checked:
                QMessageBox.warning(self, "Ничего не выбрано", "Отметьте папки с RAW в дереве.")
                return
            root: Path = result.source_root

            def under_checked(lf) -> bool:
                rel = lf.rel_path
                return any(rel == c or rel.startswith(c.rstrip("/") + "/") or c == "." for c in checked)

            # Stage 1 converts RAW only; camera JPGs go to Img/ as-is at Stage 2/3.
            files = [lf.path for lf in result.files if lf.kind == "RAW" and under_checked(lf)]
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
                f"Готово: сконвертировано {res.get('converted', 0)}, пропущено по журналу {res.get('skipped_done', 0)}, ошибок {res.get('errors', 0)}."
            )

        def _run(self, fn, on_done) -> None:
            self._set_running(True)
            worker = _Worker(fn)
            self.wizard._state["_worker1"] = worker
            worker.progress.connect(
                lambda p: self.lbl_progress.setText(
                    f"{p.get('stage', '')}: {p.get('done', '')}/{p.get('total', '')} converted={p.get('converted', '')} errors={p.get('errors', '')}"
                    if isinstance(p, dict)
                    else str(p)
                )
            )

            def _done(res):
                self._set_running(False)
                on_done(res)

            def _failed(err):
                self._set_running(False)
                QMessageBox.critical(self, "Ошибка", err)

            worker.finished.connect(_done)
            worker.failed.connect(_failed)
            worker.start()

    class Stage2Page(QWizardPage):
        def __init__(self, wizard: "RawConWizard"):
            super().__init__()
            self.wizard = wizard
            self.setTitle("Стадия 2 — наведение порядка (опционально)")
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
            self.btn = QPushButton("Выполнить Стадию 2")
            self.btn.clicked.connect(self._execute)
            layout.addWidget(self.btn)
            self.lbl = QLabel("")
            self.lbl.setWordWrap(True)
            layout.addWidget(self.lbl)

        def _execute(self) -> None:
            src = Path(self.wizard._state.get("source", ""))
            if not src.exists():
                QMessageBox.warning(self, "Ошибка", "Сначала укажите источник на Стадии 1.")
                return
            if not self.rb_organize.isChecked():
                self.lbl.setText("Выбрано «Оставить как есть».")
                return
            from ..services.organizer_service import OrganizerService

            svc = OrganizerService(src, gap_minutes=self.sp_gap.value())
            unfinished = svc.unfinished_plan()
            resume = False
            if unfinished:
                ans = QMessageBox.question(
                    self,
                    "Незавершённый план",
                    f"Есть незавершённый план {unfinished['plan_id']}: {unfinished['pending']}/{unfinished['total']} осталось. Продолжить его?",
                )
                resume = ans == QMessageBox.StandardButton.Yes
            gap = self.sp_gap.value()

            def work(progress):
                if resume:
                    return svc.resume(progress_cb=progress)
                plan = svc.build_plan()
                self.wizard._state["organize_plan"] = plan
                return svc.execute_plan(plan.plan_id, progress_cb=progress)

            worker = _Worker(work)
            self.wizard._state["_worker2"] = worker
            worker.progress.connect(
                lambda p: self.lbl.setText(f"{p.get('stage', '')}: {p.get('done', '')}/{p.get('total', '')} moved={p.get('moved', '')}")
                if isinstance(p, dict)
                else None
            )

            def _done2(r):
                self.btn.setEnabled(True)
                self.lbl.setText(
                    f"Стадия 2: moved={r.get('moved')} already={r.get('already_moved')} errors={r.get('errors')} pending={r.get('pending_remaining')} (plan {r.get('plan_id')})"
                )

            def _failed2(e):
                self.btn.setEnabled(True)
                QMessageBox.critical(self, "Ошибка", e)

            self.btn.setEnabled(False)
            worker.finished.connect(_done2)
            worker.failed.connect(_failed2)
            worker.start()

    class Stage3Page(QWizardPage):
        def __init__(self, wizard: "RawConWizard"):
            super().__init__()
            self.wizard = wizard
            self.setTitle("Стадия 3 — сборка портативного узла RawCon")
            layout = QVBoxLayout(self)
            from PySide6.QtWidgets import QCheckBox, QLineEdit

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
            self.lbl = QLabel("")
            self.lbl.setWordWrap(True)
            layout.addWidget(self.lbl)

        def _browse(self) -> None:
            d = QFileDialog.getExistingDirectory(self, "Целевой диск/папка узла RawCon")
            if d:
                self.edit_target.setText(d)

        def initializePage(self) -> None:  # noqa: N802 (Qt camelCase)
            src = self.wizard._state.get("source", "")
            if src and not self.edit_target.text():
                anchor = Path(src).anchor or "C:\\"
                self.edit_target.setText(str(Path(anchor) / "RawCon"))

        def _execute(self) -> None:
            src = Path(self.wizard._state.get("source", ""))
            target = Path((self.edit_target.text() or "").strip())
            if not src.exists() or not str(target):
                QMessageBox.warning(self, "Ошибка", "Укажите источник и целевой узел.")
                return

            deploy_flag = self.chk_deploy.isChecked()

            def work(progress):
                from ..services.assembler_service import AssemblerService

                return AssemblerService().assemble(src, target, progress_cb=progress, deploy=deploy_flag)

            worker = _Worker(work)
            self.wizard._state["_worker3"] = worker
            worker.progress.connect(
                lambda p: self.lbl.setText(f"{p.get('stage', '')}: {p.get('done', '')}/{p.get('total', '')} copied={p.get('copied', '')} errors={p.get('errors', '')}")
                if isinstance(p, dict)
                else None
            )

            def _done3(r):
                self.btn.setEnabled(True)
                self.lbl.setText(
                    "Сборка завершена: "
                    f"новых фото {r.get('photos_new')}, локаций добавлено {r.get('locations_added')}, "
                    f"Img скопировано {r.get('derivatives_copied')}, уже было {r.get('derivatives_registered_existing')}, "
                    f"без дериватива {r.get('derivatives_skipped')}, ошибок {r.get('errors')}. "
                    f"Портативный exe рядом с базой: {r.get('deployed_portable')}."
                )

            def _failed3(e):
                self.btn.setEnabled(True)
                QMessageBox.critical(self, "Ошибка сборки", e)

            self.btn.setEnabled(False)
            worker.finished.connect(_done3)
            worker.failed.connect(_failed3)
            worker.start()

    class RawConWizard(QWizard):
        def __init__(self):
            super().__init__()
            self._state: dict = {}
            self.setWindowTitle("RawCon — трёхстадийный конвейер")
            self.resize(980, 680)
            self.addPage(Stage1Page(self))
            self.addPage(Stage2Page(self))
            self.addPage(Stage3Page(self))


def run_wizard() -> int:
    if not _HAS_QT:  # pragma: no cover
        raise RuntimeError("PySide6 is not installed: pip install PySide6 (or use `app.py cli ...`)")
    import sys

    from PySide6.QtWidgets import QApplication, QMessageBox

    from ..core.portable import ArchiveLock, resolve_archive_root

    app = QApplication(sys.argv)
    lock = ArchiveLock(resolve_archive_root())
    try:
        lock.acquire()
    except RuntimeError as e:
        QMessageBox.critical(None, "RawCon уже запущен", str(e))
        return 2
    wizard = RawConWizard()
    wizard.finished.connect(lambda _r: lock.release())
    app.aboutToQuit.connect(lock.release)
    wizard.show()
    try:
        return int(app.exec())
    finally:
        lock.release()
