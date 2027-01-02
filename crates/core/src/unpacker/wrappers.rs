use swc_core::atoms::Atom;
use swc_core::common::{Mark, Span, Spanned, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowExpr, ArrowFunctionBody, AssignOp, AssignTarget, CallExpr, Callee, Decl, Expr, ExprStmt,
    FnExpr, Function, FunctionBody, Ident, Module, ModuleItem, ParenExpr, Pat, ReturnStmt, SeqExpr,
    SimpleAssignTarget, Stmt, UnaryOp, VarDecl, VarDeclKind, VarDeclarator,
};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{Visit, VisitMutWith, VisitWith};

use crate::collections::HashSet;
use crate::rules::decl_utils::collect_pat_names;
use crate::utils::paren::{strip_parens, strip_parens_mut};

/// The body of a bundle wrapper, as a module of its own.
pub(super) struct UnwrapCandidate<'a> {
    pub module: Module,
    /// Names the wrapper's factory took as parameters. The body lost their
    /// values, so a detector that keeps the body's code needs them bound.
    factory_params: Vec<Atom>,
    /// The top-level statements of the input and the wrapper's index among
    /// them, while `module` lacks the ones beside the wrapper.
    beside: Option<(&'a [ModuleItem], usize)>,
}

impl UnwrapCandidate<'_> {
    /// Whether the input holds code beside the wrapper (a raw banner or
    /// footer, other scripts) that `module` lacks.
    pub(super) fn lacks_code_beside(&self) -> bool {
        self.beside.is_some()
    }

    /// Put the code beside the wrapper around its body, where the wrapper
    /// stood. That code runs with the bundle, so a detector has to see it as
    /// the code around the bundle instead of dropping it.
    pub(super) fn add_code_beside(&mut self) {
        if let Some((body, idx)) = self.beside.take() {
            splice_wrapper_siblings(&mut self.module, body, idx);
        }
    }

    /// Whether the body reads a factory parameter that nothing binds any
    /// more. A parameter named like a CommonJS global reads that global.
    pub(super) fn reads_lost_params(&self) -> bool {
        let params: HashSet<&Atom> = self
            .factory_params
            .iter()
            .filter(|name| !matches!(name.as_ref(), "exports" | "module" | "require"))
            .collect();
        if params.is_empty() {
            return false;
        }
        let mut module = self.module.clone();
        let unresolved_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
        let mut finder = FreeNameFinder {
            names: params,
            unresolved: SyntaxContext::empty().apply_mark(unresolved_mark),
            found: false,
        };
        module.visit_with(&mut finder);
        finder.found
    }
}

struct FreeNameFinder<'a> {
    names: HashSet<&'a Atom>,
    unresolved: SyntaxContext,
    found: bool,
}

impl Visit for FreeNameFinder<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        self.found |= ident.ctxt == self.unresolved && self.names.contains(&ident.sym);
    }
}

/// The bodies of the bundle wrappers among `module`'s top-level statements.
///
/// Built one at a time: a file can hold hundreds of wrappers (every
/// `define()` of a RequireJS bundle is one), so a candidate must not outlive
/// its turn, nor copy the rest of the file before its own body looks like a
/// bundle.
pub(super) fn unwrap_candidates(module: &Module) -> impl Iterator<Item = UnwrapCandidate<'_>> {
    let wrapped = (0..module.body.len()).flat_map(|idx| wrapper_candidates(&module.body, idx));
    let plain = std::iter::once_with(|| {
        let mut plain = Vec::new();
        collect_plain_iife_module_candidate(module, &mut plain);
        plain
    })
    .flatten()
    .map(|module| UnwrapCandidate {
        module,
        factory_params: Vec::new(),
        beside: None,
    });
    wrapped.chain(plain)
}

fn wrapper_candidates(body: &[ModuleItem], idx: usize) -> Vec<UnwrapCandidate<'_>> {
    let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = &body[idx] else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for factory in [umd_factory(expr), amd_define_factory(expr)]
        .into_iter()
        .flatten()
    {
        let mut bodies = Vec::new();
        collect_factory_expr_candidates(factory, &mut bodies);
        candidates.extend(bodies.into_iter().map(|module| UnwrapCandidate {
            module,
            factory_params: factory_param_names(factory),
            beside: (body.len() > 1).then_some((body, idx)),
        }));
    }
    candidates
}

