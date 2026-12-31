use std::ops::Range;

use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;
use swc_core::common::{Mark, Spanned, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrayPat, ArrowExpr, ArrowFunctionBody, AssignExpr, AssignOp, AssignPat, AssignPatProp,
    AssignTarget, BinExpr, BinaryOp, BindingIdent, Bool, CallExpr, Callee, CatchClause, Class,
    ClassDecl, ComputedPropName, Constructor, Decl, Expr, FnDecl, Function, FunctionBody, Ident,
    IdentName, IfStmt, KeyValuePatProp, Lit, MemberExpr, MemberProp, Module, ModuleItem, Number,
    ObjectPat, ObjectPatProp, Param, Pat, Prop, PropName, PropOrSpread, Script, SimpleAssignTarget,
    Stmt, UnaryExpr, UnaryOp, UpdateExpr, VarDecl, VarDeclKind, VarDeclOrExpr,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::js_names::{is_likely_generated_alias, is_reserved_binding_name};

use super::arg_rest::{find_rest_array_copy_proof, mentions_arguments};
use super::decl_utils::{
    contains_use_strict_string_statement, fresh_binding_ident, has_direct_use_strict_directive,
    same_ident,
};
use super::eval_utils::{js_source_mentions_binding, DirectEvalAnalyzer};
use super::rename_utils::{rename_bindings, BindingRename};
use super::RewriteLevel;
use crate::utils::matchers::is_unresolved_ident;
use crate::utils::paren::strip_parens;

use crate::analysis::BindingId;

pub struct UnParameters {
    unresolved_mark: Mark,
    level: RewriteLevel,
    /// Whether the code being visited is strict: a `"use strict"` directive
    /// on the module or an enclosing function, or a class body. Strict
    /// functions never map `arguments` to their parameters.
    strict: bool,
    /// Parameter positions of the function visited next that always receive
    /// an array; see [`entries_callback_params`].
    array_params: &'static [usize],
}

impl UnParameters {
    pub fn new(unresolved_mark: Mark, level: RewriteLevel) -> Self {
        Self {
            unresolved_mark,
            level,
            strict: false,
            array_params: &[],
        }
    }
}

impl VisitMut for UnParameters {
    fn visit_mut_module(&mut self, module: &mut Module) {
        let outer = self.strict;
        self.strict = outer
            || has_use_strict_prologue(module.body.iter().map(|item| match item {
                ModuleItem::Stmt(stmt) => Some(stmt),
                ModuleItem::ModuleDecl(_) => None,
            }));
        module.visit_mut_children_with(self);
        self.strict = outer;
    }

    fn visit_mut_script(&mut self, script: &mut Script) {
        let outer = self.strict;
        self.strict = outer || has_use_strict_prologue(script.body.iter().map(Some));
        script.visit_mut_children_with(self);
        self.strict = outer;
    }

    fn visit_mut_class(&mut self, class: &mut Class) {
        let outer = self.strict;
        self.strict = true;
        class.visit_mut_children_with(self);
        self.strict = outer;
    }

    fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
        let array_params = entries_callback_params(call, self.unresolved_mark);
        call.callee.visit_mut_with(self);
        for (index, arg) in call.args.iter_mut().enumerate() {
            if index == 0 && matches!(strip_parens(&arg.expr), Expr::Fn(_)) {
                self.array_params = array_params;
            }
            arg.visit_mut_with(self);
        }
    }

    fn visit_mut_function(&mut self, func: &mut Function) {
        let array_params = std::mem::take(&mut self.array_params);
        let outer = self.strict;
        self.strict = outer
            || func
                .body
                .as_ref()
                .is_some_and(has_direct_use_strict_directive);
        func.visit_mut_children_with(self);
        let strict = self.strict;
        self.strict = outer;
        if let Some(body) = &mut func.body {
            process_function_params(
                &mut func.params,
                body,
                array_params,
                self.level,
                self.unresolved_mark,
                strict,
            );
        }
    }

    fn visit_mut_arrow_expr(&mut self, expr: &mut ArrowExpr) {
        let outer = self.strict;
        self.strict = outer
            || matches!(&*expr.body, ArrowFunctionBody::FunctionBody(body)
                if has_direct_use_strict_directive(body));
        expr.visit_mut_children_with(self);
        self.strict = outer;
        if let ArrowFunctionBody::FunctionBody(body) = &mut *expr.body {
            process_arrow_params(&mut expr.params, body, self.level, self.unresolved_mark);
        }
    }
}

/// Whether a module or script prologue (its leading string expression
/// statements; `None` stands for a module declaration, which ends it) holds a
/// `"use strict"` directive. A parenthesized string is not a directive.
fn has_use_strict_prologue<'a>(items: impl Iterator<Item = Option<&'a Stmt>>) -> bool {
    for item in items {
        let Some(Stmt::Expr(expr_stmt)) = item else {
            return false;
        };
        let Expr::Lit(Lit::Str(directive)) = expr_stmt.expr.as_ref() else {
            return false;
        };
        if directive.value.as_str() == Some("use strict") {
            return true;
        }
    }
    false
}

/// Process Pattern A (TypeScript/Babel simple form) and Pattern B (arguments-based)
/// for regular functions with Vec<Param>.
fn process_function_params(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    array_params: &[usize],
    level: RewriteLevel,
    unresolved_mark: Mark,
    strict: bool,
) {
    if has_direct_use_strict_directive(body) {
        return;
    }
    if !contains_use_strict_string_statement(body) {
        process_function_params_inner(params, body, array_params, level, unresolved_mark, strict);
        return;
    }

    let mut candidate_params = params.clone();
    let mut candidate_body = body.clone();
    process_function_params_inner(
        &mut candidate_params,
        &mut candidate_body,
        array_params,
        level,
        unresolved_mark,
        strict,
    );

    if has_direct_use_strict_directive(&candidate_body) {
        return;
    }
    *params = candidate_params;
    *body = candidate_body;
}

fn process_function_params_inner(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    array_params: &[usize],
    level: RewriteLevel,
    unresolved_mark: Mark,
    strict: bool,
) {
    // A fold removes the statement it moves into the parameter list, and the
    // statement after it can be a guard, an `arguments` default, or an alias
    // that an earlier step looks for only at the top of the body. Run the
    // steps again while the body keeps getting shorter, so that one pass
    // leaves nothing a later pass would fold.
    loop {
        let len = body.stmts.len();
        let body_bindings = collect_body_bindings(body);
        process_pattern_a_params(params, body, level, unresolved_mark, strict, &body_bindings);
        if level >= RewriteLevel::Standard {
            process_pattern_c_params(params, body, unresolved_mark, &body_bindings);
            recover_arguments_params(params, body, level, unresolved_mark, strict, &body_bindings);
            materialize_inline_temp_defaults(body, unresolved_mark);
            fold_object_property_param_aliases(params, body, unresolved_mark);
            fold_array_index_param_aliases(params, body, array_params, level, unresolved_mark);
            fold_destructured_param_aliases(params, body, unresolved_mark);
            if promote_destructured_binding_defaults(params, body, unresolved_mark) {
                fold_object_property_param_aliases(params, body, unresolved_mark);
                fold_array_index_param_aliases(params, body, array_params, level, unresolved_mark);
            }
        }
        if body.stmts.len() >= len {
            break;
        }
    }
}

/// Process Pattern A for arrow functions with Vec<Pat>.
fn process_arrow_params(
    params: &mut Vec<Pat>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
) {
    if has_direct_use_strict_directive(body) {
        return;
    }
    if !contains_use_strict_string_statement(body) {
        process_arrow_params_inner(params, body, level, unresolved_mark);
        return;
    }

    let mut candidate_params = params.clone();
    let mut candidate_body = body.clone();
    process_arrow_params_inner(
        &mut candidate_params,
        &mut candidate_body,
        level,
        unresolved_mark,
    );

    if has_direct_use_strict_directive(&candidate_body) {
        return;
    }
    *params = candidate_params;
    *body = candidate_body;
}

fn process_arrow_params_inner(
    params: &mut Vec<Pat>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
) {
    // Same rerun as `process_function_params_inner`.
    loop {
        let len = body.stmts.len();
        let body_bindings = collect_body_bindings(body);
        process_pattern_a_arrow_params(params, body, level, unresolved_mark, &body_bindings);
        if level >= RewriteLevel::Standard {
            process_pattern_c_arrow_params(params, body, unresolved_mark, &body_bindings);
            fold_destructured_arrow_param_aliases(params, body, unresolved_mark);
        }
        if body.stmts.len() >= len {
            break;
        }
    }
}

// ============================================================
// Pattern A: `if (a === void 0) { a = 1; }` → default param
// ============================================================

//
// A default parameter is evaluated before the first body statement, in
// parameter order, and a non-simple parameter list unmaps `arguments`. A
// default with side effects therefore cannot go to a parameter that an
// existing default or destructuring pattern follows: that code ran before
// the guard and would run after the default. The
// function must not observe the `arguments` slots that a mapped parameter list
// keeps in sync. A guard may follow other statements only when hoisting its
// default past them is unobservable: none of them (and no hoisted function
// declaration) mentions the parameter, so the guard still sees the call-time
// value; the default itself is a side-effect-free expression, so running it
// earlier (or on a path that returned before the guard) changes nothing; and
// every value the default reads is stable across the skipped statements — a
// parameter they do not mention, or, for outer bindings, globals, and property
// reads, skipped statements that are inert declarations and cannot write
// anything.
// `Function.length` still drops to the index of the first default, which the
// `function_length_unobserved` assumption accepts at every level.

/// Guards are only looked for near the top of the body.
const PATTERN_A_SCAN_LIMIT: usize = 15;

fn process_pattern_a_params(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
    strict: bool,
    body_bindings: &[BindingId],
) {
    if !strict && function_observes_mapping_of_slots(body, 0..params.len(), 0..0, unresolved_mark) {
        return;
    }

    let hoisted_fn_mentions = HoistedFnDeclMentions::collect(body);
    let param_bindings = current_or_later_param_bindings(params, 0);
    let mut to_remove: Vec<usize> = Vec::new();
    let mut skipped: Vec<usize> = Vec::new();
    let mut last_param_idx: Option<usize> = None;

    let scan_limit = body.stmts.len().min(PATTERN_A_SCAN_LIMIT);
    for stmt_idx in 0..scan_limit {
        let stmt = &body.stmts[stmt_idx];
        let candidate = extract_default_param_from_if(stmt, unresolved_mark).and_then(
            |(param_ident, default_val)| {
                let param_idx = find_plain_param_idx(params, &param_ident)?;
                if last_param_idx.is_some_and(|last| param_idx <= last) {
                    return None;
                }
                if default_would_run_before_later_param_code(
                    params[param_idx + 1..].iter().map(|param| &param.pat),
                    &default_val,
                    level,
                    unresolved_mark,
                ) {
                    return None;
                }
                if default_references_blocked_param_binding(
                    params,
                    param_idx,
                    &default_val,
                    body_bindings,
                ) {
                    return None;
                }
                let binding = (param_ident.sym.clone(), param_ident.ctxt);
                if !can_hoist_default_past_skipped(
                    &body.stmts,
                    &skipped,
                    &binding,
                    &param_bindings,
                    &default_val,
                    &hoisted_fn_mentions,
                    level,
                    unresolved_mark,
                ) {
                    return None;
                }
                Some((param_idx, default_val))
            },
        );
        let Some((param_idx, default_val)) = candidate else {
            skipped.push(stmt_idx);
            continue;
        };
        // Replace the param with an assignment pattern
        let original_pat =
            std::mem::replace(&mut params[param_idx].pat, Pat::Invalid(Default::default()));
        params[param_idx].pat = Pat::Assign(AssignPat {
            span: DUMMY_SP,
            left: Box::new(original_pat),
            right: default_val,
        });
        to_remove.push(stmt_idx);
        last_param_idx = Some(param_idx);
    }

    // Remove matched if statements (in reverse order to preserve indices)
    for idx in to_remove.into_iter().rev() {
        body.stmts.remove(idx);
    }
}

/// A guard preceded by other statements can still become a default when
/// those statements cannot have changed or observed the parameter, the
/// default cannot be observed running earlier, and every value the default
/// reads is the same before and after the skipped statements.
#[allow(clippy::too_many_arguments)]
fn can_hoist_default_past_skipped(
    stmts: &[Stmt],
    skipped: &[usize],
    binding: &BindingId,
    param_bindings: &[BindingId],
    default_val: &Expr,
    hoisted_fn_mentions: &HoistedFnDeclMentions,
    level: RewriteLevel,
    unresolved_mark: Mark,
) -> bool {
    if skipped.is_empty() {
        return true;
    }
    if !is_pure_default_expr(default_val, level, unresolved_mark) {
        return false;
    }
    let mentioned_before_guard = |dependency: &BindingId| {
        hoisted_fn_mentions.mentions(dependency)
            || skipped
                .iter()
                .any(|&idx| stmt_mentions_binding(&stmts[idx], dependency))
    };
    if mentioned_before_guard(binding) {
        return false;
    }

    let dependencies = default_dependencies(default_val, unresolved_mark);
    let mut needs_inert_prefix = dependencies.needs_inert_prefix;
    for dependency in &dependencies.bindings {
        if param_bindings.contains(dependency) {
            // Only this function's own code can write a parameter: a direct
            // write in a skipped statement, a closure created there, or a
            // hoisted function declaration. Plain reads leave it unchanged.
            if hoisted_fn_mentions.mentions(dependency)
                || skipped
                    .iter()
                    .any(|&idx| stmt_may_write_binding(&stmts[idx], dependency))
            {
                return false;
            }
        } else {
            // An outer binding can be written by any call the skipped
            // statements make.
            needs_inert_prefix = true;
        }
    }
    !needs_inert_prefix
        || skipped
            .iter()
            .all(|&idx| stmt_is_inert(&stmts[idx], level, unresolved_mark))
}

/// Whether hoisting a guard's default into its parameter would run it ahead
/// of code a later parameter already runs at entry: its own default or the
/// reads of its destructuring pattern. In the body the guard runs after all
/// of that; as a default it runs before. A default with no side effects can
/// run at either point.
fn default_would_run_before_later_param_code<'a>(
    mut later_params: impl Iterator<Item = &'a Pat>,
    default_val: &Expr,
    level: RewriteLevel,
    unresolved_mark: Mark,
) -> bool {
    later_params.any(|pat| match pat {
        Pat::Ident(_) => false,
        Pat::Rest(rest) => !matches!(rest.arg.as_ref(), Pat::Ident(_)),
        _ => true,
    }) && !is_pure_default_expr(default_val, level, unresolved_mark)
}

/// What a hoisted default reads: bindings referenced directly (closures are
/// skipped, they read at call time), and whether it also reads globals or
/// properties, whose values only inert skipped statements leave unchanged.
struct DefaultDependencies {
    bindings: Vec<BindingId>,
    needs_inert_prefix: bool,
}

fn default_dependencies(expr: &Expr, unresolved_mark: Mark) -> DefaultDependencies {
    struct Collector {
        unresolved_mark: Mark,
        dependencies: DefaultDependencies,
    }

    impl Visit for Collector {
        fn visit_ident(&mut self, ident: &Ident) {
            if is_undefined_ident(ident, self.unresolved_mark) {
                return;
            }
            if ident.ctxt.outer() == self.unresolved_mark {
                self.dependencies.needs_inert_prefix = true;
            } else {
                self.dependencies
                    .bindings
                    .push((ident.sym.clone(), ident.ctxt));
            }
        }

        fn visit_member_expr(&mut self, member: &MemberExpr) {
            self.dependencies.needs_inert_prefix = true;
            member.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}
        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
        fn visit_class(&mut self, _: &swc_core::ecma::ast::Class) {}
    }

    let mut collector = Collector {
        unresolved_mark,
        dependencies: DefaultDependencies {
            bindings: Vec::new(),
            needs_inert_prefix: false,
        },
    };
    expr.visit_with(&mut collector);
    collector.dependencies
}

/// True when `stmt` may write `binding`: it assigns or updates it directly,
/// declares it again, or creates a closure (function, arrow, class) that
/// mentions it and could therefore run before the guard.
fn stmt_may_write_binding(stmt: &Stmt, binding: &BindingId) -> bool {
    stmt_written_bindings(stmt, true).contains(binding)
}

/// Every binding `stmt` may write: assigned, updated, or declared again,
/// directly or inside a closure it creates. With `closure_mentions`, a
/// closure that merely mentions a binding counts too (`stmt_may_write_binding`
/// uses that to also catch a closure that reads a guarded parameter early).
/// A direct `eval` is not seen here; callers check for it themselves.
fn stmt_written_bindings(stmt: &Stmt, closure_mentions: bool) -> HashSet<BindingId> {
    struct Collector {
        closure_mentions: bool,
        closure_depth: usize,
        written: HashSet<BindingId>,
    }

    impl Collector {
        fn push(&mut self, ident: &Ident) {
            self.written.insert((ident.sym.clone(), ident.ctxt));
        }

        fn in_closure<N: VisitWith<Self>>(&mut self, node: &N) {
            self.closure_depth += 1;
            node.visit_children_with(self);
            self.closure_depth -= 1;
        }
    }

    impl Visit for Collector {
        fn visit_ident(&mut self, ident: &Ident) {
            if self.closure_mentions && self.closure_depth > 0 {
                self.push(ident);
            }
        }

        fn visit_binding_ident(&mut self, ident: &BindingIdent) {
            self.push(&ident.id);
        }

        fn visit_simple_assign_target(&mut self, target: &SimpleAssignTarget) {
            if let SimpleAssignTarget::Ident(ident) = target {
                self.push(&ident.id);
            }
            target.visit_children_with(self);
        }

        fn visit_update_expr(&mut self, update: &UpdateExpr) {
            if let Expr::Ident(ident) = update.arg.as_ref() {
                self.push(ident);
            }
            update.visit_children_with(self);
        }

        fn visit_function(&mut self, function: &Function) {
            self.in_closure(function);
        }

        fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
            self.in_closure(arrow);
        }

        fn visit_constructor(&mut self, constructor: &Constructor) {
            self.in_closure(constructor);
        }

        fn visit_class(&mut self, class: &Class) {
            self.in_closure(class);
        }
    }

    let mut collector = Collector {
        closure_mentions,
        closure_depth: 0,
        written: HashSet::default(),
    };
    stmt.visit_with(&mut collector);
    collector.written
}

