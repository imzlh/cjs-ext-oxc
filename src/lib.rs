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
//! oxc's API changes between minor releases. Versions are PINNED in Cargo.toml
//! (currently 0.138.0). The spots most likely to need edits on a version bump
//! are tagged `OXC-API:`. If you'd rather have a rock-stable dep API, see
//! README "oxc alternative": oxc_ecma_dep_graph::analyze_dependencies is a
//! purpose-built, stable call.

use std::os::raw::c_int;
use std::path::Path;
use std::{ptr, slice};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::walk;   // OXC-API: split out of oxc_ast into oxc_ast_visit as of 0.6x+
use oxc_ast_visit::Visit;  // OXC-API: ditto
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
    pub source_map: OxcString, // JSON sourcemap (v3); empty when unavailable (mode==1, or error)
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
#[derive(Default)]
struct DepCollector {
    deps: Vec<String>,
}

fn import_decl_has_runtime_dep(decl: &ImportDeclaration<'_>) -> bool {
    if decl.import_kind.is_type() {
        return false;
    }
    let Some(specifiers) = &decl.specifiers else {
        return true;
    };
    specifiers.is_empty() || specifiers.iter().any(|specifier| match specifier {
        ImportDeclarationSpecifier::ImportSpecifier(spec) => spec.import_kind.is_value(),
        ImportDeclarationSpecifier::ImportDefaultSpecifier(_)
        | ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => true,
    })
}

fn export_named_has_runtime_dep(decl: &ExportNamedDeclaration<'_>) -> bool {
    if decl.export_kind.is_type() || decl.source.is_none() {
        return false;
    }
    decl.specifiers.is_empty() || decl.specifiers.iter().any(|specifier| specifier.export_kind.is_value())
}

// ── type-only export placeholder collector ─────────────────────────────────
#[derive(Default)]
struct TypeExportCollector {
    type_names: Vec<String>,
    value_names: std::collections::HashSet<String>,
}

impl<'a> Visit<'a> for TypeExportCollector {
    fn visit_export_named_declaration(&mut self, decl: &ExportNamedDeclaration<'a>) {
        if let Some(d) = &decl.declaration {
            match d {
                Declaration::TSInterfaceDeclaration(iface) => {
                    self.type_names.push(iface.id.name.to_string());
                }
                Declaration::TSTypeAliasDeclaration(alias) => {
                    self.type_names.push(alias.id.name.to_string());
                }
                Declaration::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.value_names.insert(id.name.to_string());
                    }
                }
                Declaration::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.value_names.insert(id.name.to_string());
                    }
                }
                Declaration::VariableDeclaration(v) => {
                    for decl in &v.declarations {
                        collect_binding_names(&decl.id, &mut self.value_names);
                    }
                }
                _ => {}
            }
        } else if decl.source.is_none() {
            // `export { Foo, type Bar }` — local re-export, no declaration node.
            for spec in &decl.specifiers {
                if spec.export_kind.is_value() {
                    self.value_names.insert(spec.exported.name().to_string());
                }
            }
        }
        walk::walk_export_named_declaration(self, decl);
    }
}

fn collect_binding_names(pat: &BindingPattern<'_>, out: &mut std::collections::HashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in arr.elements.iter().flatten() {
                collect_binding_names(el, out);
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, out);
        }
    }
}

impl<'a> Visit<'a> for DepCollector {
    fn visit_import_declaration(&mut self, decl: &ImportDeclaration<'a>) {
        if import_decl_has_runtime_dep(decl) {
            self.deps.push(decl.source.value.to_string());
        }
        walk::walk_import_declaration(self, decl);
    }

    fn visit_export_named_declaration(&mut self, decl: &ExportNamedDeclaration<'a>) {
        if export_named_has_runtime_dep(decl) {
            let src = decl.source.as_ref().unwrap();
            self.deps.push(src.value.to_string());
        }
        walk::walk_export_named_declaration(self, decl);
    }

