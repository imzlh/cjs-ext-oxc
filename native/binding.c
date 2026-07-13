/* cjs-ext-oxc — QuickJS binding for CNO (circu.js).
 *
 * Exposes one external native module named "oxc":
 *
 *     oxc.transpile(source, { kind, depsOnly, filename }) -> { code, deps, sourceMap? }
 *     oxc.scanImports(source, { kind })         -> string[]
 *     oxc.transpileFast(source, kind, filename) -> { code, deps, sourceMap? }
 *     oxc.scanImportsFast(source, kind)         -> string[]
 *     oxc.transpileBytes(bytes, kind, filename) -> { code, deps, sourceMap? }
 *     oxc.scanImportsBytes(bytes, kind)         -> string[]
 *     oxc.version                               -> string
 *
 * where kind is "js" | "jsx" | "ts" | "tsx" (default "tsx", a superset that
 * parses all four). depsOnly skips codegen for a fast import-only scan.
 * filename sets the sourcemap "source" entry and lets it double as the
 * generated file's registered path for `import.meta.use('sourcemap')`.
 *
 * BUILD ABI WARNING: compile this against the SAME quickjs.h and the SAME
 * compile flags as your cno core (especially the JS_NAN_BOXING / pointer
 * config). A mismatch silently corrupts the JSValue ABI.
 *
 * SYMBOL RESOLUTION: this .so/.dll calls JS_* functions that live in the cno
 * executable. The host must EXPORT those symbols (Linux: build cno with
 * -rdynamic; macOS: -undefined dynamic_lookup here; Windows: link cno.lib).
 * See README.
 */
#include <string.h>

#include "tjs.h"        /* DEF_MODULE, TJSModuleInfo, JSContext, JSValue, JS_* (pulls quickjs.h) */
#include "header.h"     /* the Rust staticlib's C ABI */

/* Parse the optional { kind } option. Defaults to tsx (handles .ts/.tsx/.js/.jsx). */
static int kind_from_opts(JSContext *ctx, JSValueConst opts) {
    int kind = 3; /* tsx */
    if (JS_IsObject(opts)) {
        JSValue k = JS_GetPropertyStr(ctx, opts, "kind");
        if (JS_IsString(k)) {
            const char *s = JS_ToCString(ctx, k);
            if (s) {
                if (!strcmp(s, "js")) kind = 0;
                else if (!strcmp(s, "jsx")) kind = 1;
                else if (!strcmp(s, "ts")) kind = 2;
                else if (!strcmp(s, "tsx")) kind = 3;
                JS_FreeCString(ctx, s);
            }
        }
        JS_FreeValue(ctx, k);
    }
    return kind;
}

static int kind_from_int_arg(JSContext *ctx, JSValueConst value) {
    int32_t kind = 3; /* tsx */
    if (!JS_IsNumber(value)) {
        return 3;
    }
    if (JS_ToInt32(ctx, &kind, value)) {
        return 3;
    }
    return (kind >= 0 && kind <= 3) ? kind : 3;
}

static JSValue str_or_empty(JSContext *ctx, String s) {
    const char *p = s.ptr ? (const char *) s.ptr : "";
    return JS_NewStringLen(ctx, p, s.len);
}

/* ArrayBuffer-backed bytes (+ trailing NUL). Prefer ArrayBuffer over SAB:
 * long multi-file runs hit "ArrayBuffer object expected" when SAB +
 * JS_GetArrayBuffer was used to build the Uint8Array view. */