/// A statement that declares without running anything observable: an empty
/// statement, a function declaration, or a variable declaration whose
/// initializers are pure default expressions (`var _this = this;`, `let t;`).
/// Object destructuring declarations (`let { a, b } = t;`) count at
/// `standard+`: they only perform property reads (`pure_getters`). Array
/// patterns run iterator code and never count.
fn stmt_is_inert(stmt: &Stmt, level: RewriteLevel, unresolved_mark: Mark) -> bool {
    match stmt {
        Stmt::Empty(_) | Stmt::Decl(Decl::Fn(_)) => true,
        Stmt::Decl(Decl::Var(var)) => var.decls.iter().all(|decl| {
            is_inert_binding_pat(&decl.name, level, unresolved_mark)
                && decl
                    .init
                    .as_deref()
                    .is_none_or(|init| is_pure_default_expr(init, level, unresolved_mark))
        }),
        _ => false,
    }
}

fn is_inert_binding_pat(pat: &Pat, level: RewriteLevel, unresolved_mark: Mark) -> bool {
    match pat {
        Pat::Ident(_) => true,
        Pat::Object(object) if level >= RewriteLevel::Standard => {
            object.props.iter().all(|prop| match prop {
                ObjectPatProp::Assign(assign) => assign
                    .value
                    .as_deref()
                    .is_none_or(|value| is_pure_default_expr(value, level, unresolved_mark)),
                ObjectPatProp::KeyValue(kv) => {
                    !matches!(kv.key, PropName::Computed(_))
                        && is_inert_binding_pat(&kv.value, level, unresolved_mark)
                }
                ObjectPatProp::Rest(_) => false,
            })
        }
        Pat::Assign(assign) => {
            is_inert_binding_pat(&assign.left, level, unresolved_mark)
                && is_pure_default_expr(&assign.right, level, unresolved_mark)
        }
        _ => false,
    }
}

/// Bindings mentioned by function declarations anywhere in the body. Those
/// are hoisted, so any earlier statement may call them.
struct HoistedFnDeclMentions {
    bindings: Vec<BindingId>,
}

impl HoistedFnDeclMentions {
    fn collect(body: &FunctionBody) -> Self {
        struct Collector {
            bindings: Vec<BindingId>,
        }
        impl Visit for Collector {
            fn visit_fn_decl(&mut self, decl: &FnDecl) {
                let mut mentions = BindingMentionCollector {
                    bindings: Vec::new(),
                };
                decl.function.visit_with(&mut mentions);
                self.bindings.extend(mentions.bindings);
                decl.visit_children_with(self);
            }
        }
        let mut collector = Collector {
            bindings: Vec::new(),
        };
        body.visit_with(&mut collector);
        Self {
            bindings: collector.bindings,
        }
    }

    fn mentions(&self, binding: &BindingId) -> bool {
        self.bindings.contains(binding)
    }
}

struct BindingMentionCollector {
    bindings: Vec<BindingId>,
}

impl Visit for BindingMentionCollector {
    fn visit_ident(&mut self, ident: &Ident) {
        self.bindings.push((ident.sym.clone(), ident.ctxt));
    }
}

/// True when `stmt` mentions `binding` anywhere, including inside nested
/// closures (a closure created here may run before the guard).
fn stmt_mentions_binding(stmt: &Stmt, binding: &BindingId) -> bool {
    let mut collector = BindingMentionCollector {
        bindings: Vec::new(),
    };
    stmt.visit_with(&mut collector);
    collector.bindings.contains(binding)
}

/// A default that can run earlier than its guard without anyone noticing:
/// literals, function values, `this`, resolved identifier reads (body-declared
/// bindings are already rejected as TDZ hazards), and structures of those.
/// Property reads are `standard+` (`pure_getters`); unresolved global reads
/// likewise, since an undeclared global throws.
fn is_pure_default_expr(expr: &Expr, level: RewriteLevel, unresolved_mark: Mark) -> bool {
    let pure = |inner: &Expr| is_pure_default_expr(inner, level, unresolved_mark);
    match strip_parens(expr) {
        Expr::Lit(_) | Expr::This(_) | Expr::Fn(_) | Expr::Arrow(_) => true,
        Expr::Ident(ident) => {
            is_undefined_ident(ident, unresolved_mark)
                || ident.ctxt.outer() != unresolved_mark
                || level >= RewriteLevel::Standard
        }
        Expr::Tpl(template) => template.exprs.is_empty(),
        Expr::Unary(unary) => match unary.op {
            UnaryOp::Bang | UnaryOp::TypeOf | UnaryOp::Void => pure(&unary.arg),
            // Numeric coercion can call `valueOf` on an object operand, and
            // unary plus throws on a BigInt (`+1n`); `-1n` and `~1n` are fine.
            UnaryOp::Minus | UnaryOp::Tilde => matches!(strip_parens(&unary.arg), Expr::Lit(_)),
            UnaryOp::Plus => {
                matches!(strip_parens(&unary.arg), Expr::Lit(lit) if !matches!(lit, Lit::BigInt(_)))
            }
            UnaryOp::Delete => false,
        },
        Expr::Array(array) => array.elems.iter().all(|elem| match elem {
            None => true,
            Some(elem) => elem.spread.is_none() && pure(&elem.expr),
        }),
        Expr::Object(object) => object.props.iter().all(|prop| match prop {
            PropOrSpread::Spread(_) => false,
            PropOrSpread::Prop(prop) => match prop.as_ref() {
                Prop::Shorthand(ident) => pure(&Expr::Ident(ident.clone())),
                Prop::KeyValue(kv) => {
                    matches!(
                        kv.key,
                        PropName::Ident(_) | PropName::Str(_) | PropName::Num(_)
                    ) && pure(&kv.value)
                }
                Prop::Method(method) => !matches!(method.key, PropName::Computed(_)),
                Prop::Getter(_) | Prop::Setter(_) | Prop::Assign(_) => false,
            },
        }),
        Expr::Bin(binary) => match binary.op {
            // Strict equality never converts its operands.
            BinaryOp::LogicalOr
            | BinaryOp::LogicalAnd
            | BinaryOp::NullishCoalescing
            | BinaryOp::EqEqEq
            | BinaryOp::NotEqEq => pure(&binary.left) && pure(&binary.right),
            // Comparing two numbers converts nothing: `arguments.length > 1`.
            BinaryOp::Gt | BinaryOp::GtEq | BinaryOp::Lt | BinaryOp::LtEq => {
                is_number_operand(&binary.left, unresolved_mark)
                    && is_number_operand(&binary.right, unresolved_mark)
            }
            _ => false,
        },
        Expr::Cond(cond) => pure(&cond.test) && pure(&cond.cons) && pure(&cond.alt),
        Expr::Member(member) => {
            level >= RewriteLevel::Standard && is_pure_static_member_read(member)
        }
        _ => false,
    }
}

fn is_pure_static_member_read(member: &MemberExpr) -> bool {
    let key_is_static = match &member.prop {
        MemberProp::Ident(_) | MemberProp::PrivateName(_) => true,
        MemberProp::Computed(computed) => {
            matches!(computed.expr.as_ref(), Expr::Lit(Lit::Str(_) | Lit::Num(_)))
        }
    };
    if !key_is_static {
        return false;
    }
    match strip_parens(&member.obj) {
        Expr::Ident(_) | Expr::This(_) => true,
        Expr::Member(inner) => is_pure_static_member_read(inner),
        _ => false,
    }
}

/// True when the function body (including nested arrows, which share the
/// activation) can observe whether the `arguments` slots in `slots` are mapped
/// to parameters: a literal index inside `slots`, any other use of `arguments`
/// except `arguments.length`, or a direct `eval` that may mention it. The
/// top-level statements in `ignored_stmts` are not inspected for `arguments`
/// reads (direct `eval` is still checked everywhere). Only sloppy functions
/// with a simple parameter list map `arguments`, so strict callers skip this.
fn function_observes_mapping_of_slots(
    body: &FunctionBody,
    slots: Range<usize>,
    ignored_stmts: Range<usize>,
    unresolved_mark: Mark,
) -> bool {
    if slots.is_empty() {
        return false;
    }
    let mut eval_analyzer = DirectEvalAnalyzer::default();
    body.visit_with(&mut eval_analyzer);
    if eval_analyzer.unknown_direct_eval {
        return true;
    }
    let arguments_name: Atom = "arguments".into();
    if eval_analyzer
        .known_direct_eval_sources
        .iter()
        .any(|source| js_source_mentions_binding(source, &arguments_name))
    {
        return true;
    }

    let mut detector = MappedArgumentsObserver {
        unresolved_mark,
        slots,
        found: false,
    };
    for (idx, stmt) in body.stmts.iter().enumerate() {
        if !ignored_stmts.contains(&idx) {
            stmt.visit_with(&mut detector);
        }
    }
    detector.found
}

struct MappedArgumentsObserver {
    unresolved_mark: Mark,
    slots: Range<usize>,
    found: bool,
}

impl Visit for MappedArgumentsObserver {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if let Expr::Ident(obj) = member.obj.as_ref() {
            if is_arguments_ident(obj, self.unresolved_mark) {
                let unmapped_read = match &member.prop {
                    MemberProp::Ident(prop) => prop.sym.as_ref() == "length",
                    MemberProp::Computed(computed) => match computed.expr.as_ref() {
                        Expr::Lit(Lit::Num(index)) => {
                            index.value.fract() == 0.0
                                && index.value >= 0.0
                                && (index.value < self.slots.start as f64
                                    || index.value >= self.slots.end as f64)
                        }
                        _ => false,
                    },
                    MemberProp::PrivateName(_) => false,
                };
                if !unmapped_read {
                    self.found = true;
                }
                if let MemberProp::Computed(computed) = &member.prop {
                    computed.expr.visit_with(self);
                }
                return;
            }
        }
        member.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if is_arguments_ident(ident, self.unresolved_mark) {
            self.found = true;
        }
    }

    // Nested regular functions and class constructors have their own
    // `arguments`; arrows do not.
    fn visit_function(&mut self, _: &Function) {}
    fn visit_constructor(&mut self, _: &Constructor) {}
}

fn process_pattern_a_arrow_params(
    params: &mut Vec<Pat>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
    body_bindings: &[BindingId],
) {
    // Arrows have no `arguments` of their own, so only the hoisting proof
    // matters here; see `process_pattern_a_params`.
    let hoisted_fn_mentions = HoistedFnDeclMentions::collect(body);
    let param_bindings = current_or_later_arrow_param_bindings(params, 0);
    let mut to_remove: Vec<usize> = Vec::new();
    let mut skipped: Vec<usize> = Vec::new();
    let mut last_param_idx: Option<usize> = None;

    let scan_limit = body.stmts.len().min(PATTERN_A_SCAN_LIMIT);
    for stmt_idx in 0..scan_limit {
        let stmt = &body.stmts[stmt_idx];
        let candidate = extract_default_param_from_if(stmt, unresolved_mark).and_then(
            |(param_ident, default_val)| {
                let param_idx = find_plain_pat_idx(params, &param_ident)?;
                if last_param_idx.is_some_and(|last| param_idx <= last) {
                    return None;
                }
                if default_would_run_before_later_param_code(
                    params[param_idx + 1..].iter(),
                    &default_val,
                    level,
                    unresolved_mark,
                ) {
                    return None;
                }
                if default_references_blocked_arrow_binding(
                    params,
                    param_idx,
                    &default_val,
                    body_bindings,
                ) {
                    return None;
                }
                let binding = (param_ident.sym.clone(), param_ident.ctxt);
                if !can_hoist_default_past_skipped(
                    &body.stmts,
                    &skipped,
                    &binding,
                    &param_bindings,
                    &default_val,
                    &hoisted_fn_mentions,
                    level,
                    unresolved_mark,
                ) {
                    return None;
                }
                Some((param_idx, default_val))
            },
        );
        let Some((param_idx, default_val)) = candidate else {
            skipped.push(stmt_idx);
            continue;
        };
        let original_pat =
            std::mem::replace(&mut params[param_idx], Pat::Invalid(Default::default()));
        params[param_idx] = Pat::Assign(AssignPat {
            span: DUMMY_SP,
            left: Box::new(original_pat),
            right: default_val,
        });
        to_remove.push(stmt_idx);
        last_param_idx = Some(param_idx);
    }

    for idx in to_remove.into_iter().rev() {
        body.stmts.remove(idx);
    }
}

/// Extract `(param_name, default_value)` from:
/// - `if (a === void 0) a = 1;`
/// - `if (a === void 0) { a = 1; }`
/// - `if (void 0 === a) a = 1;`  (also handles `undefined`)
fn extract_default_param_from_if(stmt: &Stmt, unresolved_mark: Mark) -> Option<(Ident, Box<Expr>)> {
    let Stmt::If(IfStmt {
        test, cons, alt, ..
    }) = stmt
    else {
        return None;
    };
    if alt.is_some() {
        return None;
    }

    let param_ident = extract_void0_check(test, unresolved_mark)?;
    let default_val = extract_assign_from_cons(cons, &param_ident)?;

    Some((param_ident, default_val))
}

/// Check if `expr` is `ident === void 0` or `void 0 === ident`
/// or `ident === undefined` or `undefined === ident`.
/// Returns the checked identifier if matched.
fn extract_void0_check(expr: &Expr, unresolved_mark: Mark) -> Option<Ident> {
    let Expr::Bin(BinExpr {
        op, left, right, ..
    }) = expr
    else {
        return None;
    };
    if *op != BinaryOp::EqEqEq {
        return None;
    }

    // left === void 0 / left === undefined
    if is_void0_or_undefined(right, unresolved_mark) {
        if let Expr::Ident(id) = left.as_ref() {
            return Some(id.clone());
        }
    }
    // void 0 === right / undefined === right
    if is_void0_or_undefined(left, unresolved_mark) {
        if let Expr::Ident(id) = right.as_ref() {
            return Some(id.clone());
        }
    }

    None
}

fn is_void0_or_undefined(expr: &Expr, unresolved_mark: Mark) -> bool {
    // void 0 (or void <num>)
    if let Expr::Unary(UnaryExpr {
        op: UnaryOp::Void,
        arg,
        ..
    }) = expr
    {
        if matches!(arg.as_ref(), Expr::Lit(_)) {
            return true;
        }
    }
    // undefined identifier
    if let Expr::Ident(id) = expr {
        if is_undefined_ident(id, unresolved_mark) {
            return true;
        }
    }
    false
}

fn is_undefined_ident(id: &Ident, unresolved_mark: Mark) -> bool {
    id.sym.as_ref() == "undefined" && id.ctxt.outer() == unresolved_mark
}

fn is_arguments_ident(id: &Ident, unresolved_mark: Mark) -> bool {
    id.sym.as_ref() == "arguments" && id.ctxt.outer() == unresolved_mark
}

/// Extract the assigned default value from the consequent branch.
/// Consequent can be:
/// - `ExprStmt(Assign { left: ident, op: =, right: val })`
/// - `Block([ExprStmt(Assign { left: ident, op: =, right: val })])`
fn extract_assign_from_cons(cons: &Stmt, param_ident: &Ident) -> Option<Box<Expr>> {
    match cons {
        Stmt::Expr(expr_stmt) => extract_assign_expr(&expr_stmt.expr, param_ident),
        Stmt::Block(block) => {
            if block.stmts.len() != 1 {
                return None;
            }
            let Stmt::Expr(expr_stmt) = &block.stmts[0] else {
                return None;
            };
            extract_assign_expr(&expr_stmt.expr, param_ident)
        }
        _ => None,
    }
}

fn extract_assign_expr(expr: &Expr, param_ident: &Ident) -> Option<Box<Expr>> {
    let Expr::Assign(AssignExpr {
        op: AssignOp::Assign,
        left,
        right,
        ..
    }) = expr
    else {
        return None;
    };
    let AssignTarget::Simple(SimpleAssignTarget::Ident(ident)) = left else {
        return None;
    };
    if !same_ident(&ident.id, param_ident) {
        return None;
    }
    Some(right.clone())
}

// ============================================================
// Pattern C: `const alias = param === undefined ? {} : param`
// ============================================================

fn process_pattern_c_params(
    params: &mut [Param],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
    body_bindings: &[BindingId],
) {
    let mut stmt_idx = 0;

    while stmt_idx < body.stmts.len().min(15) {
        let Some((param_ident, default_val)) =
            extract_param_object_default_stmt(&body.stmts[stmt_idx], unresolved_mark)
        else {
            break;
        };
        let Some((param_idx, param_ident)) = find_plain_param_ident(params, &param_ident) else {
            break;
        };
        if !set_param_default(params, param_idx, default_val, body_bindings) {
            break;
        }
        rewrite_param_object_default_stmt(&mut body.stmts[stmt_idx], param_ident.clone());
        if !try_inline_dead_alias(&mut body.stmts, stmt_idx, &param_ident, unresolved_mark) {
            stmt_idx += 1;
        }
    }
}

/// After Pattern C rewrites `let alias = param === void 0 ? {} : param` to
/// `let alias = param`, try to inline the now-dead alias so that downstream
/// property folding and reassignment-default promotion can reach through to
/// the param. Only fires when a property of the alias has a reassignment
/// default in the body (the Babel 7.8 nested destructuring pattern) — this
/// avoids regressing cases where the fold's emitted-name safety check would
/// bail out on the param name shadowed in a nested scope. Returns true if
/// the alias declaration was removed.
fn try_inline_dead_alias(
    stmts: &mut Vec<Stmt>,
    alias_idx: usize,
    param_ident: &Ident,
    unresolved_mark: Mark,
) -> bool {
    let Stmt::Decl(Decl::Var(var)) = &stmts[alias_idx] else {
        return false;
    };
    if var.decls.len() != 1 {
        return false;
    }
    let Pat::Ident(alias_binding) = &var.decls[0].name else {
        return false;
    };
    let alias = &alias_binding.id;
    if same_ident(alias, param_ident) {
        return false;
    }
    if !is_likely_generated_alias(&alias.sym) {
        return false;
    }

    let rest = &stmts[alias_idx + 1..];

    // Only inline when a property of the alias has a recognized default in the
    // following statement. Without this, the inline just shifts naming work to
    // SmartInline and can regress property-fold naming via the emitted-name
    // safety check.
    if !has_property_default(rest, alias, unresolved_mark) {
        return false;
    }

    if ident_is_assigned_in(rest, param_ident) {
        return false;
    }

    let rename = [BindingRename {
        old: (alias.sym.clone(), alias.ctxt),
        new: param_ident.sym.clone(),
    }];
    for stmt in &mut stmts[alias_idx + 1..] {
        rename_bindings(stmt, &rename);
    }
    stmts.remove(alias_idx);
    true
}

