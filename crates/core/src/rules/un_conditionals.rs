use crate::collections::HashSet;

use swc_core::common::{Mark, Span, DUMMY_SP};
use swc_core::ecma::ast::{
    BinExpr, BinaryOp, BlockStmt, BreakStmt, CondExpr, Expr, ExprStmt, Ident, IfStmt, Lit,
    MemberExpr, MemberProp, Module, ModuleItem, OptChainBase, OptChainExpr, ReturnStmt, Stmt,
    SuperProp, SuperPropExpr, SwitchCase, SwitchStmt, UnaryExpr, UnaryOp,
};
use swc_core::ecma::utils::ExprFactory;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use super::decl_utils::same_ident;
use super::simplify_sequence::{split_return, try_split_assign_member};
use super::un_assignment_merging::UnAssignmentMerging;
use super::un_double_negation::strip_double_bang;
use super::un_iife::drop_discarded_iife_prefix;
use crate::utils::paren::strip_parens_owned;

/// Rewrites short-circuit and ternary expression statements into `if`
/// statements, and splits return ternaries that `is_concise_ternary` does
/// not keep.
///
/// The default pass converts a statement only when a branch is itself an
/// action (call, assignment, ...). [`UnConditionals::with_nested_actions`]
/// also converts branches whose action sits under another `&&`, `||`, or
/// ternary, such as `a && (b ? f() : g())`. The pipeline enables that only in
/// the cleanup pass: class and helper recovery match the expression form of
/// inlined helpers such as `t && (Object.setPrototypeOf ? ... : ...)`.
pub struct UnConditionals {
    nested_actions: bool,
    assignment_merging: UnAssignmentMerging,
    split_rereads: bool,
}

impl UnConditionals {
    pub fn new(unresolved_mark: Mark) -> Self {
        Self {
            nested_actions: false,
            assignment_merging: UnAssignmentMerging::new(unresolved_mark),
            split_rereads: false,
        }
    }

    pub fn with_nested_actions(unresolved_mark: Mark) -> Self {
        Self {
            nested_actions: true,
            ..Self::new(unresolved_mark)
        }
    }

    fn mode(&self) -> Mode {
        Mode {
            nested: self.nested_actions,
            split_rereads: self.split_rereads.then_some(self.assignment_merging),
        }
    }
}

/// How the pass converts the statements it builds.
#[derive(Clone, Copy)]
struct Mode {
    /// Also convert actions nested under `&&`, `||`, and ternaries.
    nested: bool,
    /// Split `(a = e).p = v` into `a = e; a.p = v;` as SimplifySequence
    /// does, and `a = b = v` into `b = v; a = v;` as UnAssignmentMerging
    /// does. Both splits re-read a binding, which an accessor on a `with`
    /// object can observe, so a module with a `with` statement keeps both
    /// patterns (`None`).
    split_rereads: Option<UnAssignmentMerging>,
}

impl Mode {
    /// The fixed passes convert only top-level actions and never re-read.
    const PLAIN: Mode = Mode {
        nested: false,
        split_rereads: None,
    };
}

impl VisitMut for UnConditionals {
    fn visit_mut_module(&mut self, module: &mut Module) {
        self.split_rereads = !super::eval_utils::module_has_with_stmt(module);
        module.visit_mut_children_with(self);
    }

    fn visit_mut_module_items(&mut self, items: &mut Vec<ModuleItem>) {
        items.visit_mut_children_with(self);

        let old = std::mem::take(items);
        for item in old {
            match item {
                ModuleItem::Stmt(stmt) => {
                    let converted = convert_stmt(stmt, self.mode());
                    items.extend(converted.into_iter().map(ModuleItem::Stmt));
                }
                other => items.push(other),
            }
        }
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);

        let old = std::mem::take(stmts);
        for stmt in old {
            stmts.extend(convert_stmt(stmt, self.mode()));
        }
    }
}

/// Converts `x && (assignments)` and `x || (assignments)` statements into
/// `if` statements. The built block splits a chain the way
/// UnAssignmentMerging does (`x && (a = b = 0)` becomes
/// `if (x) { b = 0; a = 0; }`), except in a module with a `with` statement.
pub struct UnConditionalsAssignmentOnly {
    assignment_merging: UnAssignmentMerging,
    split_chains: bool,
}

