# RawCon — аудит кода и передача разработчику (handoff)

Документ для аудита и эстафетного продолжения работ. Описывает фактическое
состояние репозитория на финальный коммит цикла `d381184` (тег
`audit-2026-12-10`, ветка `main`): Волны 0–4 по `docs/ROADMAP.md` выполнены
полностью (фундамент и `bench`-инструмент, скорость конвейера, скорость
интерфейса, редизайн Darkroom/Light Table, CI + smoke-тест, разбиение
`web.rs` на модули, заморозка Python-версии в `reference/`). Ниже —
проверенные возможности, оставшиеся известные ограничения и живой бэклог
(закрытые пункты §10 помечены с коммитами). Сопутствующие документы:
`docs/CONCEPT.md` (актуальный концепт v2), `docs/ROADMAP.md` (план и DoD),
`docs/CONCEPT_PRESENTATION.md` (презентация исходного концепта),
`docs/REUSE_MAP.md` (карта переиспользования модулей PHOTON).

---

## 1. Что это и жёсткие инварианты

RawCon — трёхстадийный конвейер разбора фотоархива (реконструкция и развитие
проекта PHOTON ARCHIVE):

```text
Стадия 1  Диск → двухфазный лёгкий скан (без чтения содержимого целиком)
          + выборочная конверсия RAW в <папка>/Img/
Стадия 2  (опционально) Наведение порядка: Год/Месяц/Съёмка/Оригиналы + Img,
          перенос по сохранённому плану (os.replace, resumable)
Стадия 3  Сборка портативного узла: центральная photon.db + PHOTO/ только из Img
```

Инварианты, которые нельзя нарушать (зафиксированы брифами и аудитами):

1. **Один нативный бинарь `rawcon.exe`** (крейт `rust/`): без установленного
   Python, без внешних папок ассетов. Весь фронтенд — один файл
   `rust/src/web/index.html`, вшитый через `include_str!`, без Node.js и CDN.
2. **В рабочем конвейере нет SHA-256 по содержимому файлов.** Идентичность —
   stat-based: `(volume_id, relative_path, file_size, mtime_ns)`. Колонки
   с именами `sha256` в схеме БД (унаследованной от PHOTON) хранят
   `stat_digest` — blake2b-512 от строки `path|size|mtime_ns`, усечённый до
   64 hex-символов (`rust/src/identity.rs`). Это не хэш содержимого.
3. **Стадия 2:** в `Оригиналы/` попадают строго RAW-файлы; XMP/CaptureOne
   не двигаются; JPG и сконвертированные Img идут в `Img/`.
4. **Стадия 3:** в центральный `PHOTO/` копируются только `Img/`-производные;
   RAW-оригиналы остаются на исходных томах и регистрируются в БД по
   stat-идентичности.
5. **CLI JSON-контракты и имена команд не меняются** без согласования;
   новые поля в JSON — только аддитивно.
6. Python-реализация (`reference/rawcon/`, PyInstaller-сборка в стиле PHOTON) —
   **замороженный справочник** (решение В4-4(а), 2026-12-10): основной и
   единственный поставляемый продукт — Rust-бинарник; Python не развивается.

## 2. Состав репозитория

Трекается 83 файла (83 — по `git ls-files` на `d381184`). Рабочая директория
после чистки от артефактов (`rust/target/` удалён) — только исходники и
корневой `rawcon.exe` (поставляемый бинарь, в `.gitignore`). Артефакты
сборки (`rust/target/`, `dist/`, `build/`, `.venv/`, `__pycache__/`) в
`.gitignore` и в репозиторий не попадают.

| Часть | Строк (оценка) | Назначение |
|---|---|---|
| `rust/src/**/*.rs` + `web/index.html`, `rust/tests/smoke.rs` | ~9 700 + ~240 | Основной продукт: CLI + Web UI + конвейер, сквозной smoke |
| `reference/rawcon/**` (Python) | ~5 800 | Замороженный справочник алгоритмов (В4-4а) |

## 3. Карта модулей Rust (`rust/src/`)