/// True when `stmts` contains a property access on `alias` whose local binding
/// receives a void-0 default in the following assignment or declaration.
fn has_property_default(stmts: &[Stmt], alias: &Ident, unresolved_mark: Mark) -> bool {
    for (i, stmt) in stmts.iter().enumerate() {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            continue;
        };
        if var.decls.len() != 1 {
            continue;
        }
        let decl = &var.decls[0];
        let Pat::Ident(local) = &decl.name else {
            continue;
        };
        let Some(init) = &decl.init else {
            continue;
        };
        let Expr::Member(member) = strip_parens(init.as_ref()) else {
            continue;
        };
        let Expr::Ident(obj) = member.obj.as_ref() else {
            continue;
        };
        if !same_ident(obj, alias) {
            continue;
        }
        if let Some(next) = stmts.get(i + 1) {
            let has_computed_declaration_default =
                matches!(
                    &member.prop,
                    MemberProp::Computed(computed)
                        if matches!(strip_parens(&computed.expr), Expr::Ident(_))
                ) && extract_default_from_temp_stmt(next, &local.id, unresolved_mark).is_some();
            if is_reassignment_default_for(next, &local.id) || has_computed_declaration_default {
                return true;
            }
        }
    }
    false
}

fn is_reassignment_default_for(stmt: &Stmt, binding: &Ident) -> bool {
    let Stmt::Expr(expr_stmt) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr_stmt.expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left else {
        return false;
    };
    same_ident(&target.id, binding)
}

fn ident_is_assigned_in(stmts: &[Stmt], ident: &Ident) -> bool {
    let mut finder = AssignFinder {
        target: ident,
        found: false,
    };
    stmts.visit_with(&mut finder);
    finder.found
}

struct AssignFinder<'a> {
    target: &'a Ident,
    found: bool,
}

impl Visit for AssignFinder<'_> {
    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if let AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) = &assign.left {
            if same_ident(&binding.id, self.target) {
                self.found = true;
                return;
            }
        }
        assign.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        if let Expr::Ident(id) = update.arg.as_ref() {
            if same_ident(id, self.target) {
                self.found = true;
                return;
            }
        }
        update.visit_children_with(self);
    }

    fn visit_function(&mut self, _: &Function) {}
    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

fn process_pattern_c_arrow_params(
    params: &mut [Pat],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
    body_bindings: &[BindingId],
) {
    let mut stmt_idx = 0;

    while stmt_idx < body.stmts.len().min(15) {
        let Some((param_ident, default_val)) =
            extract_param_object_default_stmt(&body.stmts[stmt_idx], unresolved_mark)
        else {
            break;
        };
        let Some((param_idx, param_ident)) = find_plain_arrow_param_ident(params, &param_ident)
        else {
            break;
        };
        if !set_arrow_param_default(params, param_idx, default_val, body_bindings) {
            break;
        }
        rewrite_param_object_default_stmt(&mut body.stmts[stmt_idx], param_ident.clone());
        if !try_inline_dead_alias(&mut body.stmts, stmt_idx, &param_ident, unresolved_mark) {
            stmt_idx += 1;
        }
    }
}

fn extract_param_object_default_stmt(
    stmt: &Stmt,
    unresolved_mark: Mark,
) -> Option<(Ident, Box<Expr>)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let init = var.decls[0].init.as_ref()?;
    extract_param_object_default_expr(init, unresolved_mark)
}

fn extract_param_object_default_expr(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<(Ident, Box<Expr>)> {
    let Expr::Cond(cond) = strip_parens(expr) else {
        return None;
    };
    let param_ident = extract_void0_check(cond.test.as_ref(), unresolved_mark)?;
    if !is_empty_object_literal(cond.cons.as_ref()) {
        return None;
    }
    if !is_ident_expr(cond.alt.as_ref(), &param_ident) {
        return None;
    }
    Some((param_ident, cond.cons.clone()))
}

fn rewrite_param_object_default_stmt(stmt: &mut Stmt, param_ident: Ident) {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return;
    };
    if let Some(decl) = var.decls.first_mut() {
        decl.init = Some(Box::new(Expr::Ident(param_ident)));
    }
}

fn find_plain_param_ident(params: &[Param], ident: &Ident) -> Option<(usize, Ident)> {
    if !plain_param_name_is_unique(params, ident) {
        return None;
    }
    params.iter().enumerate().find_map(|(idx, param)| {
        let Pat::Ident(binding) = &param.pat else {
            return None;
        };
        if same_ident(&binding.id, ident) {
            Some((idx, binding.id.clone()))
        } else {
            None
        }
    })
}

fn find_plain_arrow_param_ident(params: &[Pat], ident: &Ident) -> Option<(usize, Ident)> {
    params.iter().enumerate().find_map(|(idx, param)| {
        let Pat::Ident(binding) = param else {
            return None;
        };
        if same_ident(&binding.id, ident) {
            Some((idx, binding.id.clone()))
        } else {
            None
        }
    })
}

fn default_references_current_or_later_param(
    params: &[Param],
    idx: usize,
    default_val: &Expr,
) -> bool {
    let blocked = current_or_later_param_bindings(params, idx);
    expr_references_any_binding(default_val, &blocked)
}

fn default_references_current_or_later_arrow_param(
    params: &[Pat],
    idx: usize,
    default_val: &Expr,
) -> bool {
    let blocked = current_or_later_arrow_param_bindings(params, idx);
    expr_references_any_binding(default_val, &blocked)
}

fn default_references_blocked_param_binding(
    params: &[Param],
    idx: usize,
    default_val: &Expr,
    body_bindings: &[BindingId],
) -> bool {
    default_references_current_or_later_param(params, idx, default_val)
        || expr_references_any_binding(default_val, body_bindings)
}

fn default_references_blocked_arrow_binding(
    params: &[Pat],
    idx: usize,
    default_val: &Expr,
    body_bindings: &[BindingId],
) -> bool {
    default_references_current_or_later_arrow_param(params, idx, default_val)
        || expr_references_any_binding(default_val, body_bindings)
}

fn current_or_later_param_bindings(params: &[Param], idx: usize) -> Vec<BindingId> {
    let mut bindings = Vec::new();
    for param in params.iter().skip(idx) {
        collect_pat_binding_ids(&param.pat, &mut bindings);
    }
    bindings
}

fn current_or_later_arrow_param_bindings(params: &[Pat], idx: usize) -> Vec<BindingId> {
    let mut bindings = Vec::new();
    for param in params.iter().skip(idx) {
        collect_pat_binding_ids(param, &mut bindings);
    }
    bindings
}

fn collect_pat_binding_ids(pat: &Pat, out: &mut Vec<BindingId>) {
    match pat {
        Pat::Ident(binding) => out.push((binding.id.sym.clone(), binding.id.ctxt)),
        Pat::Assign(assign) => collect_pat_binding_ids(&assign.left, out),
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                collect_pat_binding_ids(elem, out);
            }
        }
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => collect_pat_binding_ids(&kv.value, out),
                    ObjectPatProp::Assign(assign) => {
                        out.push((assign.key.id.sym.clone(), assign.key.id.ctxt));
                    }
                    ObjectPatProp::Rest(rest) => collect_pat_binding_ids(&rest.arg, out),
                }
            }
        }
        Pat::Rest(rest) => collect_pat_binding_ids(&rest.arg, out),
        _ => {}
    }
}

fn collect_body_bindings(body: &FunctionBody) -> Vec<BindingId> {
    let mut collector = BodyBindingCollector {
        bindings: Vec::new(),
    };
    body.visit_with(&mut collector);
    collector.bindings
}

struct BodyBindingCollector {
    bindings: Vec<BindingId>,
}

impl Visit for BodyBindingCollector {
    fn visit_var_decl(&mut self, var: &VarDecl) {
        for decl in &var.decls {
            collect_pat_binding_ids(&decl.name, &mut self.bindings);
        }
    }

    fn visit_fn_decl(&mut self, decl: &FnDecl) {
        self.bindings
            .push((decl.ident.sym.clone(), decl.ident.ctxt));
    }

    fn visit_class_decl(&mut self, decl: &ClassDecl) {
        self.bindings
            .push((decl.ident.sym.clone(), decl.ident.ctxt));
    }

    fn visit_catch_clause(&mut self, clause: &CatchClause) {
        if let Some(param) = &clause.param {
            collect_pat_binding_ids(param, &mut self.bindings);
        }
        clause.body.visit_with(self);
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

fn expr_references_any_binding(expr: &Expr, bindings: &[BindingId]) -> bool {
    if bindings.is_empty() {
        return false;
    }
    let mut finder = BindingReferenceFinder {
        bindings,
        found: false,
    };
    expr.visit_with(&mut finder);
    finder.found
}

struct BindingReferenceFinder<'a> {
    bindings: &'a [BindingId],
    found: bool,
}

impl Visit for BindingReferenceFinder<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if self
            .bindings
            .iter()
            .any(|(sym, ctxt)| *sym == ident.sym && *ctxt == ident.ctxt)
        {
            self.found = true;
        }
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

fn set_param_default(
    params: &mut [Param],
    idx: usize,
    default_val: Box<Expr>,
    body_bindings: &[BindingId],
) -> bool {
    if default_references_blocked_param_binding(params, idx, &default_val, body_bindings) {
        return false;
    }
    let Pat::Ident(binding) = &params[idx].pat else {
        return false;
    };
    let binding = binding.clone();
    params[idx].pat = Pat::Assign(AssignPat {
        span: DUMMY_SP,
        left: Box::new(Pat::Ident(binding)),
        right: default_val,
    });
    true
}

fn set_arrow_param_default(
    params: &mut [Pat],
    idx: usize,
    default_val: Box<Expr>,
    body_bindings: &[BindingId],
) -> bool {
    if default_references_blocked_arrow_binding(params, idx, &default_val, body_bindings) {
        return false;
    }
    let Pat::Ident(binding) = &params[idx] else {
        return false;
    };
    let binding = binding.clone();
    params[idx] = Pat::Assign(AssignPat {
        span: DUMMY_SP,
        left: Box::new(Pat::Ident(binding)),
        right: default_val,
    });
    true
}

fn is_empty_object_literal(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Object(obj) if obj.props.is_empty())
}

fn is_empty_array_literal(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::Array(array) if array.elems.is_empty())
}

fn is_ident_expr(expr: &Expr, ident: &Ident) -> bool {
    matches!(strip_parens(expr), Expr::Ident(id) if same_ident(id, ident))
}

// ============================================================
// Destructured parameter alias folding
// ============================================================

fn fold_destructured_param_aliases(
    params: &mut [Param],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
) {
    loop {
        let destructuring_idx = leading_bare_decl_count(&body.stmts);
        let Some((alias, destructured_pat, default_val)) = body
            .stmts
            .get(destructuring_idx)
            .and_then(|stmt| extract_destructuring_alias_stmt(stmt, unresolved_mark))
        else {
            break;
        };
        let Some(param_idx) = find_param_alias_idx(params, &alias) else {
            break;
        };
        if destructured_pat_references_uninitialized_param_binding(
            params,
            param_idx,
            &destructured_pat,
        ) || destructured_pat_references_alias(&destructured_pat, &alias)
            || destructured_pat_has_minified_alias(&destructured_pat)
            || destructured_pat_references_later_decl_name(
                &destructured_pat,
                &body.stmts[..destructuring_idx],
            )
            || destructured_pat_references_later_decl_name(
                &destructured_pat,
                &body.stmts[destructuring_idx + 1..],
            )
            || stmts_reference_ident(&body.stmts[destructuring_idx + 1..], &alias)
            || params_reference_ident(&*params, &alias)
            || destructured_pat_reuses_other_param_name(&destructured_pat, params, param_idx)
            || !replace_param_alias_pat(
                &mut params[param_idx].pat,
                &alias,
                destructured_pat,
                default_val,
            )
        {
            break;
        }
        body.stmts.remove(destructuring_idx);
    }
}

// ============================================================
// Promote reassignment defaults on destructured bindings
// ============================================================
//
// Babel 7.8 emits nested destructuring defaults as a body reassignment:
//   function f({ outer: binding } = {}) {
//       binding = binding === void 0 ? {} : binding;
//       let temp = binding.prop;
//       let local = temp === void 0 ? val : temp;
//   }
// Newer Babel versions use a fresh temp in a VarDecl, which the existing
// fold functions handle. This step covers the reassignment form, promoting
// the default into the pattern and optionally folding property accesses
// into a nested destructuring.

fn promote_destructured_binding_defaults(
    params: &mut [Param],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
) -> bool {
    let scan_limit = body.stmts.len().min(10);

    for stmt_idx in 0..scan_limit {
        if stmt_idx >= body.stmts.len() {
            break;
        }

        let Some((binding, default_val)) =
            extract_reassignment_default(&body.stmts[stmt_idx], unresolved_mark)
        else {
            continue;
        };

        if !any_param_contains_destructured_binding(params, &binding) {
            continue;
        }
        // A sibling default that reads the binding observes it before the
        // body reassignment runs; promoting the default into the pattern
        // would change what that read sees, and folding property reads into
        // a nested pattern would remove the binding it reads.
        if params_reference_ident(&*params, &binding) {
            continue;
        }

        body.stmts.remove(stmt_idx);

        // Try to fold property accesses on the binding into a nested
        // destructuring pattern. Only attempt this when the property accesses
        // are at the front of the remaining body (the common case after
        // earlier fold passes have run).
        if stmt_idx == 0 {
            if let Some((props, _, remove_count)) =
                extract_object_property_alias_props(body, &binding, unresolved_mark)
            {
                if !stmts_reference_ident(&body.stmts[remove_count..], &binding) {
                    let nested_pat = Pat::Object(ObjectPat {
                        span: DUMMY_SP,
                        props,
                        optional: false,
                        type_ann: None,
                    });
                    let with_default = Pat::Assign(AssignPat {
                        span: DUMMY_SP,
                        left: Box::new(nested_pat),
                        right: default_val,
                    });
                    replace_destructured_binding_in_params(params, &binding, with_default);
                    body.stmts.drain(0..remove_count);
                    return true;
                }
            }
        }

        // No property folding possible — just promote the default.
        let default_pat = Pat::Assign(AssignPat {
            span: DUMMY_SP,
            left: Box::new(Pat::Ident(BindingIdent {
                id: binding.clone(),
                type_ann: None,
            })),
            right: default_val,
        });
        replace_destructured_binding_in_params(params, &binding, default_pat);
        return true;
    }

    false
}

fn extract_reassignment_default(stmt: &Stmt, unresolved_mark: Mark) -> Option<(Ident, Box<Expr>)> {
    let Stmt::Expr(expr_stmt) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr_stmt.expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) = &assign.left else {
        return None;
    };

    let Expr::Cond(cond) = strip_parens(assign.right.as_ref()) else {
        return None;
    };
    let checked = extract_void0_check(cond.test.as_ref(), unresolved_mark)?;
    if !same_ident(&checked, &binding.id) {
        return None;
    }
    if !is_ident_expr(cond.alt.as_ref(), &binding.id) {
        return None;
    }

    if !is_empty_object_literal(cond.cons.as_ref()) && !is_empty_array_literal(cond.cons.as_ref()) {
        return None;
    }

    Some((binding.id.clone(), cond.cons.clone()))
}

fn any_param_contains_destructured_binding(params: &[Param], binding: &Ident) -> bool {
    params
        .iter()
        .any(|param| pat_contains_destructured_binding(&param.pat, binding))
}

fn pat_contains_destructured_binding(pat: &Pat, binding: &Ident) -> bool {
    match pat {
        Pat::Object(obj) => obj.props.iter().any(|prop| match prop {
            ObjectPatProp::KeyValue(kv) => kv_value_is_or_contains_binding(&kv.value, binding),
            _ => false,
        }),
        Pat::Array(array) => array
            .elems
            .iter()
            .flatten()
            .any(|elem| pat_is_or_contains_binding(elem, binding)),
        Pat::Assign(assign) => pat_contains_destructured_binding(&assign.left, binding),
        _ => false,
    }
}

fn kv_value_is_or_contains_binding(pat: &Pat, binding: &Ident) -> bool {
    match pat {
        Pat::Ident(b) => same_ident(&b.id, binding),
        Pat::Assign(assign) => kv_value_is_or_contains_binding(&assign.left, binding),
        Pat::Object(_) | Pat::Array(_) => pat_contains_destructured_binding(pat, binding),
        _ => false,
    }
}

fn pat_is_or_contains_binding(pat: &Pat, binding: &Ident) -> bool {
    match pat {
        Pat::Ident(b) => same_ident(&b.id, binding),
        _ => pat_contains_destructured_binding(pat, binding),
    }
}

fn replace_destructured_binding_in_params(params: &mut [Param], binding: &Ident, replacement: Pat) {
    for param in params.iter_mut() {
        if replace_destructured_binding_in_pat(&mut param.pat, binding, &replacement) {
            return;
        }
    }
}

fn replace_destructured_binding_in_pat(pat: &mut Pat, binding: &Ident, replacement: &Pat) -> bool {
    match pat {
        Pat::Object(obj) => {
            for prop in &mut obj.props {
                if let ObjectPatProp::KeyValue(kv) = prop {
                    if replace_kv_value_binding(&mut kv.value, binding, replacement) {
                        return true;
                    }
                }
            }
            false
        }
        Pat::Array(array) => {
            for elem in array.elems.iter_mut().flatten() {
                if replace_pat_binding(elem, binding, replacement) {
                    return true;
                }
            }
            false
        }
        Pat::Assign(assign) => {
            replace_destructured_binding_in_pat(&mut assign.left, binding, replacement)
        }
        _ => false,
    }
}

fn replace_kv_value_binding(pat: &mut Pat, binding: &Ident, replacement: &Pat) -> bool {
    match pat {
        Pat::Ident(b) if same_ident(&b.id, binding) => {
            *pat = replacement.clone();
            true
        }
        Pat::Assign(assign) => {
            if let Pat::Ident(b) = assign.left.as_ref() {
                if same_ident(&b.id, binding) {
                    *pat = replacement.clone();
                    return true;
                }
            }
            replace_destructured_binding_in_pat(pat, binding, replacement)
        }
        _ => replace_destructured_binding_in_pat(pat, binding, replacement),
    }
}

