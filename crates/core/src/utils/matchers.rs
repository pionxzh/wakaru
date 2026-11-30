//! Leaf predicates shared by the rules: globals by resolver identity, static
//! member and property-key names, and the `undefined` value.
//!
//! Use these instead of writing another local copy. A global such as `Object`
//! or `undefined` is recognized by its name *and* `unresolved_mark`, never by
//! name alone (AGENTS.md, "Scope-aware identifier matching"). Where callers
//! read a shape differently (through parentheses or not, a computed `["k"]`
//! key or not), the difference is an explicit argument, so each caller keeps
//! its own strictness.
//!
//! These are single-node checks. Larger shapes stay hand-written in the rule
//! that needs them (docs/learnings/helper-detection-pattern-engine.md).

use swc_core::atoms::Atom;
use swc_core::common::Mark;
use swc_core::ecma::ast::{
    CallExpr, Callee, Expr, ExprOrSpread, Ident, Lit, MemberExpr, MemberProp, PropName, UnaryExpr,
    UnaryOp,
};

use super::paren::strip_parens;

/// `id` is the free (unresolved) global `name`.
pub(crate) fn is_unresolved_ident(id: &Ident, name: &str, unresolved_mark: Mark) -> bool {
    id.sym.as_ref() == name && id.ctxt.outer() == unresolved_mark
}

/// [`is_unresolved_ident`] for a caller that may run without the resolver:
/// with no mark, `id` is matched by name alone.
pub(crate) fn is_unresolved_or_unguarded_ident(
    id: &Ident,
    name: &str,
    unresolved_mark: Option<Mark>,
) -> bool {
    id.sym.as_ref() == name && unresolved_mark.is_none_or(|mark| id.ctxt.outer() == mark)
}

/// `expr` is the free global `name`, read through parentheses.
pub(crate) fn global_ident(expr: &Expr, name: &str, unresolved_mark: Mark) -> bool {
    matches!(strip_parens(expr), Expr::Ident(id) if is_unresolved_ident(id, name, unresolved_mark))
}

/// How a member matcher reads `Global.prop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemberForm {
    /// Read through parentheses around the member expression and around its
    /// object: `(Object.p)`, `(Object).p`. A computed key's own parentheses
    /// are never read through.
    pub parens: bool,
    /// Accept a string-literal computed key: `Object["p"]`.
    pub computed_key: bool,
}

impl MemberForm {
    /// `Object.p` only.
    pub const DOT: Self = Self {
        parens: false,
        computed_key: false,
    };
    /// `Object.p` only, through parentheses.
    pub const DOT_THROUGH_PARENS: Self = Self {
        parens: true,
        computed_key: false,
    };
    /// `Object.p` or `Object["p"]`, through parentheses.
    pub const ANY: Self = Self {
        parens: true,
        computed_key: true,
    };
}

/// `member` is `obj.prop` on the free global `obj`.
pub(crate) fn global_member_of(
    member: &MemberExpr,
    obj: &str,
    prop: &str,
    unresolved_mark: Mark,
    form: MemberForm,
) -> bool {
    let object = if form.parens {
        strip_parens(&member.obj)
    } else {
        member.obj.as_ref()
    };
    let name = if form.computed_key {
        static_member_str(&member.prop, KeyParens::Keep)
    } else {
        match &member.prop {
            MemberProp::Ident(name) => Some(name.sym.as_ref()),
            _ => None,
        }
    };
    name == Some(prop)
        && matches!(object, Expr::Ident(id) if is_unresolved_ident(id, obj, unresolved_mark))
}

/// `expr` is `obj.prop` on the free global `obj`.
pub(crate) fn global_member(
    expr: &Expr,
    obj: &str,
    prop: &str,
    unresolved_mark: Mark,
    form: MemberForm,
) -> bool {
    let expr = if form.parens {
        strip_parens(expr)
    } else {
        expr
    };
    matches!(expr, Expr::Member(member) if global_member_of(member, obj, prop, unresolved_mark, form))
}

