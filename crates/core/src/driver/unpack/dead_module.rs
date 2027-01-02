//! Dead helper-module elimination for unpack mode.
//!
//! When a transpiler helper (e.g. Babel's `_extends`) lives in its own bundle
//! module and every consumer rewrites away its usage, the consumer's binding
//! import is downgraded by `DeadImports` to a side-effect import
//! `import "./helper.js";`. The helper module then has zero *binding* importers.
//! If it is also transitively pure (its own body is side-effect-free and every
//! module it eagerly imports is pure too), evaluating it does nothing
//! observable, so it is safe to drop — and the now-vacuous side-effect imports
//! in its consumers can be stripped. A helper that imports a pure
//! helper-dependency (e.g. `_objectSpread2` -> `_defineProperty`) drops together
//! with its dependency via a cascade.
//!
//! This is a post-Phase-2 pass: the binding->side-effect downgrade only happens
//! during Phase 2, so the decision needs every module's final import shape. Each
//! module contributes an [`ImportReport`] (computed from its final AST before
//! print); the barrier counts binding importers, picks the drop set, and
//! re-parses only the affected consumers to strip their side-effect imports.
//!
//! Modules from a standalone lazy chunk (webpack JSONP/CommonJS push containers
//! with no in-file runtime) carry `external_consumers` provenance from the
//! detector: their importers live in other physical assets, so they are never
//! drop candidates regardless of local reachability.

use crate::collections::HashSet;

use anyhow::Result;
use swc_core::common::{sync::Lrc, SourceMap, GLOBALS};
use swc_core::ecma::ast::{
    CallExpr, Callee, Decl, Expr, Lit, Module, ModuleDecl, ModuleItem, Stmt,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use super::super::io::{parse_js, print_js};
use super::super::output_finalize::strip_redundant_module_use_strict;
use super::super::types::UnpackWarning;
use crate::analysis::purity::{is_pure_decl, is_pure_default_decl, is_pure_init};
use crate::facts::resolve_module_key;
use crate::module_path::{file_part, resolve_relative_specifier};
use crate::rules::transpiler_helper_utils::is_guarded_ts_helper;

/// Per-module facts needed to decide dead-module elimination, gathered from the
/// final Phase-2 AST (before print).
pub(super) struct ImportReport {
    /// Static `import ... from "<src>"` declarations as `(source, has_binding)`,
    /// where `has_binding` is true when the import binds specifiers (vs a bare
    /// side-effect import).
    static_imports: Vec<(String, bool)>,
    /// Sources of `import("<src>")`, `require("<src>")`, and re-exports
    /// (`export … from "<src>"`). These use a value of their target, so they
    /// keep it alive.
    value_refs: Vec<String>,
    /// The module's own top-level code is side-effect-free (only declarations +
    /// exports). Imports are allowed — whether the imported modules are also pure
    /// is decided transitively at the barrier.
    own_body_pure: bool,
    is_entry: bool,
    /// Phase-1 facts proved this module exports a transpiler helper.
    is_helper: bool,
    /// The module came from a container that registers modules for
    /// consumption by runtimes in other physical assets (standalone lazy
    /// chunk). Local importer analysis cannot prove such a module dead, so it
    /// is never a drop candidate.
    external_consumers: bool,
    /// Output finalization kept a top-level `"use strict"` because a bare
    /// import, which this barrier may still strip, was the only Module
    /// proof. The barrier strips the directive once a bare import survives.
    pub(super) use_strict_waits_for_imports: bool,
}

/// Collect the elimination report from a module's final AST.
pub(super) fn collect_import_report(
    module: &Module,
    is_entry: bool,
    is_helper: bool,
    external_consumers: bool,
) -> ImportReport {
    let mut static_imports = Vec::new();
    let mut value_refs = Vec::new();
    for item in &module.body {
        let reexported = match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => {
                if let Some(src) = import.src.value.as_str() {
                    static_imports.push((src.to_string(), !import.specifiers.is_empty()));
                }
                continue;
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(named)) => named.src.as_deref(),
            ModuleItem::ModuleDecl(ModuleDecl::ExportAll(all)) => Some(&*all.src),
            _ => None,
        };
        value_refs.extend(reexported.and_then(|src| src.value.as_str().map(str::to_string)));
    }

    let mut dyn_collector = DynamicRefCollector::default();
    module.visit_with(&mut dyn_collector);
    value_refs.extend(dyn_collector.refs);

    ImportReport {
        static_imports,
        value_refs,
        own_body_pure: is_own_body_pure(module),
        is_entry,
        is_helper,
        external_consumers,
        use_strict_waits_for_imports: false,
    }
}