static JSValue shared_bytes_copy(JSContext *ctx, String s) {
    if (s.len >= INT32_MAX) return JS_ThrowRangeError(ctx, "output too large");

    JSValue global = JS_GetGlobalObject(ctx);
    JSValue ctor = JS_GetPropertyStr(ctx, global, "ArrayBuffer");
    JS_FreeValue(ctx, global);
    if (JS_IsException(ctor)) return ctor;

    JSValue length = JS_NewInt64(ctx, (int64_t) s.len + 1);
    JSValue buffer = JS_CallConstructor(ctx, ctor, 1, &length);
    JS_FreeValue(ctx, ctor);
    JS_FreeValue(ctx, length);
    if (JS_IsException(buffer)) return buffer;

    size_t buffer_len = 0;
    uint8_t *data = JS_GetArrayBuffer(ctx, &buffer_len, buffer);
    if (!data || buffer_len != s.len + 1) {
        JS_FreeValue(ctx, buffer);
        return JS_EXCEPTION;
    }
    if (s.len) memcpy(data, s.ptr, s.len);
    data[s.len] = 0;

    JSValue args[] = { buffer, JS_NewInt64(ctx, 0), JS_NewInt64(ctx, s.len) };
    JSValue bytes = JS_NewTypedArray(ctx, 3, args, JS_TYPED_ARRAY_UINT8);
    JS_FreeValue(ctx, buffer);
    return bytes;
}

/* Consumes `r` (always frees it). want_code=1 -> code object; else -> deps[]. */
static JSValue build_result(JSContext *ctx, OXCResult *r, int want_code, int include_deps) {
    if (!r) return JS_ThrowOutOfMemory(ctx);

    if (!r->ok) {
        JSValue err = JS_ThrowTypeError(ctx, "oxc: %.*s",
                                        (int) r->error.len,
                                        r->error.ptr ? (const char *) r->error.ptr : "unknown error");
        cjs_oxc_result_free(r);
        return err;
    }

    JSValue out;
    if (want_code) {
        out = JS_NewObject(ctx);
        JS_SetPropertyStr(ctx, out, "code", str_or_empty(ctx, r->code));
        if (include_deps) {
            JSValue deps = JS_NewArray(ctx);
            for (size_t i = 0; i < r->deps_len; i++) {
                JS_SetPropertyUint32(ctx, deps, (uint32_t) i, str_or_empty(ctx, r->deps[i]));
            }
            JS_SetPropertyStr(ctx, out, "deps", deps);
        }
        if (r->source_map.len > 0) {
            JS_SetPropertyStr(ctx, out, "sourceMap", str_or_empty(ctx, r->source_map));
        }
    } else {
        JSValue deps = JS_NewArray(ctx);
        for (size_t i = 0; i < r->deps_len; i++) {
            JS_SetPropertyUint32(ctx, deps, (uint32_t) i, str_or_empty(ctx, r->deps[i]));
        }
        out = deps; /* scanImports returns the array directly */
    }

    cjs_oxc_result_free(r);
    return out;
}

static JSValue js_transpile(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "transpile(source, opts?) requires source");

    size_t len = 0;
    const char *src = JS_ToCStringLen(ctx, &len, argv[0]);
    if (!src) return JS_EXCEPTION;

    JSValueConst opts = argc > 1 ? argv[1] : JS_UNDEFINED;
    int kind = kind_from_opts(ctx, opts);

    int deps_only = 0;
    const char *filename = NULL;
    size_t filename_len = 0;
    if (JS_IsObject(opts)) {
        JSValue d = JS_GetPropertyStr(ctx, opts, "depsOnly");
        deps_only = JS_ToBool(ctx, d) == 1;
        JS_FreeValue(ctx, d);

        JSValue f = JS_GetPropertyStr(ctx, opts, "filename");
        if (JS_IsString(f)) filename = JS_ToCStringLen(ctx, &filename_len, f);
        JS_FreeValue(ctx, f);
    }

    OXCResult *r = cjs_oxc_transpile((const uint8_t *) src, len, kind, deps_only ? 1 : 0,
                                      (const uint8_t *) filename, filename_len);
    JS_FreeCString(ctx, src);
    if (filename) JS_FreeCString(ctx, filename);
    return build_result(ctx, r, deps_only ? 0 : 1, 1);
}

