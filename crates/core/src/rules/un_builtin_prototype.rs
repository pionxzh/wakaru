use crate::utils::matchers::static_member_prop_name;
use swc_core::common::{Mark, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowExpr, CallExpr, Callee, Expr, FnExpr, Ident, IdentName, Lit, MemberExpr, MemberProp,
    Module, Regex,
};
use swc_core::ecma::utils::ExprFactory;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use super::eval_utils::module_blocks_global_reference;
use super::rename_utils::module_declares_binding_named;
use super::RewriteLevel;
use crate::utils::paren::strip_parens;

const BUILTIN_NAMES: [&str; 6] = ["Array", "Number", "Object", "RegExp", "String", "Function"];

pub struct UnBuiltinPrototype {
    level: RewriteLevel,
    /// Context for the synthesized `Array` / `Object` / ... references: they
    /// name the globals, so they carry the unresolved mark like any other
    /// generated global reference.
    unresolved_ctxt: SyntaxContext,
    /// Builtin names the current module can emit. Printed JavaScript is
    /// name-based, so a same-named binding anywhere in the module, a `with`
    /// statement, or a direct eval would capture the synthesized reference.
    emittable: Vec<&'static str>,
}

impl UnBuiltinPrototype {
    pub fn new(unresolved_mark: Mark, level: RewriteLevel) -> Self {
        Self {
            level,
            unresolved_ctxt: SyntaxContext::empty().apply_mark(unresolved_mark),
            emittable: Vec::new(),
        }
    }
}

impl VisitMut for UnBuiltinPrototype {
    fn visit_mut_module(&mut self, module: &mut Module) {
        // `terser_unsafe_proto`: recovering the builtin name relies on the
        // producer having transformed only undeclared builtin references.
        if self.level < RewriteLevel::Standard {
            return;
        }
        // The proofs below walk the whole module for each name, so make them
        // only for the names a call here would bring in.
        let mut wanted = BuiltinCallFinder::default();
        module.visit_with(&mut wanted);
        self.emittable = BUILTIN_NAMES
            .into_iter()
            .filter(|name| {
                wanted.names.contains(name)
                    && !module_declares_binding_named(module, name)
                    && !module_blocks_global_reference(module, name)
            })
            .collect();
        if self.emittable.is_empty() {
            return;
        }
        module.visit_mut_children_with(self);
    }

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);

        // We need an owned value to work with, so take and replace.
        let taken = match expr {
            Expr::Call(_) => {
                let placeholder = Expr::Lit(Lit::Num(swc_core::ecma::ast::Number {
                    span: DUMMY_SP,
                    value: 0.0,
                    raw: None,
                }));
                std::mem::replace(expr, placeholder)
            }
            _ => return,
        };

        let Expr::Call(call) = taken else {
            *expr = taken;
            return;
        };

        match try_replace_builtin(call, self.unresolved_ctxt, &self.emittable) {
            Ok(new_expr) => *expr = new_expr,
            Err(original_call) => *expr = Expr::Call(original_call),
        }
    }
}

/// The builtins whose instance literals the module calls a method on through
/// `.call` or `.apply`.
#[derive(Default)]
struct BuiltinCallFinder {
    names: Vec<&'static str>,
}

impl Visit for BuiltinCallFinder {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Some(name) = called_builtin(call) {
            if !self.names.contains(&name) {
                self.names.push(name);
            }
        }
        call.visit_children_with(self);
    }
}

/// The builtin of `instance.method.call(...)`, or `.apply`, when `instance`
/// is a literal of it.
fn called_builtin(call: &CallExpr) -> Option<&'static str> {
    // callee must be a member expression: `instance.method.call` or `instance.method.apply`
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(outer_member) = callee.as_ref() else {
        return None;
    };

    // outer_member.prop must be `call` or `apply`
    let MemberProp::Ident(outer_prop) = &outer_member.prop else {
        return None;
    };
    if outer_prop.sym != "call" && outer_prop.sym != "apply" {
        return None;
    }

    // outer_member.obj must itself be a member expression: `instance.method`
    let Expr::Member(inner_member) = outer_member.obj.as_ref() else {
        return None;
    };

    // `[].__proto__` reads an accessor whose value on `Array.prototype`
    // differs, and a dynamic key could name it at runtime. Other own
    // properties of the literal (`length`, `lastIndex`) are not callable, so
    // `.call` throws in both forms.
    if static_member_prop_name(&inner_member.prop).is_none_or(|name| name == "__proto__") {
        return None;
    }

    // inner_member.obj is the instance literal (may be wrapped in parens)
    detect_builtin(strip_parens(inner_member.obj.as_ref()))
}

