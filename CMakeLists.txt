cmake_minimum_required(VERSION 3.20)
project(cjs_ext_swc C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

# ---------------------------------------------------------------------------
# Paths into your cno / circu.js source tree.
#   CNO_SRC_DIR : the src/ dir that contains tjs.h
#   QUICKJS_DIR : the dir that contains quickjs.h (cno deps/quickjs)
# ---------------------------------------------------------------------------
set(CNO_SRC_DIR "" CACHE PATH "Path to cno src/ dir (contains tjs.h)")
set(QUICKJS_DIR "" CACHE PATH "Path to dir containing quickjs.h")
if(NOT CNO_SRC_DIR OR NOT QUICKJS_DIR)
  message(FATAL_ERROR "Set -DCNO_SRC_DIR=... and -DQUICKJS_DIR=...")
endif()

# ---------------------------------------------------------------------------
# 1) Build the Rust (oxc) staticlib via Corrosion.
# ---------------------------------------------------------------------------
include(FetchContent)
FetchContent_Declare(Corrosion
  GIT_REPOSITORY https://github.com/corrosion-rs/corrosion.git
  GIT_TAG v0.5)
FetchContent_MakeAvailable(Corrosion)
corrosion_import_crate(MANIFEST_PATH "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml"
                       PROFILE release)
# Crate [lib] name is cjs_swc_core -> Corrosion target is `cjs_swc_core`.

# ---------------------------------------------------------------------------
# 2) Build the C glue as a loadable module that links the Rust archive.
#    Output is named to match the module you register: swc.so / swc.dll.
# ---------------------------------------------------------------------------
add_library(cjs_ext_swc MODULE native/binding.c)
target_include_directories(cjs_ext_swc PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}/include"
  "${CNO_SRC_DIR}"
  "${QUICKJS_DIR}")
target_link_libraries(cjs_ext_swc PRIVATE cjs_swc_core)
set_target_properties(cjs_ext_swc PROPERTIES PREFIX "" OUTPUT_NAME "swc")

# IMPORTANT: this module compiles against the host's quickjs.h. Pass the SAME
# QuickJS config flags your cno build uses (uncomment/adjust as needed):
# target_compile_definitions(cjs_ext_swc PRIVATE)

# ---------------------------------------------------------------------------
# 3) Platform-specific symbol resolution. The module calls JS_* functions that
#    live in the cno executable, so they are intentionally left UNDEFINED here
#    and resolved from the host process at dlopen() time.
# ---------------------------------------------------------------------------
if(APPLE)
  target_link_options(cjs_ext_swc PRIVATE -undefined dynamic_lookup)
elseif(WIN32)
  # Windows DLLs cannot have unresolved imports -> must link an import library
  # for cno.exe (and cno must export the JS_* API). See README "Windows".
  set(CNO_IMPLIB "" CACHE FILEPATH "Path to cno import library (e.g. cno.lib)")
  if(NOT CNO_IMPLIB)
    message(FATAL_ERROR "On Windows set -DCNO_IMPLIB=path\\to\\cno.lib")
  endif()
  target_link_libraries(cjs_ext_swc PRIVATE "${CNO_IMPLIB}")
else() # Linux / other ELF
  target_link_options(cjs_ext_swc PRIVATE -Wl,--allow-shlib-undefined)
  # Reminder: build cno itself with -rdynamic (ENABLE_EXPORTS) so JS_* are
  # visible to dlopen'd plugins.
endif()
