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

use swc_core::common::Mark;
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, Expr, MemberExpr, Module, ModuleItem, SimpleAssignTarget,
    Stmt,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use crate::rules::expr_utils::is_unresolved_ident;
use crate::utils::member::static_member_name;
use crate::utils::paren::strip_parens;

/// Whether `module` assigns the whole `module.exports` anywhere other than as
/// a top-level expression statement, the one position `UnEsm` always turns
/// into a default export. A cheap scan that decides whether the conversion
/// needs a copy of the module to restore.
pub(super) fn has_nested_whole_value_assignment(module: &Module, unresolved_mark: Mark) -> bool {
    let mut finder = WholeValueAssignmentFinder {
        unresolved_mark,
        found: false,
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
    };
    module.visit_with(&mut finder);
    finder.found
}

struct WholeValueAssignmentFinder {
    unresolved_mark: Mark,
    found: bool,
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
}

impl Visit for WholeValueAssignmentFinder {
    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if self.found {
            return;
        }
        if self.is_whole_value_assignment(assign) {
            self.found = true;
            return;
        }
        assign.visit_children_with(self);
    }
}