/// Try to rewrite `instance.method.call(...)` → `BuiltIn.prototype.method.call(...)`
/// Returns Ok(new_expr) on success, Err(original_call) on failure.
fn try_replace_builtin(
    call: CallExpr,
    unresolved_ctxt: SyntaxContext,
    emittable: &[&str],
) -> Result<Expr, CallExpr> {
    let builtin_name = match called_builtin(&call) {
        Some(name) if emittable.contains(&name) => name,
        _ => return Err(call),
    };

    // Now rebuild: BuiltIn.prototype.method.call_or_apply(args)
    // Consume call
    let Callee::Expr(callee_box) = call.callee else {
        unreachable!()
    };
    let Expr::Member(outer_member_owned) = *callee_box else {
        unreachable!()
    };
    let outer_prop = outer_member_owned.prop; // "call" or "apply"
    let Expr::Member(inner_member_owned) = *outer_member_owned.obj else {
        unreachable!()
    };
    let method_prop = inner_member_owned.prop; // the actual method name

    // Build `BuiltIn.prototype`
    let builtin_prototype = Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: Box::new(Expr::Ident(Ident::new(
            builtin_name.into(),
            DUMMY_SP,
            unresolved_ctxt,
        ))),
        prop: MemberProp::Ident(IdentName::new("prototype".into(), DUMMY_SP)),
    });

    // Build `BuiltIn.prototype.method`
    let prototype_method = Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: Box::new(builtin_prototype),
        prop: method_prop,
    });

    // Build `BuiltIn.prototype.method.call` (or `.apply`)
    let new_callee = Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: Box::new(prototype_method),
        prop: outer_prop,
    });

    Ok(Expr::Call(CallExpr {
        span: call.span,
        ctxt: call.ctxt,
        callee: new_callee.as_callee(),
        args: call.args,
        type_args: call.type_args,
    }))
}

fn detect_builtin(obj: &Expr) -> Option<&'static str> {
    match obj {
        Expr::Array(a) if a.elems.is_empty() => Some("Array"),
        Expr::Lit(Lit::Num(n)) if n.value == 0.0 => Some("Number"),
        Expr::Object(o) if o.props.is_empty() => Some("Object"),
        Expr::Lit(Lit::Regex(Regex { exp, .. })) if !exp.is_empty() => Some("RegExp"),
        Expr::Lit(Lit::Str(s)) if s.value.is_empty() => Some("String"),
        Expr::Fn(FnExpr { .. }) | Expr::Arrow(ArrowExpr { .. }) => Some("Function"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, Globals, Mark, SourceMap, GLOBALS};
    use swc_core::ecma::ast::{Callee, ModuleItem, Stmt};
    use swc_core::ecma::transforms::base::resolver;

    use super::*;

    fn member_root(expr: &Expr) -> &Expr {
        match expr {
            Expr::Member(member) => member_root(&member.obj),
            other => other,
        }
    }

    #[test]
    fn synthesized_builtin_reference_carries_the_unresolved_mark() {
        GLOBALS.set(&Globals::new(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let mut module =
                crate::unpacker::parse_es_module("[].splice.apply(value, args);", "fixture.js", cm)
                    .expect("fixture should parse");
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));

            module.visit_mut_with(&mut UnBuiltinPrototype::new(
                unresolved_mark,
                RewriteLevel::Aggressive,
            ));

            let ModuleItem::Stmt(Stmt::Expr(stmt)) = &module.body[0] else {
                panic!("expected an expression statement");
            };
            let Expr::Call(call) = stmt.expr.as_ref() else {
                panic!("expected a call, got {:?}", stmt.expr);
            };
            let Callee::Expr(callee) = &call.callee else {
                panic!("expected an expression callee");
            };
            let Expr::Ident(id) = member_root(callee) else {
                panic!("expected Array.prototype.splice.apply, got {callee:?}");
            };
            assert_eq!(id.sym.as_ref(), "Array");
            assert_eq!(id.ctxt.outer(), unresolved_mark);
        });
    }
}