| Файл | Ответственность | Ключевые точки |
|---|---|---|
| `main.rs` | Точка входа: clap CLI, запуск Web UI, single-instance (named mutex), `AttachConsole` для CLI из терминала | `Cli`, `Cmd`, `run()`, `run_ui()` |
| `web/mod.rs` | Публичное API Web UI: `bind()`, `serve_listener()` (поток на соединение, принятый сокет — блокирующий), `open_browser()`, реэкспорт `AppState`; index.html вшивается здесь (`include_str!("index.html")`), версия — из `build.rs`-штампа | `bind`, `serve_listener`, `index_html` |
| `web/http.rs` | HTTP-транспорт (std-only): парсинг запросов, keep-alive-флаг соединения (`thread_local`), ответы с `Connection: keep-alive/close`, graceful drain-on-close, percent-decode | `read_request`, `respond_full`, `KEEP_ALIVE` |
| `web/jobs.rs` | Состояние и фоновые задачи: `AppState` (job, control, кэш DB-соединения, in-memory fallback миниатюр), `JobInfo`, `snapshot()` прогресса (включая `phase_elapsed_sec`, `exif_fallback_1mb`, `job_seq`), `start_job` с `catch_unwind` | `AppState::snapshot`, `start_job` |
| `web/routes.rs` | Диспетчер: keep-alive цикл одного соединения → маршруты API; `/` отдаёт index.html с подставленной версией | `handle_client` |
| `web/api/*.rs` | Обработчики эндпоинтов по стадиям: `scan.rs`, `convert.rs`, `organize.rs`, `assemble.rs`, `search.rs` (+ постраничные фото съёмки), `archive.rs` (state/image/thumb/open-original); общие хелперы — в `api/mod.rs` | `handle_search`, `handle_session_photos`, `handle_thumb` |
| `web/index.html` | Весь фронтенд (4 вкладки, Darkroom-редизайн Волны 3), вшит через `include_str!` | `pollJob()`, дерево Стадии 1, Loupe с филмстрипом |
| `scanner.rs` | Двухфазное сканирование: Фаза 1 — параллельная инвентаризация по верхнеуровневым сегментам + линейное дерево RAW сразу; Фаза 2 — параллельное чтение EXIF, адаптивный пул по типу носителя (removable ≤2, fixed ≤8, `--scan-threads`), агрегация камер | `scan_light_with`, `ScanOptions.on_tree_ready`, `build_raw_tree` |
| `exif.rs` | Собственный TIFF/EXIF-парсер (JPEG APP1 и прямые TIFF/RAW), быстрый head 64 КБ с фолбэком на 1 МБ при `truncated`, извлечение наибольшего embedded JPEG (SubIFD/CR2 strips), запись EXIF в выходной JPEG | `extract_metadata`, `parse_metadata_bytes`, `extract_embedded_jpeg`, `inject_into_jpeg` |
| `convert.rs` | Стадия 1: параллельная конверсия в `Img/`, tmp→fast-verify (SOI/EOI + длина `.tmp` сверяется с буфером; `--verify-deep` — опциональный полный декод)→rename, записи журнала — писательским потоком батчами по 64/250 мс, нативная проявка RAW на `rawler` (лимитер 2 кадра, catch_unwind, автоуровни) / внешний декодер (`dcraw_emu.exe`/`darktable-cli.exe` рядом с exe, уникальные tmp на вызов) / embedded preview как фолбэк, счётчики developed и low-res превью | `convert_files_ctrl`, `develop_raw_native`, `auto_levels`, `verify_jpeg_bytes` |
| `organize.rs` | Стадия 2: построение и персистентное выполнение плана переноса, same-volume проверка, чистка пустых папок, resume | `Organizer::build_plan_persist`, `execute_plan_ctrl` |
| `assemble.rs` | Стадия 3: схема БД, регистрация фото по stat-идентичности, сессии (кластеризация по gap), копирование Img в `PHOTO/` с быстрой verify (маркеры + длина копии, размеры из SOF), `session.json`, деплой exe с обновлением устаревшей копии (`deploy_action`) | `assemble`, `deploy_from` |
| `bench.rs` | Измерительный инструмент (В0-3): `bench scan/convert/gen` — тайминги по фазам/стадиям в JSON, детерминированный генератор библиотеки | `bench_scan`, `bench_convert`, `bench_gen` |
| `journal.rs` | Рабочий журнал `.photon_work.sqlite` (WAL + `synchronous=NORMAL`): конверсии (батч-запись `mark_conversions_done`), move-plan, индекс-кэш скана `scan_cache` (load/upsert/prune) | `WorkJournal`, `ConversionMark`, `CachedScanRow` |
| `sessions.rs` | Ассоциации RAW+JPEG в кадры и кластеризация съёмок | `associate`, `cluster_sorted` |
| `identity.rs` | Stat-идентичность и генераторы ID (`PHO_…`, `FRM_…`, `AST_…`) | `stat_digest` |
| `datetime.rs` | Парсинг/форматирование дат EXIF, epoch-конверсии | `parse_dt`, `normalize_exif_dt` |
| `volume.rs` | Быстрый список томов (`GetLogicalDrives`, без PowerShell на UI-пути), регистрация томов | `list_connected_volumes`, `register_or_match` |
| `job.rs` | Общий контроль фоновых задач: пауза/стоп, атомарные счётчики, фаза сканирования | `JobControl` |