fn replace_pat_binding(pat: &mut Pat, binding: &Ident, replacement: &Pat) -> bool {
    match pat {
        Pat::Ident(b) if same_ident(&b.id, binding) => {
            *pat = replacement.clone();
            true
        }
        _ => replace_destructured_binding_in_pat(pat, binding, replacement),
    }
}

fn leading_bare_decl_count(stmts: &[Stmt]) -> usize {
    stmts.iter().take_while(|stmt| is_bare_decl(stmt)).count()
}

fn is_bare_decl(stmt: &Stmt) -> bool {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return false;
    };
    if var.kind == VarDeclKind::Const {
        return false;
    }
    var.decls
        .iter()
        .all(|decl| decl.init.is_none() && matches!(decl.name, Pat::Ident(_)))
}

fn fold_object_property_param_aliases(
    params: &mut [Param],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
) {
    loop {
        let Some((param_idx, alias, mut destructured_pat, default_val, remove_count)) =
            extract_prefix_object_property_aliases(params, body, unresolved_mark)
        else {
            break;
        };
        if destructured_pat_references_uninitialized_param_binding(
            params,
            param_idx,
            &destructured_pat,
        ) || !computed_object_param_keys_are_safe(params, param_idx, &destructured_pat)
        {
            break;
        }
        let short_alias_renames = rename_short_object_property_aliases(
            params,
            param_idx,
            &mut destructured_pat,
            &body.stmts[remove_count..],
        );
        // The binding itself was renamed in-place above. Keep any later
        // computed key or default expression inside the proposed pattern on
        // the same binding identity before the body declarations are removed.
        rename_bindings(&mut destructured_pat, &short_alias_renames);
        if destructured_pat_references_alias(&destructured_pat, &alias)
            || destructured_pat_references_later_decl_name(
                &destructured_pat,
                &body.stmts[remove_count..],
            )
            || stmts_reference_ident(&body.stmts[remove_count..], &alias)
            || params_reference_ident(&*params, &alias)
            || destructured_pat_reuses_other_param_name(&destructured_pat, params, param_idx)
            || !replace_param_alias_pat(
                &mut params[param_idx].pat,
                &alias,
                destructured_pat,
                default_val,
            )
        {
            break;
        }
        body.stmts.drain(0..remove_count);
        rename_bindings(&mut body.stmts, &short_alias_renames);
    }
}

/// The callback parameters of an array method over `Object.entries(x)`, which
/// receive its `[key, value]` pairs: `Object.entries(x).forEach(fn)`, also
/// after methods that keep the elements (`.filter(…).map(fn)`).
fn entries_callback_params(call: &CallExpr, unresolved_mark: Mark) -> &'static [usize] {
    let Some((receiver, method)) = method_call_parts(call) else {
        return &[];
    };
    let params: &'static [usize] = match method {
        "forEach" | "map" | "filter" | "some" | "every" | "find" | "findIndex" | "findLast"
        | "findLastIndex" | "flatMap" => &[0],
        "sort" => &[0, 1],
        // Without an initial value the accumulator starts as a pair, but only
        // the second parameter is always one.
        "reduce" | "reduceRight" => &[1],
        _ => return &[],
    };
    if yields_entries(receiver, unresolved_mark) {
        params
    } else {
        &[]
    }
}

fn yields_entries(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Call(call) = strip_parens(expr) else {
        return false;
    };
    let Some((receiver, method)) = method_call_parts(call) else {
        return false;
    };
    match method {
        "entries" => matches!(strip_parens(receiver), Expr::Ident(object)
            if is_unresolved_ident(object, "Object", unresolved_mark)),
        "filter" | "sort" | "slice" | "reverse" => yields_entries(receiver, unresolved_mark),
        _ => false,
    }
}

/// `(receiver, name)` of `receiver.name(…)`.
fn method_call_parts(call: &CallExpr) -> Option<(&Expr, &str)> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(member) = strip_parens(callee) else {
        return None;
    };
    let MemberProp::Ident(name) = &member.prop else {
        return None;
    };
    Some((&member.obj, name.sym.as_ref()))
}

/// `function f(p) { var a = p[0], b = p[1]; … }` → `function f([a, b]) { … }`.
///
/// An array pattern throws for a value that is not iterable (`f(5)`), where
/// the index reads give `undefined`, and reads other values from an iterable
/// that is not an array (`f(new Set([1]))`). Below `aggressive` the parameter
/// must always receive an array (`array_params`), or the reads must hold a
/// lowered element default (`t = p[1]; b = t === void 0 ? d : t`), which
/// compilers write for a pattern and `UnDestructuring` accepts too. A default
/// such as `p = []` shows neither: it applies only when the caller passes
/// nothing.
fn fold_array_index_param_aliases(
    params: &mut [Param],
    body: &mut FunctionBody,
    array_params: &[usize],
    level: RewriteLevel,
    unresolved_mark: Mark,
) {
    loop {
        let Some((param_idx, alias, destructured_pat, default_val, remove_count)) =
            extract_prefix_array_index_aliases(params, body, unresolved_mark)
        else {
            break;
        };
        if level < RewriteLevel::Aggressive
            && !array_params.contains(&param_idx)
            && !has_element_default(&destructured_pat)
        {
            break;
        }
        if destructured_pat_references_uninitialized_param_binding(
            params,
            param_idx,
            &destructured_pat,
        ) || destructured_pat_references_alias(&destructured_pat, &alias)
            || destructured_pat_references_later_decl_name(
                &destructured_pat,
                &body.stmts[remove_count..],
            )
            || stmts_reference_ident(&body.stmts[remove_count..], &alias)
            || params_reference_ident(&*params, &alias)
            || destructured_pat_reuses_other_param_name(&destructured_pat, params, param_idx)
            || !replace_param_alias_pat(
                &mut params[param_idx].pat,
                &alias,
                destructured_pat,
                default_val,
            )
        {
            break;
        }
        body.stmts.drain(0..remove_count);
    }
}

fn fold_destructured_arrow_param_aliases(
    params: &mut [Pat],
    body: &mut FunctionBody,
    unresolved_mark: Mark,
) {
    loop {
        let Some((alias, destructured_pat, default_val)) =
            extract_prefix_destructuring_alias(body, unresolved_mark)
        else {
            break;
        };
        let Some(param_idx) = find_arrow_param_alias_idx(params, &alias) else {
            break;
        };
        if destructured_pat_references_uninitialized_arrow_param_binding(
            params,
            param_idx,
            &destructured_pat,
        ) || destructured_pat_references_alias(&destructured_pat, &alias)
            || destructured_pat_has_minified_alias(&destructured_pat)
            || destructured_pat_references_later_decl_name(&destructured_pat, &body.stmts[1..])
            || stmts_reference_ident(&body.stmts[1..], &alias)
            || params_reference_ident(&*params, &alias)
            || destructured_pat_reuses_other_arrow_param_name(&destructured_pat, params, param_idx)
            || !replace_param_alias_pat(
                &mut params[param_idx],
                &alias,
                destructured_pat,
                default_val,
            )
        {
            break;
        }
        body.stmts.remove(0);
    }
}

fn extract_prefix_destructuring_alias(
    body: &FunctionBody,
    unresolved_mark: Mark,
) -> Option<(Ident, Pat, Option<Box<Expr>>)> {
    extract_destructuring_alias_stmt(body.stmts.first()?, unresolved_mark)
}

fn extract_destructuring_alias_stmt(
    stmt: &Stmt,
    unresolved_mark: Mark,
) -> Option<(Ident, Pat, Option<Box<Expr>>)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let decl = &var.decls[0];
    let destructured_pat = match &decl.name {
        Pat::Object(_) | Pat::Array(_) => decl.name.clone(),
        _ => return None,
    };
    let init = strip_parens(decl.init.as_ref()?);
    if let Expr::Ident(alias) = init {
        return Some((alias.clone(), destructured_pat, None));
    }

    let (alias, default_val) = extract_destructuring_alias_default(init, unresolved_mark)?;
    Some((alias, destructured_pat, Some(default_val)))
}

fn extract_destructuring_alias_default(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<(Ident, Box<Expr>)> {
    let Expr::Cond(cond) = strip_parens(expr) else {
        return None;
    };
    let param_ident = extract_void0_check(cond.test.as_ref(), unresolved_mark)?;
    let Expr::Ident(alias) = strip_parens(cond.alt.as_ref()) else {
        return None;
    };
    if !same_ident(alias, &param_ident) {
        return None;
    }
    let default_val = cond.cons.clone();
    if !is_empty_object_literal(&default_val) && !is_empty_array_literal(&default_val) {
        return None;
    }
    Some((alias.clone(), default_val))
}

fn extract_prefix_object_property_aliases(
    params: &[Param],
    body: &FunctionBody,
    unresolved_mark: Mark,
) -> Option<(usize, Ident, Pat, Option<Box<Expr>>, usize)> {
    for (param_idx, param) in params.iter().enumerate() {
        let alias = param_alias_ident(&param.pat)?;
        let Some((props, default_val, remove_count)) =
            extract_object_property_alias_props(body, &alias, unresolved_mark)
        else {
            continue;
        };
        return Some((
            param_idx,
            alias,
            Pat::Object(ObjectPat {
                span: DUMMY_SP,
                props,
                optional: false,
                type_ann: None,
            }),
            default_val,
            remove_count,
        ));
    }
    None
}

fn has_element_default(pat: &Pat) -> bool {
    matches!(pat, Pat::Array(array)
        if array.elems.iter().flatten().any(|elem| matches!(elem, Pat::Assign(_))))
}

fn extract_prefix_array_index_aliases(
    params: &[Param],
    body: &FunctionBody,
    unresolved_mark: Mark,
) -> Option<(usize, Ident, Pat, Option<Box<Expr>>, usize)> {
    for (param_idx, param) in params.iter().enumerate() {
        let alias = param_alias_ident(&param.pat)?;
        let Some((elems, default_val, remove_count)) =
            extract_array_index_alias_elems(body, &alias, unresolved_mark)
        else {
            continue;
        };
        return Some((
            param_idx,
            alias,
            Pat::Array(ArrayPat {
                span: DUMMY_SP,
                elems,
                optional: false,
                type_ann: None,
            }),
            default_val,
            remove_count,
        ));
    }
    None
}

fn param_alias_ident(param: &Pat) -> Option<Ident> {
    match param {
        Pat::Ident(binding) => Some(binding.id.clone()),
        Pat::Assign(assign) => {
            if let Pat::Ident(binding) = assign.left.as_ref() {
                Some(binding.id.clone())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_array_index_alias_elems(
    body: &FunctionBody,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<(Vec<Option<Pat>>, Option<Box<Expr>>, usize)> {
    let mut accesses = Vec::new();
    let mut stmt_idx = 0;
    let mut default_val = None;

    while let Some(local) = body
        .stmts
        .get(stmt_idx)
        .and_then(extract_uninit_local_ident)
    {
        if stmts_reference_ident(&body.stmts[stmt_idx + 1..], &local.id) {
            break;
        }
        stmt_idx += 1;
    }

    while stmt_idx < body.stmts.len() {
        let Some(index_alias) =
            extract_array_index_alias_stmt(&body.stmts[stmt_idx], alias, unresolved_mark)
        else {
            break;
        };
        if accesses
            .iter()
            .any(|(index, _): &(usize, Pat)| *index == index_alias.index)
        {
            break;
        }
        if default_val.is_none() {
            default_val = index_alias.default_val.clone();
        }

        if let Some(next_stmt) = body.stmts.get(stmt_idx + 1) {
            if let Some((binding, default)) =
                extract_default_from_temp_stmt(next_stmt, &index_alias.local.id, unresolved_mark)
            {
                if stmts_reference_ident(&body.stmts[stmt_idx + 2..], &index_alias.local.id) {
                    break;
                }
                accesses.push((
                    index_alias.index,
                    Pat::Assign(AssignPat {
                        span: DUMMY_SP,
                        left: Box::new(Pat::Ident(binding)),
                        right: default,
                    }),
                ));
                stmt_idx += 2;
                continue;
            }
        }

        accesses.push((index_alias.index, Pat::Ident(index_alias.local)));
        stmt_idx += 1;
    }

    if accesses.is_empty() {
        return None;
    }

    let max_index = accesses.iter().map(|(index, _)| *index).max()?;
    let mut elems = vec![None; max_index + 1];
    for (index, pat) in accesses {
        elems[index] = Some(pat);
    }
    Some((elems, default_val, stmt_idx))
}

struct ArrayIndexAlias {
    index: usize,
    local: BindingIdent,
    default_val: Option<Box<Expr>>,
}

fn extract_array_index_alias_stmt(
    stmt: &Stmt,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<ArrayIndexAlias> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(local) = &declarator.name else {
        return None;
    };
    let Expr::Member(MemberExpr { obj, prop, .. }) = strip_parens(declarator.init.as_ref()?) else {
        return None;
    };
    let default_val = extract_array_index_alias_default(obj.as_ref(), alias, unresolved_mark)?;
    let MemberProp::Computed(computed) = prop else {
        return None;
    };
    let index = extract_num_literal(computed.expr.as_ref())?;
    Some(ArrayIndexAlias {
        index,
        local: local.clone(),
        default_val,
    })
}

fn extract_array_index_alias_default(
    obj: &Expr,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<Option<Box<Expr>>> {
    let obj = strip_parens(obj);
    if matches!(obj, Expr::Ident(obj) if same_param_alias_reference(obj, alias)) {
        return Some(None);
    }

    let (default_alias, default_val) = extract_destructuring_alias_default(obj, unresolved_mark)?;
    if !same_param_alias_reference(&default_alias, alias) || !is_empty_array_literal(&default_val) {
        return None;
    }
    Some(Some(default_val))
}

fn extract_object_property_alias_props(
    body: &FunctionBody,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<(Vec<ObjectPatProp>, Option<Box<Expr>>, usize)> {
    let mut props = Vec::new();
    let mut stmt_idx = 0;
    let mut default_val = None;

    while let Some(local) = body
        .stmts
        .get(stmt_idx)
        .and_then(extract_uninit_local_ident)
    {
        if stmts_reference_ident(&body.stmts[stmt_idx + 1..], &local.id) {
            break;
        }
        stmt_idx += 1;
    }

    while stmt_idx < body.stmts.len() {
        let Some(prop_alias) =
            extract_property_alias_stmt(&body.stmts[stmt_idx], alias, unresolved_mark)
        else {
            break;
        };
        if default_val.is_none() {
            default_val = prop_alias.default_val.clone();
        }

        if let Some(next_stmt) = body.stmts.get(stmt_idx + 1) {
            if let Some((binding, default_val)) =
                extract_default_from_temp_stmt(next_stmt, &prop_alias.local.id, unresolved_mark)
            {
                if stmts_reference_ident(&body.stmts[stmt_idx + 2..], &prop_alias.local.id) {
                    break;
                }
                props.push(object_pat_prop(prop_alias.prop, binding, Some(default_val)));
                stmt_idx += 2;
                continue;
            }
        }

        props.push(object_pat_prop(prop_alias.prop, prop_alias.local, None));
        stmt_idx += 1;
    }

    if props.is_empty() {
        None
    } else {
        Some((props, default_val, stmt_idx))
    }
}

struct PropertyAlias {
    prop: PropName,
    local: BindingIdent,
    default_val: Option<Box<Expr>>,
}

fn extract_property_alias_stmt(
    stmt: &Stmt,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<PropertyAlias> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(local) = &declarator.name else {
        return None;
    };
    let init = strip_parens(declarator.init.as_ref()?);
    let Expr::Member(MemberExpr { obj, prop, .. }) = init else {
        return None;
    };
    let default_val = extract_property_alias_default(obj.as_ref(), alias, unresolved_mark)?;
    let prop = match prop {
        MemberProp::Ident(prop) => PropName::Ident(IdentName::new(prop.sym.clone(), prop.span)),
        MemberProp::Computed(computed)
            if matches!(strip_parens(&computed.expr), Expr::Ident(_)) =>
        {
            PropName::Computed(ComputedPropName {
                span: computed.span,
                expr: computed.expr.clone(),
            })
        }
        _ => return None,
    };
    Some(PropertyAlias {
        prop,
        local: local.clone(),
        default_val,
    })
}

fn extract_property_alias_default(
    obj: &Expr,
    alias: &Ident,
    unresolved_mark: Mark,
) -> Option<Option<Box<Expr>>> {
    let obj = strip_parens(obj);
    if matches!(obj, Expr::Ident(obj) if same_param_alias_reference(obj, alias)) {
        return Some(None);
    }

    let (default_alias, default_val) = extract_destructuring_alias_default(obj, unresolved_mark)?;
    if !same_param_alias_reference(&default_alias, alias) || !is_empty_object_literal(&default_val)
    {
        return None;
    }
    Some(Some(default_val))
}

fn same_param_alias_reference(reference: &Ident, alias: &Ident) -> bool {
    same_ident(reference, alias)
}

fn extract_default_from_temp_stmt(
    stmt: &Stmt,
    temp: &Ident,
    unresolved_mark: Mark,
) -> Option<(BindingIdent, Box<Expr>)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(binding) = &declarator.name else {
        return None;
    };
    let Expr::Cond(cond) = strip_parens(declarator.init.as_ref()?) else {
        return None;
    };
    let checked = extract_void0_check(cond.test.as_ref(), unresolved_mark)?;
    if !same_ident(&checked, temp) || !is_ident_expr(cond.alt.as_ref(), temp) {
        return None;
    }
    Some((binding.clone(), cond.cons.clone()))
}

fn materialize_inline_temp_defaults(body: &mut FunctionBody, unresolved_mark: Mark) {
    let mut stmt_idx = 1;
    while stmt_idx + 1 < body.stmts.len() {
        let Some(temp) = extract_member_alias_local_ident(&body.stmts[stmt_idx - 1]) else {
            stmt_idx += 1;
            continue;
        };
        let Some(local) = extract_uninit_local_ident(&body.stmts[stmt_idx]) else {
            stmt_idx += 1;
            continue;
        };
        let later = &body.stmts[stmt_idx + 1..];
        let Some(default_expr) = find_single_inline_temp_default(later, &temp, unresolved_mark)
        else {
            stmt_idx += 1;
            continue;
        };

        set_single_var_init(&mut body.stmts[stmt_idx], default_expr);
        let mut rewriter = InlineTempDefaultRewriter {
            temp: &temp,
            replacement: &local.id,
            unresolved_mark,
        };
        for stmt in &mut body.stmts[stmt_idx + 1..] {
            stmt.visit_mut_with(&mut rewriter);
        }
        stmt_idx += 1;
    }
}

fn extract_member_alias_local_ident(stmt: &Stmt) -> Option<Ident> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(local) = &declarator.name else {
        return None;
    };
    if !matches!(strip_parens(declarator.init.as_ref()?), Expr::Member(_)) {
        return None;
    }
    Some(local.id.clone())
}

fn extract_uninit_local_ident(stmt: &Stmt) -> Option<BindingIdent> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 || var.decls[0].init.is_some() {
        return None;
    }
    let Pat::Ident(local) = &var.decls[0].name else {
        return None;
    };
    Some(local.clone())
}

fn set_single_var_init(stmt: &mut Stmt, init: Box<Expr>) {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return;
    };
    if let Some(declarator) = var.decls.first_mut() {
        declarator.init = Some(init);
    }
}

fn find_single_inline_temp_default(
    stmts: &[Stmt],
    temp: &Ident,
    unresolved_mark: Mark,
) -> Option<Box<Expr>> {
    let mut finder = InlineTempDefaultFinder {
        temp,
        unresolved_mark,
        matched_expr: None,
        match_count: 0,
        other_temp_refs: 0,
    };
    stmts.visit_with(&mut finder);
    if finder.match_count == 1 && finder.other_temp_refs == 0 {
        finder.matched_expr
    } else {
        None
    }
}

fn extract_temp_default_expr(
    expr: &Expr,
    temp: &Ident,
    unresolved_mark: Mark,
) -> Option<Box<Expr>> {
    let Expr::Cond(cond) = strip_parens(expr) else {
        return None;
    };
    let checked = extract_void0_check(cond.test.as_ref(), unresolved_mark)?;
    if !same_ident(&checked, temp) || !is_ident_expr(cond.alt.as_ref(), temp) {
        return None;
    }
    Some(Box::new(expr.clone()))
}

struct InlineTempDefaultFinder<'a> {
    temp: &'a Ident,
    unresolved_mark: Mark,
    matched_expr: Option<Box<Expr>>,
    match_count: usize,
    other_temp_refs: usize,
}

impl Visit for InlineTempDefaultFinder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let Some(default_expr) = extract_temp_default_expr(expr, self.temp, self.unresolved_mark)
        {
            self.match_count += 1;
            self.matched_expr = Some(default_expr);
            return;
        }
        expr.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if same_ident(ident, self.temp) {
            self.other_temp_refs += 1;
        }
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

struct InlineTempDefaultRewriter<'a> {
    temp: &'a Ident,
    replacement: &'a Ident,
    unresolved_mark: Mark,
}

impl VisitMut for InlineTempDefaultRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if extract_temp_default_expr(expr, self.temp, self.unresolved_mark).is_some() {
            let original_span = expr.span();
            let mut replacement = self.replacement.clone();
            if original_span.lo.0 != 0 {
                replacement.span = original_span;
            }
            *expr = Expr::Ident(replacement);
            return;
        }
        expr.visit_mut_children_with(self);
    }

    fn visit_mut_function(&mut self, _: &mut Function) {}

    fn visit_mut_arrow_expr(&mut self, _: &mut ArrowExpr) {}
}

