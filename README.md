# RawCon

Новый трёхстадийный конвейер поверх ядра PHOTON ARCHIVE
(см. `docs/CONCEPT_PRESENTATION.md`, карта переиспользования —
`docs/REUSE_MAP.md`, исходный концепт — `RawCon_концепт.md`).

```text
Стадия 1  Диск → лёгкий скан (без SHA) + выборочная конверсия в <dir>/.photon_out/Img/
Стадия 2  (опционально) Наведение порядка: Год/Месяц/Съёмка/Оригиналы|Img, os.replace по журналу
Стадия 3  Сборка портативного узла PHOTON/ с общей photon.db; в PHOTO/ — только Img
```

## Запуск

```powershell
cd C:\PHOTON_PILOT\RawCon
python -m pip install -e .            # или: set PYTHONPATH=src
python app.py                         # мастер (нужен PySide6)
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
python app.py cli assemble --source D:\2026 --target E:\PHOTON
```

## Тесты

```powershell
python -m unittest discover -s tests -v
```
