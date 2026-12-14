# RawCon

Трёхстадийный конвейер поверх ядра PHOTON ARCHIVE
(см. `docs/CONCEPT.md`, карта переиспользования —
`docs/REUSE_MAP.md`). Аудит кода, карта модулей, контракты и план
улучшений для следующего разработчика — `docs/AUDIT.md`,
`docs/ROADMAP.md`.

```text
Стадия 1  Диск → лёгкий скан (без SHA содержимого) + выборочная конверсия в <dir>/Img/
Стадия 2  (опционально) Наведение порядка: Год/Месяц/Съёмка/Оригиналы|Img, rename только внутри тома, по журналу плана
Стадия 3  Сборка портативного узла RawCon/ с общей photon.db; в PHOTO/ — только Img
```

## Продукт: один нативный бинарь (Rust, без Python)

`rust/` — поставляемый RawCon одним самодостаточным `rawcon.exe`
(встроенный Web UI, std-only HTTP-сервер, SQLite внутри; Python и
внешние ассеты не нужны):

```powershell
cd rust
cargo build --release     # -> target\release\rawcon.exe
cargo test
target\release\rawcon.exe --version
target\release\rawcon.exe            # без аргументов — Web UI (4 вкладки)
```

Ограничения Rust-версии — JPEG-профили, RAW из embedded JPEG (или
внешнего dcraw/darktable рядом с exe), без JXL/AVIF-энкода; см.
`docs/AUDIT.md` §9.

## CLI (JSON в stdout)

```powershell
rawcon.exe drives
rawcon.exe scan --source D:\2026
rawcon.exe convert --source D:\2026 --dir 2026\Отпуск --profile UNIVERSAL
rawcon.exe organize --source D:\2026 --plan-only
rawcon.exe organize --source D:\2026 --target E:\Архив            # другой том: копирование с проверкой
rawcon.exe organize-resume --source D:\2026 --move-cross-volume   # после копирования удалять источник
rawcon.exe assemble --source D:\2026 --target E:\RawCon --deploy
rawcon.exe assemble --source D:\2026 --target E:\RawCon --no-dedup
rawcon.exe bench scan --source D:\2026 --json
rawcon.exe bench gen --out C:\Temp\benchlib --files 2000 --dirs 200
```

Повторные сканы одной папки берутся из индекс-кэша `scan_cache` в
`.photon_work.sqlite` в корне дерева (поле `cache_hits` в JSON скана;
прерванный по кнопке «Стоп» скан индекс не прореживает). Защита от
дубликатов по быстрому отпечатку содержимого включена по умолчанию
и отключается `--no-dedup` (также чекбоксы на Стадиях 2–3 в Web UI).

## Python-версия — замороженный справочник

Прежняя Python-реализация (движки JXL/AVIF/LibRaw, PySide UI) живёт в
`reference/` и **не поддерживается**: решение владельца 2026-12-10,
ROADMAP В4-4 вариант (а) — см. `reference/README.md` и `docs/AUDIT.md`
(P2-6). Корень репозитория — только Rust-продукт.

## Тесты и CI

```powershell
cd rust; cargo test       # unit-тесты + сквозной smoke (tests/smoke.rs)
```

CI (`.github/workflows/ci.yml`, Windows): `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings`, `cargo test`,
`cargo build --release` + артефакт `rawcon.exe`. Тулчейн закреплён в
`rust-toolchain.toml`.
