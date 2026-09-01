cmake_minimum_required(VERSION 3.20)
project(cjs_ext_oxc C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

# Corrosion cannot infer a Rust target triple for generic Linux cross toolchains.
# If it falls back to the host triple, it still forwards CMAKE_C_COMPILER as that
# host target's linker; an ARM compiler is then asked to accept host flags such
# as -m64.  GCC's configured target is the Rust triple we need in this case.
# An explicit -DRust_CARGO_TARGET=... always takes precedence.
if(CMAKE_CROSSCOMPILING AND NOT DEFINED Rust_CARGO_TARGET)
  execute_process(
    COMMAND "${CMAKE_C_COMPILER}" -dumpmachine
    OUTPUT_VARIABLE _CJS_RUST_CARGO_TARGET
    OUTPUT_STRIP_TRAILING_WHITESPACE
    RESULT_VARIABLE _CJS_RUST_CARGO_TARGET_RESULT)
  if(_CJS_RUST_CARGO_TARGET_RESULT EQUAL 0 AND _CJS_RUST_CARGO_TARGET)
    set(Rust_CARGO_TARGET "${_CJS_RUST_CARGO_TARGET}" CACHE STRING
        "Rust target triple used for cross-compiling")
    message(STATUS "Rust cross target inferred from C compiler: ${Rust_CARGO_TARGET}")
  else()
    message(FATAL_ERROR
      "Unable to infer a Rust target from ${CMAKE_C_COMPILER}; "
      "set -DRust_CARGO_TARGET=<target-triple> explicitly.")
  endif()
endif()

# ---------------------------------------------------------------------------
# Path to the circu.js checkout root (the dir that contains src/ and
# deps/quickjs/). tjs.h and quickjs.h locations are derived from it, not
# passed separately, since they always live at fixed spots relative to it.
# ---------------------------------------------------------------------------
set(CJS_DIR "" CACHE PATH "Path to circu.js root (contains src/tjs.h and deps/quickjs/quickjs.h)")
if(NOT CJS_DIR)
  message(FATAL_ERROR "Set -DCJS_DIR=/path/to/circu.js")
endif()
set(CJS_SRC_DIR "${CJS_DIR}/src")
set(CJS_QUICKJS_DIR "${CJS_DIR}/deps/quickjs")
if(NOT EXISTS "${CJS_SRC_DIR}/tjs.h")
  message(FATAL_ERROR "tjs.h not found under ${CJS_SRC_DIR} — is CJS_DIR set to the circu.js root?")
endif()
if(NOT EXISTS "${CJS_QUICKJS_DIR}/quickjs.h")
  message(FATAL_ERROR "quickjs.h not found under ${CJS_QUICKJS_DIR} — is CJS_DIR set to the circu.js root?")
endif()

# ---------------------------------------------------------------------------
# 1) Build the Rust (oxc) staticlib via Corrosion.
# ---------------------------------------------------------------------------
include(FetchContent)
FetchContent_Declare(Corrosion
  GIT_REPOSITORY https://github.com/corrosion-rs/corrosion.git
  GIT_TAG v0.6)
FetchContent_MakeAvailable(Corrosion)
corrosion_import_crate(MANIFEST_PATH "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml"
                       PROFILE release)
# Crate [lib] name is cjs_oxc_core -> Corrosion target is `cjs_oxc_core`.

# ---------------------------------------------------------------------------
# 2) Build the C glue as a loadable module that links the Rust archive.
#    Output is named to match the module you register: oxc.so / oxc.dll.
# ---------------------------------------------------------------------------
add_library(cjs_ext_oxc MODULE native/binding.c)
target_include_directories(cjs_ext_oxc PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}/include"
  "${CJS_SRC_DIR}"
  "${CJS_QUICKJS_DIR}"
  "${CJS_DIR}/deps/libuv/include")
target_link_libraries(cjs_ext_oxc PRIVATE cjs_oxc_core)
set_target_properties(cjs_ext_oxc PROPERTIES PREFIX "" OUTPUT_NAME "oxc")
if(MSVC)
  target_compile_options(cjs_ext_oxc PRIVATE /O1)
  # qjs.dll owns the QuickJS API in Windows builds. Match the declarations in
  # the host's quickjs.h so calls are emitted through its import library.
  target_compile_definitions(cjs_ext_oxc PRIVATE USING_QJS_SHARED)
else()
  target_compile_options(cjs_ext_oxc PRIVATE -Os -ffunction-sections -fdata-sections)
endif()

# IMPORTANT: this module compiles against the host's quickjs.h. Pass the SAME
# QuickJS config flags your cno build uses (uncomment/adjust as needed):
# target_compile_definitions(cjs_ext_oxc PRIVATE)

# ---------------------------------------------------------------------------
# 3) Platform-specific symbol resolution. The module calls JS_* functions that
#    live in the cno executable, so they are intentionally left UNDEFINED here
#    and resolved from the host process at dlopen() time.
# ---------------------------------------------------------------------------
if(APPLE)
  target_link_options(cjs_ext_oxc PRIVATE -undefined dynamic_lookup)
elseif(WIN32)
  # Windows DLLs cannot have unresolved imports -> must link an import library
  # for cno.exe (and cno must export the JS_* API). See README "Windows".
  set(CNO_IMPLIB "" CACHE FILEPATH "Path to cno import library (e.g. cno.lib)")
  if(NOT CNO_IMPLIB)
    message(FATAL_ERROR "On Windows set -DCNO_IMPLIB=path\\to\\cno.lib")
  endif()
  target_link_libraries(cjs_ext_oxc PRIVATE "${CNO_IMPLIB}")
else() # Linux / other ELF
  target_link_options(cjs_ext_oxc PRIVATE -Wl,--allow-shlib-undefined,--gc-sections,-s)
  # Reminder: build cno itself with -rdynamic (ENABLE_EXPORTS) so JS_* are
  # visible to dlopen'd plugins.
endif()
