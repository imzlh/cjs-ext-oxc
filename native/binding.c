/* cjs-ext-oxc — QuickJS binding for CNO (circu.js).
 *
 * Exposes one external native module named "oxc":
 *
 *     oxc.transpile(source, { kind, depsOnly, filename }) -> { code, deps, sourceMap? }
 *     oxc.scanImports(source, { kind })         -> string[]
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

static JSValue str_or_empty(JSContext *ctx, String s) {
    const char *p = s.ptr ? (const char *) s.ptr : "";
    return JS_NewStringLen(ctx, p, s.len);
}

/* Consumes `r` (always frees it). want_code=1 -> { code, deps, sourceMap }; else -> deps[]. */
static JSValue build_result(JSContext *ctx, OXCResult *r, int want_code) {
    if (!r) return JS_ThrowOutOfMemory(ctx);

    if (!r->ok) {
        JSValue err = JS_ThrowTypeError(ctx, "oxc: %.*s",
                                        (int) r->error.len,
                                        r->error.ptr ? (const char *) r->error.ptr : "unknown error");
        cjs_oxc_result_free(r);
        return err;
    }

    JSValue deps = JS_NewArray(ctx);
    for (size_t i = 0; i < r->deps_len; i++) {
        JS_SetPropertyUint32(ctx, deps, (uint32_t) i, str_or_empty(ctx, r->deps[i]));
    }

    JSValue out;
    if (want_code) {
        out = JS_NewObject(ctx);
        JS_SetPropertyStr(ctx, out, "code", str_or_empty(ctx, r->code));
        JS_SetPropertyStr(ctx, out, "deps", deps);
        if (r->source_map.len > 0) {
            JS_SetPropertyStr(ctx, out, "sourceMap", str_or_empty(ctx, r->source_map));
        }
    } else {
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
    return build_result(ctx, r, deps_only ? 0 : 1);
}

static JSValue js_scan_imports(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    if (argc < 1) return JS_ThrowTypeError(ctx, "scanImports(source, opts?) requires source");

    size_t len = 0;
    const char *src = JS_ToCStringLen(ctx, &len, argv[0]);
    if (!src) return JS_EXCEPTION;

    int kind = kind_from_opts(ctx, argc > 1 ? argv[1] : JS_UNDEFINED);
    OXCResult *r = cjs_oxc_transpile((const uint8_t *) src, len, kind, 1, NULL, 0);
    JS_FreeCString(ctx, src);
    return build_result(ctx, r, 0);
}

/* Populate the module namespace object. */
static void cjs_ext_oxc_init(JSContext *ctx, JSValue ns) {
    JS_SetPropertyStr(ctx, ns, "transpile", JS_NewCFunction(ctx, js_transpile, "transpile", 2));
    JS_SetPropertyStr(ctx, ns, "scanImports", JS_NewCFunction(ctx, js_scan_imports, "scanImports", 2));
    JS_SetPropertyStr(ctx, ns, "version", JS_NewString(ctx, "cjs-ext-oxc 0.1.0 (oxc)"));
}

/* The registered name MUST equal the name you pass to import.meta.register().
 * worker_safe = true: the transpiler is stateless and thread-independent. */
DEF_MODULE("oxc", cjs_ext_oxc_init, true)
