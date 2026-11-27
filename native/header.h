/* cjs-ext-oxc — C ABI exposed by the Rust (oxc) staticlib.
 *
 * Ownership: every OXCResult* returned by cjs_oxc_transpile() is
 * heap-allocated by Rust and must be released by Rust via cjs_oxc_result_free().
 * Never free its fields with the C allocator.
 */
#ifndef CJS_OXC_H
#define CJS_OXC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct String {
    const uint8_t *ptr; /* UTF-8 bytes, NOT NUL-terminated */
    size_t len;
} String;

typedef struct OXCResult {
    int     ok;        /* 1 = success, 0 = error */
    String  code;      /* transpiled JS (valid when ok==1 && mode==0) */
    String  source_map;/* JSON sourcemap v3 (valid when ok==1 && mode==0); empty if unavailable */
    String *deps;      /* array of import specifiers (length = deps_len) */
    size_t  deps_len;
    String  error;     /* error message (valid when ok==0) */
} OXCResult;

/* kind: 0=js  1=jsx  2=ts  3=tsx
 * mode: 0=transpile + collect deps   1=deps-only (skip transform+codegen)
 *       2=transpile-only (skip dep collection)
 * filename/filename_len: source file path, used as the sourcemap "source"
 * entry; pass NULL/0 to fall back to a placeholder name.
 * is_cjs: 1 when the caller's resolved ModuleFormat is CommonJS, otherwise 0.
 * Returns NULL only on allocation failure. */
OXCResult *cjs_oxc_transpile(const uint8_t *src, size_t src_len,
                              int kind, int mode,
                              const uint8_t *filename, size_t filename_len,
                              int is_cjs);

void cjs_oxc_result_free(OXCResult *r);

#ifdef __cplusplus
}
#endif

#endif /* CJS_OXC_H */