fn object_pat_prop(
    prop: PropName,
    binding: BindingIdent,
    default_val: Option<Box<Expr>>,
) -> ObjectPatProp {
    let value_pat = if let Some(default_val) = default_val {
        Pat::Assign(AssignPat {
            span: DUMMY_SP,
            left: Box::new(Pat::Ident(binding.clone())),
            right: default_val,
        })
    } else {
        Pat::Ident(binding.clone())
    };

    if matches!(&prop, PropName::Ident(key) if binding.id.sym == key.sym) {
        let value = match value_pat {
            Pat::Assign(assign) => Some(assign.right),
            _ => None,
        };
        ObjectPatProp::Assign(AssignPatProp {
            span: DUMMY_SP,
            key: binding,
            value,
        })
    } else {
        ObjectPatProp::KeyValue(KeyValuePatProp {
            key: prop,
            value: Box::new(value_pat),
        })
    }
}

fn computed_object_param_keys_are_safe(params: &[Param], param_idx: usize, pat: &Pat) -> bool {
    let mut computed_keys = Vec::new();
    if !collect_computed_param_key_ids(pat, &mut computed_keys) {
        return false;
    }
    if computed_keys.is_empty() {
        return true;
    }

    // The original body access runs after every parameter initializer. Keep
    // the destructured alias last so moving its key evaluation into the
    // parameter list cannot move it before a later initializer side effect.
    if param_idx + 1 != params.len() {
        return false;
    }

    let mut earlier_bindings = Vec::new();
    for param in &params[..param_idx] {
        collect_pat_binding_ids(&param.pat, &mut earlier_bindings);
    }
    computed_keys
        .iter()
        .all(|key| earlier_bindings.contains(key))
}

fn collect_computed_param_key_ids(pat: &Pat, out: &mut Vec<BindingId>) -> bool {
    match pat {
        Pat::Assign(assign) => collect_computed_param_key_ids(&assign.left, out),
        Pat::Array(array) => array
            .elems
            .iter()
            .flatten()
            .all(|elem| collect_computed_param_key_ids(elem, out)),
        Pat::Object(object) => object.props.iter().all(|prop| match prop {
            ObjectPatProp::KeyValue(kv) => {
                if let PropName::Computed(computed) = &kv.key {
                    let Expr::Ident(key) = strip_parens(&computed.expr) else {
                        return false;
                    };
                    out.push((key.sym.clone(), key.ctxt));
                }
                collect_computed_param_key_ids(&kv.value, out)
            }
            ObjectPatProp::Assign(_) => true,
            ObjectPatProp::Rest(rest) => collect_computed_param_key_ids(&rest.arg, out),
        }),
        Pat::Rest(rest) => collect_computed_param_key_ids(&rest.arg, out),
        _ => true,
    }
}

fn rename_short_object_property_aliases(
    params: &[Param],
    param_idx: usize,
    pat: &mut Pat,
    later_stmts: &[Stmt],
) -> Vec<BindingRename> {
    let mut pattern_expression_names = Vec::new();
    collect_all_pat_expr_emitted_names(pat, &mut pattern_expression_names);

    let Pat::Object(object) = pat else {
        return Vec::new();
    };

    let mut renames = Vec::new();
    let mut reserved_names = Vec::new();
    for (idx, param) in params.iter().enumerate() {
        if idx != param_idx {
            collect_pat_bound_emitted_names(&param.pat, &mut reserved_names);
        }
    }

    for prop in &mut object.props {
        let Some((old, new, replacement)) = rename_short_object_property_alias_prop(
            prop,
            later_stmts,
            &reserved_names,
            &pattern_expression_names,
        ) else {
            continue;
        };
        *prop = replacement;
        reserved_names.push(new.clone());
        renames.push(BindingRename { old, new });
    }

    renames
}

fn rename_short_object_property_alias_prop(
    prop: &mut ObjectPatProp,
    later_stmts: &[Stmt],
    reserved_names: &[Atom],
    pattern_expression_names: &[Atom],
) -> Option<(BindingId, Atom, ObjectPatProp)> {
    let ObjectPatProp::KeyValue(kv) = prop else {
        return None;
    };
    let PropName::Ident(key) = &kv.key else {
        return None;
    };
    let key_sym = key.sym.clone();
    let binding = key_value_pat_binding_mut(kv)?;
    if !is_short_alias_for_key(&key_sym, &binding.id.sym)
        || !is_preferred_short_alias_target(&key_sym)
        || is_reserved_binding_name(key_sym.as_ref())
        || reserved_names.iter().any(|name| name == &key_sym)
        // Renaming this binding would capture a same-name reference in a
        // computed key or default expression anywhere in the pattern.
        || pattern_expression_names.iter().any(|name| name == &key_sym)
        || stmts_contain_emitted_ident_name(later_stmts, &key_sym)
        || binding_used_as_named_object_value(later_stmts, &binding.id)
    {
        return None;
    }

    let old = (binding.id.sym.clone(), binding.id.ctxt);
    binding.id.sym = key_sym.clone();
    let replacement = ObjectPatProp::Assign(AssignPatProp {
        span: DUMMY_SP,
        key: binding.clone(),
        value: key_value_pat_default(kv),
    });
    Some((old, key_sym, replacement))
}

fn key_value_pat_binding_mut(kv: &mut KeyValuePatProp) -> Option<&mut BindingIdent> {
    match kv.value.as_mut() {
        Pat::Ident(binding) => Some(binding),
        Pat::Assign(assign) => match assign.left.as_mut() {
            Pat::Ident(binding) => Some(binding),
            _ => None,
        },
        _ => None,
    }
}

fn key_value_pat_default(kv: &KeyValuePatProp) -> Option<Box<Expr>> {
    match kv.value.as_ref() {
        Pat::Assign(assign) => Some(assign.right.clone()),
        _ => None,
    }
}

fn find_param_alias_idx(params: &[Param], alias: &Ident) -> Option<usize> {
    params
        .iter()
        .position(|param| param_pat_matches_alias(&param.pat, alias))
}

fn find_arrow_param_alias_idx(params: &[Pat], alias: &Ident) -> Option<usize> {
    params
        .iter()
        .position(|param| param_pat_matches_alias(param, alias))
}

fn param_pat_matches_alias(param: &Pat, alias: &Ident) -> bool {
    match param {
        Pat::Ident(binding) => same_ident(&binding.id, alias),
        Pat::Assign(assign) => {
            matches!(assign.left.as_ref(), Pat::Ident(binding) if same_ident(&binding.id, alias))
        }
        _ => false,
    }
}

fn replace_param_alias_pat(
    param: &mut Pat,
    alias: &Ident,
    destructured_pat: Pat,
    default_val: Option<Box<Expr>>,
) -> bool {
    let effective_default = default_val.as_deref().or_else(|| match param {
        Pat::Assign(assign) => Some(assign.right.as_ref()),
        _ => None,
    });
    if effective_default.is_some_and(|default| {
        destructured_pat_binding_would_capture_default(&destructured_pat, default)
    }) {
        return false;
    }

    match param {
        Pat::Ident(binding) if same_ident(&binding.id, alias) => {
            *param = if let Some(default_val) = default_val {
                Pat::Assign(AssignPat {
                    span: DUMMY_SP,
                    left: Box::new(destructured_pat),
                    right: default_val,
                })
            } else {
                destructured_pat
            };
            true
        }
        Pat::Assign(assign)
            if default_val.is_none()
                && matches!(assign.left.as_ref(), Pat::Ident(binding) if same_ident(&binding.id, alias)) =>
        {
            *assign.left = destructured_pat;
            true
        }
        _ => false,
    }
}

fn destructured_pat_reuses_other_param_name(
    destructured_pat: &Pat,
    params: &[Param],
    param_idx: usize,
) -> bool {
    let mut destructured_bindings = Vec::new();
    collect_pat_bound_emitted_names(destructured_pat, &mut destructured_bindings);
    params.iter().enumerate().any(|(idx, param)| {
        idx != param_idx && pat_binds_any_emitted_name(&param.pat, &destructured_bindings)
    })
}

fn destructured_pat_reuses_other_arrow_param_name(
    destructured_pat: &Pat,
    params: &[Pat],
    param_idx: usize,
) -> bool {
    let mut destructured_bindings = Vec::new();
    collect_pat_bound_emitted_names(destructured_pat, &mut destructured_bindings);
    params.iter().enumerate().any(|(idx, param)| {
        idx != param_idx && pat_binds_any_emitted_name(param, &destructured_bindings)
    })
}

fn pat_binds_any_emitted_name(pat: &Pat, names: &[Atom]) -> bool {
    let mut existing = Vec::new();
    collect_pat_bound_emitted_names(pat, &mut existing);
    existing.iter().any(|name| names.iter().any(|n| n == name))
}

// These collision checks intentionally use emitted names, not SyntaxContext.
// Moving a destructuring declaration into the parameter list changes where names
// are declared, so two distinct bindings with the same printed name can become an
// invalid or meaningfully different parameter list after the rewrite.
fn collect_pat_bound_emitted_names(pat: &Pat, out: &mut Vec<Atom>) {
    match pat {
        Pat::Ident(binding) => out.push(binding.id.sym.clone()),
        Pat::Assign(assign) => collect_pat_bound_emitted_names(&assign.left, out),
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                collect_pat_bound_emitted_names(elem, out);
            }
        }
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => collect_pat_bound_emitted_names(&kv.value, out),
                    ObjectPatProp::Assign(assign) => out.push(assign.key.id.sym.clone()),
                    ObjectPatProp::Rest(rest) => collect_pat_bound_emitted_names(&rest.arg, out),
                }
            }
        }
        Pat::Rest(rest) => collect_pat_bound_emitted_names(&rest.arg, out),
        _ => {}
    }
}

fn destructured_pat_binding_would_capture_default(pat: &Pat, default: &Expr) -> bool {
    let mut bound_names = Vec::new();
    collect_pat_bound_emitted_names(pat, &mut bound_names);
    if bound_names.is_empty() {
        return false;
    }

    // The declaration currently lives in the function body, which is outside
    // the parameter-default environment. Moving it into the parameter pattern
    // would make any same-name reference in that default resolve to the new
    // parameter binding. SyntaxContext cannot protect the emitted JavaScript
    // after the declaration changes scope, so compare printed names here.
    let mut default_names = Vec::new();
    collect_all_expr_emitted_names(default, &mut default_names);
    bound_names
        .iter()
        .any(|binding| default_names.iter().any(|name| name == binding))
}

fn destructured_pat_references_alias(pat: &Pat, alias: &Ident) -> bool {
    match pat {
        Pat::Assign(assign) => {
            expr_references_ident(&assign.right, alias)
                || destructured_pat_references_alias(&assign.left, alias)
        }
        Pat::Array(array) => array
            .elems
            .iter()
            .flatten()
            .any(|elem| destructured_pat_references_alias(elem, alias)),
        Pat::Object(object) => object.props.iter().any(|prop| match prop {
            ObjectPatProp::KeyValue(kv) => {
                prop_name_references_ident(&kv.key, alias)
                    || destructured_pat_references_alias(&kv.value, alias)
            }
            ObjectPatProp::Assign(assign) => assign
                .value
                .as_ref()
                .is_some_and(|value| expr_references_ident(value, alias)),
            ObjectPatProp::Rest(rest) => destructured_pat_references_alias(&rest.arg, alias),
        }),
        Pat::Rest(rest) => destructured_pat_references_alias(&rest.arg, alias),
        _ => false,
    }
}

fn destructured_pat_references_uninitialized_param_binding(
    params: &[Param],
    param_idx: usize,
    pat: &Pat,
) -> bool {
    let mut uninitialized = current_or_later_param_bindings(params, param_idx);
    collect_pat_binding_ids(pat, &mut uninitialized);
    destructured_pat_expr_references_uninitialized_binding(pat, &mut uninitialized)
}

fn destructured_pat_references_uninitialized_arrow_param_binding(
    params: &[Pat],
    param_idx: usize,
    pat: &Pat,
) -> bool {
    let mut uninitialized = current_or_later_arrow_param_bindings(params, param_idx);
    collect_pat_binding_ids(pat, &mut uninitialized);
    destructured_pat_expr_references_uninitialized_binding(pat, &mut uninitialized)
}

/// Check pattern expressions in their runtime evaluation order. A binding is
/// unavailable until its own binding element has finished evaluating, while
/// bindings initialized by earlier elements may be used by later defaults.
fn destructured_pat_expr_references_uninitialized_binding(
    pat: &Pat,
    uninitialized: &mut Vec<BindingId>,
) -> bool {
    match pat {
        Pat::Assign(assign) => {
            expr_references_any_binding(&assign.right, uninitialized)
                || destructured_pat_expr_references_uninitialized_binding(
                    &assign.left,
                    uninitialized,
                )
        }
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                if destructured_pat_expr_references_uninitialized_binding(elem, uninitialized) {
                    return true;
                }
            }
            false
        }
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => {
                        if matches!(
                            &kv.key,
                            PropName::Computed(computed)
                                if expr_references_any_binding(&computed.expr, uninitialized)
                        ) || destructured_pat_expr_references_uninitialized_binding(
                            &kv.value,
                            uninitialized,
                        ) {
                            return true;
                        }
                    }
                    ObjectPatProp::Assign(assign) => {
                        if assign
                            .value
                            .as_ref()
                            .is_some_and(|value| expr_references_any_binding(value, uninitialized))
                        {
                            return true;
                        }
                        mark_pattern_binding_initialized(&assign.key.id, uninitialized);
                    }
                    ObjectPatProp::Rest(rest) => {
                        if destructured_pat_expr_references_uninitialized_binding(
                            &rest.arg,
                            uninitialized,
                        ) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        Pat::Rest(rest) => {
            destructured_pat_expr_references_uninitialized_binding(&rest.arg, uninitialized)
        }
        Pat::Ident(binding) => {
            mark_pattern_binding_initialized(&binding.id, uninitialized);
            false
        }
        Pat::Expr(expr) => expr_references_any_binding(expr, uninitialized),
        _ => false,
    }
}

fn mark_pattern_binding_initialized(binding: &Ident, uninitialized: &mut Vec<BindingId>) {
    uninitialized.retain(|(sym, ctxt)| *sym != binding.sym || *ctxt != binding.ctxt);
}

fn destructured_pat_has_minified_alias(pat: &Pat) -> bool {
    match pat {
        Pat::Assign(assign) => destructured_pat_has_minified_alias(&assign.left),
        Pat::Array(array) => array
            .elems
            .iter()
            .flatten()
            .any(destructured_pat_has_minified_alias),
        Pat::Object(object) => object.props.iter().any(|prop| match prop {
            ObjectPatProp::KeyValue(kv) => {
                key_value_pat_has_minified_alias(kv)
                    || destructured_pat_has_minified_alias(&kv.value)
            }
            ObjectPatProp::Assign(_) => false,
            ObjectPatProp::Rest(rest) => destructured_pat_has_minified_alias(&rest.arg),
        }),
        Pat::Rest(rest) => destructured_pat_has_minified_alias(&rest.arg),
        _ => false,
    }
}

