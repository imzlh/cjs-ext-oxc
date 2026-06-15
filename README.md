# cjs-ext-swc

An **external native module** for CNO (your `circu.js` / txiki-style QuickJS +
libuv runtime) that transpiles **TS / TSX / JS / JSX → JS** and extracts a
file's **import specifiers** — in one native call. Powered by
[**oxc**](https://oxc.rs) (“A collection of high-performance JavaScript tools”,
written in Rust).

> Despite the name (`*-swc`), the engine here is **oxc** — leaner and faster to
> build than swc. The two integrate the same way; see *Swapping the engine*.

## Why it's built this way

Your pain with swc-via-WASM was three stacked slowdowns: native Rust → WASM
bytecode → WAMR **interpreter**, plus a giant AST copy across the boundary. And
sucrase was slow because it's **JS** running in QuickJS, which has **no JIT**.

The fix is to run the transpiler as **natively-compiled code that never touches
your JS engine**:

- oxc is compiled to machine code, so “QuickJS has no JIT” is irrelevant.
- No WASM, no interpreter.
- Only **`{ code, deps }`** crosses the C↔JS boundary — no AST. `deps` is a
  handful of short strings; `code` is the same order of size as the input.

And because you don't want to double your 3 MB core, oxc lives entirely in a
**separate loadable `.so`/`.dll`** — not linked into `cno`.

## Architecture

```
  +-----------------------------+        +--------------------------------+
  |  cno core (3 MB, unchanged) |        |  swc.so / swc.dll  (this repo) |
  |                             | dlopen |                                |
  |  QuickJS  <--- JS_* symbols-+------->+--- native/binding.c  (C glue)  |
  |  import.meta.register/use   |        |        |  links                 |
  +-----------------------------+        |        v                       |
                                         |   libcjs_swc_core.a  (Rust/oxc) |
                                         +--------------------------------+
```

- **`src/lib.rs`** — Rust `staticlib`. Wraps oxc, exposes a tiny C ABI
  (`cjs_swc_transpile` / `cjs_swc_result_free`). Knows nothing about QuickJS.
- **`native/binding.c`** — C glue. Implements the QuickJS functions and exports
  the single `tjs_module_info` symbol cno's loader looks for (via the
  `DEF_MODULE` macro from your `tjs.h`). Links the Rust archive.
- Final artifact: **`swc.so` / `swc.dll` / `swc.dylib`** — the only file you ship
  alongside cno.

## How cno loads it (the ABI)

Your loader (`modules.c` → `tjs__dynmod_load`) `dlopen`s the file, reads
`tjs_module_info()`, checks `abi_version == 1` and that the declared name
matches the registered name, then calls `init(ctx, ns)`. This project's
`DEF_MODULE("swc", cjs_ext_swc_init, true)` satisfies that contract
(`worker_safe = true` because the transpiler is stateless).

## Usage (JS)

```js
// default build exposes register/use on import.meta
import.meta.register("swc", "/abs/path/to/swc.so");
const swc = import.meta.use("swc");

const { code, deps } = swc.transpile(srcString, { kind: "tsx" });
//   kind: "js" | "jsx" | "ts" | "tsx"  (default "tsx", a superset of all four)

const imports = swc.scanImports(srcString, { kind: "tsx" }); // fast, no codegen
```

> If your cno is compiled with `CJS__DISABLE_MODULE_USE`, `register`/`use` are
> instead injected on the global object under the internal symbols
> `cjs.internal.register` / `cjs.internal.use` — adjust accordingly.

What gets detected as a dependency: static `import`, `export … from`,
`export * from`, dynamic `import()`, CommonJS `require("…")` (so it handles
UMD/CJS bundles like `typescript.js`), and TS `import x = require("…")`.

## Building

Prereqs: a Rust toolchain (`rustup`), CMake ≥ 3.20, and a C compiler. The first
configure fetches [Corrosion](https://github.com/corrosion-rs/corrosion) and
lets Cargo pull the pinned oxc crates (needs network the first time).

### Linux / macOS
```sh
export CNO_SRC_DIR=/path/to/cno/src           # contains tjs.h
export QUICKJS_DIR=/path/to/cno/deps/quickjs  # contains quickjs.h
./build.sh
# -> build/swc.so  (or build/swc.dylib)
```

### Windows (MSVC)
```powershell
$env:CNO_SRC_DIR="D:\path\to\cno\src"
$env:QUICKJS_DIR="D:\path\to\cno\deps\quickjs"
$env:CNO_IMPLIB="D:\path\to\cno.lib"   # see "Symbol resolution"
.\build.ps1
```

## Symbol resolution (read this — it's the #1 thing that bites)

The plugin calls `JS_*` functions that live in the **cno executable**. Those
symbols are intentionally left undefined in the plugin and resolved from the
host at load time. That only works if the host exports them:

- **Linux:** build `cno` with `-rdynamic` (CMake: `set_target_properties(cno
  PROPERTIES ENABLE_EXPORTS ON)` or `-Wl,--export-dynamic`). Otherwise
  `dlopen` succeeds but `JS_*` resolve to garbage / fail.
- **macOS:** the plugin links with `-undefined dynamic_lookup` (already set in
  CMake); the host's symbols are found at load time.
- **Windows:** a DLL cannot have unresolved imports. You must (a) make cno
  **export** the QuickJS API (a `.def` file listing `JS_*`, or `__declspec
  (dllexport)`), which produces an import lib, and (b) point `-DCNO_IMPLIB=` at
  that `cno.lib`. Statically-linked Rust also needs the usual system libs
  (`ws2_32`, `bcrypt`, `userenv`, `ntdll`); Corrosion adds these, but if you see
  unresolved externals, add them to the link.

## ABI matching (the #2 thing that bites)

`native/binding.c` includes the host's `quickjs.h`. Compile it with the **same
QuickJS configuration flags** as your cno core (especially the `JSValue`
representation — NaN-boxing vs struct). A mismatch corrupts `JSValue` silently.
Add any such `-D` flags via `target_compile_definitions` in `CMakeLists.txt`.

## oxc API churn

oxc's Rust API moves between minor releases. `Cargo.toml` **pins** exact
versions. If you bump them, the call sites tagged `OXC-API:` in `src/lib.rs` are
where edits are most likely needed (the `Visit`/`walk` module path, the
semantic `into_scoping()` shape, and the `Transformer::build_*` signature).

## Swapping the engine (oxc ↔ swc)

The C glue and ABI are engine-agnostic. To use swc instead, keep
`include/cjs_swc.h` and `native/binding.c` unchanged and reimplement the two
`#[no_mangle]` functions in `src/lib.rs` with `swc_core`. swc's
`swc_ecma_dep_graph::analyze_dependencies` is a stable, purpose-built way to get
the `deps` list if you'd rather not maintain the oxc visitor.

## Incremental note

Since cno has `mod_fswatch`, a watch-mode bundler can cache parse results and
re-scan only changed files. oxc parses fast enough that a full re-scan per
changed file is already cheap; if you later want true incremental reparsing,
tree-sitter is the better tool — but for transpile + dep-extraction, oxc here is
the right call.

## Layout

```
cjs-ext-swc/
  Cargo.toml            # Rust staticlib, pinned oxc deps
  src/lib.rs            # oxc transpile + dep scan, C ABI + FFI
  include/cjs_swc.h     # the C ABI contract
  native/binding.c      # QuickJS glue + DEF_MODULE("swc", ...)
  CMakeLists.txt        # Corrosion(Rust) + C module, per-OS link rules
  build.sh / build.ps1  # convenience wrappers
  examples/demo.js      # register + use + transpile/scan
```
