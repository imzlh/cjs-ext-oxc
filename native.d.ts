/**
 * OXC transpiler extension for cno/circu.js.
 * Rust (oxc) native bindings for fast JS/TS/JSX/TSX transpilation.
 *
 * Registered as module "oxc" via import.meta.register().
 */
declare namespace CModuleExternalOxc {

    /** Source language kind. */
    type Kind = "js" | "jsx" | "ts" | "tsx";

    /** Positional kind: 0=js, 1=jsx, 2=ts, 3=tsx. */
    type KindCode = 0 | 1 | 2 | 3;

    /** Options accepted by transpile() and scanImports(). */
    interface TranspileOpts {
        /** Source language kind. Default "tsx" (superset of all four). */
        kind?: Kind;
        /** When true, skip codegen — only collect imports. */
        depsOnly?: boolean;
        /** Source file path. Used as sourcemap "source" entry and import.meta.use('sourcemap') registration key. */
        filename?: string;
        /** Explicit CommonJS format from the caller. Default false (ESM). */
        isCjs?: boolean;
    }

    /** Result of a successful transpile / transpileFast / transpileBytes call. */
    interface TranspileResult {
        /** Transpiled JavaScript output. */
        code: string;
        /** Import specifiers found in the source. Absent on transpileFast / transpileBytes. */
        deps?: readonly string[];
        /** JSON source map (v3). Present when source map is available. */
        sourceMap?: string;
    }

    /** Transpiled output in SharedArrayBuffer-backed UTF-8 views. */
    interface SharedBytesResult {
        code: Uint8Array;
        sourceMap?: Uint8Array;
    }

    /* ── Native API ────────────────────────────────────────────────── */

    /**
     * Full transpile with dependency collection and source map.
     *
     * @param source  Source code string.
     * @param opts    Language kind, depsOnly flag, filename, and resolved CommonJS format.
     * @returns       Transpiled code, dependency list, and optional source map.
     */
    function transpile(source: string, opts?: TranspileOpts & { depsOnly?: false | undefined }): TranspileResult;

    /** depsOnly=true: skip codegen, return import specifiers only. */
    function transpile(source: string, opts: TranspileOpts & { depsOnly: true }): readonly string[];

    /**
     * Collect imports only (fast path).
     *
     * @param source  Source code string.
     * @param opts    Language kind override.
     * @returns       Array of import specifier strings.
     */
    function scanImports(source: string, opts?: Pick<TranspileOpts, "kind">): readonly string[];

    /**
     * Transpile with explicit kind and optional filename (no options object).
     * Skips dependency collection — faster than transpile().
     *
     * @param source    Source code string.
     * @param kind      Numeric language kind. Default 3 (tsx).
     * @param filename  Optional source file path for sourcemap.
     * @param isCjs     Resolved CommonJS format. Default false (ESM).
     * @returns         Transpiled code and optional source map.
     */
    function transpileFast(source: string, kind?: KindCode, filename?: string, isCjs?: boolean): TranspileResult;

    /**
     * Collect imports with explicit kind (no options object).
     *
     * @param source  Source code string.
     * @param kind    Numeric language kind. Default 3 (tsx).
     * @returns       Array of import specifier strings.
     */
    function scanImportsFast(source: string, kind?: KindCode): readonly string[];

    /**
     * Transpile from a byte buffer with explicit kind and optional filename.
     * Accepts ArrayBuffer, Uint8Array, or Uint8ClampedArray.
     * Skips dependency collection.
     *
     * @param bytes    Source code as a buffer.
     * @param kind     Numeric language kind. Default 3 (tsx).
     * @param filename Optional source file path for sourcemap.
     * @param isCjs    Resolved CommonJS format. Default false (ESM).
     * @returns        Transpiled code and optional source map.
     */
    function transpileBytes(bytes: ArrayBuffer | Uint8Array | Uint8ClampedArray, kind?: KindCode, filename?: string, isCjs?: boolean): TranspileResult;

    /**
     * Transpile directly into SharedArrayBuffer-backed views for worker IPC.
     * This avoids creating large intermediate JavaScript strings.
     */
    function transpileSharedBytes(bytes: ArrayBuffer | Uint8Array | Uint8ClampedArray, kind?: KindCode, filename?: string, isCjs?: boolean): SharedBytesResult;

    /**
     * Collect imports from a byte buffer with explicit kind.
     * Accepts ArrayBuffer, Uint8Array, or Uint8ClampedArray.
     *
     * @param bytes  Source code as a buffer.
     * @param kind   Numeric language kind. Default 3 (tsx).
     * @returns      Array of import specifier strings.
     */
    function scanImportsBytes(bytes: ArrayBuffer | Uint8Array | Uint8ClampedArray, kind?: KindCode): readonly string[];

    /** OXC engine version string. */
    const version: string;
}

export default CModuleExternalOxc;