Зависимости крейта минимальны: `clap`, `serde_json`, `rusqlite` (bundled),
`walkdir`, `blake2`, `image` (jpeg/png/bmp), `windows-sys`. HTTP-сервер
написан на чистом `std` — осознанно, чтобы бинарь оставался самодостаточным.

## 4. Python-референс (`reference/rawcon/`) — ЗАМОРОЖЕН (В4-4а, 2026-12-10)

См. `reference/README.md`. Двойная поддержка снята решением владельца:
код — справочник алгоритмов JXL/AVIF/LibRaw, в CI не участвует.

- `core/` — сканирование, метаданные, журнал, сессии, ассоциации,
  реестр томов, портативный деплой (предок Rust-модулей, см. `REUSE_MAP.md`).
- `engines/` — JPEG/JXL/AVIF/LibRaw движки конверсии (в Rust JXL/AVIF
  отсутствуют, см. ограничения).
- `services/` — conversion/organizer/assembler как сервисы над `core/`.
- `ui/wizard.py` — историческое имя файла; внутри `QMainWindow` с 4 вкладками.
- Сборка: `RawCon.spec` (PyInstaller onedir, `contents_directory="runtime"`,
  стиль оригинального PHOTON) + `build_exe.ps1` (портфельный узел:
  exe + `runtime/` + `.photon/photon.db` + `config/` + `PHOTO/`).

## 5. Стадии подробно

### Стадия 1 — скан и конверсия
- **Фаза 1 (inventory):** обход без открытия файлов; кандидаты — RAW и
  растры ≥ 15 КиБ; размер/mtime из `DirEntry`; дерево папок с RAW готово
  сразу после фазы и публикуется в UI (`partial_tree`).
- **Фаза 2 (exif):** параллельное чтение заголовков: сначала 64 КБ,
  при `truncated` — повтор на 1 МБ (редкие файлы со смещённым EXIF).
  Растры без make/model отбрасываются (`rejected_jpgs`).
- **Индекс-кэш (`scan_cache`):** таблица в `.photon_work.sqlite` в корне
  сканируемого дерева хранит EXIF-метаданные по `(rel_path, size, mtime_ns)`.
  Неизменённые файлы берутся из индекса без открытия (`cache_hits` в
  `ScanResult` и JSON-ответах скана; UI — «из индекса: N»), изменённые и
  новые перечитываются, исчезнувшие удаляются из индекса. Опции:
  `use_index` (по умолчанию `true`) и `force_rescan` (чекбокс
  «Пересканировать заново», API-поле `force_rescan`; индекс при этом всё
  равно обновляется). Прерванный (стопом) скан индекс **не прореживает**:
  `delete_scan_cache_missing` выполняется только при `!stopped`, иначе
  недосканированная часть диска потеряла бы свои строки.