impl UnConditionalsAssignmentOnly {
    pub fn new(unresolved_mark: Mark) -> Self {
        Self {
            assignment_merging: UnAssignmentMerging::new(unresolved_mark),
            split_chains: false,
        }
    }

    fn chain_splitter(&self) -> Option<UnAssignmentMerging> {
        self.split_chains.then_some(self.assignment_merging)
    }
}

impl VisitMut for UnConditionalsAssignmentOnly {
    fn visit_mut_module(&mut self, module: &mut Module) {
        self.split_chains = !super::eval_utils::module_has_with_stmt(module);
        module.visit_mut_children_with(self);
    }

    fn visit_mut_module_items(&mut self, items: &mut Vec<ModuleItem>) {
        items.visit_mut_children_with(self);

        let splitter = self.chain_splitter();
        let old = std::mem::take(items);
        for item in old {
            match item {
                ModuleItem::Stmt(stmt) => {
                    let converted = convert_assignment_only_stmt(stmt, splitter);
                    items.extend(converted.into_iter().map(ModuleItem::Stmt));
                }
                other => items.push(other),
            }
        }
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);

        let splitter = self.chain_splitter();
        let old = std::mem::take(stmts);
        for stmt in old {
            stmts.extend(convert_assignment_only_stmt(stmt, splitter));
        }
    }
}

pub struct UnConditionalsExprStmtOnly;

impl VisitMut for UnConditionalsExprStmtOnly {
    fn visit_mut_module_items(&mut self, items: &mut Vec<ModuleItem>) {
        items.visit_mut_children_with(self);

        let old = std::mem::take(items);
        for item in old {
            match item {
                ModuleItem::Stmt(stmt) => {
                    let converted = convert_cond_expr_stmt_only(stmt);
                    items.extend(converted.into_iter().map(ModuleItem::Stmt));
                }
                other => items.push(other),
            }
        }
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);

        let old = std::mem::take(stmts);
        for stmt in old {
            stmts.extend(convert_cond_expr_stmt_only(stmt));
        }
    }
}

/// Convert a single statement, returning one or more statements.
fn convert_stmt(stmt: Stmt, mode: Mode) -> Vec<Stmt> {
    match stmt {
        // A parenthesized statement expression comes from a rewrite (UnReturn
        // turns `return void (a && b())` into `(a && b());`); the printer
        // drops the parens, so look through them. A statement this pass does
        // not convert keeps them.
        Stmt::Expr(ExprStmt { expr, span }) if matches!(*expr, Expr::Paren(_)) => {
            let converted =
                try_convert_expr_stmt_to_if(span, strip_parens_owned(*expr.clone()), mode);
            if matches!(converted.as_slice(), [Stmt::Expr(_)]) {
                vec![Stmt::Expr(ExprStmt { expr, span })]
            } else {
                converted
            }
        }
        Stmt::Expr(ExprStmt { expr, span }) => try_convert_expr_stmt_to_if(span, *expr, mode),
        Stmt::Return(ReturnStmt {
            span,
            arg: Some(arg),
        }) => {
            let split = matches!(&*arg, Expr::Cond(cond) if !is_concise_ternary(cond));
            if split {
                try_split_return_ternary(*arg, span, mode).expect("checked it is Cond above")
            } else {
                vec![Stmt::Return(ReturnStmt {
                    span,
                    arg: Some(arg),
                })]
            }
        }
        other => vec![other],
    }
}

fn convert_cond_expr_stmt_only(stmt: Stmt) -> Vec<Stmt> {
    match stmt {
        Stmt::Expr(ExprStmt { expr, span }) if matches!(*expr, Expr::Cond(_)) => {
            try_convert_expr_stmt_to_if(span, *expr, Mode::PLAIN)
        }
        other => vec![other],
    }
}

fn convert_assignment_only_stmt(stmt: Stmt, splitter: Option<UnAssignmentMerging>) -> Vec<Stmt> {
    match stmt {
        Stmt::Expr(ExprStmt { expr, span }) => {
            try_convert_assignment_only_expr_stmt(span, *expr, splitter)
        }
        other => vec![other],
    }
}

