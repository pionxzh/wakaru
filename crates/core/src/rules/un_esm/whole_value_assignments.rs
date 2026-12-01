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
    AssignExpr, AssignOp, AssignTarget, BinaryOp, Decl, Expr, FunctionBody, Ident, MemberExpr,
    Module, ModuleItem, SimpleAssignTarget, Stmt,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use crate::analysis::binding_id;
use crate::analysis::binding_uses::BindingId;
use crate::rules::expr_utils::is_unresolved_ident;
use crate::utils::matchers::static_member_name;
use crate::utils::paren::strip_parens;

/// Whether `module`, with no import or export declaration, assigns the whole
/// `module.exports` where `UnEsm` cannot convert it: inside a top-level
/// `if`, loop, `switch`, or `try` statement, a top-level conditional or
/// logical expression statement, or a function body. `UnEsm` keeps such a
/// module CommonJS before converting it, and unpack's barrier-0 plan reads
/// the same function on the same AST, marks the module kept
/// (`InterfacePlan::keeps_commonjs`), and lists it for its consumers.
///
/// The plan's mark, not this function, holds every later `UnEsm` run to
/// CommonJS: a pass after barrier 0 may move a function body's statements
/// to the top level (the late recovery's `ArrowReturn` and `UnIife` inline
/// an IIFE that only returns a value), and this function would then answer
/// differently. A webpack harmony module ignores the plan's mark, so it
/// counts no function body. Some shapes are left out so that a module the
/// pipeline still recovers keeps converting:
/// - a value that reads the free `exports` or `module`: `UnEsm` recovers
///   the compat postamble `if (…) { …; module.exports = exports.default; }`
///   as a whole;
/// - a branch on a literal: esbuild's `0 && (module.exports = {…})` names
///   the exports for Node's cjs-module-lexer and never runs, and `UnEsm`
///   drops it;
/// - a function body that only returns a value, and an arrow's expression
///   body: the late recovery inlines an IIFE of either, and the assignment
///   converts;
/// - an IIFE body holding webpack export getters, which `UnEsm` splices
///   into the module;
/// - the body of a top-level function `f` the module exports whole
///   (`module.exports = f`): a lazy default helper replaces
///   `module.exports` together with its own binding there, which `UnEsm`
///   recovers as a live default export
///   (`recover_coupled_commonjs_default_binding`).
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
    // A function body: a webpack harmony module is left out, since `UnEsm`
    // does not take unpack's keep-CommonJS decision for one.
    if super::harmony_requires::is_webpack_harmony_module(module, unresolved_mark) {
        return false;
    }
    // The body of a top-level function the module exports whole
    // (`module.exports = f`) is left out: a lazy default helper replaces
    // `module.exports` together with its own binding there.
    let exported: Vec<BindingId> = module
        .body
        .iter()
        .filter_map(|item| {
            let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
                return None;
            };
            let Expr::Assign(assign) = strip_parens(&statement.expr) else {
                return None;
            };
            let Expr::Ident(value) = strip_parens(&assign.right) else {
                return None;
            };
            finder
                .is_whole_value_assignment(assign)
                .then(|| binding_id(value))
        })
        .collect();
    let mut bodies = FunctionBodyFinder {
        finder,
        unresolved_mark,
    };
    for item in &module.body {
        if matches!(item, ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function)))
            if exported.contains(&binding_id(&function.ident)))
        {
            continue;
        }
        item.visit_with(&mut bodies);
        if bodies.finder.found {
            return true;
        }
    }
    false
}

/// Looks for a whole-value assignment in a function body, except one the
/// pipeline is likely to move to the top level, where `UnEsm` would convert
/// it: a body that only returns a value (`ArrowReturn` makes it an
/// expression body, which `UnIife` inlines for a call with no arguments),
/// an arrow's expression body, and an IIFE body holding webpack export
/// getters, which `UnEsm` splices into the module.
struct FunctionBodyFinder {
    finder: WholeValueAssignmentFinder,
    unresolved_mark: Mark,
}

impl Visit for FunctionBodyFinder {
    fn visit_function_body(&mut self, body: &FunctionBody) {
        if self.finder.found
            || matches!(body.stmts.as_slice(), [Stmt::Return(_)])
            || super::block_contains_direct_webpack_export_getter(body, self.unresolved_mark)
        {
            return;
        }
        body.visit_with(&mut self.finder);
    }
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