/// Eliminate dead helper modules from the Phase-2 output.
///
/// Drops a module `H` iff it is a recognized helper, transitively pure (its own
/// body is side-effect-free and every module it eagerly imports is also pure),
/// not an entry, and every module that binding-imports it is itself dropped
/// (cascade). This lets a helper that imports a pure helper-dependency (e.g.
/// `_objectSpread2` -> `_defineProperty`) be dropped together with its
/// dependency. Consumers' now-vacuous side-effect imports of dropped modules are
/// stripped.
pub(super) fn eliminate_dead_helper_modules(
    triples: Vec<(String, String, Vec<UnpackWarning>, Option<ImportReport>)>,
) -> (Vec<(String, String)>, Vec<UnpackWarning>) {
    // A module that failed to decompile has no report, so we cannot see its
    // references and cannot prove another module is unused. Drop nothing.
    let dropped = if triples.iter().any(|(_, _, _, report)| report.is_none()) {
        HashSet::default()
    } else {
        let mut dropped = compute_dropped(&triples);
        // Defense in depth behind the `external_consumers` provenance flag: a
        // drop set covering the complete output has no surviving graph root
        // that proves these modules are unreachable. If a container without
        // chunk provenance ever produces that shape, fail closed instead of
        // emitting an empty tree.
        if dropped.len() == triples.len() {
            dropped.clear();
        }
        dropped
    };

    let all: HashSet<String> = triples.iter().map(|(name, ..)| name.clone()).collect();
    let mut modules = Vec::with_capacity(triples.len());
    let mut warnings = Vec::new();
    for (filename, code, module_warnings, report) in triples {
        if dropped.contains(&filename) {
            continue;
        }
        warnings.extend(module_warnings);

        let imports_dropped = report.as_ref().is_some_and(|report| {
            report.static_imports.iter().any(|(src, has_binding)| {
                !has_binding
                    && referenced_module(&all, &filename, src)
                        .is_some_and(|target| dropped.contains(&target))
            })
        });

        let use_strict_waits = report
            .as_ref()
            .is_some_and(|report| report.use_strict_waits_for_imports);

        if imports_dropped || use_strict_waits {
            match strip_side_effect_imports(&code, &filename, &all, &dropped, use_strict_waits) {
                Ok(stripped) => modules.push((filename, stripped)),
                // Re-parse should not fail (we just printed this code), but fall
                // back to the unstripped code rather than losing the module.
                Err(_) => modules.push((filename, code)),
            }
        } else {
            modules.push((filename, code));
        }
    }

    (modules, warnings)
}

/// The module of `all` that `specifier`, written in `from_filename`, loads
/// from. It may leave out the `.js` extension and carry a URL query or
/// fragment. Whatever a query asks for (`./x.js?v=1`, `./x.js?raw`), the file
/// has to be there.
fn referenced_module(
    all: &HashSet<String>,
    from_filename: &str,
    specifier: &str,
) -> Option<String> {
    [Some(specifier), file_part(specifier)]
        .into_iter()
        .flatten()
        .find_map(|specifier| {
            let path = resolve_relative_specifier(from_filename, specifier)?;
            resolve_module_key(|key| all.contains(key), None, &path)
        })
}