/// The arguments of a call `obj.prop(…)` on the free global `obj`.
pub(crate) fn global_method_call<'a>(
    call: &'a CallExpr,
    obj: &str,
    prop: &str,
    unresolved_mark: Mark,
    form: MemberForm,
) -> Option<&'a [ExprOrSpread]> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    global_member(callee, obj, prop, unresolved_mark, form).then_some(call.args.as_slice())
}

/// Whether a computed key is read through its parentheses: `o[("k")]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyParens {
    Keep,
    Strip,
}

/// The name of a static member access: `.name` or `["name"]`.
pub(crate) fn static_member_str(prop: &MemberProp, key_parens: KeyParens) -> Option<&str> {
    match prop {
        MemberProp::Ident(name) => Some(name.sym.as_ref()),
        MemberProp::Computed(computed) => {
            let key = match key_parens {
                KeyParens::Keep => computed.expr.as_ref(),
                KeyParens::Strip => strip_parens(&computed.expr),
            };
            match key {
                Expr::Lit(Lit::Str(value)) => value.value.as_str(),
                _ => None,
            }
        }
        MemberProp::PrivateName(_) => None,
    }
}

/// [`static_member_str`] with the key read as written.
pub(crate) fn static_member_prop_name(prop: &MemberProp) -> Option<&str> {
    static_member_str(prop, KeyParens::Keep)
}

/// [`static_member_str`] as an atom, with the key read as written.
pub(crate) fn static_member_name(prop: &MemberProp) -> Option<Atom> {
    static_member_prop_name(prop).map(Atom::from)
}

/// Whether a property-key matcher accepts a computed string key `["k"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComputedPropKey {
    Reject,
    Accept,
}

/// The name of a static property key: `name`, `"name"`, and with
/// [`ComputedPropKey::Accept`] also `["name"]`. Numeric keys give `None`.
pub(crate) fn static_prop_str(name: &PropName, computed: ComputedPropKey) -> Option<&str> {
    match name {
        PropName::Ident(ident) => Some(ident.sym.as_ref()),
        PropName::Str(value) => value.value.as_str(),
        PropName::Computed(key) if computed == ComputedPropKey::Accept => match key.expr.as_ref() {
            Expr::Lit(Lit::Str(value)) => value.value.as_str(),
            _ => None,
        },
        _ => None,
    }
}

/// [`static_prop_str`] without computed keys, as an atom.
pub(crate) fn static_prop_name(name: &PropName) -> Option<Atom> {
    static_prop_str(name, ComputedPropKey::Reject).map(Atom::from)
}

/// Which `void` operands count as `undefined`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VoidArg {
    /// `void 0` only.
    Zero,
    /// `void` of any literal, read through parentheses: `void 0`, `void ("")`.
    Literal,
}

/// `expr` is the free global `undefined` or a `void` the caller accepts. The
/// expression itself is not read through parentheses.
pub(crate) fn is_undefined_value(expr: &Expr, unresolved_mark: Mark, void: VoidArg) -> bool {
    match expr {
        Expr::Ident(id) => is_unresolved_ident(id, "undefined", unresolved_mark),
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Void,
            arg,
            ..
        }) => match void {
            VoidArg::Zero => matches!(&**arg, Expr::Lit(Lit::Num(n)) if n.value == 0.0),
            VoidArg::Literal => matches!(strip_parens(arg), Expr::Lit(_)),
        },
        _ => false,
    }
}