- **Конверсия:** выбранные по дереву папки → `<dir>/Img/<stem>.jpg`,
  resumable по журналу (пропуск уже конвертированного), параллельные
  воркеры, прогресс/счётчики живые с учётом пропущенных при Resume,
  low-res превью (< 2000 px по длинной стороне) считаются отдельно.
- **Профили (Rust):** `UNIVERSAL` (JPEG q85, long edge 2560), `QUALITY`
  (JPEG q90), `INSTANT` (без ресайза); `BALANCED`/`COMPACT` — фолбэк
  JPEG q90 с `profile_note` (JXL-энкодера в Rust нет); `ALTERNATIVE` —
  явная ошибка «не поддерживается».

### Стадия 2 — наведение порядка
План строится по съёмкам (gap, по умолчанию 90 мин), **сохраняется в журнал
до первого переноса** и выполняется атомарным `rename` внутри тома либо
проверенным копированием (tmp в целевой папке → сверка длины → rename)
между томами; источник при кросс-томном копировании остаётся на месте,
если не задан `--move-cross-volume` / `move_cross_volume=true`.
RAW — в `<Год>/<Месяц>/<Дата_съёмки>/Оригиналы/`, JPG и Img — туда же в
`Img/`. Resume доигрывает `PENDING`-строки исходного плана (ID съёмок не
пересобираются). После полного успеха пустые исходные папки удаляются.
Журнал работ живёт в корне источника; если источник read-only (SD-карта),
`Organizer::new` автоматически пробует журнал в `target_root`.
**Защита от дубликатов** (`dedup`, по умолчанию ВКЛ; `--no-dedup`):
при построении плана кадр с тем же `(filename_lower, size,
quick_content_sig)` — в плане или уже в целевой папке — пропускается
(`duplicates_skipped` в превью и результате; сигнатура — `identity.rs`,
size + голова/хвост по 64 КБ).
Предпросмотр плана в UI показывает папку, начало съёмки, счётчики RAW/Img
и сводную плашку.

### Стадия 3 — портативная база
- Создаётся/обновляется `<target>/.photon/photon.db` (WAL, внешние ключи,
  сидирование 6 исторических профилей конверсии).
- Оригиналы регистрируются по `(volume_id, relative_path, size, mtime_ns)`;
  блокированные тома (`UNKNOWN/OFFLINE/IDENTITY_CONFLICT`) останавливают сборку.
  При включённой защите от дубликатов (`dedup`, `--no-dedup` для выключения)
  вторая локация того же кадра (совпадение size + capture_time +
  camera_model + `quick_content_sig`, проверяется по всем локациям
  существующего фото) привязывается к существующему `photo_id` вместо
  создания дубля (`duplicates_skipped` в результате и `scan_runs`).
- В `PHOTO/<Год>/<Месяц>/…` копируются только Img-производные (tmp→verify→rename),
  RAW+JPEG пары связываются в кадры, сессии получают `camera_model` и статус
  полноты (`COMPLETE_FOR_SCANNED_SOURCES` / `PARTIAL`), рядом пишется `session.json`.
- Опционально (`--deploy` / чекбокс UI): `rawcon.exe` копируется в узел.
- `convert_missing` доконвертирует RAW перед сборкой — с тем же
  прогрессом/паузой/стопом, что Стадия 1.

## 6. Контракты

### CLI (`rawcon.exe <команда>`, JSON в stdout)

| Команда | Ключевые аргументы |
|---|---|
| `drives` | — (список томов для пикера) |
| `scan` | `--source`, `--gap-minutes=90` (ответ включает `cache_hits`; индекс — `scan_cache` в `.photon_work.sqlite` в корне дерева) |
| `convert` | `--source`, `--dir` (повторяемый), `--profile=UNIVERSAL`, `--quality`, `--long-edge`, `--use-external-decoder` |
| `organize` | `--source`, `--target?`, `--gap-minutes=90`, `--plan-only`, `--no-dedup` (выключить защиту от дубликатов), `--move-cross-volume` (удалять источник после проверенного кросс-томного копирования) |
| `organize-resume` | `--source`, `--target?`, `--gap-minutes=90`, `--move-cross-volume` |
| `assemble` | `--source`, `--target`, `--profile=UNIVERSAL`, `--convert-missing`, `--deploy`, `--no-dedup` |