/// Compute the set of module filenames to drop, via two fixpoints over the
/// module graph (all reports are present — callers bail on missing ones).
fn compute_dropped(
    triples: &[(String, String, Vec<UnpackWarning>, Option<ImportReport>)],
) -> HashSet<String> {
    let report_of = |filename: &str| -> &ImportReport {
        triples
            .iter()
            .find(|(name, ..)| name == filename)
            .and_then(|(_, _, _, report)| report.as_ref())
            .expect("reports are present")
    };
    let all: HashSet<String> = triples.iter().map(|(name, ..)| name.clone()).collect();

    // Per-module: eager in-set import deps, an external-dep flag (any import that
    // is bare or resolves outside the bundle), and the binding-importer edges.
    let mut in_deps: crate::collections::HashMap<&str, Vec<String>> =
        crate::collections::HashMap::default();
    let mut has_external: HashSet<&str> = HashSet::default();
    let mut binding_importers: crate::collections::HashMap<String, Vec<String>> =
        crate::collections::HashMap::default();
    for (filename, _, _, report) in triples {
        let report = report.as_ref().expect("reports are present");
        let mut deps = Vec::new();
        for (src, has_binding) in &report.static_imports {
            match referenced_module(&all, filename, src) {
                Some(target) => {
                    if *has_binding {
                        binding_importers
                            .entry(target.clone())
                            .or_default()
                            .push(filename.clone());
                    }
                    deps.push(target);
                }
                // Bare or out-of-bundle import: an eager dependency we cannot
                // prove pure, so the module is not transitively pure.
                _ => {
                    has_external.insert(filename.as_str());
                }
            }
        }
        for src in &report.value_refs {
            if let Some(target) = referenced_module(&all, filename, src) {
                binding_importers
                    .entry(target)
                    .or_default()
                    .push(filename.clone());
            }
        }
        in_deps.insert(filename.as_str(), deps);
    }

    // Fixpoint 1 — transitive purity: a module is pure iff its own body is pure,
    // it has no external eager dep, and every in-bundle eager dep is also pure.
    let mut pure: HashSet<String> = triples
        .iter()
        .filter(|(name, ..)| report_of(name).own_body_pure && !has_external.contains(name.as_str()))
        .map(|(name, ..)| name.clone())
        .collect();
    loop {
        let remove: Vec<String> = pure
            .iter()
            .filter(|name| in_deps[name.as_str()].iter().any(|dep| !pure.contains(dep)))
            .cloned()
            .collect();
        if remove.is_empty() {
            break;
        }
        for name in remove {
            pure.remove(&name);
        }
    }

    // Fixpoint 2 — cascade: start from droppable candidates (recognized helper,
    // transitively pure, non-entry, no external consumers), then remove any
    // whose binding-importer is still live (not itself dropped). Dropping a
    // helper removes its own binding imports, so a helper-dependency whose only
    // binding importer is dropped becomes droppable too. A module whose
    // container has external consumers (a standalone lazy chunk) is never a
    // candidate: its importers live in other physical assets that this
    // analysis cannot see.
    let mut candidate: HashSet<String> = triples
        .iter()
        .filter(|(name, ..)| {
            let report = report_of(name);
            report.is_helper
                && !report.is_entry
                && !report.external_consumers
                && pure.contains(name.as_str())
        })
        .map(|(name, ..)| name.clone())
        .collect();
    loop {
        let remove: Vec<String> = candidate
            .iter()
            .filter(|name| {
                binding_importers
                    .get(name.as_str())
                    .is_some_and(|importers| importers.iter().any(|m| !candidate.contains(m)))
            })
            .cloned()
            .collect();
        if remove.is_empty() {
            break;
        }
        for name in remove {
            candidate.remove(&name);
        }
    }

    candidate
}

