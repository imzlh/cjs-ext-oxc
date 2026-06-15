#!/usr/bin/env sh
# Linux / macOS build helper.
#   CNO_SRC_DIR=/path/to/cno/src QUICKJS_DIR=/path/to/cno/deps/quickjs ./build.sh
set -eu
: "${CNO_SRC_DIR:?set CNO_SRC_DIR to your cno src/ dir (has tjs.h)}"
: "${QUICKJS_DIR:?set QUICKJS_DIR to the dir with quickjs.h}"

cmake -S . -B build -DCMAKE_BUILD_TYPE=Release \
  -DCNO_SRC_DIR="$CNO_SRC_DIR" \
  -DQUICKJS_DIR="$QUICKJS_DIR"
cmake --build build --config Release --parallel

echo
echo "Built module ->"
ls -la build/swc.* 2>/dev/null || true
echo
echo "Make sure cno itself was linked with -rdynamic (Linux) so the plugin can"
echo "resolve JS_* symbols from the host at load time."
