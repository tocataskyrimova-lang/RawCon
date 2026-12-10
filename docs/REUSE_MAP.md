# RawCon — карта переиспользования кода прежнего PHOTON ARCHIVE

Источник кода: байткод, извлечённый из `PHOTON.exe` (PyInstaller PYZ,
Python 3.14) прежней сборки. Исходных `.py` в поставке не было, поэтому
модули ниже **пересобраны в чистый эквивалентный Python** по дампам
констант/SQL/disassembly; алгоритмы, форматы ID, SQL-схема и профили
сохранены, имена пакетов сменены `photon → rawcon`. Там, где концепт
требовал доработки, поведение изменено и помечено «адаптирован».

## Забираем как есть (ядро)

| Прежний модуль | Новый файл RawCon | Что сохранено |
|---|---|---|
| `photon/core/portable.py` | `reference/rawcon/core/portable.py` | `resolve_archive_root` (exe-dir/frozen, родитель `runtime/`), `resolve_config_dir`, `ArchiveLock` на `msvcrt` с `PID=` |
| `photon/core/volume_registry.py` | `reference/rawcon/core/volume_registry.py` | GUID/serial тома через Win32, серийник диска через PowerShell, VOL_-id, `IDENTITY_CONFLICT` при клонированном GUID (адаптирован только `refresh_all_volumes`: больше не затирает локации `MISSING`, см. ниже) |
| `photon/core/resolver.py` | `reference/rawcon/core/resolver.py` | `to_volume_relative`, `to_scope_prefix`, `resolve_location`, `resolve_online_for_photo` — БД хранит только пути от корня тома |
| `photon/core/identity.py` | `reference/rawcon/core/identity.py` | `compute_sha256(_cancellable)`, чанки 4 МиБ, `PHO_/FRM_/AST_` генераторы, `fast_lookup_location`/`find_photo_by_sha256` |
| `photon/core/integrity.py` | `reference/rawcon/core/integrity.py` | `verify_derivative_file`: полное декодирование Pillow, SHA-256, размеры, флаги EXIF/ICC |
| `photon/core/sessions.py` | `reference/rawcon/core/sessions.py` | fingerprint `SHA256(first‖last)`, кластеры по разрыву (90 мин), `SHOOT_`-аллокация с удлинением, расширение без смены ID, merge proposals. Дополнен чистым планировщиком `plan_sessions()` без БД — нужен Стадиям 2–3 до сборки базы |
| `photon/core/associations.py` | `reference/rawcon/core/associations.py` | скоринг пары RAW+JPEG: stem 0.5 / frame-number 0.4 / Δt≤2с 0.4 / совместимая камера 0.1, порог 0.8, ничья → пропуск. Выделен чистый `score_pair`/`associate()` без БД + DB-вариант |
| `photon/core/database.py` | `reference/rawcon/core/database.py` | SQLite WAL, FK, схема v3 (16 таблиц), сид 6 профилей, Backup API, `integrity_check`. Миграции упрощены до идемпотентного «доведения до v3» |
| `photon/core/archive_tree.py` | `reference/rawcon/core/archive_tree.py` | путь дериватива `PHOTO/YYYY/MM/YYYY-MM-DD_<SHOOT>/ГГГГММДД_<short>_<seq06d>.<ext>` (+суффиксы), `session.json` |
| `photon/engines/base.py` | `reference/rawcon/engines/base.py` | `ProfileSpec`, все 6 профилей 1-в-1, `EngineCapabilities`, протокол энкодера |
| `photon/engines/libraw_engine.py` | `reference/rawcon/engines/libraw_engine.py` | rawpy: AHD, camera WB, sRGB/8bit, FBDD off, resize Lanczos; `extract_embedded_jpeg` |
| `photon/engines/jpeg_engine.py` | `reference/rawcon/engines/jpeg_engine.py` | Pillow/libjpeg: quality, subsampling, optimize, EXIF+ICC |
| `photon/engines/jxl_engine.py` | `reference/rawcon/engines/jxl_engine.py` | pillow-jxl: именно `quality`, effort, `num_threads=1` |
| `photon/engines/avif_engine.py` | `reference/rawcon/engines/avif_engine.py` | pillow-avif: quality, speed |
| `photon/engines/scheduler.py` | `reference/rawcon/engines/scheduler.py` | `effective_workers` (explicit / BACKGROUND=cores//4 / иначе min(8,cores)), bounded in-flight 2×workers, pause/resume/stop, `OMP_NUM_THREADS=1`, проверка свободного места |

## Дорабатываем (концепт §3)

| Прежний модуль | Новый файл | Что изменено |
|---|---|---|
| `photon/core/discovery.py` | `reference/rawcon/core/discovery.py` | Оставлены `DiscoveryRules` (в т.ч. `config/discovery_rules.json`) и расширения. Для Стадии 1 добавлен лёгкий путь: JPG/TIF принимается только при камерном EXIF (Make/Model); RAW — по расширению. Полная классификация M2 (AI/editor hints и т.д.) сохранена как `classify_file` для совместимости |
| `photon/core/metadata.py` | `reference/rawcon/core/metadata.py` | Вместо ARW-only `extract_arw_metadata` — единый `extract_metadata(path)` для ARW/CR2/других RAW и JPG: exifread + опционально Pillow EXIF. Сохраняются exposure/f-number/lens/serial/ISO/orientation. Убраны дефолты `SONY/UNKNOWN`: отсутствующее = `None`, в дериватив пишется, только если задано |
| `photon/services/publisher.py` (растровый путь) | `reference/rawcon/services/conversion_service.py` | Растр при конверсии: `ImageOps.exif_transpose` + конверсия встроенного ICC в sRGB (perceptual) — как было только в QuickCompress. Плюс атомарная публикация во временный файл в целевой папке, верификация до `os.replace` |
| `photon/core/volume_registry.py` (`refresh_all_volumes`) | тот же файл | Исправлен дефект прежней сборки: обновление статуса тома больше не перетирает `original_locations.status='MISSING'` в ONLINE/OFFLINE |

## Пишем заново (нового в прежней сборке нет)

| Новый файл | Роль |
|---|---|
| `reference/rawcon/core/light_scanner.py` | Стадия 1: обход с прунием по правилам, дерево каталогов с RAW (собственные/рекурсивные объём и счётчики), сводка по (камера → типы файлов, предварительные съёмки), без хэширования |
| `reference/rawcon/core/work_journal.py` | `.photon_work.sqlite`: журнал конверсии Стадии 1 `(rel,size,mtime_ns,profile)→DONE` и `move_plan` Стадии 2 `(plan_id,src,dst,kind,status)`; resume недоделанных планов без пересоздания SHOOT_ID |
| `reference/rawcon/services/conversion_service.py` | Стадия 1: выборочная конверсия в `<dir>/Img/`, resume по журналу, чистка `*.tmp`, телеметрия/прогресс через scheduler |
| `reference/rawcon/services/organizer_service.py` | Стадия 2: построение плана Год/Месяц/Съёмка (Оригиналы/ строго RAW — решение пользователя; Img/ — конвертированные + камерные JPG), запись плана до перемещений, `os.replace` только внутри тома, доигрывание PENDING |
| `reference/rawcon/services/assembler_service.py` | Стадия 3: сборка портативного узла `PHOTON/` (только Img в `PHOTO/` — решение пользователя), идемпотентная регистрация в общей БД по SHA/fast-lookup, копирование деривативов через tmp+verify+replace |
| `reference/rawcon/ui/wizard.py` | Новый 3-шаговый мастер вместо 5 вкладок |
| `reference/rawcon/cli.py`, `app.py` | CLI Стадий 1–3 + точка входа мастера |

## Выбрасываем (по концепту §3)

| Прежний модуль | Почему |
|---|---|
| `photon/core/scanner.py` (M1, только ARW) | Заменён лёгким сканером с полным списком RAW |
| `photon/services/import_service.py` (M1) | Дублировал M2-путь; его сессии/транзакции живут в `sessions`+`assembler` |
| `photon/ui/import_view.py` | Вкладка старого импорта; заменена Стадиями 1–3 мастера |
| `photon/ui/quick_compress_dialog.py` | Поглощён Стадией 1 (та же конверсия, но с журналом и выходом в `Img/`) |
| `photon/engines/gpu_engine.py` | Мёртв без CuPy в поставке; концепт требует выкинуть. Точка расширения для GPU-nvJPEG при желании — отдельно |
| `photon/services/rename_service.py` | Заглушка dry-run; заменён `organizer_service` с реальным (но только внутритомовым) переносом |
| `photon/core/journal.py` (`operation_journal`) | Заменён рабочим журналом Стадий 1–2; в главной БД остался только `import_jobs` как часть схемы v3 |
| `photon/core/smart_scanner.py`, `discovery_service.py` | Полный M2-скан с хэшированием заменён лёгким сканером Стадии 1; нужные куски (правила, скоринг, кластеризация) перенесены в `discovery`/`associations`/`sessions` |