fn try_convert_assignment_only_expr_stmt(
    span: Span,
    expr: Expr,
    splitter: Option<UnAssignmentMerging>,
) -> Vec<Stmt> {
    match expr {
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalAnd,
            left,
            right,
            ..
        }) if is_assignment_only_expr(&right) => vec![Stmt::If(IfStmt {
            span,
            test: if_test(left),
            cons: Box::new(expr_to_assignment_only_block_stmt(*right, splitter)),
            alt: None,
        })],
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalOr,
            left,
            right,
            ..
        }) if is_assignment_only_expr(&right) => vec![Stmt::If(IfStmt {
            span,
            test: if_test(negate_expr(*left)),
            cons: Box::new(expr_to_assignment_only_block_stmt(*right, splitter)),
            alt: None,
        })],
        other => vec![Stmt::Expr(ExprStmt {
            span,
            expr: Box::new(other),
        })],
    }
}

fn is_assignment_only_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Assign(_) => true,
        Expr::Seq(seq) => seq.exprs.iter().all(|expr| is_assignment_only_expr(expr)),
        Expr::Paren(paren) => is_assignment_only_expr(&paren.expr),
        _ => false,
    }
}

fn expr_to_assignment_only_block_stmt(expr: Expr, splitter: Option<UnAssignmentMerging>) -> Stmt {
    let inner = match expr {
        Expr::Paren(paren) => *paren.expr,
        other => other,
    };
    let exprs = match inner {
        Expr::Seq(seq) => seq.exprs,
        other => vec![Box::new(other)],
    };
    let stmts = exprs
        .into_iter()
        .flat_map(|expr| {
            let stmt = Stmt::Expr(ExprStmt {
                span: DUMMY_SP,
                expr,
            });
            match splitter {
                Some(assignment_merging) => assignment_merging.split_chained_assignment(stmt),
                None => vec![stmt],
            }
        })
        .collect();
    Stmt::Block(BlockStmt {
        span: DUMMY_SP,
        ctxt: Default::default(),
        stmts,
    })
}

/// Try to convert an ExprStmt-level expression to an if statement.
/// Returns a Vec<Stmt> which is either the converted if statement(s) or
/// the original ExprStmt wrapped in a Vec.
fn try_convert_expr_stmt_to_if(span: Span, expr: Expr, mode: Mode) -> Vec<Stmt> {
    match expr {
        Expr::Cond(cond_expr) => {
            if let Some(switch_stmt) = try_cond_to_switch_expr_stmt(&cond_expr, mode) {
                return vec![switch_stmt];
            }

            // Only convert if at least one branch is action-like (has side effects)
            if !is_action_expr(&cond_expr.cons, mode.nested)
                && !is_action_expr(&cond_expr.alt, mode.nested)
            {
                return vec![Stmt::Expr(ExprStmt {
                    span,
                    expr: Box::new(Expr::Cond(cond_expr)),
                })];
            }
            let (mut stmts, test) = lift_test_prefix(span, cond_expr.test, mode);
            stmts.push(convert_cond_to_if(
                span,
                *test,
                cond_expr.cons,
                cond_expr.alt,
                mode,
            ));
            stmts
        }
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalAnd,
            left,
            right,
            ..
        }) => {
            // x && action() → if (x) { action(); }
            // But only if right-hand side is "action-like" (not a simple value)
            if !is_action_expr(&right, mode.nested) {
                return vec![Stmt::Expr(ExprStmt {
                    span,
                    expr: Box::new((*left).make_bin(BinaryOp::LogicalAnd, *right)),
                })];
            }
            let (mut stmts, test) = lift_test_prefix(span, left, mode);
            stmts.push(Stmt::If(IfStmt {
                span,
                test: if_test(test),
                cons: Box::new(expr_to_block_stmt(*right, mode)),
                alt: None,
            }));
            stmts
        }
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalOr,
            left,
            right,
            ..
        }) => {
            // x || action() → if (!x) { action(); }
            if !is_action_expr(&right, mode.nested) {
                return vec![Stmt::Expr(ExprStmt {
                    span,
                    expr: Box::new((*left).make_bin(BinaryOp::LogicalOr, *right)),
                })];
            }
            let (mut stmts, test) = lift_test_prefix(span, left, mode);
            stmts.push(Stmt::If(IfStmt {
                span,
                test: if_test(negate_expr(*test)),
                cons: Box::new(expr_to_block_stmt(*right, mode)),
                alt: None,
            }));
            stmts
        }
        // LogicalNullish (??) - do NOT convert
        other => vec![Stmt::Expr(ExprStmt {
            span,
            expr: Box::new(other),
        })],
    }
}