/// Re-parse `code` and remove side-effect imports whose source resolves to a
/// dropped module, then reprint.
/// Strip the side-effect imports of dropped modules. With `use_strict_waits`,
/// also finish the top-level `"use strict"` strip that output finalization
/// deferred: the remaining bare imports are final now, so they prove the
/// Module goal as they do for single-file output.
fn strip_side_effect_imports(
    code: &str,
    from_filename: &str,
    all: &HashSet<String>,
    dropped: &HashSet<String>,
    use_strict_waits: bool,
) -> Result<String> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = parse_js(code, from_filename, cm.clone())?;
        module.body.retain(|item| {
            let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
                return true;
            };
            if !import.specifiers.is_empty() {
                return true;
            }
            let Some(src) = import.src.value.as_str() else {
                return true;
            };
            !referenced_module(all, from_filename, src)
                .is_some_and(|target| dropped.contains(&target))
        });
        if use_strict_waits {
            strip_redundant_module_use_strict(&mut module, from_filename, true);
        }
        print_js(&module, cm)
    })
}

/// True when the module's own top-level code has no side effects: every item is
/// a declaration, a plain import, or a local export. Imports are allowed (an
/// import declaration runs no code here); whether the imported modules are
/// themselves pure is decided transitively at the barrier. Re-exports with a
/// source (`export ... from "x"`, `export *`) are treated conservatively as
/// disqualifying, so the only eager dependencies to reason about are imports.
fn is_own_body_pure(module: &Module) -> bool {
    module.body.iter().all(|item| match item {
        ModuleItem::Stmt(Stmt::Decl(decl)) => is_pure_decl_or_ts_helper(decl),
        ModuleItem::ModuleDecl(decl) => match decl {
            ModuleDecl::Import(_) => true,
            ModuleDecl::ExportAll(_) => false,
            ModuleDecl::ExportNamed(named) => named.src.is_none(),
            ModuleDecl::ExportDecl(export) => is_pure_decl_or_ts_helper(&export.decl),
            ModuleDecl::ExportDefaultDecl(export) => is_pure_default_decl(&export.decl),
            ModuleDecl::ExportDefaultExpr(export) => is_pure_init(&export.expr),
            _ => false,
        },
        // Bare expression statements, etc. are potential side effects.
        _ => false,
    })
}

/// [`is_pure_decl`], or a `var` that also binds helpers as TypeScript writes
/// them: `var __assign = this && this.__assign || function …`. Reading the
/// guard runs nothing.
fn is_pure_decl_or_ts_helper(decl: &Decl) -> bool {
    match decl {
        Decl::Var(var) => var.decls.iter().all(|declarator| {
            declarator
                .init
                .as_deref()
                .is_none_or(|init| is_pure_init(init) || is_guarded_ts_helper(init))
        }),
        decl => is_pure_decl(decl),
    }
}

#[derive(Default)]
struct DynamicRefCollector {
    refs: Vec<String>,
}

impl DynamicRefCollector {
    fn string_arg(call: &CallExpr) -> Option<String> {
        let arg = call.args.first()?;
        if arg.spread.is_some() {
            return None;
        }
        let Expr::Lit(Lit::Str(s)) = arg.expr.as_ref() else {
            return None;
        };
        s.value.as_str().map(str::to_string)
    }
}

impl Visit for DynamicRefCollector {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        let referenced = match &call.callee {
            Callee::Import(_) => Self::string_arg(call),
            Callee::Expr(expr) => match expr.as_ref() {
                Expr::Ident(ident) if ident.sym.as_ref() == "require" => Self::string_arg(call),
                _ => None,
            },
            _ => None,
        };
        if let Some(referenced) = referenced {
            self.refs.push(referenced);
        }
        call.visit_children_with(self);
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::io::parse_js;
    use super::*;
    use swc_core::common::{sync::Lrc, SourceMap, GLOBALS};