Без команды (или `--ui`) поднимается Web UI на `127.0.0.1` (порт `--port`,
0 = свободный), второй экземпляр отклоняется named-mutex'ом.

### Web API (18 маршрутов, `web.rs::handle_client`)

`GET /` (вшитый UI), `GET /api/state` (сводка БД: фото/производные/байты/тома),
`GET /api/drives`, `GET /api/job/status`, `POST /api/job/{pause,resume,stop}`,
`POST /api/browse-folder` (нативный диалог `SHBrowseForFolderW`),
`POST /api/shutdown`, `POST /api/scan`, `POST /api/convert`,
`POST /api/organize`, `POST /api/organize/preview`, `GET /api/organize/pending`,
`POST /api/assemble`, `GET /api/search` (камеры, годы, EXIF по кадрам),
`GET /api/image`, `POST /api/open-original` (подсветка в Проводнике `/select,`).

Snapshot задачи (`/api/job/status`) включает: `job_seq`, `kind`, `status`,
`phase` (`""|"inventory"|"exif"`), `done/total/current`,
`converted/skipped_done/errors/low_res_previews`, `elapsed_sec`, `fps`,
`eta_sec`, `partial_tree` (дерево после Фазы 1 скана), `result`, `error`.

### База данных (`photon.db`)

Таблицы (схема — `assemble.rs::SCHEMA_SQL`): `volumes`, `sessions`,
`session_aliases`, `photos` (EXIF-поля: iso/exposure/f_number/lens/frame_seq
и др.), `original_locations`, `conversion_profiles`, `derivatives`,
`scan_runs`, `import_jobs`, `operation_journal`, `rename_plans`,
`discovery_candidates`, `raw_jpeg_associations`, `frames`, `assets`,
`schema_migrations` + индексы. Журнал работ — отдельный
`.photon_work.sqlite` в корне источника (конверсии + move-plan +
`scan_cache` — индекс EXIF скана, см. Стадию 1).

## 7. Сборка, тесты, запуск (проверено)

```powershell
cd C:\PHOTON_PILOT\RawCon\rust
cargo test                 # unit-тесты + сквозной smoke (tests/smoke.rs), без предупреждений
cargo build --release      # без предупреждений; бинарь -> target\release\rawcon.exe
.\rawcon.exe               # Web UI (двойной клик — то же самое)
.\rawcon.exe --port 18765  # Web UI на фиксированном порту (для smoke)
.\rawcon.exe scan --source D:\2026

# Python-референс (заморожен, В4-4а):
cd C:\PHOTON_PILOT\RawCon\reference
python -m unittest discover -s tests   # прежние тесты замороженного кода
```

Smoke-проверка Web UI (как проводилась при аудите): сгенерировать тестовые
данные (шумные JPEG ≥ 15 КиБ с EXIF через Pillow+piexif; фальшивый `.ARW`
с минимальным TIFF-заголовком), поднять `rawcon.exe --port <n>`, дёргать
`POST /api/scan|convert|assemble`, поллить `/api/job/status` до `done`,
проверять `/api/state` и `/api/search` (годы, EXIF, счётчики).

## 8. Что работает (подтверждено тестами/smoke)

- Полный конвейер 1→3 в обоих вариантах (CLI и Web UI): скан → конверсия →
  организация → сборка, повторные запуски идемпотентны (журнал + stat-идентичности).
- Двухфазный скан: дерево RAW доступно до чтения EXIF; прогресс Фазы 2 честен
  (`total` известен после инвентаризации), 64 КБ fast-path с фолбэком на 1 МБ
  (тест с ExifIFD за 64 КБ).
- Пауза/продолжить/стоп и живой прогресс (кадр/с, ETA) на всех стадиях,
  включая Resume после перезапуска.