fn factory_param_names(factory: &Expr) -> Vec<Atom> {
    let mut names = HashSet::default();
    match factory {
        Expr::Fn(FnExpr { function, .. }) => {
            for param in &function.params {
                collect_pat_names(&param.pat, &mut names);
            }
        }
        Expr::Arrow(arrow) => {
            for param in &arrow.params {
                collect_pat_names(param, &mut names);
            }
        }
        _ => {}
    }
    names.into_iter().collect()
}

// Plain IIFEs are much broader than UMD/AMD wrapper shapes, so only accept one
// when it owns the entire parsed module. Otherwise a successful inner detector
// would silently discard sibling top-level statements.
fn collect_plain_iife_module_candidate(module: &Module, candidates: &mut Vec<Module>) {
    let [item] = module.body.as_slice() else {
        return;
    };
    match item {
        ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) => {
            collect_plain_iife_candidates(expr, candidates);
        }
        // var app = (() => { ... })();  — esbuild --global-name / rollup
        // iife output assigns the wrapper result to a global.
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) => {
            let [declarator] = var_decl.decls.as_slice() else {
                return;
            };
            if !matches!(declarator.name, Pat::Ident(_)) {
                return;
            }
            if let Some(init) = &declarator.init {
                collect_plain_iife_candidates(init, candidates);
            }
        }
        _ => {}
    }
}

// Zero-arg IIFE wrapper around an entire bundle: `(() => { ... })();`,
// `(function () { ... })();`, or `!function () { ... }();`. esbuild's
// --format=iife (the browser default) and rollup's iife output emit this
// shape. The body becomes a detection candidate; a trailing `return X;`
// (named-global form) becomes `X;` so its startup/effects still run even
// though the wrapper result itself is not represented by the module graph.
fn collect_plain_iife_candidates(expr: &Expr, candidates: &mut Vec<Module>) {
    let Some(call) = top_level_call(expr) else {
        return;
    };
    if !call.args.is_empty() {
        return;
    }
    let Some(body) = plain_iife_callee_body(&call.callee) else {
        return;
    };

    let stmts = body.stmts.as_slice();
    if super::stmts_have_function_level_special_bindings(stmts) {
        return;
    }
    let mut inner = stmts.to_vec();
    if let Some(Stmt::Return(return_stmt)) = inner.last_mut() {
        if let Some(arg) = return_stmt.arg.take() {
            *inner.last_mut().expect("terminal return is present") = Stmt::Expr(ExprStmt {
                span: return_stmt.span,
                expr: arg,
            });
        } else {
            inner.pop();
        }
    }
    if inner.is_empty() || super::stmts_have_function_level_return(&inner) {
        return;
    }
    candidates.push(module_from_stmts(inner));
}

fn plain_iife_callee_body(callee: &Callee) -> Option<&FunctionBody> {
    let Callee::Expr(callee_expr) = callee else {
        return None;
    };
    match strip_parens(callee_expr) {
        Expr::Fn(FnExpr {
            ident: None,
            function,
        }) if !function.is_async && !function.is_generator && function.params.is_empty() => {
            function.body.as_ref()
        }
        Expr::Arrow(arrow) if !arrow.is_async && arrow.params.is_empty() => {
            let ArrowFunctionBody::FunctionBody(body) = &*arrow.body else {
                return None;
            };
            Some(body)
        }
        _ => None,
    }
}

/// Tries Bun's compiled CommonJS container by moving its body into the
/// detector candidate instead of cloning the entire embedded bundle.
///
/// A rejected candidate is restored exactly so an ordinary function with the
/// same parameter names still follows the plain-source fallback.
pub(super) fn try_detect_bun_compile_candidate<T>(
    module: &mut Module,
    mut detect: impl FnMut(Module) -> Result<T, Module>,
) -> Option<T> {
    for item in &mut module.body {
        let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = item else {
            continue;
        };
        let Some(body) = bun_compile_body_mut(expr) else {
            continue;
        };
        let body_span = body.span;
        let mut candidate = module_from_stmts(std::mem::take(&mut body.stmts));
        candidate.span = body_span;
        let candidate = match detect(candidate) {
            Ok(result) => return Some(result),
            Err(candidate) => candidate,
        };
        body.stmts = candidate
            .body
            .into_iter()
            .map(|item| match item {
                ModuleItem::Stmt(stmt) => stmt,
                ModuleItem::ModuleDecl(_) => {
                    unreachable!("Bun wrapper candidates contain statements only")
                }
            })
            .collect();
    }
    None
}