fn key_value_pat_has_minified_alias(kv: &swc_core::ecma::ast::KeyValuePatProp) -> bool {
    let PropName::Ident(key) = &kv.key else {
        return false;
    };
    match kv.value.as_ref() {
        Pat::Ident(binding) => is_short_alias_for_key(&key.sym, &binding.id.sym),
        Pat::Assign(assign) => {
            matches!(assign.left.as_ref(), Pat::Ident(binding) if is_short_alias_for_key(&key.sym, &binding.id.sym))
        }
        _ => false,
    }
}

fn is_short_alias_for_key(key: &Atom, alias: &Atom) -> bool {
    key != alias && is_likely_generated_alias(alias)
}

fn is_preferred_short_alias_target(key: &Atom) -> bool {
    matches!(key.as_ref(), "type" | "kind" | "name" | "key")
}

fn stmts_contain_emitted_ident_name(stmts: &[Stmt], name: &Atom) -> bool {
    let mut finder = EmittedIdentNameFinder2 { name, found: false };
    stmts.visit_with(&mut finder);
    finder.found
}

struct EmittedIdentNameFinder2<'a> {
    name: &'a Atom,
    found: bool,
}

impl Visit for EmittedIdentNameFinder2<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == *self.name {
            self.found = true;
        }
    }

    fn visit_prop_name(&mut self, prop: &PropName) {
        if let PropName::Computed(computed) = prop {
            computed.visit_with(self);
        }
    }

    fn visit_member_prop(&mut self, prop: &MemberProp) {
        if let MemberProp::Computed(computed) = prop {
            computed.visit_children_with(self);
        }
    }
}

fn binding_used_as_named_object_value(stmts: &[Stmt], binding: &Ident) -> bool {
    let mut finder = NamedObjectValueFinder {
        binding,
        found: false,
    };
    stmts.visit_with(&mut finder);
    finder.found
}

struct NamedObjectValueFinder<'a> {
    binding: &'a Ident,
    found: bool,
}

impl Visit for NamedObjectValueFinder<'_> {
    fn visit_prop(&mut self, prop: &Prop) {
        if let Prop::KeyValue(key_value) = prop {
            if let (PropName::Ident(key), Expr::Ident(value)) =
                (&key_value.key, key_value.value.as_ref())
            {
                if key.sym != self.binding.sym
                    && key.sym.len() > 2
                    && same_ident(value, self.binding)
                {
                    self.found = true;
                    return;
                }
            }
        }
        prop.visit_children_with(self);
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

fn destructured_pat_references_later_decl_name(pat: &Pat, later_stmts: &[Stmt]) -> bool {
    let mut referenced = Vec::new();
    collect_pat_expr_reference_emitted_names(pat, &mut referenced);
    if referenced.is_empty() {
        return false;
    }

    let mut later_bindings = Vec::new();
    collect_direct_decl_emitted_names(later_stmts, &mut later_bindings);
    referenced
        .iter()
        .any(|name| later_bindings.iter().any(|binding| binding == name))
}

// This is also an emitted-name check: moving pattern defaults into parameter
// scope can make a default expression resolve before a later body declaration.
fn collect_pat_expr_reference_emitted_names(pat: &Pat, out: &mut Vec<Atom>) {
    match pat {
        Pat::Assign(assign) => {
            collect_expr_reference_emitted_names(&assign.right, out);
            collect_pat_expr_reference_emitted_names(&assign.left, out);
        }
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                collect_pat_expr_reference_emitted_names(elem, out);
            }
        }
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => {
                        collect_prop_name_reference_emitted_names(&kv.key, out);
                        collect_pat_expr_reference_emitted_names(&kv.value, out);
                    }
                    ObjectPatProp::Assign(assign) => {
                        if let Some(value) = &assign.value {
                            collect_expr_reference_emitted_names(value, out);
                        }
                    }
                    ObjectPatProp::Rest(rest) => {
                        collect_pat_expr_reference_emitted_names(&rest.arg, out)
                    }
                }
            }
        }
        Pat::Rest(rest) => collect_pat_expr_reference_emitted_names(&rest.arg, out),
        _ => {}
    }
}

fn collect_prop_name_reference_emitted_names(prop: &PropName, out: &mut Vec<Atom>) {
    if let PropName::Computed(computed) = prop {
        collect_expr_reference_emitted_names(&computed.expr, out);
    }
}

fn collect_expr_reference_emitted_names(expr: &Expr, out: &mut Vec<Atom>) {
    let mut visitor = EmittedIdentNameCollector { names: out };
    expr.visit_with(&mut visitor);
}

// This deliberately includes nested function and arrow bodies. A short alias
// rename creates a new parameter binding whose scope also contains closures
// created by a parameter default, so a same-name free reference there could be
// captured. Counting locally bound names is conservative but safe for this
// readability-only rename.
fn collect_all_pat_expr_emitted_names(pat: &Pat, out: &mut Vec<Atom>) {
    match pat {
        Pat::Assign(assign) => {
            collect_all_expr_emitted_names(&assign.right, out);
            collect_all_pat_expr_emitted_names(&assign.left, out);
        }
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                collect_all_pat_expr_emitted_names(elem, out);
            }
        }
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => {
                        if let PropName::Computed(computed) = &kv.key {
                            collect_all_expr_emitted_names(&computed.expr, out);
                        }
                        collect_all_pat_expr_emitted_names(&kv.value, out);
                    }
                    ObjectPatProp::Assign(assign) => {
                        if let Some(value) = &assign.value {
                            collect_all_expr_emitted_names(value, out);
                        }
                    }
                    ObjectPatProp::Rest(rest) => collect_all_pat_expr_emitted_names(&rest.arg, out),
                }
            }
        }
        Pat::Rest(rest) => collect_all_pat_expr_emitted_names(&rest.arg, out),
        Pat::Expr(expr) => collect_all_expr_emitted_names(expr, out),
        Pat::Ident(_) | Pat::Invalid(_) => {}
    }
}

fn collect_all_expr_emitted_names(expr: &Expr, out: &mut Vec<Atom>) {
    let mut visitor = AllEmittedIdentNameCollector { names: out };
    expr.visit_with(&mut visitor);
}

fn collect_direct_decl_emitted_names(stmts: &[Stmt], out: &mut Vec<Atom>) {
    for stmt in stmts {
        let Stmt::Decl(decl) = stmt else {
            continue;
        };
        match decl {
            Decl::Var(var) => {
                for declarator in &var.decls {
                    collect_pat_bound_emitted_names(&declarator.name, out);
                }
            }
            Decl::Fn(fn_decl) => out.push(fn_decl.ident.sym.clone()),
            Decl::Class(class_decl) => out.push(class_decl.ident.sym.clone()),
            _ => {}
        }
    }
}

struct EmittedIdentNameCollector<'a> {
    names: &'a mut Vec<Atom>,
}

impl Visit for EmittedIdentNameCollector<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        self.names.push(ident.sym.clone());
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
}

struct AllEmittedIdentNameCollector<'a> {
    names: &'a mut Vec<Atom>,
}

impl Visit for AllEmittedIdentNameCollector<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        self.names.push(ident.sym.clone());
    }
}

fn prop_name_references_ident(prop: &PropName, alias: &Ident) -> bool {
    matches!(prop, PropName::Computed(computed) if expr_references_ident(&computed.expr, alias))
}

fn stmts_reference_ident(stmts: &[Stmt], alias: &Ident) -> bool {
    let mut visitor = IdentReferenceFinder {
        alias,
        found: false,
    };
    stmts.visit_with(&mut visitor);
    visitor.found
}

/// Whether a parameter default or computed pattern key reads `alias`.
/// Defaults evaluate in the parameter scope, so a body declaration can never
/// stand in for a parameter they read; binding positions are not reads.
fn params_reference_ident<P>(params: &P, alias: &Ident) -> bool
where
    P: ?Sized,
    for<'a> P: VisitWith<ParamValueReferenceFinder<'a>>,
{
    let mut visitor = ParamValueReferenceFinder {
        alias,
        found: false,
    };
    params.visit_with(&mut visitor);
    visitor.found
}

struct ParamValueReferenceFinder<'a> {
    alias: &'a Ident,
    found: bool,
}

impl Visit for ParamValueReferenceFinder<'_> {
    fn visit_binding_ident(&mut self, _: &BindingIdent) {}

    fn visit_ident(&mut self, ident: &Ident) {
        if same_ident(ident, self.alias) {
            self.found = true;
        }
    }
}

fn expr_references_ident(expr: &Expr, alias: &Ident) -> bool {
    let mut visitor = IdentReferenceFinder {
        alias,
        found: false,
    };
    expr.visit_with(&mut visitor);
    visitor.found
}

struct IdentReferenceFinder<'a> {
    alias: &'a Ident,
    found: bool,
}

impl Visit for IdentReferenceFinder<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if same_ident(ident, self.alias) {
            self.found = true;
        }
    }
}

// ============================================================
// Pattern B: arguments-based default params
// ============================================================

/// Pattern B and the inline form turn `arguments` reads back into parameters.
///
/// Each read moves to the start of the call, so it may move only when that
/// is unobservable. That is decided from what ran before the read
/// (`RunBefore`), never by proving that arbitrary code commutes: a default
/// that already ran first may be anything, and one that ran later must be
/// pure and read only parameters that nothing before it wrote.
///
/// In sloppy functions the rewrite also changes which `arguments` slots are
/// mapped to parameters: a default makes the list non-simple, which unmaps
/// every slot, and a plain alias parameter maps a slot that was not mapped
/// before. The change shows only through a write on one side: a changed
/// slot's parameter is written, or `arguments` is written, escapes, or meets
/// a direct `eval`. When that can happen and the rest of the function can see
/// a changed slot, both rewrites are undone. Strict functions never map
/// `arguments`.
fn recover_arguments_params(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
    strict: bool,
    body_bindings: &[BindingId],
) {
    if !mentions_arguments(body) {
        return;
    }
    if strict {
        process_pattern_b_params(params, body, level, unresolved_mark, body_bindings);
        rewrite_inline_arguments_defaults(params, body, level, unresolved_mark, body_bindings);
        return;
    }

    let original_mapped = mapped_param_count(params);
    let original = (params.clone(), body.clone());

    process_pattern_b_params(params, body, level, unresolved_mark, body_bindings);
    rewrite_inline_arguments_defaults(params, body, level, unresolved_mark, body_bindings);

    let mapped = mapped_param_count(params);
    let changed = original_mapped.min(mapped)..original_mapped.max(mapped);
    if changed.is_empty()
        || !mapping_change_can_show(params, body, &changed, level, unresolved_mark)
    {
        return;
    }
    // Babel's and TypeScript's rest copy loop reads `arguments[i]` from the
    // first slot past the parameter list, which is past every changed slot,
    // so the loop cannot see the mapping change.
    let rest_copy = find_rest_array_copy_proof(body, params.len(), unresolved_mark)
        .map_or(0..0, |proof| proof.start_stmt..proof.ready_stmt);
    if function_observes_mapping_of_slots(body, changed, rest_copy, unresolved_mark) {
        (*params, *body) = original;
    }
}

/// Mapping ties a parameter to its `arguments` slot, so it only shows when
/// one of them is written: the body may write a parameter in `changed`, uses
/// `arguments` other than through `.length` and literal-index reads (which
/// covers writes and escapes), or has a direct `eval`, even in a nested
/// function.
fn mapping_change_can_show(
    params: &[Param],
    body: &FunctionBody,
    changed: &Range<usize>,
    level: RewriteLevel,
    unresolved_mark: Mark,
) -> bool {
    let mut changed_params = Vec::new();
    for param in &params[changed.clone()] {
        collect_pat_binding_ids(&param.pat, &mut changed_params);
    }
    body.stmts.iter().any(|stmt| {
        !stmt_reads_arguments_only(stmt, level, unresolved_mark)
            || stmt_has_direct_eval(stmt, unresolved_mark)
            || {
                let written = stmt_written_bindings(stmt, false);
                changed_params
                    .iter()
                    .any(|binding| written.contains(binding))
            }
    })
}

/// What ran in the body before a matched `arguments` read.
#[derive(Clone)]
struct RunBefore {
    /// Only empty statements, string expression statements, function
    /// declarations, and declarations with constant initializers
    /// (`var self = this, args = arguments;`): no code ran at all.
    runs_nothing: bool,
    /// Every statement is inert (`stmt_is_inert`): it may read values, but it
    /// calls nothing and writes only the bindings it declares.
    inert: bool,
    /// `arguments` was only read through `.length` and literal indexes, and
    /// there was no direct `eval`.
    reads_arguments_only: bool,
    /// The function's parameters that these statements may write.
    written_params: Vec<BindingId>,
}

impl RunBefore {
    fn nothing() -> Self {
        Self {
            runs_nothing: true,
            inert: true,
            reads_arguments_only: true,
            written_params: Vec::new(),
        }
    }

    fn add(
        &mut self,
        stmt: &Stmt,
        param_bindings: &[BindingId],
        level: RewriteLevel,
        unresolved_mark: Mark,
    ) {
        self.runs_nothing = self.runs_nothing && stmt_runs_nothing(stmt, unresolved_mark);
        self.inert = self.inert && stmt_is_inert(stmt, level, unresolved_mark);
        self.reads_arguments_only =
            self.reads_arguments_only && stmt_reads_arguments_only(stmt, level, unresolved_mark);
        let eval = stmt_has_direct_eval(stmt, unresolved_mark);
        self.reads_arguments_only = self.reads_arguments_only && !eval;
        let written = stmt_written_bindings(stmt, false);
        for binding in param_bindings {
            if (eval || written.contains(binding)) && !self.written_params.contains(binding) {
                self.written_params.push(binding.clone());
            }
        }
    }

    /// Whether `arguments` still holds the call's values: nothing before
    /// could reach it (inert statements call nothing; an alias they create
    /// stays unused until later), or nothing before used it except to read.
    fn arguments_unchanged(&self) -> bool {
        self.inert || self.reads_arguments_only
    }

    /// Whether a parameter may hold another value than the call passed. A
    /// hoisted function declaration that mentions it only matters when
    /// something before could have called it.
    fn may_have_written(
        &self,
        binding: &BindingId,
        hoisted_fn_mentions: &HoistedFnDeclMentions,
    ) -> bool {
        self.written_params.contains(binding)
            || (!self.inert && hoisted_fn_mentions.mentions(binding))
    }
}

/// Whether a matched `arguments` default can become a parameter default,
/// given what ran before it. Parameter defaults run before the body, in
/// parameter order, so either:
/// - the default already ran first: it is the first read its statement
///   evaluates (`leading` says what the statement evaluated before it),
///   nothing before it ran any code (or, for a pure default, nothing but
///   inert statements and pure reads), and no later parameter has a default
///   that would now run after it instead of before; or
/// - running it earlier gives the same value: it is pure and reads only
///   parameters that nothing before it wrote.
///
/// Either way `arguments` must still hold the call's values where it sat.
#[allow(clippy::too_many_arguments)]
fn arguments_default_can_move(
    default_val: &Expr,
    param_idx: usize,
    leading: Option<EvaluatedBefore>,
    before: &RunBefore,
    params: &[Param],
    param_bindings: &[BindingId],
    hoisted_fn_mentions: &HoistedFnDeclMentions,
    level: RewriteLevel,
    unresolved_mark: Mark,
) -> bool {
    if !before.arguments_unchanged() || expr_awaits_or_yields(default_val) {
        return false;
    }
    let dependencies = default_dependencies(default_val, unresolved_mark);
    if dependencies.bindings.iter().any(|dependency| {
        param_bindings.contains(dependency)
            && before.may_have_written(dependency, hoisted_fn_mentions)
    }) {
        return false;
    }
    let pure = is_pure_default_expr(default_val, level, unresolved_mark);
    let reads_only_params = !dependencies.needs_inert_prefix
        && dependencies
            .bindings
            .iter()
            .all(|dependency| param_bindings.contains(dependency));
    if pure && reads_only_params {
        return true;
    }
    let Some(evaluated_before) = leading else {
        return false;
    };
    later_params_are_plain(params, param_idx, unresolved_mark)
        && if pure {
            before.inert
        } else {
            before.runs_nothing && evaluated_before == EvaluatedBefore::Nothing
        }
}

/// Whether `stmt` calls `eval` directly anywhere, nested functions included:
/// the evaluated code may write any binding it can see, `arguments` too.
fn stmt_has_direct_eval(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }

    impl Visit for Finder {
        fn visit_call_expr(&mut self, call: &swc_core::ecma::ast::CallExpr) {
            if let Callee::Expr(callee) = &call.callee {
                if matches!(callee.as_ref(), Expr::Ident(ident)
                    if ident.sym.as_ref() == "eval" && ident.ctxt.outer() == self.unresolved_mark)
                {
                    self.found = true;
                }
            }
            call.visit_children_with(self);
        }
    }

    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    stmt.visit_with(&mut finder);
    finder.found
}

/// Whether `expr` awaits or yields for its own function. A parameter default
/// may do neither, so such a default stays in the body.
fn expr_awaits_or_yields(expr: &Expr) -> bool {
    struct Finder {
        found: bool,
    }

    impl Visit for Finder {
        fn visit_await_expr(&mut self, _: &swc_core::ecma::ast::AwaitExpr) {
            self.found = true;
        }

        fn visit_yield_expr(&mut self, _: &swc_core::ecma::ast::YieldExpr) {
            self.found = true;
        }

        fn visit_function(&mut self, _: &Function) {}
        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
        fn visit_class(&mut self, _: &Class) {}
    }

    let mut finder = Finder { found: false };
    expr.visit_with(&mut finder);
    finder.found
}

/// Whether every parameter after `idx` is a plain identifier or has a
/// constant default: none of them runs code that the default placed at `idx`
/// would now run before.
fn later_params_are_plain(params: &[Param], idx: usize, unresolved_mark: Mark) -> bool {
    params.iter().skip(idx + 1).all(|param| match &param.pat {
        Pat::Ident(_) => true,
        // A constant default reads nothing, so its order does not matter.
        Pat::Assign(assign) => {
            matches!(assign.left.as_ref(), Pat::Ident(_))
                && is_constant_value(&assign.right, unresolved_mark)
        }
        _ => false,
    })
}

/// A number literal or `arguments.length`: a comparison between two of them
/// runs no conversion code.
fn is_number_operand(expr: &Expr, unresolved_mark: Mark) -> bool {
    match strip_parens(expr) {
        Expr::Lit(Lit::Num(_)) => true,
        expr => is_arguments_length(expr, unresolved_mark),
    }
}