/// Check if an expression is "action-like" - has clear side effects worth converting to if/else.
/// Actions are calls (including optional calls), `new`, assignments, updates,
/// `delete`, yield, and await, and a sequence holding one. With `nested`, a
/// ternary with an action branch and `&&` / `||` with an action on the right
/// also count; the recursive statement conversion of the branch recovers them.
/// Pure reads (identifiers, literals, member access, etc.) are NOT action-like.
fn is_action_expr(expr: &Box<Expr>, nested: bool) -> bool {
    match expr.as_ref() {
        Expr::Call(_)
        | Expr::New(_)
        | Expr::Assign(_)
        | Expr::Update(_)
        | Expr::Yield(_)
        | Expr::Await(_) => true,
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Delete,
            ..
        }) => true,
        Expr::OptChain(opt) => opt.base.is_call(),
        Expr::Seq(seq) => seq.exprs.iter().any(|expr| is_action_expr(expr, nested)),
        Expr::Paren(paren) => is_action_expr(&paren.expr, nested),
        Expr::Cond(cond) if nested => {
            is_action_expr(&cond.cons, nested) || is_action_expr(&cond.alt, nested)
        }
        Expr::Bin(BinExpr {
            op: BinaryOp::LogicalAnd | BinaryOp::LogicalOr,
            right,
            ..
        }) if nested => is_action_expr(right, nested),
        _ => false,
    }
}

#[derive(Clone)]
struct SwitchChain {
    discriminant: Ident,
    cases: Vec<(Box<Expr>, Box<Expr>)>,
    default: Box<Expr>,
}

fn try_cond_to_switch_expr_stmt(cond: &CondExpr, mode: Mode) -> Option<Stmt> {
    let chain = collect_switch_chain(cond)?;
    if !chain_has_action(&chain, mode.nested) {
        return None;
    }

    Some(Stmt::Switch(SwitchStmt {
        span: DUMMY_SP,
        body_ctxt: Default::default(),
        discriminant: Box::new(Expr::Ident(chain.discriminant.clone())),
        cases: switch_cases_from_expr_chain(chain, mode),
    }))
}

fn try_cond_to_switch_return(cond: &CondExpr, return_span: Span, mode: Mode) -> Option<Stmt> {
    let chain = collect_switch_chain(cond)?;
    let mut cases = Vec::with_capacity(chain.cases.len() + 1);

    for (test, body) in chain.cases {
        cases.push(SwitchCase {
            span: DUMMY_SP,
            test: Some(test),
            cons: return_stmts(return_span, body, mode),
        });
    }

    cases.push(SwitchCase {
        span: DUMMY_SP,
        test: None,
        cons: return_stmts(return_span, chain.default, mode),
    });

    Some(Stmt::Switch(SwitchStmt {
        span: DUMMY_SP,
        body_ctxt: Default::default(),
        discriminant: Box::new(Expr::Ident(chain.discriminant)),
        cases,
    }))
}

fn collect_switch_chain(cond: &CondExpr) -> Option<SwitchChain> {
    let mut discriminant = None;
    let mut cases = Vec::new();
    let mut seen_cases = HashSet::default();
    let mut current = cond;

    loop {
        let (case_discriminant, case_test) = extract_strict_case_test(&current.test)?;
        if let Some(existing) = &discriminant {
            if !same_ident(existing, &case_discriminant) {
                return None;
            }
        } else {
            discriminant = Some(case_discriminant);
        }

        let key = literal_case_key(&case_test)?;
        if !seen_cases.insert(key) {
            return None;
        }
        cases.push((case_test, current.cons.clone()));

        match current.alt.as_ref() {
            Expr::Cond(next) => current = next,
            _ => {
                if cases.len() < 2 {
                    return None;
                }
                return Some(SwitchChain {
                    discriminant: discriminant.expect("set by first case"),
                    cases,
                    default: current.alt.clone(),
                });
            }
        }
    }
}

fn extract_strict_case_test(test: &Expr) -> Option<(Ident, Box<Expr>)> {
    let Expr::Bin(BinExpr {
        op: BinaryOp::EqEqEq,
        left,
        right,
        ..
    }) = unparen_expr(test)
    else {
        return None;
    };

    match (unparen_expr(left), unparen_expr(right)) {
        (Expr::Ident(discriminant), case) if literal_case_key(case).is_some() => {
            Some((discriminant.clone(), Box::new(case.clone())))
        }
        (case, Expr::Ident(discriminant)) if literal_case_key(case).is_some() => {
            Some((discriminant.clone(), Box::new(case.clone())))
        }
        _ => None,
    }
}

