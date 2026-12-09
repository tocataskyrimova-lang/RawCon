# Build autonomous RawCon.exe (PyInstaller onedir + runtime/) on Windows.
#
#   .\build_exe.ps1
#
# Creates/uses .venv, installs requirements + PyInstaller, runs the test
# suite (build aborts on failure), then builds dist\RawCon\RawCon.exe.

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $Root

$VenvPython = Join-Path $Root '.venv\Scripts\python.exe'
$VenvPyInstaller = Join-Path $Root '.venv\Scripts\pyinstaller.exe'

if (-not (Test-Path $VenvPython)) {
    Write-Host 'Creating virtualenv .venv ...'
    python -m venv .venv
    if ($LASTEXITCODE -ne 0) { throw 'python -m venv .venv failed' }
}

Write-Host 'Installing dependencies into .venv ...'
& $VenvPython -m pip install --upgrade pip
if ($LASTEXITCODE -ne 0) { throw 'pip upgrade failed' }
& $VenvPython -m pip install -r requirements.txt pyinstaller
if ($LASTEXITCODE -ne 0) { throw 'pip install failed' }

Write-Host 'Running tests ...'
& $VenvPython -m unittest discover -s tests -v
if ($LASTEXITCODE -ne 0) { throw 'Tests failed - build aborted' }

Write-Host 'Building RawCon.exe (PyInstaller onedir, runtime/) ...'
$DistNode = Join-Path $Root 'dist\RawCon'
if (Test-Path $DistNode) { Remove-Item -Recurse -Force $DistNode }
& $VenvPyInstaller --noconfirm --clean RawCon.spec
if ($LASTEXITCODE -ne 0) { throw 'PyInstaller build failed' }

$Exe = Join-Path $Root 'dist\RawCon\RawCon.exe'
$RuntimeDir = Join-Path $Root 'dist\RawCon\runtime'
if (-not (Test-Path $Exe)) { throw "Expected executable not found: $Exe" }
if (-not (Test-Path $RuntimeDir)) { throw "Expected runtime directory not found: $RuntimeDir" }

# Assemble the portable node in the same layout as the original PHOTON
# distribution (exe + runtime/ at the root, plus .photon/, config/, PHOTO/).
$Node = Join-Path $Root 'dist\RawCon'
New-Item -ItemType Directory -Force -Path `
    (Join-Path $Node '.photon\manifests'), `
    (Join-Path $Node '.photon\backups'), `
    (Join-Path $Node 'config'), `
    (Join-Path $Node 'PHOTO') | Out-Null

Write-Host 'Initializing empty archive database in portable node ...'
& $VenvPython -c "import sys; sys.path.insert(0, 'src'); from pathlib import Path; from rawcon.core.database import ArchiveDatabase; ArchiveDatabase(Path(sys.argv[1]) / '.photon' / 'photon.db').close()" $Node
if ($LASTEXITCODE -ne 0) { throw 'archive init failed' }
if (-not (Test-Path (Join-Path $Node '.photon\photon.db'))) { throw 'photon.db was not created in portable node' }

Write-Host ''
Write-Host "Built portable node (PHOTON-style layout): $Node"
Write-Host "  $Exe"
Write-Host "  $RuntimeDir"
Write-Host "  $(Join-Path $Node '.photon\photon.db')"
Write-Host "  $(Join-Path $Node 'config')"
Write-Host "  $(Join-Path $Node 'PHOTO')"