static JSValue js_transpile_fast(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "transpileFast(source, kind, filename?) requires source");

    size_t len = 0;
    const char *src = JS_ToCStringLen(ctx, &len, argv[0]);
    if (!src) return JS_EXCEPTION;

    int kind = argc > 1 ? kind_from_int_arg(ctx, argv[1]) : 3;
    const char *filename = NULL;
    size_t filename_len = 0;
    if (argc > 2 && JS_IsString(argv[2])) {
        filename = JS_ToCStringLen(ctx, &filename_len, argv[2]);
    }

    OXCResult *r = cjs_oxc_transpile((const uint8_t *) src, len, kind, 2,
                                      (const uint8_t *) filename, filename_len);
    JS_FreeCString(ctx, src);
    if (filename) JS_FreeCString(ctx, filename);
    return build_result(ctx, r, 1, 0);
}

static JSValue js_scan_imports(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "scanImports(source, opts?) requires source");

    size_t len = 0;
    const char *src = JS_ToCStringLen(ctx, &len, argv[0]);
    if (!src) return JS_EXCEPTION;

    int kind = kind_from_opts(ctx, argc > 1 ? argv[1] : JS_UNDEFINED);
    OXCResult *r = cjs_oxc_transpile((const uint8_t *) src, len, kind, 1, NULL, 0);
    JS_FreeCString(ctx, src);
    return build_result(ctx, r, 0, 1);
}

static JSValue js_scan_imports_fast(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "scanImportsFast(source, kind?) requires source");

    size_t len = 0;
    const char *src = JS_ToCStringLen(ctx, &len, argv[0]);
    if (!src) return JS_EXCEPTION;

    int kind = argc > 1 ? kind_from_int_arg(ctx, argv[1]) : 3;
    OXCResult *r = cjs_oxc_transpile((const uint8_t *) src, len, kind, 1, NULL, 0);
    JS_FreeCString(ctx, src);
    return build_result(ctx, r, 0, 1);
}

static uint8_t *get_bytes(JSContext *ctx, JSValueConst value, size_t *len, JSValue *ab_ref) {
    size_t off = 0;
    size_t view_len = 0;
    size_t bytes_per_element = 0;
    *ab_ref = JS_UNDEFINED;
    uint8_t *ptr = JS_GetArrayBuffer(ctx, len, value);
    if (ptr) return ptr;
    // TypedArray path: clear the "ArrayBuffer object expected" from the cast above.
    {
        JSValue exc = JS_GetException(ctx);
        JS_FreeValue(ctx, exc);
    }

    JSValue ab = JS_GetTypedArrayBuffer(ctx, value, &off, &view_len, &bytes_per_element);
    if (JS_IsException(ab)) return NULL;
    ptr = JS_GetArrayBuffer(ctx, len, ab);
    if (!ptr) {
        JS_FreeValue(ctx, ab);
        return NULL;
    }
    *len = view_len;
    *ab_ref = ab;
    return ptr + off;
}

static JSValue js_scan_imports_bytes(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "scanImportsBytes(bytes, kind?) requires bytes");

    size_t len = 0;
    JSValue ab_ref = JS_UNDEFINED;
    uint8_t *src = get_bytes(ctx, argv[0], &len, &ab_ref);
    if (!src) return JS_ThrowTypeError(ctx, "scanImportsBytes expects ArrayBuffer/TypedArray");

    int kind = argc > 1 ? kind_from_int_arg(ctx, argv[1]) : 3;
    OXCResult *r = cjs_oxc_transpile(src, len, kind, 1, NULL, 0);
    JS_FreeValue(ctx, ab_ref);
    return build_result(ctx, r, 0, 1);
}