/// A statement that runs no code: an empty statement, a string expression
/// statement (a directive), a function declaration, or a variable
/// declaration whose initializers are constants.
fn stmt_runs_nothing(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    match stmt {
        Stmt::Empty(_) | Stmt::Decl(Decl::Fn(_)) => true,
        Stmt::Expr(expr_stmt) => matches!(expr_stmt.expr.as_ref(), Expr::Lit(Lit::Str(_))),
        Stmt::Decl(Decl::Var(var)) => var.decls.iter().all(|decl| {
            matches!(decl.name, Pat::Ident(_))
                && decl
                    .init
                    .as_deref()
                    .is_none_or(|init| is_constant_value(init, unresolved_mark))
        }),
        _ => false,
    }
}

/// A value whose evaluation runs no code and reads nothing that code could
/// change: literals, function values, `this`, `arguments`, `undefined`.
fn is_constant_value(expr: &Expr, unresolved_mark: Mark) -> bool {
    match strip_parens(expr) {
        Expr::Lit(_) | Expr::This(_) | Expr::Fn(_) | Expr::Arrow(_) => true,
        Expr::Ident(ident) => {
            is_arguments_ident(ident, unresolved_mark) || is_undefined_ident(ident, unresolved_mark)
        }
        Expr::Unary(unary) => {
            unary.op == UnaryOp::Void && matches!(strip_parens(&unary.arg), Expr::Lit(_))
        }
        _ => false,
    }
}

/// True when `stmt` uses `arguments` (its own activation's: nested arrows
/// count, nested functions do not) only to read it, and makes no direct
/// `eval` call. Such a statement cannot change what `arguments[N]` holds.
/// Reads are `.length`, literal indexes, a spread (`...arguments`), and a
/// copy through the intrinsic `slice` (`Array.prototype.slice.call(arguments,
/// k)` or `[].slice.call(arguments)`), all under the execution environment
/// baseline. At `standard+`, `fn.apply(x, arguments)` is a read too
/// (`intrinsic_function_call`): the intrinsic `apply` passes a copy, while a
/// callable object with its own `apply` method would receive the object.
fn stmt_reads_arguments_only(stmt: &Stmt, level: RewriteLevel, unresolved_mark: Mark) -> bool {
    struct Checker {
        level: RewriteLevel,
        unresolved_mark: Mark,
        ok: bool,
    }

    impl Checker {
        fn is_arguments(&self, expr: &Expr) -> bool {
            matches!(strip_parens(expr), Expr::Ident(ident)
                if is_arguments_ident(ident, self.unresolved_mark))
        }

        /// The index of a call argument that hands `arguments` to a reader:
        /// the receiver of an intrinsic `slice` copy, or the list of `apply`.
        fn reading_arguments_arg(&self, call: &swc_core::ecma::ast::CallExpr) -> Option<usize> {
            let Callee::Expr(callee) = &call.callee else {
                return None;
            };
            let Expr::Member(member) = strip_parens(callee) else {
                return None;
            };
            let MemberProp::Ident(method) = &member.prop else {
                return None;
            };
            let idx = match method.sym.as_ref() {
                "call" if self.is_intrinsic_slice(&member.obj) => 0,
                "apply" if self.level >= RewriteLevel::Standard => 1,
                _ => return None,
            };
            let arg = call.args.get(idx)?;
            (arg.spread.is_none() && self.is_arguments(&arg.expr)).then_some(idx)
        }

        /// `Array.prototype.slice` (with the global `Array`) or `[].slice`.
        fn is_intrinsic_slice(&self, expr: &Expr) -> bool {
            let Expr::Member(member) = strip_parens(expr) else {
                return false;
            };
            if !matches!(&member.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == "slice") {
                return false;
            }
            match strip_parens(&member.obj) {
                Expr::Array(array) => array.elems.is_empty(),
                Expr::Member(proto) => {
                    matches!(&proto.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == "prototype")
                        && matches!(proto.obj.as_ref(), Expr::Ident(array)
                            if array.sym.as_ref() == "Array"
                                && array.ctxt.outer() == self.unresolved_mark)
                }
                _ => false,
            }
        }

        fn is_arguments_member(&self, expr: &Expr) -> bool {
            matches!(strip_parens(expr), Expr::Member(member)
                if matches!(member.obj.as_ref(), Expr::Ident(obj)
                    if is_arguments_ident(obj, self.unresolved_mark)))
        }
    }

    impl Visit for Checker {
        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if let Expr::Ident(obj) = member.obj.as_ref() {
                if is_arguments_ident(obj, self.unresolved_mark) {
                    let read = match &member.prop {
                        MemberProp::Ident(prop) => prop.sym.as_ref() == "length",
                        MemberProp::Computed(computed) => {
                            extract_num_literal(&computed.expr).is_some()
                        }
                        MemberProp::PrivateName(_) => false,
                    };
                    if !read {
                        self.ok = false;
                    }
                    return;
                }
            }
            member.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            if is_arguments_ident(ident, self.unresolved_mark) {
                self.ok = false;
            }
        }

        fn visit_assign_expr(&mut self, assign: &AssignExpr) {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(member)) = &assign.left {
                if matches!(member.obj.as_ref(), Expr::Ident(obj)
                    if is_arguments_ident(obj, self.unresolved_mark))
                {
                    self.ok = false;
                }
            }
            assign.visit_children_with(self);
        }

        fn visit_update_expr(&mut self, update: &UpdateExpr) {
            if self.is_arguments_member(&update.arg) {
                self.ok = false;
            }
            update.visit_children_with(self);
        }

        fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
            if unary.op == UnaryOp::Delete && self.is_arguments_member(&unary.arg) {
                self.ok = false;
            }
            unary.visit_children_with(self);
        }

        fn visit_pat(&mut self, pat: &Pat) {
            if let Pat::Expr(expr) = pat {
                if self.is_arguments_member(expr) {
                    self.ok = false;
                }
            }
            pat.visit_children_with(self);
        }

        fn visit_call_expr(&mut self, call: &swc_core::ecma::ast::CallExpr) {
            if let swc_core::ecma::ast::Callee::Expr(callee) = &call.callee {
                if matches!(callee.as_ref(), Expr::Ident(ident)
                    if ident.sym.as_ref() == "eval" && ident.ctxt.outer() == self.unresolved_mark)
                {
                    self.ok = false;
                }
            }
            if let Some(skip) = self.reading_arguments_arg(call) {
                call.callee.visit_with(self);
                for (idx, arg) in call.args.iter().enumerate() {
                    if idx != skip {
                        arg.visit_with(self);
                    }
                }
                return;
            }
            call.visit_children_with(self);
        }

        fn visit_expr_or_spread(&mut self, arg: &swc_core::ecma::ast::ExprOrSpread) {
            if arg.spread.is_some() && self.is_arguments(&arg.expr) {
                return;
            }
            arg.visit_children_with(self);
        }

        // Nested regular functions and class constructors have their own
        // `arguments`; arrows do not.
        fn visit_function(&mut self, _: &Function) {}
        fn visit_constructor(&mut self, _: &Constructor) {}
    }

    let mut checker = Checker {
        level,
        unresolved_mark,
        ok: true,
    };
    stmt.visit_with(&mut checker);
    checker.ok
}

/// What a statement evaluates before its first `arguments` read.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EvaluatedBefore {
    /// Side-effect-free reads (`is_pure_default_expr`), such as the callee
    /// and the earlier arguments in `g(e, read)`.
    PureReads,
    /// Only constants (`is_constant_value`): nothing ran at all.
    Nothing,
}

/// The first `arguments` default or optional read that `stmt` evaluates, and
/// what the statement evaluates before it: `return (read).then(f)`,
/// `if (read) …`, `(function (x) { … })(t, read)`, `for (var e = read; …)`.
/// The read must run whenever the statement does, so the right side of `&&`,
/// `||`, and `??`, conditional branches, and loop bodies are not followed.
fn first_evaluated_arguments_read(
    stmt: &Stmt,
    level: RewriteLevel,
    unresolved_mark: Mark,
) -> Option<(&Expr, EvaluatedBefore)> {
    let finder = FirstReadFinder {
        level,
        unresolved_mark,
    };
    match stmt {
        Stmt::Expr(expr_stmt) => finder.find(&expr_stmt.expr),
        Stmt::Return(ret) => finder.find(ret.arg.as_deref()?),
        Stmt::Throw(throw) => finder.find(&throw.arg),
        Stmt::If(if_stmt) => finder.find(&if_stmt.test),
        Stmt::Switch(switch) => finder.find(&switch.discriminant),
        Stmt::Decl(Decl::Var(var)) => finder.find_in_var_decl(var),
        Stmt::For(for_stmt) => match for_stmt.init.as_ref()? {
            VarDeclOrExpr::VarDecl(var) => finder.find_in_var_decl(var),
            VarDeclOrExpr::Expr(expr) => finder.find(expr),
        },
        _ => None,
    }
}

struct FirstReadFinder {
    level: RewriteLevel,
    unresolved_mark: Mark,
}

impl FirstReadFinder {
    fn find<'e>(&self, expr: &'e Expr) -> Option<(&'e Expr, EvaluatedBefore)> {
        // Parentheses first: the rewriter replaces the innermost match.
        if let Expr::Paren(paren) = expr {
            return self.find(&paren.expr);
        }
        if extract_arguments_default_expr(expr, self.unresolved_mark).is_some()
            || extract_simple_arguments_optional(expr, self.unresolved_mark).is_some()
        {
            return Some((expr, EvaluatedBefore::Nothing));
        }
        match expr {
            Expr::Seq(seq) => self.find_in_order(seq.exprs.iter().map(|expr| Some(&**expr))),
            Expr::Bin(bin)
                if matches!(
                    bin.op,
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
                ) =>
            {
                self.find(&bin.left)
            }
            Expr::Bin(bin) => self.find_in_order([Some(&*bin.left), Some(&*bin.right)].into_iter()),
            Expr::Cond(cond) => self.find(&cond.test),
            Expr::Member(member) => self.find(&member.obj),
            Expr::Unary(unary) if unary.op != UnaryOp::Delete => self.find(&unary.arg),
            Expr::Await(await_expr) => self.find(&await_expr.arg),
            Expr::Assign(assign)
                if assign.op == AssignOp::Assign
                    && matches!(
                        assign.left,
                        AssignTarget::Simple(SimpleAssignTarget::Ident(_))
                    ) =>
            {
                self.find(&assign.right)
            }
            Expr::Call(call) => {
                let Callee::Expr(callee) = &call.callee else {
                    return None;
                };
                self.find_in_order(
                    std::iter::once(Some(&**callee)).chain(
                        call.args
                            .iter()
                            .map(|arg| arg.spread.is_none().then_some(&*arg.expr)),
                    ),
                )
            }
            Expr::New(new) => self.find_in_order(
                std::iter::once(Some(&*new.callee)).chain(
                    new.args
                        .iter()
                        .flatten()
                        .map(|arg| arg.spread.is_none().then_some(&*arg.expr)),
                ),
            ),
            Expr::Array(array) => self.find_in_order(
                array
                    .elems
                    .iter()
                    .flatten()
                    .map(|elem| elem.spread.is_none().then_some(&*elem.expr)),
            ),
            Expr::Tpl(tpl) => self.find_in_order(tpl.exprs.iter().map(|expr| Some(&**expr))),
            Expr::Object(object) => self.find_in_object(object),
            _ => None,
        }
    }

    /// Operands evaluated left to right: the first one that holds a read wins,
    /// and every operand before it must be a constant or a pure read. `None`
    /// stands for an operand that cannot be passed over (a spread).
    fn find_in_order<'e>(
        &self,
        operands: impl Iterator<Item = Option<&'e Expr>>,
    ) -> Option<(&'e Expr, EvaluatedBefore)> {
        let mut before = EvaluatedBefore::Nothing;
        for operand in operands {
            let operand = operand?;
            if let Some((read, inner)) = self.find(operand) {
                return Some((read, before.min(inner)));
            }
            before = before.min(self.classify(operand)?);
        }
        None
    }

    /// Properties run in order: a computed key, then the value. A method only
    /// creates a function; a spread, getter, or setter ends the search.
    fn find_in_object<'e>(
        &self,
        object: &'e swc_core::ecma::ast::ObjectLit,
    ) -> Option<(&'e Expr, EvaluatedBefore)> {
        let mut before = EvaluatedBefore::Nothing;
        for prop in &object.props {
            let PropOrSpread::Prop(prop) = prop else {
                return None;
            };
            match prop.as_ref() {
                Prop::KeyValue(kv) => {
                    let key = match &kv.key {
                        PropName::Computed(key) => Some(&*key.expr),
                        _ => None,
                    };
                    for operand in key.into_iter().chain(std::iter::once(&*kv.value)) {
                        if let Some((read, inner)) = self.find(operand) {
                            return Some((read, before.min(inner)));
                        }
                        before = before.min(self.classify(operand)?);
                    }
                }
                Prop::Shorthand(ident) => {
                    before = before.min(self.classify(&Expr::Ident(ident.clone()))?);
                }
                Prop::Method(method) if !matches!(method.key, PropName::Computed(_)) => {}
                _ => return None,
            }
        }
        None
    }

    /// Declarators run in order; one without an initializer runs nothing,
    /// and a destructuring pattern may call getters, so nothing after it
    /// counts.
    fn find_in_var_decl<'e>(&self, var: &'e VarDecl) -> Option<(&'e Expr, EvaluatedBefore)> {
        let mut before = EvaluatedBefore::Nothing;
        for decl in &var.decls {
            if let Some(init) = decl.init.as_deref() {
                if let Some((read, inner)) = self.find(init) {
                    return Some((read, before.min(inner)));
                }
                before = before.min(self.classify(init)?);
            }
            if !matches!(decl.name, Pat::Ident(_)) {
                return None;
            }
        }
        None
    }

    fn classify(&self, expr: &Expr) -> Option<EvaluatedBefore> {
        if is_constant_value(expr, self.unresolved_mark) {
            Some(EvaluatedBefore::Nothing)
        } else if is_pure_default_expr(expr, self.level, self.unresolved_mark) {
            Some(EvaluatedBefore::PureReads)
        } else {
            None
        }
    }
}

/// How many leading `arguments` slots are mapped to parameters: all of them
/// for a simple parameter list (plain identifiers only), none otherwise.
fn mapped_param_count(params: &[Param]) -> usize {
    if params
        .iter()
        .all(|param| matches!(param.pat, Pat::Ident(_)))
    {
        params.len()
    } else {
        0
    }
}

/// A matched declaration moves into the parameter list when
/// `arguments_default_can_move` allows it (the declaration's initializer is
/// the first thing it evaluates). An alias has no default to run; it needs
/// `arguments` unchanged before it. Both need their binding untouched before
/// the declaration: a `var` read there is `undefined`, not the argument.
fn process_pattern_b_params(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
    body_bindings: &[BindingId],
) {
    let hoisted_fn_mentions = HoistedFnDeclMentions::collect(body);
    let param_bindings = current_or_later_param_bindings(params, 0);
    let mut to_remove: Vec<usize> = Vec::new();
    let mut skipped: Vec<usize> = Vec::new();
    let mut before = RunBefore::nothing();

    // Scan entire body for var declarations matching the arguments pattern
    for (stmt_idx, stmt) in body.stmts.iter().enumerate() {
        let untouched_before = |binding: &BindingId| {
            !((!before.inert && hoisted_fn_mentions.mentions(binding))
                || skipped
                    .iter()
                    .any(|&idx| stmt_mentions_binding(&body.stmts[idx], binding)))
        };
        let moved = if let Some((param_idx, param_ident, default_val)) =
            extract_arguments_default(stmt, unresolved_mark)
        {
            let binding = (param_ident.sym.clone(), param_ident.ctxt);
            untouched_before(&binding)
                && param_slot_can_use_ident(params, param_idx, &param_ident)
                && arguments_default_can_move(
                    &default_val,
                    param_idx,
                    Some(EvaluatedBefore::Nothing),
                    &before,
                    params,
                    &param_bindings,
                    &hoisted_fn_mentions,
                    level,
                    unresolved_mark,
                )
                && ensure_default_param(params, param_idx, param_ident, default_val, body_bindings)
                    .is_some()
        } else if let Some((param_idx, param_ident)) =
            extract_arguments_alias(stmt, unresolved_mark)
        {
            let binding = (param_ident.sym.clone(), param_ident.ctxt);
            untouched_before(&binding)
                && before.arguments_unchanged()
                && param_slot_can_use_ident(params, param_idx, &param_ident)
                && ensure_plain_param(params, param_idx, param_ident).is_some()
        } else {
            false
        };

        if moved {
            to_remove.push(stmt_idx);
        } else {
            skipped.push(stmt_idx);
            before.add(stmt, &param_bindings, level, unresolved_mark);
        }
    }

    for idx in to_remove.into_iter().rev() {
        body.stmts.remove(idx);
    }
}

/// Match:
/// `var name = arguments.length > N && arguments[N] !== undefined ? arguments[N] : defaultVal`
/// Returns `(param_index, var_name, default_value)` if matched.
fn extract_arguments_default(
    stmt: &Stmt,
    unresolved_mark: Mark,
) -> Option<(usize, Ident, Box<Expr>)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    // Only var/let declarations with a single declarator
    if var.kind == VarDeclKind::Const {
        return None;
    }
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(BindingIdent { id: var_ident, .. }) = &declarator.name else {
        return None;
    };
    let init = declarator.init.as_ref()?;

    let (param_idx, default_val) = extract_arguments_default_expr(init.as_ref(), unresolved_mark)?;
    Some((param_idx, var_ident.clone(), default_val))
}

/// Check if `expr` is `arguments.length > N ? arguments[N] : undefined` (simple optional)
fn extract_simple_arguments_optional(expr: &Expr, unresolved_mark: Mark) -> Option<usize> {
    let Expr::Cond(cond) = expr else {
        return None;
    };
    let n = extract_arguments_length_threshold(cond.test.as_ref(), unresolved_mark)?;
    if !is_arguments_idx(&cond.cons, n, unresolved_mark) {
        return None;
    }
    if !is_void0_or_undefined(&cond.alt, unresolved_mark) {
        return None;
    }
    Some(n)
}

