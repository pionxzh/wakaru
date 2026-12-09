//! esbuild's dynamic-require helper restored to `require`.
//!
//! An ES module bundle has no `require`, so esbuild routes each `require`
//! call it does not bundle (an external specifier, a variable one) through
//! a helper that calls the host's `require` when there is one and throws
//! otherwise (producer esbuild@0.25 `--bundle`, formats esm and iife,
//! minified or not):
//!
//! ```js
//! var __require = ((x) => typeof require !== "undefined" ? require : ...)(function(x) {
//!   if (typeof require !== "undefined") return require.apply(this, arguments);
//!   throw Error('Dynamic require of "' + x + '" is not supported');
//! });
//! var lib = __require("lib");
//! ```
//!
//! [`plan_dynamic_require`] finds such a helper, proven by its body as the
//! heuristic splitter proves it, and [`DynamicRequirePlan::apply`] writes each
//! call as the `require` call the source made and drops the declaration.
//! Where the host has no `require`, the restored call throws a
//! `ReferenceError` instead of the helper's `Error`.
//!
//! The helper is restored only when every use is a direct call and the
//! global `require` is what each call would reach. A use of any other kind
//! (passed as a value, `__require.resolve`, a write, an export), or a call
//! inside a function that sees a local `require` binding, keeps the helper
//! and every one of its calls.

use swc_core::atoms::Atom;
use swc_core::common::{Mark, SyntaxContext};
use swc_core::ecma::ast::{
    ArrowExpr, CallExpr, Callee, Decl, Expr, Function, Ident, Module, ModuleItem, Pat, Stmt,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::collections::{HashMap, HashSet};
use crate::unpacker::scope_hoist::is_esbuild_dynamic_require_helper;
use crate::unpacker::BindingId;

use super::lazy_import::binding_of;

/// Helpers to restore and the spans of their calls.
pub(super) struct DynamicRequirePlan {
    helpers: HashSet<Atom>,
    calls: HashSet<(u32, u32)>,
}

/// Find the restorable dynamic-require helpers of a bundle whose resolved
/// AST is `analysis_module`.
pub(super) fn plan_dynamic_require(
    analysis_module: &Module,
    unresolved_mark: Mark,
) -> Option<DynamicRequirePlan> {
    let helpers: Vec<BindingId> = analysis_module
        .body
        .iter()
        .filter_map(|item| match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => Some(var),
            _ => None,
        })
        .flat_map(|var| &var.decls)
        .filter_map(|decl| {
            let Pat::Ident(binding) = &decl.name else {
                return None;
            };
            is_esbuild_dynamic_require_helper(decl.init.as_deref()?)
                .then(|| binding_of(&binding.id))
        })
        .collect();
    if helpers.is_empty() {
        return None;
    }

    let mut uses = HelperUses {
        helpers: &helpers,
        unresolved_mark,
        scopes: Vec::new(),
        next_scope: 0,
        shadowing_scopes: HashSet::default(),
        top_level_shadowed: false,
        calls: HashMap::default(),
        other_uses: HashMap::default(),
    };
    analysis_module.visit_with(&mut uses);
    if uses.top_level_shadowed {
        return None;
    }

    let mut plan = DynamicRequirePlan {
        helpers: HashSet::default(),
        calls: HashSet::default(),
    };
    for helper in &helpers {
        let calls = uses.calls.remove(helper).unwrap_or_default();
        // The declaration is the one use that is not a call.
        if uses.other_uses.get(helper).copied().unwrap_or(0) != 1
            || calls.iter().any(|(span, scopes)| {
                span.0 == 0
                    || scopes
                        .iter()
                        .any(|scope| uses.shadowing_scopes.contains(scope))
            })
        {
            continue;
        }
        plan.helpers.insert(helper.0.clone());
        plan.calls.extend(calls.into_iter().map(|(span, _)| span));
    }
    (!plan.helpers.is_empty()).then_some(plan)
}

impl DynamicRequirePlan {
    /// Rewrite `module`, the bundle or its resolved clone (the two share
    /// item layout and spans). `require_ctxt` is the context the restored
    /// `require` takes: the unresolved one in the resolved clone.
    pub(super) fn apply(&self, module: &mut Module, require_ctxt: SyntaxContext) {
        module.visit_mut_with(&mut CallRewriter {
            plan: self,
            require_ctxt,
        });
        module.body.retain_mut(|item| {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
                return true;
            };
            let before = var.decls.len();
            var.decls.retain(|decl| {
                !matches!(&decl.name, Pat::Ident(binding)
                    if self.helpers.contains(&binding.id.sym)
                        && decl.init.as_deref().is_some_and(is_esbuild_dynamic_require_helper))
            });
            var.decls.len() == before || !var.decls.is_empty()
        });
    }
}

/// Collects each helper's calls with the function scopes around them, and
/// the scopes a local `require` binding is declared or read in.
struct HelperUses<'a> {
    helpers: &'a [BindingId],
    unresolved_mark: Mark,
    /// Ids of the functions and arrows around the current node.
    scopes: Vec<usize>,
    next_scope: usize,
    /// Functions that mention a local `require`. A binding's scope lies
    /// inside the nearest function around its declaration, so a call outside
    /// every such function reaches the global `require`.
    shadowing_scopes: HashSet<usize>,
    /// A local `require` outside every function.
    top_level_shadowed: bool,
    calls: HashMap<BindingId, Vec<((u32, u32), Vec<usize>)>>,
    other_uses: HashMap<BindingId, usize>,
}

impl HelperUses<'_> {
    fn enter_scope(&mut self) {
        self.scopes.push(self.next_scope);
        self.next_scope += 1;
    }

    fn helper(&self, ident: &Ident) -> Option<BindingId> {
        let binding = binding_of(ident);
        self.helpers.contains(&binding).then_some(binding)
    }
}

impl Visit for HelperUses<'_> {
    fn visit_function(&mut self, function: &Function) {
        self.enter_scope();
        function.visit_children_with(self);
        self.scopes.pop();
    }

    fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
        self.enter_scope();
        arrow.visit_children_with(self);
        self.scopes.pop();
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee) = &call.callee {
            if let Expr::Ident(ident) = &**callee {
                if let Some(helper) = self.helper(ident) {
                    self.calls
                        .entry(helper)
                        .or_default()
                        .push(((call.span.lo.0, call.span.hi.0), self.scopes.clone()));
                    call.args.visit_with(self);
                    return;
                }
            }
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if let Some(helper) = self.helper(ident) {
            *self.other_uses.entry(helper).or_default() += 1;
        } else if ident.sym == "require" && ident.ctxt.outer() != self.unresolved_mark {
            match self.scopes.last() {
                Some(scope) => {
                    self.shadowing_scopes.insert(*scope);
                }
                None => self.top_level_shadowed = true,
            }
        }
    }
}

struct CallRewriter<'a> {
    plan: &'a DynamicRequirePlan,
    require_ctxt: SyntaxContext,
}

impl VisitMut for CallRewriter<'_> {
    fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
        call.visit_mut_children_with(self);
        if !self.plan.calls.contains(&(call.span.lo.0, call.span.hi.0)) {
            return;
        }
        let Callee::Expr(callee) = &mut call.callee else {
            return;
        };
        let Expr::Ident(ident) = &mut **callee else {
            return;
        };
        if self.plan.helpers.contains(&ident.sym) {
            *ident = Ident::new("require".into(), ident.span, self.require_ctxt);
        }
    }
}