fn switch_cases_from_expr_chain(chain: SwitchChain, mode: Mode) -> Vec<SwitchCase> {
    let mut cases = Vec::with_capacity(chain.cases.len() + 1);
    for (test, body) in chain.cases {
        cases.push(SwitchCase {
            span: DUMMY_SP,
            test: Some(test),
            cons: expr_to_case_stmts(*body, true, mode),
        });
    }

    cases.push(SwitchCase {
        span: DUMMY_SP,
        test: None,
        cons: expr_to_case_stmts(*chain.default, false, mode),
    });

    cases
}

fn expr_to_case_stmts(expr: Expr, append_break: bool, mode: Mode) -> Vec<Stmt> {
    let inner = strip_parens_owned(expr);
    let mut stmts = match inner {
        Expr::Seq(seq) => seq
            .exprs
            .into_iter()
            .flat_map(|expr| expr_to_case_stmts(*expr, false, mode))
            .collect(),
        Expr::Cond(cond) => vec![convert_cond_to_if(
            cond.span, *cond.test, cond.cons, cond.alt, mode,
        )],
        other => expr_stmts(DUMMY_SP, Box::new(other), mode),
    };

    if append_break {
        stmts.push(Stmt::Break(BreakStmt {
            span: DUMMY_SP,
            label: None,
        }));
    }

    stmts
}

fn chain_has_action(chain: &SwitchChain, nested: bool) -> bool {
    chain
        .cases
        .iter()
        .any(|(_, body)| is_action_expr(body, nested))
        || is_action_expr(&chain.default, nested)
}

fn literal_case_key(expr: &Expr) -> Option<String> {
    match unparen_expr(expr) {
        Expr::Lit(Lit::Str(value)) => Some(format!("str:{}", value.value.to_string_lossy())),
        Expr::Lit(Lit::Bool(value)) => Some(format!("bool:{}", value.value)),
        Expr::Lit(Lit::Null(_)) => Some("null".to_string()),
        Expr::Lit(Lit::Num(value)) => Some(numeric_case_key(value.value)),
        Expr::Unary(UnaryExpr { op, arg, .. }) if matches!(op, UnaryOp::Plus | UnaryOp::Minus) => {
            let Expr::Lit(Lit::Num(value)) = unparen_expr(arg) else {
                return None;
            };
            let value = if *op == UnaryOp::Minus {
                -value.value
            } else {
                value.value
            };
            Some(numeric_case_key(value))
        }
        Expr::Lit(Lit::BigInt(value)) => Some(format!("bigint:{}", value.value)),
        _ => None,
    }
}

fn numeric_case_key(value: f64) -> String {
    format!("num:{}:{}", value, value.is_sign_positive())
}

fn unparen_expr(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(paren) => unparen_expr(&paren.expr),
        other => other,
    }
}

/// Convert a ternary expression to an if statement.
fn convert_cond_to_if(span: Span, test: Expr, cons: Box<Expr>, alt: Box<Expr>, mode: Mode) -> Stmt {
    let cons_stmt = convert_cons_branch_to_stmt(*cons, mode);
    let alt_stmt = convert_alt_branch_to_stmt(*alt, mode);

    Stmt::If(IfStmt {
        span,
        test: if_test(Box::new(test)),
        cons: Box::new(cons_stmt),
        alt: Some(Box::new(alt_stmt)),
    })
}

/// Convert the consequent branch of a ternary to a statement.
/// If the cons is itself a ternary, wrap it in a block (not an else-if).
fn convert_cons_branch_to_stmt(expr: Expr, mode: Mode) -> Stmt {
    match expr {
        Expr::Cond(inner) => {
            // Nested ternary in cons position → convert to if, wrapped in a block
            let inner_if = convert_cond_to_if(inner.span, *inner.test, inner.cons, inner.alt, mode);
            Stmt::Block(BlockStmt {
                span: DUMMY_SP,
                ctxt: Default::default(),
                stmts: vec![inner_if],
            })
        }
        other => expr_to_block_stmt(other, mode),
    }
}