/// Extract index N from `arguments.length > N && arguments[N] !== undefined`
fn extract_arguments_cond_index(expr: &Expr, unresolved_mark: Mark) -> Option<usize> {
    let expr = strip_parens(expr);
    let Expr::Bin(BinExpr {
        op, left, right, ..
    }) = expr
    else {
        return None;
    };

    // Handle: `arguments.length > N && arguments[N] !== undefined`
    if *op == BinaryOp::LogicalAnd {
        let n = extract_arguments_length_threshold(left.as_ref(), unresolved_mark)?;

        // Right side: `arguments[N] !== undefined` or `undefined !== arguments[N]`
        let Expr::Bin(BinExpr {
            op: neq_op,
            left: rl,
            right: rr,
            ..
        }) = right.as_ref()
        else {
            return None;
        };
        if *neq_op != BinaryOp::NotEqEq {
            return None;
        }
        // arguments[N] !== undefined  OR  undefined !== arguments[N]
        let args_side = if is_void0_or_undefined(rr, unresolved_mark) {
            rl.as_ref()
        } else if is_void0_or_undefined(rl, unresolved_mark) {
            rr.as_ref()
        } else {
            return None;
        };
        if !is_arguments_idx(args_side, n, unresolved_mark) {
            return None;
        }
        return Some(n);
    }

    None
}

fn extract_arguments_length_threshold(expr: &Expr, unresolved_mark: Mark) -> Option<usize> {
    let expr = strip_parens(expr);
    let Expr::Bin(BinExpr {
        op, left, right, ..
    }) = expr
    else {
        return None;
    };
    match *op {
        BinaryOp::Gt if is_arguments_length(left.as_ref(), unresolved_mark) => {
            extract_num_literal(right.as_ref())
        }
        BinaryOp::Lt if is_arguments_length(right.as_ref(), unresolved_mark) => {
            extract_num_literal(left.as_ref())
        }
        _ => None,
    }
}

fn extract_arguments_default_expr(
    expr: &Expr,
    unresolved_mark: Mark,
) -> Option<(usize, Box<Expr>)> {
    let expr = strip_parens(expr);
    if let Some(n) = extract_simple_arguments_optional(expr, unresolved_mark) {
        let _ = n;
        return None;
    }

    match expr {
        Expr::Cond(cond) => {
            let param_idx = extract_arguments_cond_index(cond.test.as_ref(), unresolved_mark)?;
            if !is_arguments_idx(cond.cons.as_ref(), param_idx, unresolved_mark) {
                return None;
            }
            if is_void0_or_undefined(cond.alt.as_ref(), unresolved_mark) {
                return None;
            }
            Some((param_idx, cond.alt.clone()))
        }
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalOr,
            left,
            right,
            ..
        }) => {
            let Expr::Unary(UnaryExpr {
                op: UnaryOp::Bang,
                arg,
                ..
            }) = left.as_ref()
            else {
                return None;
            };
            let param_idx = extract_arguments_cond_index(arg.as_ref(), unresolved_mark)?;
            if !is_arguments_idx(right.as_ref(), param_idx, unresolved_mark) {
                return None;
            }
            Some((
                param_idx,
                Box::new(Expr::Lit(Lit::Bool(Bool {
                    span: DUMMY_SP,
                    value: true,
                }))),
            ))
        }
        _ => None,
    }
}

fn extract_arguments_alias(stmt: &Stmt, unresolved_mark: Mark) -> Option<(usize, Ident)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let declarator = &var.decls[0];
    let Pat::Ident(BindingIdent { id: var_ident, .. }) = &declarator.name else {
        return None;
    };
    let init = declarator.init.as_ref()?;
    let param_idx = extract_arguments_index_expr(init.as_ref(), unresolved_mark)
        .or_else(|| extract_simple_arguments_optional(init.as_ref(), unresolved_mark))?;
    Some((param_idx, var_ident.clone()))
}

fn extract_arguments_index_expr(expr: &Expr, unresolved_mark: Mark) -> Option<usize> {
    let expr = strip_parens(expr);
    let Expr::Member(MemberExpr { obj, prop, .. }) = expr else {
        return None;
    };
    if !matches!(obj.as_ref(), Expr::Ident(id) if is_arguments_ident(id, unresolved_mark)) {
        return None;
    }
    let MemberProp::Computed(computed) = prop else {
        return None;
    };
    extract_num_literal(computed.expr.as_ref())
}

/// Check if expr is `arguments.length`
fn is_arguments_length(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Member(MemberExpr { obj, prop, .. }) = expr else {
        return false;
    };
    if !matches!(obj.as_ref(), Expr::Ident(id) if is_arguments_ident(id, unresolved_mark)) {
        return false;
    }
    matches!(prop, MemberProp::Ident(i) if i.sym == "length")
}

/// Check if expr is `arguments[N]`
fn is_arguments_idx(expr: &Expr, n: usize, unresolved_mark: Mark) -> bool {
    let Expr::Member(MemberExpr { obj, prop, .. }) = expr else {
        return false;
    };
    if !matches!(obj.as_ref(), Expr::Ident(id) if is_arguments_ident(id, unresolved_mark)) {
        return false;
    }
    let MemberProp::Computed(computed) = prop else {
        return false;
    };
    if let Some(idx) = extract_num_literal(&computed.expr) {
        idx == n
    } else {
        false
    }
}

fn extract_num_literal(expr: &Expr) -> Option<usize> {
    if let Expr::Lit(swc_core::ecma::ast::Lit::Num(Number { value, .. })) = expr {
        if *value >= 0.0 && value.fract() == 0.0 {
            return Some(*value as usize);
        }
    }
    None
}

// ============================================================
// Helpers
// ============================================================

fn find_plain_param_idx(params: &[Param], ident: &Ident) -> Option<usize> {
    if !plain_param_name_is_unique(params, ident) {
        return None;
    }
    params.iter().position(|p| {
        if let Pat::Ident(BindingIdent { id, .. }) = &p.pat {
            same_ident(id, ident)
        } else {
            false
        }
    })
}

fn plain_param_name_is_unique(params: &[Param], ident: &Ident) -> bool {
    params
        .iter()
        .filter(|param| matches!(&param.pat, Pat::Ident(binding) if binding.id.sym == ident.sym))
        .count()
        == 1
}

fn find_plain_pat_idx(params: &[Pat], ident: &Ident) -> Option<usize> {
    params.iter().position(|p| {
        if let Pat::Ident(BindingIdent { id, .. }) = p {
            same_ident(id, ident)
        } else {
            false
        }
    })
}

fn make_ident_param(name: Atom) -> Param {
    Param {
        span: DUMMY_SP,
        decorators: Vec::new(),
        pat: Pat::Ident(BindingIdent {
            id: fresh_binding_ident(name, DUMMY_SP),
            type_ann: None,
        }),
    }
}

/// An inline read runs where the expression sits; as a parameter it runs
/// before the body. Each statement is judged by what ran before it
/// (`RunBefore`): the first read a statement evaluates has only the earlier
/// statements before it, any other read also has the rest of its own
/// statement.
fn rewrite_inline_arguments_defaults(
    params: &mut Vec<Param>,
    body: &mut FunctionBody,
    level: RewriteLevel,
    unresolved_mark: Mark,
    body_bindings: &[BindingId],
) {
    if !body_has_inline_arguments_read(body, unresolved_mark) {
        return;
    }
    let param_name_candidates = collect_inline_param_name_candidates(body);
    let initial_param_count = params.len();
    let param_bindings = current_or_later_param_bindings(params, 0);
    let mut rewriter = InlineArgumentsDefaultRewriter {
        params,
        initial_param_count,
        level,
        unresolved_mark,
        body_bindings,
        param_name_candidates,
        consumed_param_name_bindings: Vec::new(),
        placeholder_idents: HashMap::default(),
        hoisted_fn_mentions: HoistedFnDeclMentions::collect(body),
        param_bindings,
        leading: None,
        before_stmt: RunBefore::nothing(),
        before_rest: RunBefore::nothing(),
    };
    for stmt in body.stmts.iter_mut() {
        rewriter.leading = first_evaluated_arguments_read(stmt, level, unresolved_mark)
            .map(|(expr, evaluated_before)| (expr as *const Expr, evaluated_before));
        rewriter.before_rest = rewriter.before_stmt.clone();
        rewriter
            .before_rest
            .add(stmt, &rewriter.param_bindings, level, unresolved_mark);
        stmt.visit_mut_with(&mut rewriter);
        // Judge what the statement still runs after its reads moved out.
        let mut before_stmt = std::mem::replace(&mut rewriter.before_stmt, RunBefore::nothing());
        before_stmt.add(stmt, &rewriter.param_bindings, level, unresolved_mark);
        rewriter.before_stmt = before_stmt;
    }
    let consumed = rewriter.consumed_param_name_bindings;
    remove_consumed_empty_param_name_decls(body, &consumed);
}

/// Whether the body still has an `arguments` default or optional read
/// (declarations Pattern B moved are already gone).
fn body_has_inline_arguments_read(body: &FunctionBody, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }

    impl Visit for Finder {
        fn visit_expr(&mut self, expr: &Expr) {
            if self.found {
                return;
            }
            if extract_arguments_default_expr(expr, self.unresolved_mark).is_some()
                || extract_simple_arguments_optional(expr, self.unresolved_mark).is_some()
            {
                self.found = true;
                return;
            }
            expr.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}
        fn visit_constructor(&mut self, _: &Constructor) {}
    }

    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    body.visit_with(&mut finder);
    finder.found
}

fn ensure_params_len(params: &mut Vec<Param>, idx: usize) {
    while params.len() <= idx {
        let placeholder_name = format!("_param_{}", params.len());
        params.push(make_ident_param(placeholder_name.into()));
    }
}

fn placeholder_name(idx: usize) -> Atom {
    format!("_param_{}", idx).into()
}

fn is_placeholder(sym: &Atom, idx: usize) -> bool {
    *sym == placeholder_name(idx)
}

fn param_slot_can_use_name(params: &[Param], idx: usize, preferred_name: &Atom) -> bool {
    // A body `var` that redeclares a parameter is that parameter's binding:
    // `function (e) { var n = e.x, e = arguments[1]; }` reuses `e` for the
    // second argument. Moving it into slot 1 would declare `e` twice, which a
    // parameter list with a default rejects.
    if param_name_taken_by_other_slot(params, idx, preferred_name) {
        return false;
    }
    let Some(param) = params.get(idx) else {
        return true;
    };
    let Pat::Ident(binding) = &param.pat else {
        return false;
    };
    binding.id.sym == *preferred_name || is_placeholder(&binding.id.sym, idx)
}

fn param_name_taken_by_other_slot(params: &[Param], idx: usize, name: &Atom) -> bool {
    params
        .iter()
        .enumerate()
        .filter(|(other, _)| *other != idx)
        .any(|(_, param)| {
            let mut bindings = Vec::new();
            collect_pat_binding_ids(&param.pat, &mut bindings);
            bindings.iter().any(|(sym, _)| sym == name)
        })
}

fn param_slot_can_use_ident(params: &[Param], idx: usize, preferred_ident: &Ident) -> bool {
    param_slot_can_use_name(params, idx, &preferred_ident.sym)
}

fn ensure_plain_param(
    params: &mut Vec<Param>,
    idx: usize,
    preferred_ident: Ident,
) -> Option<Ident> {
    ensure_params_len(params, idx);
    let Pat::Ident(binding) = &mut params[idx].pat else {
        return None;
    };
    if is_placeholder(&binding.id.sym, idx) {
        binding.id = preferred_ident;
    }
    Some(binding.id.clone())
}

fn ensure_default_param(
    params: &mut Vec<Param>,
    idx: usize,
    preferred_ident: Ident,
    default_val: Box<Expr>,
    body_bindings: &[BindingId],
) -> Option<Ident> {
    if expr_references_any_binding(&default_val, body_bindings) {
        return None;
    }
    ensure_params_len(params, idx);
    if default_references_current_or_later_param(params, idx, &default_val) {
        return None;
    }

    let (ident, can_replace) = match &params[idx].pat {
        Pat::Ident(binding) => {
            let mut id = binding.id.clone();
            if is_placeholder(&id.sym, idx) {
                id = preferred_ident;
            }
            (id, true)
        }
        _ => (preferred_ident, false),
    };

    if !can_replace {
        return None;
    }

    params[idx].pat = Pat::Assign(AssignPat {
        span: DUMMY_SP,
        left: Box::new(Pat::Ident(BindingIdent {
            id: ident.clone(),
            type_ann: None,
        })),
        right: default_val,
    });
    Some(ident)
}

#[derive(Clone)]
struct InlineParamNameCandidate {
    ident: Ident,
    binding: BindingId,
}

struct InlineArgumentsDefaultRewriter<'a> {
    params: &'a mut Vec<Param>,
    initial_param_count: usize,
    level: RewriteLevel,
    unresolved_mark: Mark,
    /// The function's own parameters before this rewrite.
    param_bindings: Vec<BindingId>,
    hoisted_fn_mentions: HoistedFnDeclMentions,
    /// The read the current statement evaluates first, if any, and what the
    /// statement evaluates before it. The read is only compared by address,
    /// never dereferenced.
    leading: Option<(*const Expr, EvaluatedBefore)>,
    /// What ran before the current statement.
    before_stmt: RunBefore,
    /// What may have run before any other read in the current statement:
    /// the earlier statements and the statement itself.
    before_rest: RunBefore,
    body_bindings: &'a [BindingId],
    param_name_candidates: Vec<Option<InlineParamNameCandidate>>,
    consumed_param_name_bindings: Vec<BindingId>,
    /// The invented `_param_N` identifier per slot. Every read of the same
    /// slot and the parameter it declares must share one context, so the
    /// identifier is created once and cloned afterwards.
    placeholder_idents: HashMap<usize, Ident>,
}

impl VisitMut for InlineArgumentsDefaultRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        let leading = self
            .leading
            .filter(|(read, _)| std::ptr::eq(*read, expr as *const Expr))
            .map(|(_, evaluated_before)| evaluated_before);
        expr.visit_mut_children_with(self);
        let before = if leading.is_some() {
            &self.before_stmt
        } else {
            &self.before_rest
        };

        if let Some((idx, default_val)) = extract_arguments_default_expr(expr, self.unresolved_mark)
        {
            if !arguments_default_can_move(
                &default_val,
                idx,
                leading,
                before,
                self.params,
                &self.param_bindings,
                &self.hoisted_fn_mentions,
                self.level,
                self.unresolved_mark,
            ) {
                return;
            }
            let original_span = expr.span();
            let preferred_ident = self.preferred_param_ident(idx);
            if param_slot_can_use_ident(self.params, idx, &preferred_ident) {
                if let Some(mut ident) = ensure_default_param(
                    self.params,
                    idx,
                    preferred_ident,
                    default_val,
                    self.body_bindings,
                ) {
                    self.mark_param_name_consumed(idx);
                    if original_span.lo.0 != 0 {
                        ident.span = original_span;
                    }
                    *expr = Expr::Ident(ident);
                }
            }
            return;
        }

        let Some(idx) = extract_simple_arguments_optional(expr, self.unresolved_mark) else {
            return;
        };
        if !before.arguments_unchanged() {
            return;
        }

        let original_span = expr.span();
        let preferred_ident = self.preferred_param_ident(idx);
        if param_slot_can_use_ident(self.params, idx, &preferred_ident) {
            if let Some(mut ident) = ensure_plain_param(self.params, idx, preferred_ident) {
                self.mark_param_name_consumed(idx);
                if original_span.lo.0 != 0 {
                    ident.span = original_span;
                }
                *expr = Expr::Ident(ident);
            }
        }
    }

    fn visit_mut_function(&mut self, _: &mut Function) {}

    fn visit_mut_constructor(&mut self, _: &mut Constructor) {}

    fn visit_mut_arrow_expr(&mut self, _: &mut ArrowExpr) {}
}

impl InlineArgumentsDefaultRewriter<'_> {
    fn preferred_param_ident(&mut self, idx: usize) -> Ident {
        if let Some(candidate) = self.param_name_candidate(idx) {
            return candidate.ident.clone();
        }
        self.placeholder_idents
            .entry(idx)
            .or_insert_with(|| fresh_binding_ident(placeholder_name(idx), DUMMY_SP))
            .clone()
    }

    fn mark_param_name_consumed(&mut self, idx: usize) {
        let Some(binding) = self
            .param_name_candidate(idx)
            .map(|candidate| candidate.binding.clone())
        else {
            return;
        };
        if !self
            .consumed_param_name_bindings
            .iter()
            .any(|consumed| consumed == &binding)
        {
            self.consumed_param_name_bindings.push(binding);
        }
    }

    fn param_name_candidate(&self, idx: usize) -> Option<&InlineParamNameCandidate> {
        self.param_name_candidates
            .get(idx)
            .and_then(|candidate| candidate.as_ref())
            .or_else(|| {
                idx.checked_sub(self.initial_param_count)
                    .and_then(|offset| {
                        self.param_name_candidates
                            .get(offset)
                            .and_then(|candidate| candidate.as_ref())
                    })
            })
            .filter(|candidate| {
                !param_name_taken_by_other_slot(self.params, idx, &candidate.ident.sym)
            })
    }
}

fn collect_inline_param_name_candidates(
    body: &FunctionBody,
) -> Vec<Option<InlineParamNameCandidate>> {
    let mut candidates = Vec::new();

    for (stmt_idx, stmt) in body.stmts.iter().enumerate() {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            break;
        };
        if var.kind == VarDeclKind::Const {
            break;
        }

        let mut stmt_candidates = Vec::new();
        for declarator in &var.decls {
            if declarator.init.is_some() {
                return candidates;
            }
            let Pat::Ident(binding) = &declarator.name else {
                return candidates;
            };
            if stmts_reference_ident(&body.stmts[stmt_idx + 1..], &binding.id) {
                stmt_candidates.push(None);
            } else {
                stmt_candidates.push(Some(InlineParamNameCandidate {
                    ident: binding.id.clone(),
                    binding: (binding.id.sym.clone(), binding.id.ctxt),
                }));
            }
        }
        candidates.extend(stmt_candidates);
    }

    candidates
}

fn remove_consumed_empty_param_name_decls(body: &mut FunctionBody, consumed: &[BindingId]) {
    if consumed.is_empty() {
        return;
    }

    body.stmts.retain_mut(|stmt| {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            return true;
        };
        var.decls.retain(|declarator| {
            if declarator.init.is_some() {
                return true;
            }
            let Pat::Ident(binding) = &declarator.name else {
                return true;
            };
            !consumed
                .iter()
                .any(|(sym, ctxt)| *sym == binding.id.sym && *ctxt == binding.id.ctxt)
        });
        !var.decls.is_empty()
    });
}
