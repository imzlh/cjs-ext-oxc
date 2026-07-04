# Windows (MSVC) build helper.
#   $env:CJS_DIR="D:\path\to\circu.js"
#   $env:CNO_IMPLIB="D:\path\to\cno.lib"
#   .\build.ps1
$ErrorActionPreference = "Stop"

if (-not $env:CJS_DIR)    { throw "set CJS_DIR (path to circu.js checkout root)" }
if (-not $env:CNO_IMPLIB) { throw "set CNO_IMPLIB (path to cno.lib)" }

cmake -S . -B build -DCMAKE_BUILD_TYPE=Release `
  -DCJS_DIR="$env:CJS_DIR" `
  -DCNO_IMPLIB="$env:CNO_IMPLIB"
cmake --build build --config Release --parallel

Write-Host "`nBuilt module -> build\Release\oxc.dll (or build\oxc.dll)"