/// Convert the alternate branch of a ternary to a statement.
/// If the alt is another ternary/convertible-logical, make it an else-if (not wrapped in block).
fn convert_alt_branch_to_stmt(expr: Expr, mode: Mode) -> Stmt {
    match expr {
        // Another ternary → becomes else-if chain
        Expr::Cond(inner) => {
            convert_cond_to_if(inner.span, *inner.test, inner.cons, inner.alt, mode)
        }
        // Logical AND in alt → convert to if statement (not wrapped in block)
        Expr::Bin(BinExpr {
            span,
            op: BinaryOp::LogicalAnd,
            left,
            right,
        }) if is_action_expr(&right, mode.nested) => Stmt::If(IfStmt {
            span,
            test: if_test(left),
            cons: Box::new(expr_to_block_stmt(*right, mode)),
            alt: None,
        }),
        // Logical OR in alt → convert to if statement
        Expr::Bin(BinExpr {
            span,
            op: BinaryOp::LogicalOr,
            left,
            right,
        }) if is_action_expr(&right, mode.nested) => Stmt::If(IfStmt {
            span,
            test: if_test(negate_expr(*left)),
            cons: Box::new(expr_to_block_stmt(*right, mode)),
            alt: None,
        }),
        // Wrap in block
        other => expr_to_block_stmt(other, mode),
    }
}

/// Wrap an expression in a block statement.
/// Sequence expressions (including paren-wrapped) are expanded into converted statements.
fn expr_to_block_stmt(expr: Expr, mode: Mode) -> Stmt {
    let inner = match expr {
        Expr::Paren(paren) => *paren.expr,
        other => other,
    };
    let stmts = expr_stmts(DUMMY_SP, Box::new(inner), mode);
    Stmt::Block(BlockStmt {
        span: DUMMY_SP,
        ctxt: Default::default(),
        stmts,
    })
}

/// The test of an `if` this pass builds. UnDoubleNegation runs before this
/// pass, so a `!!x && f()` it turns into an `if` would keep the `!!` that
/// UnDoubleNegation drops from every `if` test; drop it here instead.
fn if_test(mut test: Box<Expr>) -> Box<Expr> {
    strip_double_bang(&mut test);
    test
}

/// Negate an expression, removing double negation and flipping equality
/// operators. Relational operators keep the `!` because `!(a < b)` is not
/// `a >= b` when either side is NaN.
fn negate_expr(expr: Expr) -> Box<Expr> {
    match expr {
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Bang,
            arg,
            ..
        }) => arg,
        Expr::Bin(mut bin)
            if matches!(
                bin.op,
                BinaryOp::EqEq | BinaryOp::NotEq | BinaryOp::EqEqEq | BinaryOp::NotEqEq
            ) =>
        {
            bin.op = match bin.op {
                BinaryOp::EqEq => BinaryOp::NotEq,
                BinaryOp::NotEq => BinaryOp::EqEq,
                BinaryOp::EqEqEq => BinaryOp::NotEqEq,
                _ => BinaryOp::EqEqEq,
            };
            Box::new(Expr::Bin(bin))
        }
        expr => Box::new(Expr::Unary(UnaryExpr {
            span: DUMMY_SP,
            op: UnaryOp::Bang,
            arg: Box::new(expr),
        })),
    }
}

/// Accept one binary operator between two simple values as a simple branch
/// (`a.p - b.p`, `a === b`) in [`is_concise_ternary`].
const SIMPLE_BINARY_BRANCHES: bool = true;

/// Whether a returned ternary reads well as it is: this rule then leaves
/// `return t ? a : b` alone instead of splitting it into
/// `if (t) { return a; } return b;`, and UnCurlyBraces leaves the arrow body
/// `() => t ? a : b` as an expression. Both forms behave the same, so this
/// decides readability only.
///
/// Both branches must be simple values: an identifier, `this`, a literal, a
/// member read whose object and computed key are simple values, or a unary
/// operator other than `delete` on a simple value. With
/// [`SIMPLE_BINARY_BRANCHES`], one binary operator between two simple values
/// counts too. A branch that is itself a ternary keeps the split, so a nested
/// chain still becomes an `if` chain or a `switch`, and a branch that calls,
/// assigns, or holds a sequence keeps it as well. The split then checks each
/// consequent on its own: one this predicate accepts stays a ternary, so
/// `return t ? u ? a : b : c` becomes `if (t) { return u ? a : b; } return c;`.
///
/// An `undefined` or `void 0` alternate keeps the split: a minifier writes
/// `if (t) return a;` at the end of a function as `return t ? a : void 0`,
/// and the split gives that back once the trailing `return undefined` is
/// dropped.
///
/// The test may read and call anything. An assignment, update, `delete`,
/// sequence, `yield`, ternary, function, or class in it keeps the split.
pub(crate) fn is_concise_ternary(cond: &CondExpr) -> bool {
    is_simple_branch(&cond.cons)
        && is_simple_branch(&cond.alt)
        && !is_undefined_like(&cond.alt)
        && is_plain_test(&cond.test)
}

