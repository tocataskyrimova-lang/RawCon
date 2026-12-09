# -*- mode: python ; coding: utf-8 -*-
"""PyInstaller onedir spec for RawCon.

Produces dist/RawCon/RawCon.exe with all dependencies in dist/RawCon/runtime/
(contents_directory="runtime"), windowed (console=False). The resulting
folder runs without a system Python installation.
"""

from PyInstaller.utils.hooks import collect_all

datas = []
binaries = []
hiddenimports = []

for _pkg in ("rawpy", "pillow_jxl", "pillow_avif", "piexif", "exifread", "PySide6", "shiboken6"):
    try:
        _d, _b, _h = collect_all(_pkg)
        datas += _d
        binaries += _b
        hiddenimports += _h
    except Exception:
        pass

hiddenimports += [
    "rawcon.ui.wizard",
    "PIL.JpegImagePlugin",
    "PIL.AvifImagePlugin",
    "pillow_jxl.JpegXLImagePlugin",
    "pillow_avif.AvifImagePlugin",
    "piexif",
    "exifread",
    "rawpy._rawpy",
]

a = Analysis(
    ["app.py"],
    pathex=["src"],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=["cupy"],
    noarchive=False,
)
pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name="RawCon",
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    console=False,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    codesign_entitlements_file=None,
    contents_directory="runtime",
)

coll = COLLECT(
    exe,
    a.binaries,
    a.datas,
    strip=False,
    upx=False,
    upx_exclude=[],
    name="RawCon",
)