fn bun_compile_body_mut(expr: &mut Box<Expr>) -> Option<&mut FunctionBody> {
    let Expr::Fn(FnExpr { function, .. }) = strip_parens_mut(expr) else {
        return None;
    };
    if function.is_async || function.is_generator {
        return None;
    }
    let params = function
        .params
        .iter()
        .map(|param| pat_ident_sym(&param.pat))
        .collect::<Option<Vec<_>>>()?;
    let expected = ["exports", "require", "module", "__filename", "__dirname"];
    if params.len() != expected.len()
        || params
            .iter()
            .zip(expected)
            .any(|(actual, expected)| actual.as_ref() != expected)
    {
        return None;
    }
    function.body.as_mut()
}

fn umd_factory(expr: &Expr) -> Option<&Expr> {
    let call = top_level_call(expr)?;
    let (wrapper_params, wrapper_body) = wrapper_callee_parts(&call.callee)?;
    let factory_sym = wrapper_params.get(1)?;
    if !body_looks_like_umd_wrapper(wrapper_body, factory_sym) {
        return None;
    }

    let factory_arg = call.args.get(1)?;
    if factory_arg.spread.is_some() {
        return None;
    }
    Some(strip_parens(&factory_arg.expr))
}

fn amd_define_factory(expr: &Expr) -> Option<&Expr> {
    let call = top_level_call(expr)?;
    let Callee::Expr(callee_expr) = &call.callee else {
        return None;
    };
    let Expr::Ident(callee_ident) = strip_parens(callee_expr) else {
        return None;
    };
    if callee_ident.sym.as_ref() != "define" {
        return None;
    }

    let factory_arg = call.args.iter().rev().find(|arg| {
        arg.spread.is_none()
            && matches!(
                strip_parens(&arg.expr),
                Expr::Fn(_) | Expr::Arrow(_) | Expr::Call(_) | Expr::Unary(_)
            )
    })?;
    Some(strip_parens(&factory_arg.expr))
}

fn top_level_call(expr: &Expr) -> Option<&CallExpr> {
    match strip_parens(expr) {
        Expr::Call(call) => Some(call),
        Expr::Unary(unary) if matches!(unary.op, UnaryOp::Bang) => match strip_parens(&unary.arg) {
            Expr::Call(call) => Some(call),
            _ => None,
        },
        _ => None,
    }
}

fn wrapper_callee_parts(callee: &Callee) -> Option<(Vec<Atom>, &FunctionBody)> {
    let Callee::Expr(callee_expr) = callee else {
        return None;
    };
    match strip_parens(callee_expr) {
        Expr::Fn(FnExpr { function, .. }) => function_parts(function),
        Expr::Arrow(arrow) => arrow_parts(arrow),
        _ => None,
    }
}

fn function_parts(function: &Function) -> Option<(Vec<Atom>, &FunctionBody)> {
    let params = function
        .params
        .iter()
        .filter_map(|param| pat_ident_sym(&param.pat))
        .collect();
    Some((params, function.body.as_ref()?))
}

fn arrow_parts(arrow: &ArrowExpr) -> Option<(Vec<Atom>, &FunctionBody)> {
    let params = arrow.params.iter().filter_map(pat_ident_sym).collect();
    let ArrowFunctionBody::FunctionBody(body) = &*arrow.body else {
        return None;
    };
    Some((params, body))
}

fn pat_ident_sym(pat: &Pat) -> Option<Atom> {
    match pat {
        Pat::Ident(binding) => Some(binding.sym.clone()),
        _ => None,
    }
}

pub(super) fn body_looks_like_umd_wrapper(body: &FunctionBody, factory_sym: &Atom) -> bool {
    let mut visitor = UmdWrapperUseVisitor {
        factory_sym,
        seen_factory_call: false,
        seen_define: false,
        seen_exports: false,
        seen_module: false,
    };
    body.visit_with(&mut visitor);
    visitor.seen_factory_call
        && (visitor.seen_define || visitor.seen_exports || visitor.seen_module)
}

struct UmdWrapperUseVisitor<'a> {
    factory_sym: &'a Atom,
    seen_factory_call: bool,
    seen_define: bool,
    seen_exports: bool,
    seen_module: bool,
}

