# Windows (MSVC) build helper.
#   $env:CNO_SRC_DIR="D:\path\to\cno\src"
#   $env:QUICKJS_DIR="D:\path\to\cno\deps\quickjs"
#   $env:CNO_IMPLIB="D:\path\to\cno.lib"
#   .\build.ps1
$ErrorActionPreference = "Stop"

if (-not $env:CNO_SRC_DIR) { throw "set CNO_SRC_DIR" }
if (-not $env:QUICKJS_DIR) { throw "set QUICKJS_DIR" }
if (-not $env:CNO_IMPLIB)  { throw "set CNO_IMPLIB (path to cno.lib)" }

cmake -S . -B build -DCMAKE_BUILD_TYPE=Release `
  -DCNO_SRC_DIR="$env:CNO_SRC_DIR" `
  -DQUICKJS_DIR="$env:QUICKJS_DIR" `
  -DCNO_IMPLIB="$env:CNO_IMPLIB"
cmake --build build --config Release --parallel

Write-Host "`nBuilt module -> build\Release\swc.dll (or build\swc.dll)"
