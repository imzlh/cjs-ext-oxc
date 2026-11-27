use swc_common::{
    comments::SingleThreadedComments, source_map::DefaultSourceMapGenConfig, sync::Lrc, FileName,
    Globals, Mark, SourceMap, SyntaxContext, GLOBALS,
};
use swc_ecma_ast::{EsVersion, Expr, ModuleItem, Pass, Program, Script, Stmt};
use swc_ecma_codegen::{text_writer::JsWriter, Emitter};
use swc_ecma_parser::{parse_file_as_module, parse_file_as_script, EsSyntax, Syntax};
use swc_ecma_transforms_base::{
    fixer::fixer,
    helpers::{inject_helpers, Helpers, HELPERS},
    hygiene::{hygiene_with_config, Config as HygieneConfig},
    resolver,
};
use swc_ecma_transforms_proposal::decorator_2023_11::decorator_2023_11;
use swc_ecma_visit::{VisitMut, VisitMutWith};

struct ClearHelperContexts;

impl VisitMut for ClearHelperContexts {
    fn visit_mut_syntax_context(&mut self, context: &mut SyntaxContext) {
        *context = SyntaxContext::empty();
    }
}

struct ReplaceSyntaxContext {
    from: SyntaxContext,
    to: SyntaxContext,
}

impl VisitMut for ReplaceSyntaxContext {
    fn visit_mut_syntax_context(&mut self, context: &mut SyntaxContext) {
        if *context == self.from {
            *context = self.to;
        }
    }
}

fn is_directive(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Expr(statement) if matches!(&*statement.expr, Expr::Lit(swc_ecma_ast::Lit::Str(_))))
}

pub fn lower(
    code: String,
    source_map: Option<String>,
    filename: &str,
    is_cjs: bool,
) -> Result<(String, Option<String>), String> {
    GLOBALS.set(&Globals::new(), || {
        let source: Lrc<SourceMap> = Default::default();
        let file = source.new_source_file(FileName::Custom(filename.into()).into(), code);
        let comments = SingleThreadedComments::default();
        let syntax = Syntax::Es(EsSyntax {
            decorators: true,
            auto_accessors: true,
            explicit_resource_management: true,
            allow_return_outside_function: is_cjs,
            ..Default::default()
        });
        let mut errors = Vec::new();
        let mut program = if is_cjs {
            Program::Script(
                parse_file_as_script(
                    &file,
                    syntax,
                    EsVersion::latest(),
                    Some(&comments),
                    &mut errors,
                )
                .map_err(|error| format!("decorators: {:?}", error.kind()))?,
            )
        } else {
            Program::Module(
                parse_file_as_module(
                    &file,
                    syntax,
                    EsVersion::latest(),
                    Some(&comments),
                    &mut errors,
                )
                .map_err(|error| format!("decorators: {:?}", error.kind()))?,
            )
        };
        if let Some(error) = errors.first() {
            return Err(format!("decorators: {:?}", error.kind()));
        }

        let unresolved = Mark::new();
        let top_level = Mark::new();
        let helpers = Helpers::new(false);
        HELPERS.set(&helpers, || -> Result<(), String> {
            resolver(unresolved, top_level, false).process(&mut program);
            let unresolved_context = SyntaxContext::empty().apply_mark(unresolved);
            let protected_context = unresolved_context.apply_mark(Mark::new());
            // Exclude source references from SWC's fixture-only implicit-global rewrite.
            // Restore them before hygiene so JS retains its strict/sloppy semantics.
            program.visit_mut_with(&mut ReplaceSyntaxContext {
                from: unresolved_context,
                to: protected_context,
            });
            if is_cjs {
                let Program::Script(script) =
                    std::mem::replace(&mut program, Program::Script(Script::default()))
                else {
                    unreachable!("CJS parsing must produce a Script")
                };
                program = Program::Module(swc_ecma_ast::Module {
                    span: script.span,
                    body: script.body.into_iter().map(ModuleItem::Stmt).collect(),
                    shebang: script.shebang,
                });
            }
            decorator_2023_11().process(&mut program);
            if is_cjs {
                let Program::Module(module) =
                    std::mem::replace(&mut program, Program::Script(Script::default()))
                else {
                    unreachable!("decorator lowering must preserve the Program variant")
                };
                let body = module
                    .body
                    .into_iter()
                    .map(|item| match item {
                        ModuleItem::Stmt(stmt) => Ok(stmt),
                        ModuleItem::ModuleDecl(_) => {
                            Err("decorators: CJS lowering introduced a module declaration"
                                .to_owned())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                program = Program::Script(Script {
                    span: module.span,
                    body,
                    shebang: module.shebang,
                });
            }
            program.visit_mut_with(&mut ReplaceSyntaxContext {
                from: protected_context,
                to: unresolved_context,
            });

            // Resolve helper closures independently, including forward declarations.
            let mut helper_script = Script::default();
            helper_script.visit_mut_with(&mut inject_helpers(unresolved));
            helper_script.visit_mut_with(&mut ClearHelperContexts);
            helper_script.visit_mut_with(&mut resolver(unresolved, helpers.mark(), false));
            match &mut program {
                Program::Module(module) => {
                    let insertion = module
                        .body
                        .iter()
                        .take_while(
                            |item| matches!(item, ModuleItem::Stmt(stmt) if is_directive(stmt)),
                        )
                        .count();
                    module.body.splice(
                        insertion..insertion,
                        helper_script.body.into_iter().map(ModuleItem::Stmt),
                    );
                }
                Program::Script(script) => {
                    let insertion = script
                        .body
                        .iter()
                        .take_while(|stmt| is_directive(stmt))
                        .count();
                    script.body.splice(insertion..insertion, helper_script.body);
                }
            }
            (
                hygiene_with_config(HygieneConfig {
                    top_level_mark: top_level,
                    ignore_eval: false,
                    ..Default::default()
                }),
                fixer(Some(&comments)),
            )
                .process(&mut program);
            Ok(())
        })?;

        let mut bytes = Vec::new();
        let mut mappings = Vec::new();
        {
            let mut emitter = Emitter {
                cfg: Default::default(),
                comments: Some(&comments),
                cm: source.clone(),
                wr: JsWriter::new(source.clone(), "\n", &mut bytes, Some(&mut mappings)),
            };
            emitter
                .emit_program(&program)
                .map_err(|error| format!("decorators: {error}"))?;
        }
        let original = source_map
            .map(|map| swc_sourcemap::SourceMap::from_slice(map.as_bytes()))
            .transpose()
            .map_err(|error| format!("decorators: {error}"))?;
        let map = source.build_source_map(&mappings, original, DefaultSourceMapGenConfig);
        let mut map_bytes = Vec::new();
        map.to_writer(&mut map_bytes)
            .map_err(|error| format!("decorators: {error}"))?;
        let code = String::from_utf8(bytes).map_err(|error| format!("decorators: {error}"))?;
        let map = String::from_utf8(map_bytes).map_err(|error| format!("decorators: {error}"))?;
        Ok((code, Some(map)))
    })
}