impl Visit for UmdWrapperUseVisitor<'_> {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee_expr) = &call.callee {
            if let Expr::Ident(ident) = strip_parens(callee_expr) {
                if &ident.sym == self.factory_sym {
                    self.seen_factory_call = true;
                }
            }
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        match ident.sym.as_ref() {
            "define" => self.seen_define = true,
            "exports" => self.seen_exports = true,
            "module" => self.seen_module = true,
            _ => {}
        }
    }
}

fn collect_factory_expr_candidates(expr: &Expr, candidates: &mut Vec<Module>) {
    match strip_parens(expr) {
        Expr::Fn(FnExpr { function, .. }) => collect_function_candidates(function, candidates),
        Expr::Arrow(arrow) => collect_arrow_candidates(arrow, candidates),
        expr => push_expr_candidate(expr, candidates),
    }
}

fn collect_function_candidates(function: &Function, candidates: &mut Vec<Module>) {
    let Some(body) = &function.body else {
        return;
    };
    if function.params.is_empty() && !function.is_async && !function.is_generator {
        if let Some(body) = hoisted_return_body(body) {
            // The factory, called as the wrapper calls it, with its
            // declarations back in place.
            let span = body.span;
            let factory = Expr::Fn(FnExpr {
                ident: None,
                function: Box::new(Function {
                    body: Some(body),
                    ..function.clone()
                }),
            });
            push_expr_candidate(
                &Expr::Call(CallExpr {
                    span,
                    callee: Callee::Expr(Box::new(Expr::Paren(ParenExpr {
                        span,
                        expr: Box::new(factory),
                    }))),
                    ..Default::default()
                }),
                candidates,
            );
            return;
        }
    }
    collect_block_candidates(body, candidates);
}

/// Terser's form of a factory that returns its bundle: the declarations
/// become assignments at the head of the returned sequence, and the `var`
/// is left after the return,
/// `return t = {…}, n = {}, function e(r) {…}(1); var t, n`. Since the
/// assignments run first, in order, putting them back as the `var`'s
/// initializers before the return runs the same code:
/// `var t = {…}, n = {}; return function e(r) {…}(1)`. `None` for any
/// other body.
fn hoisted_return_body(body: &FunctionBody) -> Option<FunctionBody> {
    let [Stmt::Return(ret), rest @ ..] = body.stmts.as_slice() else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let mut decls: Vec<VarDeclarator> = Vec::new();
    for stmt in rest {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            return None;
        };
        if var.kind != VarDeclKind::Var {
            return None;
        }
        for decl in &var.decls {
            if decl.init.is_some() || !matches!(decl.name, Pat::Ident(_)) {
                return None;
            }
            decls.push(decl.clone());
        }
    }
    let Expr::Seq(seq) = strip_parens(ret.arg.as_deref()?) else {
        return None;
    };
    let mut moved = 0;
    for element in &seq.exprs {
        let Expr::Assign(assign) = strip_parens(element) else {
            break;
        };
        if assign.op != AssignOp::Assign {
            break;
        }
        let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left else {
            break;
        };
        let Some(decl) = decls
            .iter_mut()
            .find(|decl| matches!(&decl.name, Pat::Ident(name) if name.sym == target.sym))
        else {
            break;
        };
        if decl.init.is_some() {
            break;
        }
        decl.init = Some(assign.right.clone());
        decl.span = assign.span;
        moved += 1;
    }
    let remaining = &seq.exprs[moved..];
    if moved == 0 || remaining.is_empty() {
        return None;
    }
    let arg = match remaining {
        [only] => only.clone(),
        _ => Box::new(Expr::Seq(SeqExpr {
            span: Span::new(remaining[0].span().lo, seq.span.hi),
            exprs: remaining.to_vec(),
        })),
    };
    let var_span = Span::new(seq.exprs[0].span().lo, seq.exprs[moved - 1].span().hi);
    Some(FunctionBody {
        span: body.span,
        stmts: vec![
            Stmt::Decl(Decl::Var(Box::new(VarDecl {
                span: var_span,
                kind: VarDeclKind::Var,
                decls,
                ..Default::default()
            }))),
            Stmt::Return(ReturnStmt {
                span: ret.span,
                arg: Some(arg),
            }),
        ],
    })
}

fn collect_arrow_candidates(arrow: &ArrowExpr, candidates: &mut Vec<Module>) {
    match &*arrow.body {
        ArrowFunctionBody::FunctionBody(body) => collect_block_candidates(body, candidates),
        ArrowFunctionBody::Expr(expr) => push_expr_candidate(strip_parens(expr), candidates),
    }
}