    fn parse(source: &str) -> Module {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            parse_js(source, "test.js", cm).expect("source should parse")
        })
    }

    fn report(
        static_imports: Vec<(&str, bool)>,
        value_refs: Vec<&str>,
        own_body_pure: bool,
        is_entry: bool,
        is_helper: bool,
    ) -> Option<ImportReport> {
        let mut report = report_with_external_consumers(
            static_imports,
            value_refs,
            own_body_pure,
            is_entry,
            is_helper,
        );
        report.as_mut().unwrap().external_consumers = false;
        report
    }

    fn report_with_external_consumers(
        static_imports: Vec<(&str, bool)>,
        value_refs: Vec<&str>,
        own_body_pure: bool,
        is_entry: bool,
        is_helper: bool,
    ) -> Option<ImportReport> {
        Some(ImportReport {
            static_imports: static_imports
                .into_iter()
                .map(|(s, b)| (s.to_string(), b))
                .collect(),
            value_refs: value_refs.into_iter().map(str::to_string).collect(),
            own_body_pure,
            is_entry,
            is_helper,
            external_consumers: true,
            use_strict_waits_for_imports: false,
        })
    }

    fn names(modules: &[(String, String)]) -> Vec<&str> {
        modules.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn waiting(mut report: Option<ImportReport>) -> Option<ImportReport> {
        report.as_mut().unwrap().use_strict_waits_for_imports = true;
        report
    }

    #[test]
    fn strips_deferred_use_strict_once_a_bare_import_survives() {
        let triples = vec![
            (
                "dep.js".to_string(),
                "console.log(1);".to_string(),
                vec![],
                report(vec![], vec![], false, false, false),
            ),
            (
                "user.js".to_string(),
                "import \"./dep.js\";\n\"use strict\";\nrun();".to_string(),
                vec![],
                waiting(report(
                    vec![("./dep.js", false)],
                    vec![],
                    false,
                    true,
                    false,
                )),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        let user = &modules[1].1;
        assert!(user.contains("./dep.js"), "{user}");
        assert!(!user.contains("use strict"), "{user}");
    }

    #[test]
    fn keeps_deferred_use_strict_when_its_bare_imports_are_dropped() {
        // With the only bare import stripped, nothing proves the Module goal.
        let triples = vec![
            (
                "helper.js".to_string(),
                "export default function _x() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, true),
            ),
            (
                "user.js".to_string(),
                "import \"./helper.js\";\n\"use strict\";\nrun();".to_string(),
                vec![],
                waiting(report(
                    vec![("./helper.js", false)],
                    vec![],
                    false,
                    true,
                    false,
                )),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert_eq!(names(&modules), vec!["user.js"]);
        let user = &modules[0].1;
        assert!(!user.contains("helper.js"), "{user}");
        assert!(user.contains("use strict"), "{user}");
    }

    #[test]
    fn strips_deferred_use_strict_when_a_module_has_no_report() {
        // A missing report drops nothing, so every bare import survives.
        let triples = vec![
            ("broken.js".to_string(), "oops(".to_string(), vec![], None),
            (
                "user.js".to_string(),
                "import \"./broken.js\";\n\"use strict\";\nrun();".to_string(),
                vec![],
                waiting(report(
                    vec![("./broken.js", false)],
                    vec![],
                    false,
                    true,
                    false,
                )),
            ),
            (
                "plain.js".to_string(),
                "\"use strict\";\nrun();".to_string(),
                vec![],
                report(vec![], vec![], false, true, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert_eq!(modules[0].1, "oops(");
        assert!(!modules[1].1.contains("use strict"), "{}", modules[1].1);
        assert_eq!(modules[2].1, "\"use strict\";\nrun();");
    }

    #[test]
    fn pure_helper_body_is_pure() {
        assert!(is_own_body_pure(&parse(
            "function _x() { return 1; } export default _x;"
        )));
    }

    #[test]
    fn a_guarded_typescript_helper_is_pure() {
        assert!(is_own_body_pure(&parse(
            "export var __assign = this && this.__assign || function() {
                __assign = Object.assign;
                return __assign.apply(this, arguments);
            };"
        )));
        assert!(!is_own_body_pure(&parse(
            "export var setup = this && this.setup || function() { return start(); }();"
        )));
    }

    #[test]
    fn import_alone_does_not_make_body_impure() {
        // own-body purity allows imports; whether the dep is pure is transitive.
        assert!(is_own_body_pure(&parse(
            "import a from \"./a.js\"; export const x = a;"
        )));
    }

    #[test]
    fn top_level_side_effect_is_not_pure() {
        assert!(!is_own_body_pure(&parse("doThing(); export const x = 1;")));
    }

    #[test]
    fn class_declaration_is_not_pure() {
        assert!(!is_own_body_pure(&parse(
            "class C { static { sideEffect(); } } export default function _x() {}"
        )));
    }

    #[test]
    fn export_default_class_is_not_pure() {
        assert!(!is_own_body_pure(&parse(
            "export default class C { static { sideEffect(); } }"
        )));
    }

    #[test]
    fn reexport_from_source_is_not_pure() {
        assert!(!is_own_body_pure(&parse("export { y } from \"./y.js\";")));
    }

    #[test]
    fn report_distinguishes_binding_and_side_effect_imports() {
        let report = collect_import_report(
            &parse("import a from \"./a.js\"; import \"./b.js\";"),
            false,
            true,
            false,
        );
        assert!(report
            .static_imports
            .iter()
            .any(|(s, b)| s == "./a.js" && *b));
        assert!(report
            .static_imports
            .iter()
            .any(|(s, b)| s == "./b.js" && !*b));
    }

    #[test]
    fn report_collects_value_refs() {
        let report = collect_import_report(
            &parse("const x = import(\"./a.js\"); const y = require(\"./b.js\");"),
            false,
            false,
            false,
        );
        assert!(report.value_refs.contains(&"./a.js".to_string()));
        assert!(report.value_refs.contains(&"./b.js".to_string()));
    }

    #[test]
    fn drops_pure_helper_with_only_side_effect_importer() {
        let triples = vec![
            (
                "helper.js".to_string(),
                "export default function _x() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, true),
            ),
            (
                "consumer.js".to_string(),
                "import \"./helper.js\";\nexport const x = 1;".to_string(),
                vec![],
                report(vec![("./helper.js", false)], vec![], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert_eq!(names(&modules), vec!["consumer.js"]);
        let consumer = &modules[0].1;
        assert!(
            !consumer.contains("helper.js"),
            "side-effect import should be stripped:\n{consumer}"
        );
    }

    #[test]
    fn keeps_helper_with_binding_importer() {
        let triples = vec![
            (
                "helper.js".to_string(),
                "export default function _x() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, true),
            ),
            (
                "consumer.js".to_string(),
                "import _x from \"./helper.js\";".to_string(),
                vec![],
                report(vec![("./helper.js", true)], vec![], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"helper.js"));
    }

    #[test]
    fn keeps_a_helper_used_through_any_spelling_of_its_file() {
        let helper = "export default function _x() {}";
        let run = |user: &str, other: &str| {
            let module = |name: &str, code: &str, is_helper| {
                let report = collect_import_report(&parse(code), false, is_helper, false);
                (name.to_string(), code.to_string(), vec![], Some(report))
            };
            let (modules, _) = eliminate_dead_helper_modules(vec![
                module("lib/helper.js", helper, true),
                module("lib/user.js", user, false),
                module("other.js", other, false),
            ]);
            modules
        };
        let unused = "import \"./lib/helper.js?v=1\"; console.log(1);";
        for user in [
            "import _x from \"./helper.js?v=1\"; console.log(_x);",
            "import _x from \"./helper.js?raw\"; console.log(_x);",
            "import _x from \"./helper.js#part\"; console.log(_x);",
            "import _x from \"./helper\"; console.log(_x);",
            "export { default as x } from \"./helper.js\";",
            "export * from \"./helper.js\";",
            "export const load = () => import(\"./helper.js?v=1\");",
        ] {
            assert!(
                names(&run(user, unused)).contains(&"lib/helper.js"),
                "{user}"
            );
        }
        // No module uses it: the bare imports of it go as well.
        let modules = run("import \"./helper\"; console.log(2);", unused);
        assert_eq!(names(&modules), ["lib/user.js", "other.js"]);
        assert!(modules.iter().all(|(_, code)| !code.contains("import")));
    }

    #[test]
    fn keeps_non_helper_pure_module() {
        let triples = vec![
            (
                "util.js".to_string(),
                "export default function f() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, false),
            ),
            (
                "consumer.js".to_string(),
                "import \"./util.js\";".to_string(),
                vec![],
                report(vec![("./util.js", false)], vec![], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"util.js"));
    }

    #[test]
    fn keeps_entry_helper_module() {
        let triples = vec![(
            "helper.js".to_string(),
            "export default function _x() {}".to_string(),
            vec![],
            report(vec![], vec![], true, true, true),
        )];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"helper.js"));
    }

    #[test]
    fn keeps_complete_helper_only_output() {
        let triples = vec![(
            "helper.js".to_string(),
            "export default function _x() {}".to_string(),
            vec![],
            report(vec![], vec![], true, false, true),
        )];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"helper.js"));
    }

    #[test]
    fn keeps_externally_consumable_helper_beside_live_module() {
        // Mixed standalone chunk: an app module plus a pure exported helper
        // with no local importer. The total-drop guard cannot fire (the app
        // module survives), so only the external-consumers provenance keeps
        // the helper whose consumers live in another physical asset.
        let triples = vec![
            (
                "app.js".to_string(),
                "boot();".to_string(),
                vec![],
                report_with_external_consumers(vec![], vec![], false, false, false),
            ),
            (
                "helper.js".to_string(),
                "export default function _x() {}".to_string(),
                vec![],
                report_with_external_consumers(vec![], vec![], true, false, true),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"app.js"));
        assert!(names(&modules).contains(&"helper.js"));
    }

    #[test]
    fn keeps_dynamically_referenced_helper() {
        let triples = vec![
            (
                "helper.js".to_string(),
                "export default function _x() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, true),
            ),
            (
                "consumer.js".to_string(),
                "const m = import(\"./helper.js\");".to_string(),
                vec![],
                report(vec![], vec!["./helper.js"], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"helper.js"));
    }

    #[test]
    fn drops_helper_chain_via_transitive_purity_and_cascade() {
        // objectSpread2 binding-imports defineProperty; the consumer only keeps a
        // side-effect import of objectSpread2. Both helpers are pure, so both drop.
        let triples = vec![
            (
                "defineProperty.js".to_string(),
                "export default function _dp() {}".to_string(),
                vec![],
                report(vec![], vec![], true, false, true),
            ),
            (
                "objectSpread2.js".to_string(),
                "import dp from \"./defineProperty.js\";\nexport default function _os() { return dp; }".to_string(),
                vec![],
                report(vec![("./defineProperty.js", true)], vec![], true, false, true),
            ),
            (
                "consumer.js".to_string(),
                "import \"./objectSpread2.js\";\nexport const x = 1;".to_string(),
                vec![],
                report(vec![("./objectSpread2.js", false)], vec![], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert_eq!(names(&modules), vec!["consumer.js"]);
    }

    #[test]
    fn keeps_helper_with_external_dependency() {
        // helper imports an out-of-bundle module, so it is not transitively pure.
        let triples = vec![
            (
                "helper.js".to_string(),
                "import x from \"react\";\nexport default function _h() { return x; }".to_string(),
                vec![],
                report(vec![("react", true)], vec![], true, false, true),
            ),
            (
                "consumer.js".to_string(),
                "import \"./helper.js\";".to_string(),
                vec![],
                report(vec![("./helper.js", false)], vec![], false, false, false),
            ),
        ];
        let (modules, _) = eliminate_dead_helper_modules(triples);
        assert!(names(&modules).contains(&"helper.js"));
    }
}
