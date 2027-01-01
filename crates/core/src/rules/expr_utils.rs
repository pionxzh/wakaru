use swc_core::atoms::Wtf8Atom;
use swc_core::common::Mark;
use swc_core::ecma::ast::{Expr, Lit, MemberProp, Str, UnaryExpr, UnaryOp};

use crate::utils::matchers::{is_undefined_value, VoidArg};
use crate::utils::paren::strip_parens;

pub(crate) use crate::utils::matchers::{is_unresolved_ident, is_unresolved_undefined};

/// The string value of a string literal, whichever quote it is printed with.
///
/// The input parsers turn most templates with no substitutions into string
/// literals (`quote_plain_templates` in `utils/plain_template.rs`). The ones
/// they keep, such as a template with a line break, are still plain strings at
/// runtime, so a rule that *reads* a string literal (a helper's key list, a
/// `typeof` comparand, a name) should accept both. Returns the value of a
/// `Lit::Str`, or the cooked
/// value of a template with exactly one quasi and no expressions. A tagged
/// template is a different node (`Expr::TaggedTpl`) and never matches, and a
/// template whose segment has no cooked value (an invalid escape) returns
/// `None`.
///
/// Use this only where the string's value is read. A template is never a
/// directive (`` `use strict` `` as a statement does nothing), and code that
/// keeps or emits the `Str` node itself still needs a real string literal.
pub fn string_lit_value(expr: &Expr) -> Option<&Wtf8Atom> {
    match expr {
        Expr::Lit(Lit::Str(s)) => Some(&s.value),
        Expr::Tpl(tpl) if tpl.exprs.is_empty() && tpl.quasis.len() == 1 => {
            tpl.quasis[0].cooked.as_ref()
        }
        _ => None,
    }
}

/// [`string_lit_value`] as a `Str` node, for callers that carry the literal
/// along (a name candidate, an element tag). A template comes back as a plain
/// string literal with no `raw`, so the printer quotes it afresh.
pub fn as_string_lit(expr: &Expr) -> Option<Str> {
    match expr {
        Expr::Lit(Lit::Str(s)) => Some(s.clone()),
        Expr::Tpl(tpl) => Some(Str {
            span: tpl.span,
            value: string_lit_value(expr)?.clone(),
            raw: None,
        }),
        _ => None,
    }
}

pub fn exprs_structurally_equal(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Ident(ai), Expr::Ident(bi)) => ai.sym == bi.sym && ai.ctxt == bi.ctxt,
        (Expr::This(_), Expr::This(_)) => true,
        (Expr::Member(am), Expr::Member(bm)) => {
            exprs_structurally_equal(&am.obj, &bm.obj) && member_props_equal(&am.prop, &bm.prop)
        }
        (Expr::Array(aa), Expr::Array(ab)) => aa.elems.is_empty() && ab.elems.is_empty(),
        (Expr::Lit(la), Expr::Lit(lb)) => lits_equal(la, lb),
        _ => false,
    }
}

fn member_props_equal(a: &MemberProp, b: &MemberProp) -> bool {
    match (a, b) {
        (MemberProp::Ident(ai), MemberProp::Ident(bi)) => ai.sym == bi.sym,
        (MemberProp::Computed(ac), MemberProp::Computed(bc)) => {
            exprs_structurally_equal(&ac.expr, &bc.expr)
        }
        _ => false,
    }
}

fn lits_equal(a: &Lit, b: &Lit) -> bool {
    match (a, b) {
        (Lit::Str(a), Lit::Str(b)) => a.value == b.value,
        (Lit::Num(a), Lit::Num(b)) => a.value == b.value,
        (Lit::Bool(a), Lit::Bool(b)) => a.value == b.value,
        (Lit::Null(_), Lit::Null(_)) => true,
        _ => false,
    }
}

/// Whether `expr` is a primitive constant, which every evaluation returns
/// unchanged. A regular expression is a new object each time.
pub(crate) fn is_constant_literal(expr: &Expr, unresolved_mark: Mark) -> bool {
    match strip_parens(expr) {
        Expr::Lit(Lit::Str(_) | Lit::Bool(_) | Lit::Null(_) | Lit::Num(_) | Lit::BigInt(_)) => true,
        Expr::Tpl(template) => template.exprs.is_empty(),
        // `-1`, `!0`
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Minus | UnaryOp::Bang,
            arg,
            ..
        }) => matches!(strip_parens(arg), Expr::Lit(Lit::Num(_) | Lit::BigInt(_))),
        expr => is_undefined_value(expr, unresolved_mark, VoidArg::Literal),
    }
}
