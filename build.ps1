# Windows (MSVC) build helper. Needs a Rust toolchain (cargo on PATH).
#   $env:CJS_DIR="D:\path\to\circu.js"
#   # JS_* lives in qjs.dll -> link ITS import lib, not cjs.lib (see README)
#   $env:CNO_IMPLIB="D:\path\to\build\circu.js\deps\quickjs\qjs.lib"
#   .\build.ps1
$ErrorActionPreference = "Stop"

if (-not $env:CJS_DIR)    { throw "set CJS_DIR (path to circu.js checkout root)" }
if (-not $env:CNO_IMPLIB) { throw "set CNO_IMPLIB (path to deps\circu.js\deps\quickjs\qjs.lib)" }

try { cargo --version *> $null } catch { throw "cargo not found on PATH — a Rust toolchain is required" }
if ($LASTEXITCODE -ne 0) { throw "cargo not found on PATH — a Rust toolchain is required" }

# Release even against a Debug host: the Rust staticlib always uses the release
# dynamic CRT and is linked into this DLL. USING_QJS_SHARED matches the host and
# gives the JS_* prototypes __declspec(dllimport). See README.
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release `
  -DCJS_DIR="$env:CJS_DIR" `
  -DCNO_IMPLIB="$env:CNO_IMPLIB" `
  -DCMAKE_C_FLAGS="/DUSING_QJS_SHARED"
cmake --build build --config Release --parallel

# Ninja (single-config) writes build\oxc.dll; Visual Studio adds Release\.
$dll = @("build\oxc.dll", "build\Release\oxc.dll") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if ($dll) {
    Write-Host "`nBuilt module -> $dll"
} else {
    Write-Warning "`nBuild reported success but no oxc.dll was found under build\"
}
