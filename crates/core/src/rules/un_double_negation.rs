use swc_core::common::util::take::Take;
use swc_core::ecma::ast::{
    CondExpr, DoWhileStmt, Expr, ForStmt, IfStmt, UnaryExpr, UnaryOp, WhileStmt,
};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

/// Drops `!!` from a test read only for its truthiness: an `if`, loop, or
/// ternary test.
pub struct UnDoubleNegation;

impl VisitMut for UnDoubleNegation {
    fn visit_mut_if_stmt(&mut self, stmt: &mut IfStmt) {
        stmt.visit_mut_children_with(self);
        strip_double_bang(&mut stmt.test);
    }

    fn visit_mut_while_stmt(&mut self, stmt: &mut WhileStmt) {
        stmt.visit_mut_children_with(self);
        strip_double_bang(&mut stmt.test);
    }

    fn visit_mut_do_while_stmt(&mut self, stmt: &mut DoWhileStmt) {
        stmt.visit_mut_children_with(self);
        strip_double_bang(&mut stmt.test);
    }

    fn visit_mut_for_stmt(&mut self, stmt: &mut ForStmt) {
        stmt.visit_mut_children_with(self);
        if let Some(test) = &mut stmt.test {
            strip_double_bang(test);
        }
    }

    fn visit_mut_cond_expr(&mut self, expr: &mut CondExpr) {
        expr.visit_mut_children_with(self);
        strip_double_bang(&mut expr.test);
    }
}

/// `!!x` → `x` in a test whose value is read only for its truthiness. A
/// test's value is that of the expression inside its parentheses and of the
/// last expression of a sequence, so `(!!x)` and `(a, !!x)` lose the `!!`
/// too, as does `!(!x)`.
pub(crate) fn strip_double_bang(expr: &mut Box<Expr>) {
    match &mut **expr {
        Expr::Paren(paren) => strip_double_bang(&mut paren.expr),
        Expr::Seq(seq) => {
            if let Some(last) = seq.exprs.last_mut() {
                strip_double_bang(last);
            }
        }
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Bang,
            arg: inner,
            ..
        }) => {
            if let Some(innermost) = double_bang_operand(inner) {
                let taken = innermost.take();
                **expr = *taken;
            }
        }
        _ => {}
    }
}

/// The operand `x` of the inner `!x`, looking through parentheses around it.
fn double_bang_operand(expr: &mut Box<Expr>) -> Option<&mut Box<Expr>> {
    match &mut **expr {
        Expr::Paren(paren) => double_bang_operand(&mut paren.expr),
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Bang,
            arg,
            ..
        }) => Some(arg),
        _ => None,
    }
}