    fn visit_export_all_declaration(&mut self, decl: &ExportAllDeclaration<'a>) {
        if decl.export_kind.is_value() {
            self.deps.push(decl.source.value.to_string());
        }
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
        if decl.import_kind.is_type() {
            walk::walk_ts_import_equals_declaration(self, decl);
            return;
        }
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
    filename: &str,
) -> Result<(Option<String>, Option<String>, Vec<String>), String> {
    let allocator = Allocator::default();
    let st = source_type(kind);

    let parsed = Parser::new(&allocator, src, st).parse();

    // Collect deps first when needed (works even on a partially-recovered AST).
    let deps = if mode == 2 {
        Vec::new()
    } else {
        let mut dc = DepCollector::default();
        dc.visit_program(&parsed.program);
        dc.deps
    };

    // For an import scan we tolerate recoverable syntax errors; only a hard
    // (panicked) parse failure is fatal.
    if parsed.panicked {
        // OXC-API: `ParserReturn::errors` was renamed to `diagnostics`
        // (type `oxc_diagnostics::Diagnostics`, Derefs to `Vec<OxcDiagnostic>`).
        let msg = parsed
            .diagnostics
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(if msg.is_empty() { "parse failed".into() } else { msg });
    }

    // Fast path: caller only wants imports — skip transform + codegen.
    if mode == 1 {
        return Ok((None, None, deps));
    }

    // Collect top-level type-only exports before the TS transform strips
    // them, so we can stub them back in after codegen (see
    // TypeExportCollector doc comment above).
    let mut tec = TypeExportCollector::default();
    tec.visit_program(&parsed.program);

    let mut program = parsed.program;

    // Recent oxc transformer wants symbols + scopes from semantic analysis.
    // OXC-API: builder + into_*() names move around; adjust on version bumps.
    let semantic = SemanticBuilder::new().build(&program).semantic;
    let scoping = semantic.into_scoping(); // OXC-API: older = into_symbol_table_and_scope_tree()

    let options = TransformOptions::default(); // OXC-API: set jsx runtime/target here
    let ret = Transformer::new(&allocator, Path::new("input.tsx"), &options)
        .build_with_scoping(scoping, &mut program); // OXC-API: older = build_with_symbols_and_scopes(symbols, scopes, &mut program)

    // `TransformerReturn::diagnostics` is real now (not just a discardable
    // return value) — surface transform failures instead of emitting bad code.
    if ret.diagnostics.has_errors() {
        let msg = ret
            .diagnostics
            .errors()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(msg);
    }

    let codegen_options = oxc_codegen::CodegenOptions {
        source_map_path: Some(Path::new(filename).to_path_buf()),
        ..oxc_codegen::CodegenOptions::default()
    };
    let ret = Codegen::new().with_options(codegen_options).with_source_text(src).build(&program);
    let source_map = ret.map.map(|m| m.to_json_string());
    let code = append_type_placeholders(ret.code, &tec);
    Ok((Some(code), source_map, deps))
}

fn append_type_placeholders(mut code: String, tec: &TypeExportCollector) -> String {
    for name in &tec.type_names {
        if tec.value_names.contains(name) {
            continue; // declaration-merged with a real value elsewhere in the file
        }
        code.push_str("\nexport const ");
        code.push_str(name);
        code.push_str(" = void 0;");
    }
    code
}

// ── FFI entry points ─────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn cjs_oxc_transpile(
    src: *const u8,
    src_len: usize,
    kind: c_int,
    mode: c_int,
    filename: *const u8,
    filename_len: usize,
) -> *mut OXCResult {
    // Belt and suspenders: catch panics even though release builds use panic=abort.
    let res = std::panic::catch_unwind(|| {
        if src.is_null() {
            return Err("null source pointer".to_string());
        }
        let bytes = unsafe { slice::from_raw_parts(src, src_len) };
        let s = std::str::from_utf8(bytes).map_err(|e| format!("source is not UTF-8: {e}"))?;
        let fname = if filename.is_null() || filename_len == 0 {
            "input.tsx"
        } else {
            let fbytes = unsafe { slice::from_raw_parts(filename, filename_len) };
            std::str::from_utf8(fbytes).unwrap_or("input.tsx")
        };
        transpile_impl(s, kind, mode, fname)
    })
    .unwrap_or_else(|_| Err("panic inside oxc transpile".to_string()));

    let boxed = match res {
        Ok((code, source_map, deps)) => {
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
                source_map: source_map.map(OxcString::from_string).unwrap_or(OxcString::EMPTY),
                deps: deps_ptr,
                deps_len,
                error: OxcString::EMPTY,
            })
        }
        Err(msg) => Box::new(OXCResult {
            ok: 0,
            code: OxcString::EMPTY,
            source_map: OxcString::EMPTY,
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
        r.source_map.free();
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

#[cfg(test)]
mod tests {
    use super::*;

    // Regression test: a plain (non-`type`) re-export of a type-only
    // interface must not disappear from the transpiled output — it should
    // come back as a `const ... = void 0;` stub so importers that forgot
    // `import type` still resolve, instead of the ESM linker throwing
    // "Could not find export 'X' in module 'Y'".
    //
    // The interface has to be declared locally: OXC can resolve a same-file
    // `export interface Foo {}` and safely elide any `export { Foo }` that
    // references it. The bug this guards is the *cross-module* case — e.g.
    // `import { PeerCertificate } from '../tls'; export { PeerCertificate };`
    // — where OXC has no way to know PeerCertificate is type-only without
    // whole-program info, so it keeps the binding, and the placeholder must
    // exist on the *defining* module's side (this file) to satisfy it.
    #[test]
    fn stubs_reexported_type_only_interface() {
        let src = r#"
            export interface PeerCertificate { subject: string; }
        "#;
        let (code, _map, _deps) = transpile_impl(src, 2, 0, "input.tsx").expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(code.contains("export const PeerCertificate = void 0;"), "missing stub: {code}");
        assert!(!code.contains("interface"), "TS interface syntax should be stripped: {code}");
    }

    // A local value declaration with the same name as an exported type
    // (TS declaration merging, e.g. `namespace Foo {}` + `interface Foo {}`)
    // must win — no bogus `const Foo = void 0;` shadowing the real value.
    #[test]
    fn skips_placeholder_when_value_with_same_name_exists() {
        let src = r#"
            export interface Foo { x: number; }
            export const Foo = 1;
        "#;
        let (code, _map, _deps) = transpile_impl(src, 2, 0, "input.tsx").expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert_eq!(code.matches("Foo").count(), 1, "expected exactly one Foo binding: {code}");
    }

    #[test]
    fn no_placeholder_for_unexported_type() {
        let src = r#"
            interface Internal { x: number; }
            export const value = 1;
        "#;
        let (code, _map, _deps) = transpile_impl(src, 2, 0, "input.tsx").expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(!code.contains("Internal"), "unexported interface should not get a stub: {code}");
    }

    #[test]
    fn transform_only_mode_skips_dependency_collection() {
        let src = r#"
            import value from "dep";
            export const out: number = value;
        "#;
        let (_code, _map, deps) = transpile_impl(src, 2, 1, "input.ts").expect("scan should succeed");
        assert_eq!(deps, vec!["dep"]);

        let (code, _map, deps) = transpile_impl(src, 2, 2, "input.ts").expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(deps.is_empty(), "transform-only mode should not collect deps: {deps:?}");
        assert!(code.contains("export const out = value;"), "missing transformed code: {code}");
    }
}
