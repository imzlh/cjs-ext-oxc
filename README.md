# ext-oxc

`ext-oxc/` builds the optional native `oxc` module used by CTS for fast
TypeScript/JSX transform and import scanning.

The extension is intentionally separate from the core runtime. The final
artifact is a loadable native library:

```text
oxc.so
oxc.dylib
oxc.dll
```

## Architecture

```text
CTS TypeScript
  -> cts/src/oxc.ts
  -> import.meta.register("oxc", path)
  -> import.meta.use("oxc")
  -> native/binding.c
  -> Rust staticlib in src/lib.rs
  -> pinned OXC crates
```

Files:

| Path | Role |
| --- | --- |
| `src/lib.rs` | Rust implementation and C ABI wrapper |
| `include/cjs_oxc.h` | C ABI declarations |
| `native/binding.c` | QuickJS/circu.js module glue |
| `Cargo.toml` | Pinned OXC crate versions |
| `CMakeLists.txt` | Native extension build |
| `build.sh`, `build.ps1` | Convenience build scripts |
| `examples/` | Small extension usage examples |

## Exposed API

The JS-facing module exposes:

```ts
transpile(source, options)
scanImports(source, options)
```

`transpile()` returns generated JavaScript and dependency information.
`scanImports()` extracts import/require specifiers without generating code.

Supported source kinds are:

```text
js, jsx, ts, tsx
```

## Build

Linux/macOS:

```sh
export CJS_DIR=/absolute/path/to/circu.js
./build.sh
```

Windows:

```powershell
$env:CJS_DIR="D:\path\to\circu.js"
$env:CNO_IMPLIB="D:\path\to\cno.lib"
.\build.ps1
```

The first build may need network access for Cargo dependencies and the CMake
Rust integration dependency.

## Host Symbol Requirements

The extension calls QuickJS `JS_*` APIs supplied by the host runtime. The host
must export those symbols.

Platform notes:

- Linux: build the host with exported symbols, for example via CMake
  `ENABLE_EXPORTS` or linker `-rdynamic`.
- macOS: unresolved symbols are resolved by the host at load time.
- Windows: build an import library for the host and pass it as `CNO_IMPLIB`.

The extension must be compiled against the same QuickJS ABI/configuration as
the host runtime.

## CTS Integration

CTS tries to load OXC from `cts/src/oxc.ts`. When loading succeeds:

- dependency scanning can use `scanImports()`
- source transformation can use `transpile()`
- Sucrase remains the fallback path

Disable OXC with:

```sh
cno run --no-oxc <file>
CTS_NO_OXC=true cno run <file>
```

## Maintenance Notes

OXC Rust APIs change between releases. Crate versions in `Cargo.toml` are
pinned. If they are bumped, inspect call sites marked with `OXC-API:` in
`src/lib.rs`.
