//! cjs-ext-oxc — oxc-powered TS/JSX transpiler + import scanner, exposed to
//! CNO (circu.js / txiki-style QuickJS+libuv runtime) as an EXTERNAL native
//! module.
//!
//! Built as a `staticlib`. The QuickJS glue in `native/binding.c` links this
//! archive and exports the one symbol cno looks for (`tjs_module_info`).
//! oxc never enters the cno core binary — it all ships in the separate .so/.dll
//! you load with `import.meta.register("oxc", path)`.
//!
//! ── API churn warning ───────────────────────────────────────────────────
//! oxc's API changes between minor releases. Versions are PINNED in Cargo.toml.
//! The spots most likely to need edits on a version bump are tagged `OXC-API:`.
//! If you'd rather have a rock-stable dep API, see README "oxc alternative":
//! oxc_ecma_dep_graph::analyze_dependencies is a purpose-built, stable call.

use std::os::raw::c_int;
use std::path::Path;
use std::{ptr, slice};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast::visit::walk;   // OXC-API: in some versions this is `oxc_ast_visit::walk`
use oxc_ast::Visit;         // OXC-API: ... and `oxc_ast_visit::Visit`
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};

// ── C ABI mirror of include/cjs_oxc.h ───────────────────────────────────────

#[repr(C)]
pub struct OxcString {
    pub ptr: *const u8,
    pub len: usize,
}

impl OxcString {
    const EMPTY: OxcString = OxcString { ptr: ptr::null(), len: 0 };

    fn from_string(s: String) -> OxcString {
        let boxed = s.into_boxed_str();
        let len = boxed.len();
        let ptr = Box::into_raw(boxed) as *const u8;
        OxcString { ptr, len }
    }

    unsafe fn free(self) {
        if !self.ptr.is_null() && self.len > 0 {
            let slice = slice::from_raw_parts_mut(self.ptr as *mut u8, self.len);
            drop(Box::from_raw(slice as *mut [u8]));
        }
    }
}

#[repr(C)]
pub struct OXCResult {
    pub ok: c_int,
    pub code: OxcString,
    pub deps: *mut OxcString,
    pub deps_len: usize,
    pub error: OxcString,
}

// ── source kind ─────────────────────────────────────────────────────────────

fn source_type(kind: c_int) -> SourceType {
    // Builder form is the most stable across oxc versions.
    let ts = matches!(kind, 2 | 3);
    let jsx = matches!(kind, 1 | 3);
    SourceType::default()
        .with_module(true)
        .with_typescript(ts)
        .with_jsx(jsx)
}

// ── dependency collector ────────────────────────────────────────────────────
//
// Covers: static `import`, `export ... from`, `export * from`, dynamic
// `import()`, CommonJS `require("...")`, and TS `import x = require("...")`.
//
// NOTE on recursion: in oxc, overriding a `visit_*` method REPLACES the default
// walk, so each override must call the matching `walk::walk_*` to keep
// descending. That is what lets us catch dynamic import()/require() nested deep
// inside function bodies.
#[derive(Default)]
struct DepCollector {
    deps: Vec<String>,
}

impl<'a> Visit<'a> for DepCollector {
    fn visit_import_declaration(&mut self, decl: &ImportDeclaration<'a>) {
        self.deps.push(decl.source.value.to_string());
        walk::walk_import_declaration(self, decl);
    }

    fn visit_export_named_declaration(&mut self, decl: &ExportNamedDeclaration<'a>) {
        if let Some(src) = &decl.source {
            self.deps.push(src.value.to_string());
        }
        walk::walk_export_named_declaration(self, decl);
    }

    fn visit_export_all_declaration(&mut self, decl: &ExportAllDeclaration<'a>) {
        self.deps.push(decl.source.value.to_string());
        walk::walk_export_all_declaration(self, decl);
    }