- Встроенный просмотр архива: обложки съёмок, фильтры камера/год/месяц/поиск,
  EXIF под миниатюрами, лайтбокс со стрелками, «показать оригинал».
- Сборка без Python: один `rawcon.exe` (~10 МБ после встраивания `rawler`),
  Web UI и диалог папок — без вынесенных ассетов; второй экземпляр
  блокируется мьютексом.
- Проявка RAW из сенсора нативно в бинаре: демозаик + camera WB + sRGB +
  автоуровни; `developed`-счётчик в результате конверсии и карточке UI
  отличает проявленные кадры от извлечённых превью.

## 9. Известные ограничения

1. ~~RAW-разработка в Rust — только embedded JPEG preview~~ — закрыто
   нативной проявкой на `rawler` (чистый Rust: PPG-демозаик, camera WB,
   калибровка по матрице цвета, sRGB) + перцентильные автоуровни поверх —
   аналог Python `LibRawEngine.develop_rgb` (rawpy/AHD/camera-WB/sRGB).
   Проявка — путь по умолчанию для всех профилей, кроме `INSTANT`
   (embedded-only); embedded preview остался фолбэком для форматов,
   которые `rawler` не декодирует (помечаются low-res < 2000 px).
   Внешний `dcraw_emu.exe`/`darktable-cli.exe` по-прежнему поддерживается
   как опция. Проверка на живой библиотеке (Sony ILCE-7M2, 49 ARW):
   проявленные производные 2560×1707 против 1616×1080 у превью; тон
   `rawler` светлее LibRaw (средняя яркость кадра выше) — автоуровни
   нормируют диапазон по перцентилям 0,5/99,5, но базовую гамму не меняют.
2. **Нет JXL/AVIF энкода в Rust.** `BALANCED`/`COMPACT` молча деградируют
   в JPEG q90 (пометка `profile_note` только в CLI-статистике); готовые
   JXL/AVIF-файлы из источника копируются как есть.
3. ~~Release-профиль: `panic = "abort"`~~ — закрыто В0-1 (2026-12-10):
   `panic = "unwind"`, паники job'ов ловятся `catch_unwind` и падают в
   `status="error"`, а не в abort процесса. См. P0-1.
4. ~~`fps` включает Фазу 1~~ — закрыто В1-8: `phase_elapsed_sec` в снимке,
   скорость Фазы 2 считается от начала фазы. См. P1-1.
5. ~~`deploy` не обновляет exe в узле~~ — закрыто В1-9: `deploy_action`
   (copied/updated/up_to_date), заблокированный exe стейджится как
   `rawcon.new.exe` и подменяется при следующем старте. См. P1-2.
6. ~~Предпросмотр Стадии 2 матчит по подстроке пути~~ — закрыто В1-10:
   бэкенд возвращает `raw_count`/`img_count` по каждой съёмке. См. P1-3.
7. Диалог выбора папки (`/api/browse-folder`) не покрыт автотестом
   (требует живого пользователя) — только компиляция и ручная проверка.
8. Файл `.rawcon.lock` с портом пишется рядом с exe (guard — named mutex,
   а не этот файл) и остаётся после завершения; удалён из дерева при чистке,
   но код продолжает его создавать при запуске UI.

## 10. Бэклог улучшений (эстафета)

### P0 — исправить раньше всего