/// `undefined` by name or `void` of a literal. A local binding named
/// `undefined` also matches; that only changes the layout chosen.
fn is_undefined_like(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(paren) => is_undefined_like(&paren.expr),
        Expr::Ident(ident) => ident.sym == "undefined",
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Void,
            arg,
            ..
        }) => matches!(unparen_expr(arg), Expr::Lit(_)),
        _ => false,
    }
}

fn is_simple_branch(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(paren) => is_simple_branch(&paren.expr),
        Expr::Bin(bin) if SIMPLE_BINARY_BRANCHES => {
            is_simple_value(&bin.left) && is_simple_value(&bin.right)
        }
        other => is_simple_value(other),
    }
}

fn is_simple_value(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_) | Expr::This(_) | Expr::Lit(_) => true,
        Expr::Paren(paren) => is_simple_value(&paren.expr),
        Expr::Member(member) => is_simple_member(member),
        Expr::OptChain(OptChainExpr { base, .. }) => match base.as_ref() {
            OptChainBase::Member(member) => is_simple_member(member),
            OptChainBase::Call(_) => false,
        },
        Expr::SuperProp(SuperPropExpr { prop, .. }) => match prop {
            SuperProp::Ident(_) => true,
            SuperProp::Computed(key) => is_simple_value(&key.expr),
        },
        Expr::Unary(UnaryExpr { op, arg, .. }) => *op != UnaryOp::Delete && is_simple_value(arg),
        _ => false,
    }
}

fn is_simple_member(member: &MemberExpr) -> bool {
    is_simple_value(&member.obj)
        && match &member.prop {
            MemberProp::Computed(key) => is_simple_value(&key.expr),
            MemberProp::Ident(_) | MemberProp::PrivateName(_) => true,
        }
}

fn is_plain_test(test: &Expr) -> bool {
    struct FindsStatementShape(bool);

    impl Visit for FindsStatementShape {
        fn visit_expr(&mut self, expr: &Expr) {
            match expr {
                Expr::Assign(_)
                | Expr::Update(_)
                | Expr::Seq(_)
                | Expr::Yield(_)
                | Expr::Cond(_)
                | Expr::Arrow(_)
                | Expr::Fn(_)
                | Expr::Class(_)
                | Expr::Unary(UnaryExpr {
                    op: UnaryOp::Delete,
                    ..
                }) => self.0 = true,
                other => other.visit_children_with(self),
            }
        }
    }

    let mut finder = FindsStatementShape(false);
    test.visit_with(&mut finder);
    !finder.0
}

/// Try to split a `return cond ? a : b ? c : d` into
/// `if (cond) { return a; } if (b) { return c; } return d;`
/// Only converts if the top-level expression is a ternary.
fn try_split_return_ternary(expr: Expr, return_span: Span, mode: Mode) -> Option<Vec<Stmt>> {
    let Expr::Cond(cond) = expr else {
        return None;
    };

    if let Some(switch_stmt) = try_cond_to_switch_return(&cond, return_span, mode) {
        return Some(vec![switch_stmt]);
    }

    let mut stmts = Vec::new();
    build_return_chain(
        cond.span,
        *cond.test,
        cond.cons,
        cond.alt,
        &mut stmts,
        return_span,
        mode,
    );
    Some(stmts)
}

/// `cond_span` is the span of the ternary this `if` replaces.
fn build_return_chain(
    cond_span: Span,
    test: Expr,
    cons: Box<Expr>,
    alt: Box<Expr>,
    stmts: &mut Vec<Stmt>,
    span: Span,
    mode: Mode,
) {
    // if (test) { return cons; }
    stmts.push(Stmt::If(IfStmt {
        span: cond_span,
        test: if_test(Box::new(test)),
        cons: Box::new(Stmt::Block(BlockStmt {
            span: DUMMY_SP,
            ctxt: Default::default(),
            stmts: return_stmts_from_expr(*cons, span, mode),
        })),
        alt: None,
    }));

    // Recurse or emit final return
    match *alt {
        Expr::Cond(next_cond) => {
            build_return_chain(
                next_cond.span,
                *next_cond.test,
                next_cond.cons,
                next_cond.alt,
                stmts,
                span,
                mode,
            );
        }
        other => stmts.extend(return_stmts(span, Box::new(other), mode)),
    }
}

