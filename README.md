# RawCon

Новый трёхстадийный конвейер поверх ядра PHOTON ARCHIVE
(см. `docs/CONCEPT_PRESENTATION.md`, карта переиспользования —
`docs/REUSE_MAP.md`, исходный концепт — `RawCon_концепт.md`).
Аудит кода, карта модулей, контракты и план улучшений для следующего
разработчика — `docs/AUDIT.md`.

```text
Стадия 1  Диск → лёгкий скан (без SHA) + выборочная конверсия в <dir>/Img/
Стадия 2  (опционально) Наведение порядка: Год/Месяц/Съёмка/Оригиналы|Img, os.replace по журналу
Стадия 3  Сборка портативного узла RawCon/ с общей photon.db; в PHOTO/ — только Img
```

## Запуск

```powershell
cd C:\PHOTON_PILOT\RawCon
python -m pip install -e .            # или: set PYTHONPATH=src
python app.py                         # главное окно, 4 вкладки (нужен PySide6)
python app.py cli --help              # CLI стадий
```

Окружение без необязательных зависимостей тоже работает: ядро, сканер,
журнал, организатор и сборщик не требуют PySide6/rawpy/exifread при импорте
(тяжёлые импорты ленивые). Для конверсии нужны Pillow (+pillow-jxl/pillow-avif
и rawpy — по выбранному формату).

## CLI

```powershell
python app.py cli scan  --source D:\2026
python app.py cli convert --source D:\2026 --dir 2026\Отпуск --profile BALANCED
python app.py cli organize --source D:\2026 --gap-minutes 90
python app.py cli organize-resume --source D:\2026
python app.py cli assemble --source D:\2026 --target E:\RawCon
```

## Нативный бинарь на Rust (без Python)

`rust/` — тот же конвейер Стадий 1–3 одним самодостаточным `rawcon.exe`
(~3,6 МБ, Python для запуска не нужен):

```powershell
cd rust
cargo build --release     # -> target\release\rawcon.exe
cargo test --release
target\release\rawcon.exe scan --source D:\2026
target\release\rawcon.exe assemble --source D:\2026 --target E:\RawCon --deploy
```

Запуск без аргументов поднимает встроенный Web UI (4 вкладки: Стадии 1–3
и Поиск/просмотр архива); CLI-подкоманды сохранены. Ограничения Rust v1 —
JPEG-профили, RAW из embedded JPEG (или внешнего dcraw/darktable рядом
с exe), без JXL/AVIF-энкода — см. `rust/README.md`. Python-версия собирается
автономным `.\build_exe.ps1` — собирает портативный узел в стиле оригинального
PHOTON: `dist\RawCon\RawCon.exe` + `runtime\` + `.photon\photon.db` (инициализирована) +
`config\` + `PHOTO\`.

## Тесты

```powershell
python -m unittest discover -s tests -v   # Python: 20 тестов
cd rust; cargo test                       # Rust: 17 тестов, сборка без предупреждений
```
