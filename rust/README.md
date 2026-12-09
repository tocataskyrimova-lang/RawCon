# RawCon (Rust) — один нативный бинарь без Python

`rawcon.exe` — самодостаточный Windows-бинарник (release, LTO, strip):
не требует установленного Python, PySide6 или рантайма. Размер — ~3,3 МБ.

## Сборка

```powershell
cd C:\PHOTON_PILOT\RawCon\rust
cargo build --release
# -> target\release\rawcon.exe
cargo test --release
```

## Команды (Стадии 1–3)

```powershell
rawcon.exe scan     --source D:\2026
rawcon.exe convert  --source D:\2026 --dir 2026\Отпуск --profile UNIVERSAL
rawcon.exe organize --source D:\2026 [--plan-only]
rawcon.exe organize-resume --source D:\2026
rawcon.exe assemble --source D:\2026 --target E:\RawCon [--deploy] [--convert-missing]
rawcon.exe drives
```

Вывод — JSON в stdout, прогресс — в stderr.

## Что умеет v1

- Лёгкий скан без хэширования тел файлов: RAW + камерные JPG (собственный
  TIFF/EXIF-парсер), дерево RAW, статистика ARW/CR2/OTHER_RAW/JPG.
- Идентичность только по `(volume, relative_path, size, mtime_ns)` + blake2b.
- Стадия 1: конверсия в `<dir>/Img/` (атомарно tmp→verify→rename, resume по
  `.photon_work.sqlite`). Профили v1: `UNIVERSAL`/`QUALITY` (JPEG). RAW
  конвертируется из внедрённого JPEG-превью (JPEGInterchangeFormat).
- Стадия 2: план перемещений в журнале, `os.replace` только внутри тома,
  resume без пересоздания SHOOT_ID (`SHOOT_<YYYYMMDD>_<HHMM>_<4hex>`).
- Стадия 3: центральная `photon.db` (совместимая схема v3), сессии, пары
  RAW+JPEG одним кадром, в `PHOTO/` — только Img; `--deploy` копирует
  `rawcon.exe` рядом с базой.

## Ограничения v1 (честно)

- Нет GUI: только CLI (Python-wizard остаётся в корне репозитория).
- Нет полной RAW-проявки (LibRaw-паритет): RAW-конверсия — из embedded JPEG.
- JXL/AVIF-энкодеры не подключены: профили `BALANCED/COMPACT/ALTERNATIVE`
  возвращают явную ошибку; готовые файлы этих форматов сборщик копирует как есть.
- Деривативы JPEG пишутся без встроенного EXIF/ICC (метаданные оригинала
  хранятся в БД); ICC-конверсия в sRGB не выполняется.
- Идентификаторы фото/кадров — Rust-native blake2b (форматы `PHO_/FRM_/AST_/SHOOT_`
  сохранены, значения не совпадают с Python SHA-путем).
