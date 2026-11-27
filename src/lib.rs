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
use oxc_ast_visit::{walk, walk_mut}; // OXC-API: split out of oxc_ast into oxc_ast_visit as of 0.6x+
use oxc_ast_visit::{Visit, VisitMut};
use oxc_codegen::Codegen;
use oxc_minifier::{CompressOptions, Compressor};
use oxc_parser::Parser;
use oxc_semantic::{ScopeFlags, Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_transformer::{TransformOptions, Transformer};

mod decorators;

// ── C ABI mirror of include/cjs_oxc.h ───────────────────────────────────────

#[repr(C)]
pub struct OxcString {
    pub ptr: *const u8,
    pub len: usize,
}

impl OxcString {
    const EMPTY: OxcString = OxcString {
        ptr: ptr::null(),
        len: 0,
    };

    fn from_string(s: String) -> OxcString {
        let boxed = s.into_boxed_str();
        let len = boxed.len();
        let ptr = Box::into_raw(boxed) as *const u8;
        OxcString { ptr, len }
    }

    unsafe fn free(self) {
        if !self.ptr.is_null() {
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

fn source_type(kind: c_int, is_cjs: bool) -> SourceType {
    let ts = matches!(kind, 2 | 3);
    let jsx = matches!(kind, 1 | 3);
    let module_type = if is_cjs {
        SourceType::cjs()
    } else {
        SourceType::mjs()
    };
    module_type.with_typescript(ts).with_jsx(jsx)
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
    specifiers.is_empty()
        || specifiers.iter().any(|specifier| match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(spec) => spec.import_kind.is_value(),
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_)
            | ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => true,
        })
}

fn export_named_has_runtime_dep(decl: &ExportNamedDeclaration<'_>) -> bool {
    if decl.export_kind.is_type() || decl.source.is_none() {
        return false;
    }
    decl.specifiers.is_empty()
        || decl
            .specifiers
            .iter()
            .any(|specifier| specifier.export_kind.is_value())
}

// ── type-only export placeholder collector ─────────────────────────────────
#[derive(Default)]
struct TypeExportCollector {
    type_names: Vec<String>,
    value_names: std::collections::HashSet<String>,
    has_decorators: bool,
}

impl<'a> Visit<'a> for TypeExportCollector {
    fn visit_decorator(&mut self, decorator: &Decorator<'a>) {
        self.has_decorators = true;
        walk::walk_decorator(self, decorator);
    }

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

fn span_key(span: Span) -> (u32, u32) {
    (span.start, span.end)
}

fn is_bundle_feature_import(decl: &ImportDeclaration<'_>) -> bool {
    decl.source.value == "bun:bundle"
}

fn collect_type_only_import_spans(
    program: &Program<'_>,
    scoping: &Scoping,
) -> std::collections::HashSet<(u32, u32)> {
    let mut type_only_spans = std::collections::HashSet::new();
    for statement in &program.body {
        let Statement::ImportDeclaration(decl) = statement else {
            continue;
        };
        let Some(specifiers) = &decl.specifiers else {
            continue;
        };
        for specifier in specifiers {
            let mut has_type_reference = false;
            for reference in scoping.get_resolved_references(specifier.local().symbol_id()) {
                if reference.is_type() {
                    has_type_reference = true;
                } else {
                    has_type_reference = false;
                    break;
                }
            }
            if has_type_reference {
                type_only_spans.insert(span_key(specifier.span()));
            }
        }
    }

    type_only_spans
}

fn remove_type_only_imports(
    program: &mut Program<'_>,
    type_only_spans: &std::collections::HashSet<(u32, u32)>,
) -> bool {
    if type_only_spans.is_empty() {
        return false;
    }
    let mut changed = false;
    program.body.retain_mut(|statement| {
        let Statement::ImportDeclaration(decl) = statement else {
            return true;
        };
        let empty_after_cleanup = {
            let Some(specifiers) = &mut decl.specifiers else {
                return true;
            };
            let original_len = specifiers.len();
            specifiers.retain(|specifier| !type_only_spans.contains(&span_key(specifier.span())));
            changed |= specifiers.len() != original_len;
            specifiers.is_empty()
        };
        if !empty_after_cleanup {
            return true;
        }
        if decl.import_kind.is_type() {
            return false;
        }
        // Preserve module evaluation when an ordinary import loses all of its
        // bindings to type erasure.
        decl.specifiers = None;
        true
    });
    changed
}

struct BundleUseValidator<'s> {
    symbol_id: SymbolId,
    binding_name: String,
    scoping: &'s Scoping,
    in_test: bool,
    accepted_callee_spans: std::collections::HashSet<(u32, u32)>,
    replacement_spans: std::collections::HashSet<(u32, u32)>,
    invalid_use: bool,
}

impl BundleUseValidator<'_> {
    fn is_target_reference(&self, id: &IdentifierReference<'_>) -> Option<bool> {
        id.reference_id.get().map(|reference_id| {
            let reference = self.scoping.get_reference(reference_id);
            reference.is_value() && reference.symbol_id() == Some(self.symbol_id)
        })
    }
}

impl<'a> Visit<'a> for BundleUseValidator<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        let previous = std::mem::replace(&mut self.in_test, false);
        walk::walk_function(self, function, flags);
        self.in_test = previous;
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let previous = std::mem::replace(&mut self.in_test, false);
        walk::walk_function_body(self, body);
        self.in_test = previous;
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        let previous = std::mem::replace(&mut self.in_test, false);
        walk::walk_arrow_function_expression(self, function);
        self.in_test = previous;
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        let previous = std::mem::replace(&mut self.in_test, false);
        walk::walk_class(self, class);
        self.in_test = previous;
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        match self.is_target_reference(id) {
            Some(true) if !self.accepted_callee_spans.contains(&span_key(id.span)) => {
                self.invalid_use = true;
            }
            None if id.name.as_str() == self.binding_name => {
                self.invalid_use = true;
            }
            _ => {}
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.in_test
            && !call.optional
            && call.type_arguments.is_none()
            && call.arguments.len() == 1
            && matches!(call.arguments.first(), Some(Argument::StringLiteral(_)))
        {
            if let Expression::Identifier(id) = &call.callee {
                if self.is_target_reference(id) == Some(true) {
                    self.accepted_callee_spans.insert(span_key(id.span));
                    self.replacement_spans.insert(span_key(call.span));
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_if_statement(&mut self, statement: &IfStatement<'a>) {
        let previous = std::mem::replace(&mut self.in_test, true);
        self.visit_expression(&statement.test);
        self.in_test = previous;
        self.visit_statement(&statement.consequent);
        if let Some(alternate) = &statement.alternate {
            self.visit_statement(alternate);
        }
    }

    fn visit_conditional_expression(&mut self, expression: &ConditionalExpression<'a>) {
        let previous = self.in_test;
        self.in_test = true;
        self.visit_expression(&expression.test);
        self.in_test = previous;
        self.visit_expression(&expression.consequent);
        self.visit_expression(&expression.alternate);
    }
}

#[derive(Default)]
struct UnsupportedBundleModuleForm<'s> {
    scoping: Option<&'s Scoping>,
    require_candidate: bool,
    found: bool,
}

impl<'a> Visit<'a> for UnsupportedBundleModuleForm<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &call.callee {
            if id.name == "require"
                && matches!(call.arguments.first(), Some(Argument::StringLiteral(source)) if source.value == "bun:bundle")
            {
                self.require_candidate = true;
                if let Some(scoping) = self.scoping {
                    if id
                        .reference_id
                        .get()
                        .is_none_or(|reference_id| !scoping.has_binding(reference_id))
                    {
                        self.found = true;
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_import_expression(&mut self, expression: &ImportExpression<'a>) {
        if matches!(&expression.source, Expression::StringLiteral(source) if source.value == "bun:bundle")
        {
            self.found = true;
        }
        walk::walk_import_expression(self, expression);
    }

    fn visit_export_named_declaration(&mut self, decl: &ExportNamedDeclaration<'a>) {
        if decl
            .source
            .as_ref()
            .is_some_and(|source| source.value == "bun:bundle")
        {
            self.found = true;
        }
        walk::walk_export_named_declaration(self, decl);
    }

    fn visit_export_all_declaration(&mut self, decl: &ExportAllDeclaration<'a>) {
        if decl.source.value == "bun:bundle" {
            self.found = true;
        }
        walk::walk_export_all_declaration(self, decl);
    }

    fn visit_ts_import_equals_declaration(&mut self, decl: &TSImportEqualsDeclaration<'a>) {
        if let TSModuleReference::ExternalModuleReference(source) = &decl.module_reference {
            if source.expression.value == "bun:bundle" {
                self.found = true;
            }
        }
        walk::walk_ts_import_equals_declaration(self, decl);
    }
}

struct BundleFeatureReplacer<'a> {
    allocator: &'a Allocator,
    spans: std::collections::HashSet<(u32, u32)>,
}

impl<'a> VisitMut<'a> for BundleFeatureReplacer<'a> {
    fn visit_expression(&mut self, expression: &mut Expression<'a>) {
        if let Expression::CallExpression(call) = expression {
            if self.spans.contains(&span_key(call.span)) {
                *expression = Expression::new_boolean_literal(
                    call.span,
                    false,
                    &oxc_ast::AstBuilder::new(self.allocator),
                );
                return;
            }
        }
        walk_mut::walk_expression(self, expression);
    }
}

fn lower_bundle_feature<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
) -> Result<bool, String> {
    let mut unsupported_forms = UnsupportedBundleModuleForm::default();
    unsupported_forms.visit_program(program);
    if unsupported_forms.found {
        return Err("bun:bundle: unsupported module form".into());
    }

    let bundle_imports = program
        .body
        .iter()
        .filter_map(|statement| match statement {
            Statement::ImportDeclaration(decl) if is_bundle_feature_import(decl) => Some(decl),
            _ => None,
        })
        .collect::<Vec<_>>();
    if bundle_imports.is_empty() && !unsupported_forms.require_candidate {
        return Ok(false);
    }
    let semantic = SemanticBuilder::new().build(program).semantic;
    if unsupported_forms.require_candidate {
        let mut checked_forms = UnsupportedBundleModuleForm {
            scoping: Some(semantic.scoping()),
            ..Default::default()
        };
        checked_forms.visit_program(program);
        if checked_forms.found {
            return Err("bun:bundle: unsupported module form".into());
        }
    }
    if bundle_imports.is_empty() {
        return Ok(false);
    }
    if bundle_imports.len() != 1 {
        return Err("bun:bundle: expected one feature import".into());
    }

    let decl = bundle_imports[0];
    let Some(specifiers) = &decl.specifiers else {
        return Err("bun:bundle: expected a named feature import".into());
    };
    if decl.import_kind.is_type()
        || decl.phase.is_some()
        || decl.with_clause.is_some()
        || specifiers.len() != 1
    {
        return Err("bun:bundle: expected only a value import of feature".into());
    }
    let ImportDeclarationSpecifier::ImportSpecifier(specifier) = &specifiers[0] else {
        return Err("bun:bundle: expected a named feature import".into());
    };
    if !specifier.import_kind.is_value()
        || !matches!(&specifier.imported, ModuleExportName::IdentifierName(name) if name.name == "feature")
    {
        return Err("bun:bundle: expected a named feature import".into());
    }
    let import_span = decl.span;

    let feature_binding_name = specifier.local.name;
    let spans = {
        let Some(symbol_id) = semantic.scoping().get_root_binding(feature_binding_name) else {
            return Err("bun:bundle: could not resolve imported feature binding".into());
        };
        let mut validator = BundleUseValidator {
            symbol_id,
            binding_name: feature_binding_name.to_string(),
            scoping: semantic.scoping(),
            in_test: false,
            accepted_callee_spans: std::collections::HashSet::new(),
            replacement_spans: std::collections::HashSet::new(),
            invalid_use: false,
        };
        validator.visit_program(program);
        if validator.invalid_use {
            return Err(
                "bun:bundle: feature() requires a string literal in a conditional test".into(),
            );
        }
        std::mem::take(&mut validator.replacement_spans)
    };
    drop(semantic);
    BundleFeatureReplacer { allocator, spans }.visit_program(program);
    program.body.retain(|statement| {
        !matches!(statement, Statement::ImportDeclaration(import) if import.span == import_span)
    });
    Ok(true)
}

// ── core ────────────────────────────────────────────────────────────────────

fn transpile_impl(
    src: &str,
    kind: c_int,
    mode: c_int,
    filename: &str,
    is_cjs: bool,
) -> Result<(Option<String>, Option<String>, Vec<String>), String> {
    let allocator = Allocator::default();
    let st = source_type(kind, is_cjs);

    let parsed = Parser::new(&allocator, src, st).parse();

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
        return Err(if msg.is_empty() {
            "parse failed".into()
        } else {
            msg
        });
    }

    let mut program = parsed.program;
    let bundle_feature = lower_bundle_feature(&allocator, &mut program)?;
    if bundle_feature {
        program.body.retain(|statement| {
            !matches!(statement, Statement::ImportDeclaration(import) if !import_decl_has_runtime_dep(import))
        });
    }

    // Collect dependencies after removing compile-time-only imports.
    let mut deps = if mode == 2 || bundle_feature {
        Vec::new()
    } else {
        let mut dc = DepCollector::default();
        dc.visit_program(&program);
        dc.deps
    };

    // Fast path: caller only wants imports — skip transform + codegen.
    if mode == 1 && !bundle_feature {
        return Ok((None, None, deps));
    }

    // Collect top-level type-only exports before the TS transform strips
    // them, so we can stub them back in after codegen (see
    // TypeExportCollector doc comment above).
    let mut tec = TypeExportCollector::default();
    tec.visit_program(&program);

    // Recent oxc transformer wants symbols + scopes from semantic analysis.
    // OXC-API: builder + into_*() names move around; adjust on version bumps.
    let mut semantic = SemanticBuilder::new().build(&program).semantic;
    if bundle_feature {
        let type_only_spans = collect_type_only_import_spans(&program, semantic.scoping());
        drop(semantic);
        remove_type_only_imports(&mut program, &type_only_spans);
        semantic = SemanticBuilder::new().build(&program).semantic;
    }
    let scoping = semantic.into_scoping(); // OXC-API: older = into_symbol_table_and_scope_tree()

    let mut options = TransformOptions::default(); // OXC-API: set jsx runtime/target here
                                                   // Let DCE remove unused value bindings without losing module side effects.
    options.typescript.only_remove_type_imports = bundle_feature;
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

    if bundle_feature {
        let mut options = CompressOptions::dce();
        options.treeshake.annotations = false;
        Compressor::new(&allocator).dead_code_elimination(&mut program, options);
        if mode != 2 {
            let mut collector = DepCollector::default();
            collector.visit_program(&program);
            deps = collector.deps;
        }
        if mode == 1 {
            return Ok((None, None, deps));
        }
    }

    let codegen_options = oxc_codegen::CodegenOptions {
        source_map_path: Some(Path::new(filename).to_path_buf()),
        ..oxc_codegen::CodegenOptions::default()
    };
    let ret = Codegen::new()
        .with_options(codegen_options)
        .with_source_text(src)
        .build(&program);
    let source_map = ret.map.map(|m| m.to_json_string());
    let (code, source_map) = if tec.has_decorators {
        decorators::lower(ret.code, source_map, filename, is_cjs)?
    } else {
        (ret.code, source_map)
    };
    let code = append_type_placeholders(code, &tec);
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
    is_cjs: c_int,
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
        transpile_impl(s, kind, mode, fname, is_cjs != 0)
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
                source_map: source_map
                    .map(OxcString::from_string)
                    .unwrap_or(OxcString::EMPTY),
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

    #[test]
    fn decorators_use_explicit_commonjs_format() {
        let source = r#"
            function decorate(value) { return value; }
            @decorate
            class Subject {}
            return Subject;
        "#;
        for filename in ["package.js", "explicit.cjs", "explicit.cts"] {
            for mode in [0, 2] {
                let (code, _, _) = transpile_impl(source, 0, mode, filename, true)
                    .expect("CommonJS decorators must allow a top-level return");
                assert!(!code.expect("codegen output").contains("@decorate"));
                transpile_impl(source, 0, mode, filename, false)
                    .expect_err("ESM decorators must reject a top-level return");
            }
        }

        let module_source =
            "function decorate(value) { return value; } @decorate export class Subject {}";
        transpile_impl(module_source, 0, 2, "explicit.cjs", false)
            .expect("explicit ESM format must override the filename suffix");
    }

    #[test]
    fn decorated_cjs_class_declaration_keeps_its_resolved_binding() {
        for source in [
            r#"
                function decorate(value) { return value; }
                @decorate
                class Subject { method() { return 42; } }
                return new Subject().method();
            "#,
            r#"
                function decorate(value) {
                    return class extends value { static replacement = true; };
                }
                @decorate
                class Subject {
                    #value = 40;
                    static read() { return this.replacement; }
                    method() { return this.#value + 2; }
                }
                return new Subject().method() + (Subject.read() ? 0 : 100);
            "#,
        ] {
            let (code, _, _) =
                transpile_impl(source, 0, 2, "subject.js", true).expect("CJS transform");
            let code = code.expect("codegen output");
            assert!(
                code.contains("new _Subject().method()"),
                "expected the call to use the decorator result binding: {code}"
            );
            assert!(
                !code.contains("new Subject().method()"),
                "dangling original class reference after lowering: {code}"
            );
        }
    }

    #[test]
    fn decorated_class_expression_name_and_export_binding_semantics() {
        let cjs_source = r#"
            function decorate(value) { return value; }
            function factory() {
                @decorate
                class Local { static self() { return Local; } }
                return Local;
            }
            return factory().self();
        "#;
        let (code, _, _) =
            transpile_impl(cjs_source, 0, 2, "subject.js", true).expect("CJS transform");
        let code = code.expect("codegen output");
        assert!(
            code.contains("return _Local"),
            "class-local reference lost: {code}"
        );
        assert!(
            !code.contains("return Local"),
            "nested class declaration retained an unbound original reference: {code}"
        );

        let esm_source = r#"
            function decorate(value) { return value; }
            @decorate
            export class Subject {
                static self() { return Subject; }
            }
        "#;
        let (code, _, _) =
            transpile_impl(esm_source, 0, 2, "subject.js", false).expect("ESM transform");
        let code = code.expect("codegen output");
        assert!(
            code.contains("export { _Subject as Subject }"),
            "class export binding missing: {code}"
        );
        assert!(
            code.contains("return _Subject") || code.contains("return Subject"),
            "exported class's self-reference was not preserved: {code}"
        );

        let expression_source = r#"
            function decorate(value) { return value; }
            const value = @decorate class Named {
                static self() { return Named; }
            };
            return value.self();
        "#;
        let (code, _, _) =
            transpile_impl(expression_source, 0, 2, "subject.js", true).expect("CJS transform");
        let code = code.expect("codegen output");
        assert!(
            code.contains("return _Named") || code.contains("return Named"),
            "named class expression lost its private self-binding: {code}"
        );
    }

    #[test]
    fn decorators_preserve_comments_from_oxc_codegen() {
        let source = r#"
            /*! decorator-license */
            function decorate(value) { return value; }
            // before-decorated-class
            @decorate
            class Subject {
                // inside-decorated-method
                method() { return 42; }
            }
            // after-decorated-class
            Subject;
        "#;
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, source_type(0, false)).parse();
        assert!(!parsed.panicked && !parsed.diagnostics.has_errors());
        let first_codegen = Codegen::new().build(&parsed.program).code;
        assert!(first_codegen.contains("@decorate"), "{first_codegen}");
        let comments = [
            "/*! decorator-license */",
            "// before-decorated-class",
            "// inside-decorated-method",
            "// after-decorated-class",
        ];
        for comment in comments {
            assert!(
                first_codegen.contains(comment),
                "the OXC codegen baseline must retain {comment}: {first_codegen}"
            );
        }

        for is_cjs in [false, true] {
            let (lowered, _) =
                decorators::lower(first_codegen.clone(), None, "comments.js", is_cjs)
                    .expect("decorator lowering should retain OXC comments");
            let (code, _, _) = transpile_impl(source, 0, 2, "comments.js", is_cjs)
                .expect("decorators with comments should transpile");
            let code = code.expect("codegen output");
            for output in [&lowered, &code] {
                for comment in comments {
                    assert_eq!(
                        output.matches(comment).count(),
                        1,
                        "decorator lowering must retain {comment} exactly once: {output}"
                    );
                }
            }
        }
    }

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
        let (code, _map, _deps) =
            transpile_impl(src, 2, 0, "input.tsx", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(
            code.contains("export const PeerCertificate = void 0;"),
            "missing stub: {code}"
        );
        assert!(
            !code.contains("interface"),
            "TS interface syntax should be stripped: {code}"
        );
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
        let (code, _map, _deps) =
            transpile_impl(src, 2, 0, "input.tsx", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert_eq!(
            code.matches("Foo").count(),
            1,
            "expected exactly one Foo binding: {code}"
        );
    }

    #[test]
    fn no_placeholder_for_unexported_type() {
        let src = r#"
            interface Internal { x: number; }
            export const value = 1;
        "#;
        let (code, _map, _deps) =
            transpile_impl(src, 2, 0, "input.tsx", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(
            !code.contains("Internal"),
            "unexported interface should not get a stub: {code}"
        );
    }

    #[test]
    fn bundle_feature_preserves_type_only_import_side_effects() {
        let src = r#"
            import { feature } from "bun:bundle";
            import { PackageType } from "pkg";
            type Local = PackageType;
            if (feature("server")) console.log("server");
        "#;
        let (code, _map, deps) =
            transpile_impl(src, 2, 0, "input.tsx", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert_eq!(deps, vec!["pkg"]);
        assert!(
            code.contains("import \"pkg\""),
            "missing side-effect import: {code}"
        );
        assert!(
            !code.contains("PackageType"),
            "type binding should be erased: {code}"
        );
    }

    #[test]
    fn transform_only_mode_skips_dependency_collection() {
        let src = r#"
            import value from "dep";
            export const out: number = value;
        "#;
        let (_code, _map, deps) =
            transpile_impl(src, 2, 1, "input.ts", false).expect("scan should succeed");
        assert_eq!(deps, vec!["dep"]);

        let (code, _map, deps) =
            transpile_impl(src, 2, 2, "input.ts", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert!(
            deps.is_empty(),
            "transform-only mode should not collect deps: {deps:?}"
        );
        assert!(
            code.contains("export const out = value;"),
            "missing transformed code: {code}"
        );
    }

    #[test]
    fn lowers_bundle_feature_before_dependency_scan() {
        let src = r#"
            import { feature as hasFeature } from "bun:bundle";
            import { missing, live } from "state";
            import { unused } from "effects";
            import { type Absent } from "type-only";
            export const local = (feature) => feature("LOCAL");
            if (hasFeature("FLAG")) { enabled(missing()); import("dead"); }
            export const selected = hasFeature("OTHER") ? missing() : live;
        "#;
        let (code, _map, deps) =
            transpile_impl(src, 2, 0, "input.ts", false).expect("transpile should succeed");
        let code = code.expect("codegen output");
        assert_eq!(deps, vec!["state", "effects"]);
        assert!(
            !code.contains("hasFeature"),
            "intrinsic calls/import should be removed: {code}"
        );
        assert!(
            !code.contains("missing"),
            "dead import binding should be removed: {code}"
        );
        assert!(
            !code.contains("enabled"),
            "disabled branch should be removed: {code}"
        );
        assert!(
            code.contains("export const selected = live"),
            "live import binding should remain: {code}"
        );
        assert!(
            code.contains("import \"effects\""),
            "unused imports must retain module side effects: {code}"
        );
        assert!(
            code.contains("feature(\"LOCAL\")"),
            "shadowed local call must remain: {code}"
        );

        let (_code, _map, deps) =
            transpile_impl(src, 2, 1, "input.ts", false).expect("scan should succeed");
        assert_eq!(
            deps,
            vec!["state", "effects"],
            "scan and transform must agree"
        );
    }

    #[test]
    fn rejects_non_literal_or_non_test_bundle_feature_uses() {
        for source in [
            "import { feature } from 'bun:bundle'; if (feature(name)) {}",
            "import { feature } from 'bun:bundle'; const enabled = feature('FLAG');",
            "const bundle = require('bun:bundle');",
        ] {
            let error = transpile_impl(source, 0, 0, "input.ts", false)
                .expect_err("invalid use should fail");
            assert!(
                error.starts_with("bun:bundle:"),
                "unexpected diagnostic: {error}"
            );
        }
        let (code, _, _) = transpile_impl(
            "function local(require) { return require('bun:bundle'); }",
            0,
            0,
            "input.js",
            false,
        )
        .expect("shadowed require should remain a local call");
        assert!(code
            .expect("codegen output")
            .contains("require(\"bun:bundle\")"));
    }

    #[test]
    fn lowers_feature_calls_through_test_expressions() {
        for source in [
            "import { feature } from 'bun:bundle'; if (check(feature('ARGUMENT'))) {}",
            "import { feature } from 'bun:bundle'; if (feature('FLAG') && check(feature('ARGUMENT'))) {}",
            "import { feature } from 'bun:bundle'; if (feature('FLAG') ? check(feature('ARGUMENT')) : false) {}",
        ] {
            let (code, _map, deps) = transpile_impl(source, 0, 0, "input.ts", false).expect("test feature call should lower");
            let code = code.expect("codegen output");
            assert!(deps.is_empty(), "bun:bundle import should be removed: {deps:?}");
            assert!(!code.contains("feature(\""), "imported feature calls should be replaced: {code}");
        }

        let source = "import { feature } from 'bun:bundle'; if (() => feature('NESTED')) {}";
        let error = transpile_impl(source, 0, 0, "input.ts", false)
            .expect_err("feature inside a deferred function body must be rejected");
        assert!(
            error.starts_with("bun:bundle:"),
            "unexpected diagnostic: {error}"
        );

        let source = "import { feature } from 'bun:bundle'; if (feature('FLAG')) {}";
        let (code, _map, deps) = transpile_impl(source, 0, 0, "input.ts", false)
            .expect("direct conditional feature call should lower");
        let code = code.expect("codegen output");
        assert!(
            deps.is_empty(),
            "bun:bundle import should be removed: {deps:?}"
        );
        assert!(
            !code.contains("feature(\""),
            "direct feature call should be replaced: {code}"
        );
    }
}