/// The free global `undefined` or `void 0`.
pub(crate) fn is_unresolved_undefined(expr: &Expr, unresolved_mark: Mark) -> bool {
    is_undefined_value(expr, unresolved_mark, VoidArg::Zero)
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, SourceMap, GLOBALS};
    use swc_core::ecma::ast::{Module, ModuleItem, Stmt};
    use swc_core::ecma::transforms::base::resolver;
    use swc_core::ecma::visit::VisitMutWith;

    use super::*;

    /// Parses `source`, runs the resolver, and hands the last statement's
    /// expression to `check`.
    fn with_last_expr(source: &str, check: impl FnOnce(&Expr, Mark)) {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let mut module: Module = crate::unpacker::parse_es_module(source, "input.js", cm)
                .expect("source should parse");
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
            let Some(ModuleItem::Stmt(Stmt::Expr(stmt))) = module.body.last() else {
                panic!("expected a trailing expression statement");
            };
            check(&stmt.expr, unresolved_mark);
        });
    }

    #[test]
    fn global_member_needs_the_free_object() {
        with_last_expr("Object.defineProperty;", |expr, mark| {
            assert!(global_member(
                expr,
                "Object",
                "defineProperty",
                mark,
                MemberForm::DOT
            ));
        });
        with_last_expr("var Object = {}; Object.defineProperty;", |expr, mark| {
            assert!(!global_member(
                expr,
                "Object",
                "defineProperty",
                mark,
                MemberForm::ANY
            ));
        });
    }

    #[test]
    fn member_form_controls_keys_and_parens() {
        with_last_expr(r#"(Object)["keys"];"#, |expr, mark| {
            assert!(global_member(expr, "Object", "keys", mark, MemberForm::ANY));
            assert!(!global_member(
                expr,
                "Object",
                "keys",
                mark,
                MemberForm {
                    parens: false,
                    computed_key: true
                }
            ));
            assert!(!global_member(
                expr,
                "Object",
                "keys",
                mark,
                MemberForm::DOT
            ));
        });
        with_last_expr("(Object.keys);", |expr, mark| {
            assert!(global_member(expr, "Object", "keys", mark, MemberForm::ANY));
            assert!(!global_member(
                expr,
                "Object",
                "keys",
                mark,
                MemberForm::DOT
            ));
        });
    }

    #[test]
    fn global_method_call_returns_the_arguments() {
        with_last_expr("Promise.all(a, b);", |expr, mark| {
            let Expr::Call(call) = expr else {
                panic!("expected a call");
            };
            let args = global_method_call(call, "Promise", "all", mark, MemberForm::DOT);
            assert_eq!(args.map(<[_]>::len), Some(2));
            assert!(global_method_call(call, "Promise", "race", mark, MemberForm::DOT).is_none());
        });
    }

    #[test]
    fn undefined_value_respects_bindings_and_void_operand() {
        with_last_expr("undefined;", |expr, mark| {
            assert!(is_unresolved_undefined(expr, mark));
        });
        with_last_expr("let undefined = 1; undefined;", |expr, mark| {
            assert!(!is_undefined_value(expr, mark, VoidArg::Literal));
        });
        with_last_expr(r#"void ("x");"#, |expr, mark| {
            assert!(is_undefined_value(expr, mark, VoidArg::Literal));
            assert!(!is_undefined_value(expr, mark, VoidArg::Zero));
        });
    }

    #[test]
    fn static_names_follow_the_requested_key_forms() {
        with_last_expr(r#"o[("k")];"#, |expr, _| {
            let Expr::Member(member) = expr else {
                panic!("expected a member");
            };
            assert_eq!(static_member_str(&member.prop, KeyParens::Keep), None);
            assert_eq!(static_member_str(&member.prop, KeyParens::Strip), Some("k"));
        });
        with_last_expr(r#"({ ["k"]: 1, "s": 2, 3: 4 });"#, |expr, _| {
            let Expr::Paren(paren) = expr else {
                panic!("expected a parenthesized object");
            };
            let Expr::Object(object) = paren.expr.as_ref() else {
                panic!("expected an object");
            };
            let keys: Vec<_> = object
                .props
                .iter()
                .map(|prop| {
                    let prop = prop.as_prop().and_then(|prop| prop.as_key_value()).unwrap();
                    (
                        static_prop_str(&prop.key, ComputedPropKey::Reject),
                        static_prop_str(&prop.key, ComputedPropKey::Accept),
                    )
                })
                .collect();
            assert_eq!(
                keys,
                [(None, Some("k")), (Some("s"), Some("s")), (None, None)]
            );
        });
    }
}
