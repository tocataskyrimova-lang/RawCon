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

## Web UI (по умолчанию при запуске без аргументов)

Двойной клик по `rawcon.exe` (или `rawcon.exe --ui [--port 0]`) поднимает
локальный HTTP-сервер на `127.0.0.1:<свободный порт>` (порт пишется в
`.rawcon.lock` рядом с exe) и открывает браузер. Повторный запуск открывает
URL уже работающего экземпляра (именованный mutex `Global\RawCon_WebUI_Lock`)
и завершается. Фронтенд — один HTML-файл, вшитый через `include_str!`
(без Node/CDN/внешних ассетов); сервер — чистый std TCP без крейтов.

Вкладки: **Стадия 1** (диски, скан, дерево RAW с чекбоксами, конвертация
RAW с Пауза/Продолжить/Стоп и прогрессом), **Стадия 2** (порядок/resume
незавершённого плана), **Стадия 3** (сборка базы + `--deploy`),
**Поиск и архив** (фильтры, превью `Img`, модалка, «Открыть оригинал»).
Если рядом с exe уже есть непустая база — открывается сразу «Поиск и архив».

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
  конвертируется из внедрённого JPEG-превью (JPEGInterchangeFormat) с
  подсчётом `low_res_previews` (длинная сторона превью < 2000 px);
  опционально — внешний `dcraw_emu.exe`/`darktable-cli.exe` рядом с exe
  (`--use-external-decoder` / чекбокс в UI).
- Выходные JPEG: пиксели повёрнуты по EXIF Orientation (сброс в 1),
  в APP1 пишется базовый EXIF (Make/Model/DateTimeOriginal/ISO/
  Exposure/FNumber/LensModel).
- Стадия 2: план перемещений в журнале, `os.replace` только внутри тома,
  resume без пересоздания SHOOT_ID (`SHOOT_<YYYYMMDD>_<HHMM>_<4hex>`).
- Стадия 3: центральная `photon.db` (совместимая схема v3), сессии, пары
  RAW+JPEG одним кадром, в `PHOTO/` — только Img; `--deploy` копирует
  `rawcon.exe` рядом с базой.

## Ограничения v1 (честно)

- Web UI работает только локально на одной машине (127.0.0.1); сервер
  останавливается кнопкой «Закрыть RawCon» в интерфейсе или завершением процесса.
- Нет полной RAW-проявки (LibRaw-паритет): RAW-конверсия — из embedded JPEG
  (или внешнего dcraw/darktable, если найден рядом с exe).
- JXL/AVIF-энкодеры не подключены: профили `BALANCED/COMPACT/ALTERNATIVE`
  возвращают явную ошибку; готовые файлы этих форматов сборщик копирует как есть.
- В деривативы пишется базовый EXIF, но без ICC-профиля; ICC-конверсия
  в sRGB в Rust-версии не выполняется.
- Идентификаторы фото/кадров — Rust-native blake2b (форматы `PHO_/FRM_/AST_/SHOOT_`
  сохранены, значения не совпадают с Python SHA-путем).