**P0-1. ~~Противоречие `panic="abort"` ↔ `catch_unwind`~~ — ЗАКРЫТО (В0-1, коммит `7706385`).**
`panic = "unwind"` в release; `panic!`/`expect` в путях convert/organize/assemble
заменены на `Result`/skip; тесты `job_panic_is_reported_as_error` +
`release_profile_does_not_abort_on_panic`.
Где: `rust/Cargo.toml` (`panic = "abort"` в release), `web.rs::start_job`
(`catch_unwind` вокруг job'а), `organize.rs` (`panic!("cannot scan …")`),
`convert.rs` (panic при reopen журнала).
Проблема: в release паника job'а не ложится в `Err("job panicked")`, а
абортит весь процесс вместе с UI. Готово, когда: выбрана одна стратегия —
либо убрать `panic="abort"` (бинарник чуть больше), либо честно документировать
abort и заменить `expect/panic!` на `Result` в путях, достижимых из Web UI.

**P0-2. ~~Коллизия временных файлов внешнего декодера~~ — ЗАКРЫТО (В0-2, коммит `7706385`).**
Имена `rawcon_<prefix>_<pid>_<tid>_<seq>.tif|jpg` (`AtomicU64` + thread id),
удаление tmp на всех выходах; тест `external_decoder_tmp_paths_are_unique`.
Где: `convert.rs::decode_with_external` — tmp-пути `rawcon_dcraw_<pid>.tif` /
`rawcon_dt_<pid>.jpg` одинаковы для всех воркеров (до 8 потоков).
Проблема: при включённом `--use-external-decoder` параллельные потоки
затирают друг другу TIFF/JPG. Готово, когда: имя уникально на вызов
(счётчик+nanos), есть тест с двумя одновременными вызовами.

### P1 — качество и корректность UX

**P1-1. ~~Честная скорость Фазы 2~~ — ЗАКРЫТО (В1-8, коммит `de49ed6`).**
`JobControl::phase_started_at` (штамп при смене фазы), снимок отдаёт
`phase_elapsed_sec`, `fps`/`eta` для фазы `exif` считаются от неё.

**P1-2. ~~Обновление exe в узле при `--deploy`~~ — ЗАКРЫТО (В1-9, коммит `e561ce8`).**
`deploy_from` сравнивает size+mtime (копии штампуются mtime источника):
`copied`/`updated`/`up_to_date` в JSON (`deploy_action`, `deploy_pending`);
заблокированный файл — `rawcon.new.exe` + свап при старте узла.

**P1-3. ~~Надёжное сопоставление items↔съёмки в предпросмотре Стадии 2~~ — ЗАКРЫТО (В1-10, коммит `4d9c19f`).**
Бэкенд считает `raw_count`/`img_count` при построении плана (`ShootPlan`),
`dst.includes(needle)` на фронте удалён.

**P1-4. Транзиентные RST при частом поллинге std-HTTP-сервера.**
Наблюдалось при smoke через urllib: единичные `ConnectionAbortedError`
во время фоновых задач, сервер при этом жив, следующий запрос успешен.
Вероятная причина — закрытие сокета с непрочитанными данными.
Решение: аккуратный drain/linger при закрытии, нагрузочный тест поллинга
(браузерный `pollJob` каждые 600 мс это переживает, но починить стоит).

**P1-5. ~~Полноценная RAW-разработка в бинаре~~ — ЗАКРЫТО нативной проявкой
на `rawler` + автоуровни** (подробно — ограничение №1 в разделе 9).
Остаточные хвосты: (а) тон/гамма `rawler` отличаются от LibRaw — если
понадобится паритет, калибровать экспозицию/гамму по эталонным кадрам;
(б) проявка ограничена лимитером в 2 параллельных кадра (память f32-
промежутка) — на больших объёмах это узкое место по скорости
(~1,4 кадра/с на 49 реальных ARW); (в) форматы вне покрытия `rawler`
по-прежнему уходят в embedded preview с плашкой low-res (В4-5).

**P1-6. ~~Ясность по JXL/AVIF~~ — ЗАКРЫТО в части UI (В4-5).**
`profile_note` отдаётся в результате конверсии Web API и показывается в UI
(плашка + строка в карточке результата); `BALANCED`/`COMPACT` доступны в
селекте профиля с честной пометкой JPEG-fallback. Встраивание энкодорав —
отдельный стратегический пункт, не в этом цикле.

### P2 — поддерживаемость

**P2-1. Поиск без комбинаторного перебора параметров.** `web.rs::handle_search`
строится на позиционных плейсхолдерах с ручным перебором комбинаций
фильтров — переписать на динамический `params_from_iter`.

**P2-2. E2E-smoke в репозиторий.** Smoke-скрипты аудита жили вне репозитория
(в TEMP). Добавить воспроизводимый сценарий (генерация тестовых EXIF-JPEG +
фиктивный RAW + прогон scan→convert→assemble→search с ассертами) как
`tests/smoke_web.py` или integration-тест Rust, чтобы следующий разработчик
не изобретал данные заново.

**P2-3. ~~Версионный штамп~~ — ЗАКРЫТО (В0-4, коммит `7706385`).**
`build.rs` штампует git-коммит (`RAWCON_COMMIT`), `--version` печатает
`0.1.0+<commit>`, бейдж в шапке Web UI + `GET /api/version`.

**P2-4. ~~`.rawcon.lock`~~ — ЗАКРЫТО/подтверждено (В4-5 проверка кода).**
Guard — named mutex; файл с портом удаляется при штатном завершении UI
(`run_ui` после `serve_listener`), при аварийной смерти перезаписывается
следующим запуском. Поведение оставлено как есть.

**P2-5. ~~Метрика фолбэков EXIF~~ — ЗАКРЫТО (В4-5).**
Счётчик `exif_1mb_fallback_count()` в снимке job'а (`exif_fallback_1mb`) и в
`bench scan`; тест на инкремент в `exif_ifd_beyond_64k_triggers_fallback`.

**P2-6. ~~Решение по судьбе Python-версии~~ — ЗАКРЫТО (В4-4 вариант (а), решение владельца 2026-12-10).**
`src/rawcon/` → `reference/rawcon/` как замороженный справочник алгоритмов
(JXL/AVIF/LibRaw), двойная поддержка прекращена; см. `reference/README.md`.
Порты алгоритмов в Rust — только отдельными пунктами дорожной карты.

**P2-7. ~~Адаптивность пулов~~ — ЗАКРЫТО (В1-4/В1-5, коммит `c166cd3`, после замеров В0-3).**
Пулы по `GetDriveTypeW`: removable ≤2, fixed ≤8; `--scan-threads` override;
`bench scan` отдаёт `drive_type`/`inventory_threads`/`exif_threads`.

## 11. Эстафета: с чего начать следующему разработчику

1. Прочитать этот файл и инварианты раздела 1 — они дороже остального кода.
2. Собрать и прогнать тесты (команды раздела 7); поднять Web UI и пройти
   глазами все 4 вкладки на тестовых данных (рецепт генерации — раздел 7).
3. Взять P0-1 или P0-2 (файл/функция указаны в бэклоге, рядом в коде стоят
   комментарии `NOTE(relay)`).
4. После изменений: `cargo test` + `cargo build --release` **без
   предупреждений**, скопировать бинарь в корень репозитория
   (`rawcon.exe` — поставляемый артефакт), прогнать smoke.
5. Артефакты сборки не коммитить (`target/`, `dist/`, `.venv/` в ignore —
   удаляются одной чисткой, в рабочем дереве должно остаться только
   `rawcon.exe`); коммит и пуш — в `main`.
6. Новые поля JSON — только аддитивно; CLI-имена не переименовывать.

## 12. История ключевых решений (кратко)

1. Реконструкция концепции PHOTON ARCHIVE из исходного дистрибутива →
   `CONCEPT_RECONSTRUCTED.md` (вне репозитория RawCon).
2. Python-реализация конвейера → Rust как один самодостаточный бинарь
   (Web UI вместо Qt, std-only HTTP, вшитый фронтенд).
3. Python-сборка в стиле PHOTON (PyInstaller onedir + `runtime/`) как референс.
4. Аудит P0–P2: быстрые диски без PowerShell, CR2/SubIFD превью, параллельная
   конверсия, корректная статистика БД.
5. Живой прогресс/пауза/стоп на всех стадиях, нативный диалог папок,
   человеческие карточки итогов, браузер архива с EXIF и лайтбоксом.
6. Двухфазное сканирование + 64 КБ EXIF fast-path с фолбэком на 1 МБ.
7. Чистка мёртвого кода и артефактов (разделы 3–4 этого документа актуальны
   после чистки).