fn collect_block_candidates(body: &FunctionBody, candidates: &mut Vec<Module>) {
    if let [Stmt::Return(ReturnStmt {
        arg: Some(expr), ..
    })] = body.stmts.as_slice()
    {
        push_expr_candidate(strip_parens(expr), candidates);
        return;
    }

    if body
        .stmts
        .iter()
        .all(|stmt| !matches!(stmt, Stmt::Return(_)))
    {
        candidates.push(module_from_stmts(body.stmts.clone()));
    }
}

/// Put the module items before and after `body[idx]` (the wrapper statement)
/// around `candidate`'s statements.
fn splice_wrapper_siblings(candidate: &mut Module, body: &[ModuleItem], idx: usize) {
    let inner = std::mem::take(&mut candidate.body);
    candidate.body = body[..idx]
        .iter()
        .cloned()
        .chain(inner)
        .chain(body[idx + 1..].iter().cloned())
        .collect();
    let (Some(first), Some(last)) = (candidate.body.first(), candidate.body.last()) else {
        return;
    };
    if first.span().lo.0 != 0 && last.span().hi.0 != 0 {
        candidate.span = Span::new(first.span().lo, last.span().hi);
    }
}

fn push_expr_candidate(expr: &Expr, candidates: &mut Vec<Module>) {
    let expr = strip_parens(expr);
    candidates.push(module_from_stmts(vec![Stmt::Expr(ExprStmt {
        span: expr.span(),
        expr: Box::new(expr.clone()),
    })]));
}

/// Candidates keep a real span covering their statements: downstream
/// detection looks up the candidate's source file through `module.span`
/// (e.g. esbuild path-comment hints), and a `DUMMY_SP` module panics there.
fn module_from_stmts(stmts: Vec<Stmt>) -> Module {
    let span = match (stmts.first(), stmts.last()) {
        (Some(first), Some(last)) if first.span().lo.0 != 0 && last.span().hi.0 != 0 => {
            Span::new(first.span().lo, last.span().hi)
        }
        _ => DUMMY_SP,
    };
    Module {
        span,
        body: stmts.into_iter().map(ModuleItem::Stmt).collect(),
        shebang: None,
    }
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, SourceMap, GLOBALS};

    use super::{try_detect_bun_compile_candidate, unwrap_candidates};

    #[test]
    fn a_candidate_holds_only_its_own_body_until_the_code_beside_it_is_added() {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let wrappers = 50;
            let source: String = (0..wrappers)
                .map(|idx| format!("define(\"m{idx}\", [], function () {{ a({idx}); b(); }});\n"))
                .collect();
            let module = crate::unpacker::parse_es_module(&source, "defines.js", cm)
                .expect("fixture should parse");

            let mut seen = 0;
            for (idx, mut candidate) in unwrap_candidates(&module).enumerate() {
                assert!(candidate.lacks_code_beside());
                assert_eq!(candidate.module.body.len(), 2);

                let own = candidate.module.body.clone();
                candidate.add_code_beside();
                assert!(!candidate.lacks_code_beside());
                let body = &candidate.module.body;
                assert_eq!(body.len(), wrappers - 1 + own.len());
                assert_eq!(body[..idx], module.body[..idx]);
                assert_eq!(body[idx..idx + own.len()], own);
                assert_eq!(body[idx + own.len()..], module.body[idx + 1..]);
                seen += 1;
            }
            assert_eq!(seen, wrappers);
        });
    }

    #[test]
    fn rejected_bun_compile_candidate_restores_moved_body() {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let mut module = crate::unpacker::parse_es_module(
                r#"
                (function(exports, require, module, __filename, __dirname) {
                    const value = 1;
                    module.exports = value;
                })
                "#,
                "bun-wrapper.js",
                cm,
            )
            .expect("fixture should parse");

            let mut rejected_body_len = 0;
            let rejected = try_detect_bun_compile_candidate(&mut module, |candidate| {
                rejected_body_len = candidate.body.len();
                Err::<(), _>(candidate)
            });
            assert!(rejected.is_none());
            assert_eq!(rejected_body_len, 2);

            let accepted =
                try_detect_bun_compile_candidate(&mut module, |candidate| Ok(candidate.body.len()));
            assert_eq!(accepted, Some(2), "rejected body should be restored");
        });
    }
}
