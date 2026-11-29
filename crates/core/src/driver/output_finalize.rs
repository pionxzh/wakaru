use swc_core::ecma::ast::{
    Expr, Lit, MetaPropExpr, MetaPropKind, Module, ModuleDecl, ModuleItem, Stmt,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use crate::output_validate::{filename_source_goal, SourceGoal};
use crate::utils::paren::strip_parens;

/// Remove an otherwise empty top-level `"use strict"` body, or remove top-level
/// `"use strict"` expressions when the final output has a trusted Module goal.
/// Function-level directives are intentionally outside this finalization pass
/// and remain available to every rewrite rule.
pub(super) fn strip_redundant_module_use_strict(
    module: &mut Module,
    filename: &str,
    bare_imports_are_stable: bool,
) {
    if !module.body.is_empty() && module.body.iter().all(is_use_strict_item) {
        module.body.clear();
        return;
    }

    if !is_definitely_module(module, filename, bare_imports_are_stable) {
        return;
    }

    module.body.retain(|item| !is_use_strict_item(item));
}

/// Whether [`strip_redundant_module_use_strict`], called with untrusted bare
/// imports, kept a top-level `"use strict"` only because a bare import was the
/// sole Module proof. Once the bare imports are final, a module that still has
/// one gets the same strip as the single-file output.
pub(super) fn use_strict_waits_for_bare_imports(module: &Module, filename: &str) -> bool {
    module.body.iter().any(is_use_strict_item)
        && !is_definitely_module(module, filename, false)
        && is_definitely_module(module, filename, true)
}

/// Also matches `("use strict");`: the rule pipeline parenthesizes a
/// `"use strict"` that was not a directive in the input once it reaches the
/// prologue, and it is just as redundant in a module.
fn is_use_strict_item(item: &ModuleItem) -> bool {
    matches!(
        item,
        ModuleItem::Stmt(Stmt::Expr(statement))
            if matches!(
                strip_parens(&statement.expr),
                Expr::Lit(Lit::Str(value))
                    if value.value.as_str() == Some("use strict")
            )
    )
}

fn is_definitely_module(module: &Module, filename: &str, bare_imports_are_stable: bool) -> bool {
    match filename_source_goal(filename) {
        // An explicit script extension conflicts with module-only AST syntax.
        // Preserve source rather than guessing which signal the caller meant.
        SourceGoal::Script => return false,
        SourceGoal::Module => return true,
        SourceGoal::Ambiguous => {}
    }

    if module.body.iter().any(|item| match item {
        ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => {
            bare_imports_are_stable || !import.specifiers.is_empty()
        }
        ModuleItem::ModuleDecl(_) => true,
        ModuleItem::Stmt(_) => false,
    }) {
        return true;
    }

    let mut finder = ImportMetaFinder::default();
    module.visit_with(&mut finder);
    finder.found
}

#[derive(Default)]
struct ImportMetaFinder {
    found: bool,
}

impl Visit for ImportMetaFinder {
    fn visit_meta_prop_expr(&mut self, expression: &MetaPropExpr) {
        if expression.kind == MetaPropKind::ImportMeta {
            self.found = true;
        }
    }
}
