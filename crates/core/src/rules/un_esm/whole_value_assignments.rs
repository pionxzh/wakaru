//! Finds the assignments that replace the whole CommonJS value,
//! `module.exports = v`, that a conversion to ESM can leave behind.
//!
//! `UnEsm` turns a top-level `module.exports = v` into `export default v`,
//! but one in a branch, a loop, a function body, or nested in another
//! expression has no ESM form: it stays an assignment to `module`, which an
//! ES module does not have. The module then has no default export, and an
//! ES importer of it fails to link. `UnEsm` keeps such a module CommonJS
//! (`UnEsm::convert_or_keep`).
//!
//! Only whole-value assignments count. Other residual uses of `module` or
//! `exports` (a `module.hot` guard, a `typeof module` probe, a property
//! write) do not keep a module CommonJS here.
//!
//! Most such modules are found only by converting them and looking at the
//! output. One class is decided before any conversion,
//! [`keeps_whole_value_commonjs`], so that unpack's barrier-0 plan can tell
//! the module's consumers that it stays CommonJS
//! (`crate::interface_plan::InterfacePlan::whole_value_sources`), and
//! `UnEsm` keeps exactly those modules CommonJS without converting them.

use swc_core::common::Mark;
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, BinaryOp, Expr, Ident, MemberExpr, Module, ModuleItem,
    SimpleAssignTarget, Stmt,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use crate::rules::expr_utils::is_unresolved_ident;
use crate::utils::matchers::static_member_name;
use crate::utils::paren::strip_parens;

/// Whether `module`, with no import or export declaration, assigns the whole
/// `module.exports` inside a top-level `if`, loop, `switch`, or `try`
/// statement, or a top-level conditional or logical expression statement.
/// `UnEsm` keeps such a module CommonJS before converting it, and the
/// barrier-0 plan reads the same answer, so the two cannot disagree.
///
/// The class is narrower than what the conversion leaves behind, so that it
/// holds through every later pass that runs `UnEsm` again: no pass turns
/// such a statement into a top-level `module.exports = v` (an
/// assignment in a function body could, once an IIFE around it is
/// unwrapped). An assignment whose value reads the free `exports` or
/// `module` does not count: `UnEsm` recovers the compat postamble
/// `if (…) { …; module.exports = exports.default; }` as a whole. A branch on
/// a literal does not count either: esbuild's `0 && (module.exports = {…})`
/// names the exports for Node's cjs-module-lexer and never runs, and
/// `UnEsm` drops it.
pub(crate) fn keeps_whole_value_commonjs(module: &Module, unresolved_mark: Mark) -> bool {
    if module
        .body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)))
    {
        return false;
    }
    let mut finder = WholeValueAssignmentFinder {
        unresolved_mark,
        found: false,
        skip_commonjs_values: true,
    };
    for item in &module.body {
        match item {
            ModuleItem::Stmt(
                statement @ (Stmt::If(_)
                | Stmt::For(_)
                | Stmt::ForIn(_)
                | Stmt::ForOf(_)
                | Stmt::While(_)
                | Stmt::DoWhile(_)
                | Stmt::Switch(_)
                | Stmt::Try(_)),
            ) => {
                if !matches!(statement, Stmt::If(branch) if is_literal(&branch.test)) {
                    statement.visit_with(&mut finder)
                }
            }
            // The same branch written as an expression, which
            // `UnConditionals` turns into an `if` only after `UnEsm`:
            // `c ? module.exports = a : module.exports = b`,
            // `c && (module.exports = v)`.
            ModuleItem::Stmt(Stmt::Expr(statement)) => match strip_parens(&statement.expr) {
                expr @ Expr::Cond(conditional) if !is_literal(&conditional.test) => {
                    expr.visit_with(&mut finder)
                }
                expr @ Expr::Bin(binary)
                    if matches!(
                        binary.op,
                        BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
                    ) && !is_literal(&binary.left) =>
                {
                    expr.visit_with(&mut finder)
                }
                _ => {}
            },
            _ => {}
        }
        if finder.found {
            return true;
        }
    }
    false
}

fn is_literal(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Lit(_))
}

/// Whether `module` assigns the whole `module.exports` anywhere other than as
/// a top-level expression statement, the one position `UnEsm` always turns
/// into a default export. A cheap scan that decides whether the conversion
/// needs a copy of the module to restore.
pub(super) fn has_nested_whole_value_assignment(module: &Module, unresolved_mark: Mark) -> bool {
    let mut finder = WholeValueAssignmentFinder {
        unresolved_mark,
        found: false,
        skip_commonjs_values: false,
    };
    for item in &module.body {
        match item {
            ModuleItem::Stmt(Stmt::Expr(statement)) => match strip_parens(&statement.expr) {
                // The statement's own assignment converts; its value may
                // still hold another one.
                Expr::Assign(assign) if finder.is_whole_value_assignment(assign) => {
                    assign.right.visit_with(&mut finder)
                }
                expr => expr.visit_with(&mut finder),
            },
            item => item.visit_with(&mut finder),
        }
        if finder.found {
            return true;
        }
    }
    false
}

/// Whether `module` assigns the whole `module.exports` anywhere.
pub(super) fn has_whole_value_assignment(module: &Module, unresolved_mark: Mark) -> bool {
    let mut finder = WholeValueAssignmentFinder {
        unresolved_mark,
        found: false,
        skip_commonjs_values: false,
    };
    module.visit_with(&mut finder);
    finder.found
}

struct WholeValueAssignmentFinder {
    unresolved_mark: Mark,
    found: bool,
    /// Leave out an assignment whose value reads the free `exports` or
    /// `module`.
    skip_commonjs_values: bool,
}

impl WholeValueAssignmentFinder {
    /// `module.exports = v`, with `module` the free global. A compound
    /// assignment (`module.exports ||= v`) reads the value first and is not
    /// a shape `UnEsm` converts either way.
    fn is_whole_value_assignment(&self, assign: &AssignExpr) -> bool {
        if assign.op != AssignOp::Assign {
            return false;
        }
        let member = match &assign.left {
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => member,
            AssignTarget::Simple(SimpleAssignTarget::Paren(paren)) => {
                match strip_parens(&paren.expr) {
                    Expr::Member(member) => member,
                    _ => return false,
                }
            }
            _ => return false,
        };
        self.is_module_exports(member)
    }

    fn is_module_exports(&self, member: &MemberExpr) -> bool {
        matches!(member.obj.as_ref(), Expr::Ident(object) if is_unresolved_ident(object, "module", self.unresolved_mark))
            && static_member_name(&member.prop).as_deref() == Some("exports")
    }

    fn reads_commonjs_object(&self, value: &Expr) -> bool {
        struct Finder {
            unresolved_mark: Mark,
            found: bool,
        }
        impl Visit for Finder {
            fn visit_ident(&mut self, ident: &Ident) {
                self.found |= is_unresolved_ident(ident, "exports", self.unresolved_mark)
                    || is_unresolved_ident(ident, "module", self.unresolved_mark);
            }
        }
        let mut finder = Finder {
            unresolved_mark: self.unresolved_mark,
            found: false,
        };
        value.visit_with(&mut finder);
        finder.found
    }
}

impl Visit for WholeValueAssignmentFinder {
    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if self.found {
            return;
        }
        if self.is_whole_value_assignment(assign)
            && !(self.skip_commonjs_values && self.reads_commonjs_object(&assign.right))
        {
            self.found = true;
            return;
        }
        assign.visit_children_with(self);
    }
}
