#!/usr/bin/env sh
# Linux / macOS build helper.
#   CJS_DIR=/path/to/circu.js ./build.sh
set -eu
: "${CJS_DIR:?set CJS_DIR to your circu.js checkout root (has src/tjs.h and deps/quickjs/quickjs.h)}"

cmake -S . -B build -DCMAKE_BUILD_TYPE=Release \
  -DCJS_DIR="$CJS_DIR"
cmake --build build --config Release --parallel

echo
echo "Built module ->"
ls -la build/oxc.* 2>/dev/null || true
echo
echo "Make sure cno itself was linked with -rdynamic (Linux) so the plugin can"
echo "resolve JS_* symbols from the host at load time."