    fn visit_import_expression(&mut self, expr: &ImportExpression<'a>) {
        if let Expression::StringLiteral(s) = &expr.source {
            self.deps.push(s.value.to_string());
        }
        walk::walk_import_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &call.callee {
            if id.name == "require" {
                if let Some(Argument::StringLiteral(s)) = call.arguments.first() {
                    self.deps.push(s.value.to_string());
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_ts_import_equals_declaration(&mut self, decl: &TSImportEqualsDeclaration<'a>) {
        if let TSModuleReference::ExternalModuleReference(ext) = &decl.module_reference {
            self.deps.push(ext.expression.value.to_string());
        }
        walk::walk_ts_import_equals_declaration(self, decl);
    }
}

// ── core ────────────────────────────────────────────────────────────────────

fn transpile_impl(
    src: &str,
    kind: c_int,
    mode: c_int,
) -> Result<(Option<String>, Vec<String>), String> {
    let allocator = Allocator::default();
    let st = source_type(kind);

    let parsed = Parser::new(&allocator, src, st).parse();

    // Collect deps first (works even on a partially-recovered AST).
    let mut dc = DepCollector::default();
    dc.visit_program(&parsed.program);
    let deps = dc.deps;

    // For an import scan we tolerate recoverable syntax errors; only a hard
    // (panicked) parse failure is fatal.
    if parsed.panicked {
        let msg = parsed
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(if msg.is_empty() { "parse failed".into() } else { msg });
    }

    // Fast path: caller only wants imports — skip transform + codegen.
    if mode == 1 {
        return Ok((None, deps));
    }

    let mut program = parsed.program;

    // Recent oxc transformer wants symbols + scopes from semantic analysis.
    // OXC-API: builder + into_*() names move around; adjust on version bumps.
    let semantic = SemanticBuilder::new().build(&program).semantic;
    let scoping = semantic.into_scoping(); // OXC-API: older = into_symbol_table_and_scope_tree()

    let options = TransformOptions::default(); // OXC-API: set jsx runtime/target here
    let _ = Transformer::new(&allocator, Path::new("input.tsx"), &options)
        .build_with_scoping(scoping, &mut program); // OXC-API: older = build_with_symbols_and_scopes(symbols, scopes, &mut program)

    let code = Codegen::new().build(&program).code;
    Ok((Some(code), deps))
}

// ── FFI entry points ─────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn cjs_oxc_transpile(
    src: *const u8,
    src_len: usize,
    kind: c_int,
    mode: c_int,
) -> *mut OXCResult {
    // Belt and suspenders: catch panics even though release builds use panic=abort.
    let res = std::panic::catch_unwind(|| {
        if src.is_null() {
            return Err("null source pointer".to_string());
        }
        let bytes = unsafe { slice::from_raw_parts(src, src_len) };
        let s = std::str::from_utf8(bytes).map_err(|e| format!("source is not UTF-8: {e}"))?;
        transpile_impl(s, kind, mode)
    })
    .unwrap_or_else(|_| Err("panic inside oxc transpile".to_string()));

    let boxed = match res {
        Ok((code, deps)) => {
            let dep_strs: Vec<OxcString> = deps.into_iter().map(OxcString::from_string).collect();
            let deps_len = dep_strs.len();
            let deps_ptr = if deps_len == 0 {
                ptr::null_mut()
            } else {
                Box::into_raw(dep_strs.into_boxed_slice()) as *mut OxcString
            };
            Box::new(OXCResult {
                ok: 1,
                code: code.map(OxcString::from_string).unwrap_or(OxcString::EMPTY),
                deps: deps_ptr,
                deps_len,
                error: OxcString::EMPTY,
            })
        }
        Err(msg) => Box::new(OXCResult {
            ok: 0,
            code: OxcString::EMPTY,
            deps: ptr::null_mut(),
            deps_len: 0,
            error: OxcString::from_string(msg),
        }),
    };
    Box::into_raw(boxed)
}

#[no_mangle]
pub extern "C" fn cjs_oxc_result_free(r: *mut OXCResult) {
    if r.is_null() {
        return;
    }
    unsafe {
        let r = Box::from_raw(r);
        r.code.free();
        r.error.free();
        if !r.deps.is_null() && r.deps_len > 0 {
            let slice = slice::from_raw_parts_mut(r.deps, r.deps_len);
            let boxed: Box<[OxcString]> = Box::from_raw(slice as *mut [OxcString]);
            for s in boxed.into_vec() {
                s.free();
            }
        }
    }
}