static JSValue js_transpile_bytes(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "transpileBytes(bytes, kind, filename?) requires bytes");

    size_t len = 0;
    JSValue ab_ref = JS_UNDEFINED;
    uint8_t *src = get_bytes(ctx, argv[0], &len, &ab_ref);
    if (!src) return JS_ThrowTypeError(ctx, "transpileBytes expects ArrayBuffer/TypedArray");

    int kind = argc > 1 ? kind_from_int_arg(ctx, argv[1]) : 3;
    const char *filename = NULL;
    size_t filename_len = 0;
    if (argc > 2 && JS_IsString(argv[2])) {
        filename = JS_ToCStringLen(ctx, &filename_len, argv[2]);
    }

    OXCResult *r = cjs_oxc_transpile(src, len, kind, 2,
                                      (const uint8_t *) filename, filename_len);
    if (filename) JS_FreeCString(ctx, filename);
    JS_FreeValue(ctx, ab_ref);
    return build_result(ctx, r, 1, 0);
}

static JSValue js_transpile_shared_bytes(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "transpileSharedBytes(bytes, kind, filename?) requires bytes");

    size_t len = 0;
    JSValue ab_ref = JS_UNDEFINED;
    uint8_t *src = get_bytes(ctx, argv[0], &len, &ab_ref);
    if (!src) return JS_ThrowTypeError(ctx, "transpileSharedBytes expects ArrayBuffer/TypedArray");

    int kind = argc > 1 ? kind_from_int_arg(ctx, argv[1]) : 3;
    const char *filename = NULL;
    size_t filename_len = 0;
    if (argc > 2 && JS_IsString(argv[2])) {
        filename = JS_ToCStringLen(ctx, &filename_len, argv[2]);
    }

    OXCResult *r = cjs_oxc_transpile(src, len, kind, 2,
                                      (const uint8_t *) filename, filename_len);
    if (filename) JS_FreeCString(ctx, filename);
    JS_FreeValue(ctx, ab_ref);
    if (!r || !r->ok) return build_result(ctx, r, 1, 0);

    JSValue out = JS_NewObject(ctx);
    if (JS_IsException(out)) goto fail;
    JSValue code = shared_bytes_copy(ctx, r->code);
    if (JS_IsException(code)) goto fail;
    if (JS_SetPropertyStr(ctx, out, "code", code) < 0) goto fail;
    if (r->source_map.len > 0) {
        JSValue source_map = shared_bytes_copy(ctx, r->source_map);
        if (JS_IsException(source_map)) goto fail;
        if (JS_SetPropertyStr(ctx, out, "sourceMap", source_map) < 0) goto fail;
    }
    cjs_oxc_result_free(r);
    return out;
fail:
    JS_FreeValue(ctx, out);
    cjs_oxc_result_free(r);
    return JS_EXCEPTION;
}

/* Populate the module namespace object. */
static void cjs_ext_oxc_init(JSContext *ctx, JSValue ns) {
    JS_SetPropertyStr(ctx, ns, "transpile", JS_NewCFunction(ctx, js_transpile, "transpile", 2));
    JS_SetPropertyStr(ctx, ns, "scanImports", JS_NewCFunction(ctx, js_scan_imports, "scanImports", 2));
    JS_SetPropertyStr(ctx, ns, "transpileFast", JS_NewCFunction(ctx, js_transpile_fast, "transpileFast", 3));
    JS_SetPropertyStr(ctx, ns, "scanImportsFast", JS_NewCFunction(ctx, js_scan_imports_fast, "scanImportsFast", 2));
    JS_SetPropertyStr(ctx, ns, "transpileBytes", JS_NewCFunction(ctx, js_transpile_bytes, "transpileBytes", 3));
    JS_SetPropertyStr(ctx, ns, "transpileSharedBytes", JS_NewCFunction(ctx, js_transpile_shared_bytes, "transpileSharedBytes", 3));
    JS_SetPropertyStr(ctx, ns, "scanImportsBytes", JS_NewCFunction(ctx, js_scan_imports_bytes, "scanImportsBytes", 2));
    JS_SetPropertyStr(ctx, ns, "version", JS_NewString(ctx, "cjs-ext-oxc 0.1.0 (oxc)"));
}

/* The registered name MUST equal the name you pass to import.meta.register().
 * worker_safe = true: the transpiler is stateless and thread-independent. */
DEF_MODULE("oxc", cjs_ext_oxc_init, true)
