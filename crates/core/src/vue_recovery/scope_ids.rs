//! What the template compiler adds for the scope id of `<style scoped>`.
//!
//! The id is on every element that a component renders. The render function gets
//! it from the runtime, but content outside of it needs help from the compiler:
//! hoisted vnodes and slots are wrapped in functions that set the id, and static
//! HTML has the id in its text. None of that is in the source component.

use swc_core::atoms::Atom;
use swc_core::ecma::ast::{
    ArrowFunctionBody, AssignOp, AssignTarget, CallExpr, Decl, Expr, Module, ModuleItem, Pat,
    SimpleAssignTarget, Stmt, VarDecl, VarDeclarator,
};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

use super::context::{call_callee_ident, unwrap_paren_expr};
use super::syntax::string_lit;
use crate::analysis::{binding_id, BindingId};
use crate::collections::HashSet;

const SCOPE_ID_PREFIX: &str = "data-v-";

/// Replace `W(() => vnode)`, where `W` sets the scope id for a hoisted vnode, with
/// the vnode.
pub(super) fn unwrap_hoisted_vnodes(module: &mut Module) {
    let wrappers = top_level_vars(module)
        .flat_map(|(_, var)| &var.decls)
        .filter_map(|declarator| match (&declarator.name, &declarator.init) {
            (Pat::Ident(binding), Some(init)) if is_hoist_wrapper(init) => {
                Some(binding_id(&binding.id))
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    if !wrappers.is_empty() {
        module.visit_mut_with(&mut HoistUnwrapper { wrappers });
    }
}

/// The functions that a component wraps its slots in to set the scope id. They are
/// `withCtx` otherwise.
pub(super) fn slot_wrappers(module: &Module) -> Vec<Atom> {
    top_level_vars(module)
        .filter_map(|(index, var)| {
            let sets_scope_id = module.body.get(index + 1).is_some_and(is_push_scope_id);
            slot_wrapper(var.decls.last()?, sets_scope_id)
        })
        .collect()
}

fn top_level_vars(module: &Module) -> impl Iterator<Item = (usize, &VarDecl)> {
    module
        .body
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => Some((index, var.as_ref())),
            _ => None,
        })
}

/// Remove the scope id that the compiler writes at the end of each start tag of
/// static HTML. A `>` in text or in an attribute value is escaped there.
pub(super) fn remove_scope_id_attrs(html: &str) -> String {
    let attr = format!(" {SCOPE_ID_PREFIX}");
    let mut output = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(&attr) {
        let (before, found) = rest.split_at(start);
        output.push_str(before);
        let id_len = found[attr.len()..]
            .find(|ch: char| !ch.is_ascii_alphanumeric())
            .unwrap_or(found.len() - attr.len());
        let (id, after) = found.split_at(attr.len() + id_len);
        if id_len == 0 || !after.starts_with('>') {
            output.push_str(id);
        }
        rest = after;
    }
    output.push_str(rest);
    output
}

struct HoistUnwrapper {
    wrappers: HashSet<BindingId>,
}

impl VisitMut for HoistUnwrapper {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        let Expr::Call(call) = expr else {
            return;
        };
        if !call_callee_ident(call)
            .is_some_and(|callee| self.wrappers.contains(&binding_id(callee)))
        {
            return;
        }
        if let Some(vnode) = wrapped_vnode(call) {
            *expr = vnode;
        }
    }
}

fn wrapped_vnode(call: &CallExpr) -> Option<Expr> {
    let Expr::Arrow(arrow) = only_arg(call)? else {
        return None;
    };
    match arrow.body.as_ref() {
        ArrowFunctionBody::Expr(vnode) if arrow.params.is_empty() => Some(vnode.as_ref().clone()),
        _ => None,
    }
}

fn only_arg(call: &CallExpr) -> Option<&Expr> {
    match call.args.as_slice() {
        [arg] if arg.spread.is_none() => Some(unwrap_paren_expr(&arg.expr)),
        _ => None,
    }
}

/// `(n) => (pushScopeId("data-v-…"), n = n(), popScopeId(), n)`, which Vue 3.2 to
/// 3.4 define in each component with hoisted vnodes.
fn is_hoist_wrapper(init: &Expr) -> bool {
    let Expr::Arrow(arrow) = unwrap_paren_expr(init) else {
        return false;
    };
    let [Pat::Ident(param)] = arrow.params.as_slice() else {
        return false;
    };
    let param = binding_id(&param.id);
    let is_param = |expr: &Expr| matches!(unwrap_paren_expr(expr), Expr::Ident(ident) if binding_id(ident) == param);

    let steps = match arrow.body.as_ref() {
        ArrowFunctionBody::Expr(body) => match unwrap_paren_expr(body) {
            Expr::Seq(seq) => Some(seq.exprs.iter().map(|expr| expr.as_ref()).collect()),
            _ => None,
        },
        ArrowFunctionBody::FunctionBody(body) => body
            .stmts
            .iter()
            .map(|stmt| match stmt {
                Stmt::Expr(stmt) => Some(stmt.expr.as_ref()),
                Stmt::Return(stmt) => stmt.arg.as_deref(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>(),
    };
    let Some([push, assign, pop, result]) = steps.as_deref() else {
        return false;
    };
    let Expr::Assign(assign) = unwrap_paren_expr(assign) else {
        return false;
    };
    let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left else {
        return false;
    };
    is_push_scope_id_call(push)
        && assign.op == AssignOp::Assign
        && binding_id(&target.id) == param
        && matches!(
            unwrap_paren_expr(&assign.right),
            Expr::Call(call)
                if call.args.is_empty()
                    && call_callee_ident(call).is_some_and(|callee| binding_id(callee) == param)
        )
        && matches!(unwrap_paren_expr(pop), Expr::Call(call) if call.args.is_empty())
        && is_param(result)
}

/// `const _withId = withScopeId("data-v-…")` in Vue 3.0 and 3.1. A bundler drops
/// the argument, which the runtime does not use; then the `pushScopeId` that
/// starts the hoisted vnodes has to follow.
fn slot_wrapper(declarator: &VarDeclarator, sets_scope_id: bool) -> Option<Atom> {
    let Pat::Ident(binding) = &declarator.name else {
        return None;
    };
    let init = unwrap_paren_expr(declarator.init.as_deref()?);
    let Expr::Call(call) = init else {
        return None;
    };
    call_callee_ident(call)?;
    (is_push_scope_id_call(init) || call.args.is_empty() && sets_scope_id)
        .then(|| binding.id.sym.clone())
}

fn is_push_scope_id(item: &ModuleItem) -> bool {
    matches!(item, ModuleItem::Stmt(Stmt::Expr(stmt)) if is_push_scope_id_call(&stmt.expr))
}

/// A call of a function with a scope id as its only argument.
fn is_push_scope_id_call(expr: &Expr) -> bool {
    let Expr::Call(call) = unwrap_paren_expr(expr) else {
        return false;
    };
    call_callee_ident(call).is_some()
        && only_arg(call)
            .and_then(string_lit)
            .is_some_and(|id| id.starts_with(SCOPE_ID_PREFIX))
}