/// The body of the `if` a return ternary's consequent becomes. A consequent
/// ternary splits again unless [`is_concise_ternary`] keeps it, the same
/// choice a `return` of it on its own gets.
fn return_stmts_from_expr(expr: Expr, span: Span, mode: Mode) -> Vec<Stmt> {
    match expr {
        Expr::Cond(ref cond) if !is_concise_ternary(cond) => {
            try_split_return_ternary(expr, span, mode).expect("checked it is Cond above")
        }
        other => return_stmts(span, Box::new(other), mode),
    }
}

/// `return arg`, with a sequence branch split the way SimplifySequence splits
/// it: `return (a(), 1)` becomes `a(); return 1;`. SimplifySequence has
/// already run when this rule splits a return ternary, so a sequence left in
/// a branch would otherwise stay in the output. The split-off statements get
/// the same conversion as any other statement of this pass.
fn return_stmts(span: Span, arg: Box<Expr>, mode: Mode) -> Vec<Stmt> {
    if !is_seq(&arg) {
        return vec![Stmt::Return(ReturnStmt {
            span,
            arg: Some(arg),
        })];
    }
    split_return(span, arg)
        .into_iter()
        .flat_map(|stmt| match stmt {
            Stmt::Expr(ExprStmt { span, expr }) => expr_stmts(span, expr, mode),
            // `return (c = v, t ? a : b)`: the trailing return can itself be
            // a return ternary to split.
            other => convert_stmt(other, mode),
        })
        .collect()
}

/// The statements for evaluating `expr` for its effects, flat in the way
/// SimplifySequence and UnAssignmentMerging leave statements: a sequence
/// becomes one statement per element, `(a = e).p = v` becomes
/// `a = e; a.p = v;`, a chain UnAssignmentMerging accepts (`a = b = 0`)
/// becomes `b = 0; a = 0;`, and each statement then gets this pass's
/// conversion. Both rules have already run when this pass builds a block, so
/// a statement left unflattened here would stay so.
fn expr_stmts(span: Span, expr: Box<Expr>, mode: Mode) -> Vec<Stmt> {
    match *expr {
        Expr::Paren(paren) => expr_stmts(span, paren.expr, mode),
        Expr::Seq(seq) => seq
            .exprs
            .into_iter()
            .flat_map(|expr| expr_stmts(span, expr, mode))
            .collect(),
        other => {
            if let Some(assignment_merging) = mode.split_rereads {
                if let Some(stmts) = try_split_assign_member(&other, span) {
                    return stmts;
                }
                if is_chained_assignment(&other) {
                    return assignment_merging.split_chained_assignment(Stmt::Expr(ExprStmt {
                        span,
                        expr: Box::new(other),
                    }));
                }
            }
            // The value is discarded from here on: `!function () {}()` gets
            // the shape UnIife gives such a statement, since both passes of
            // this rule run after it.
            let mut stmt = ExprStmt {
                span,
                expr: Box::new(other),
            };
            drop_discarded_iife_prefix(&mut stmt);
            convert_stmt(Stmt::Expr(stmt), mode)
        }
    }
}

/// Move the leading elements of a sequence test out in front of the `if`
/// built from it: `(a(), b) && c()` becomes `a(); if (b) { c(); }`.
fn lift_test_prefix(span: Span, test: Box<Expr>, mode: Mode) -> (Vec<Stmt>, Box<Expr>) {
    match *test {
        Expr::Paren(paren) if is_seq(&paren.expr) => lift_test_prefix(span, paren.expr, mode),
        Expr::Seq(mut seq) if seq.exprs.len() > 1 => {
            let last = seq.exprs.pop().expect("sequence length checked");
            let prefix = seq
                .exprs
                .into_iter()
                .flat_map(|expr| expr_stmts(span, expr, mode))
                .collect();
            (prefix, last)
        }
        other => (Vec::new(), Box::new(other)),
    }
}

fn is_chained_assignment(expr: &Expr) -> bool {
    matches!(expr, Expr::Assign(assign) if matches!(*assign.right, Expr::Assign(_)))
}

fn is_seq(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(paren) => is_seq(&paren.expr),
        Expr::Seq(_) => true,
        _ => false,
    }
}
