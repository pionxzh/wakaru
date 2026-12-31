//! Separates a reused webpack factory parameter from its runtime value with
//! every write left in place.
//!
//! Minifiers reuse a factory parameter as a temp once its last runtime use is
//! done: `t.kind = ((n = {})[t.A] = 0, n)`. This module walks the factory body
//! in evaluation order and decides for each reference whether the parameter
//! still holds the value webpack passed or already holds a value the factory
//! wrote. The first group takes the canonical runtime name, the second a new
//! module-local `var`. A reference that can see either value makes the split
//! fail.

use swc_core::atoms::Atom;
use swc_core::common::{Mark, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, BinaryOp, CallExpr, Callee, Decl, Expr, ExprOrSpread,
    ForHead, Ident, MemberExpr, MemberProp, Module, ModuleDecl, ModuleItem, OptChainBase, Pat,
    Prop, PropName, PropOrSpread, SimpleAssignTarget, Stmt, SwitchCase, UpdateExpr, VarDeclOrExpr,
    VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use super::webpack_common::{
    canonicalize_static_loader_call, fresh_runtime_value_name, has_hoisted_function_capture,
    var_binding_declaration_item, BindingFinder, FactoryRuntimeParameter, ReusedLoaderModuleIds,
    ReusedRuntimeParameter,
};
use crate::analysis::binding_uses::{BindingId, BindingUseIndex};
use crate::rules::eval_utils::DirectEvalPresence;
use crate::rules::rename_utils::{
    collect_free_reference_names, collect_module_names, rename_bindings_in_module, BindingRename,
};
use crate::utils::paren::strip_parens;

/// Returns whether every reference was assigned to one of the two lifetimes.
/// `module` is unchanged otherwise.
pub(super) fn split_reused_parameter_in_place(
    module: &mut Module,
    parameter: &ReusedRuntimeParameter,
    unresolved_mark: Mark,
    module_ids: &ReusedLoaderModuleIds<'_>,
) -> bool {
    let canonical = parameter.kind.canonical_name();
    let target = &parameter.binding;
    // A hoisted function can run on either side of the first write.
    if parameter.source.as_ref() == canonical || has_hoisted_function_capture(module, target) {
        return false;
    }
    let mut eval = DirectEvalPresence::default();
    module.visit_with(&mut eval);
    if eval.found {
        return false;
    }

    let mut used_names = collect_module_names(module);
    used_names.extend(collect_free_reference_names(module, unresolved_mark));

    let mut candidate = module.clone();
    let mut splitter = LifetimeSplitter {
        target,
        kind: parameter.kind,
        canonical_ctxt: SyntaxContext::empty().apply_mark(unresolved_mark),
        module_ids,
        value: ParameterValue::Runtime,
        reads_runtime_value: false,
        valid: true,
    };
    let mut first_write = None;
    for (index, item) in candidate.body.iter_mut().enumerate() {
        splitter.visit_item(item);
        if !splitter.valid {
            return false;
        }
        if first_write.is_none() && splitter.value != ParameterValue::Runtime {
            first_write = Some(index);
        }
    }
    let Some(first_write) = first_write else {
        return false;
    };
    if splitter.reads_runtime_value && used_names.contains(&Atom::from(canonical)) {
        return false;
    }

    let local_name = fresh_runtime_value_name(&parameter.source, &mut used_names);
    // `var param = value` declares the local where it stands.
    if !BindingUseIndex::collect(&candidate).has_declaration(target) {
        candidate.body.insert(
            first_write,
            var_binding_declaration_item(Ident::new(target.0.clone(), DUMMY_SP, target.1)),
        );
    }
    rename_bindings_in_module(
        &mut candidate,
        &[BindingRename {
            old: target.clone(),
            new: local_name,
        }],
    );
    let remaining = BindingUseIndex::collect(&candidate);
    if remaining.use_count(target) != 0 || remaining.has_declaration(target) {
        return false;
    }
    *module = candidate;
    true
}

/// What the parameter holds at one point of the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParameterValue {
    /// The value webpack passed, on every path here.
    Runtime,
    /// A value the factory wrote, on every path here. No later point can hold
    /// the runtime value again.
    Local,
    /// Depends on the path taken.
    Either,
}

impl ParameterValue {
    fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Either
        }
    }
}

struct LifetimeSplitter<'a> {
    target: &'a BindingId,
    kind: FactoryRuntimeParameter,
    canonical_ctxt: SyntaxContext,
    module_ids: &'a ReusedLoaderModuleIds<'a>,
    value: ParameterValue,
    reads_runtime_value: bool,
    valid: bool,
}

impl LifetimeSplitter<'_> {
    /// Nothing more to decide: the walk failed, or every later reference
    /// belongs to the local.
    fn done(&self) -> bool {
        !self.valid || self.value == ParameterValue::Local
    }

    fn is_target(&self, ident: &Ident) -> bool {
        ident.sym == self.target.0 && ident.ctxt == self.target.1
    }

    fn mentions<N>(&self, node: &N) -> bool
    where
        for<'b> N: VisitWith<BindingFinder<'b>>,
    {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        node.visit_with(&mut finder);
        finder.found
    }

    fn writes<N>(&self, node: &N) -> bool
    where
        for<'b> N: VisitWith<ParameterWriteFinder<'b>>,
    {
        let mut finder = ParameterWriteFinder {
            target: self.target,
            found: false,
        };
        node.visit_with(&mut finder);
        finder.found
    }

    /// Code whose evaluation time is unknown (a closure, a class body) or
    /// whose order this walk does not model.
    fn reject_mentions<N>(&mut self, node: &N)
    where
        for<'b> N: VisitWith<BindingFinder<'b>>,
    {
        if self.value != ParameterValue::Local && self.mentions(node) {
            self.valid = false;
        }
    }

    fn read_runtime_value(&mut self, ident: &mut Ident) {
        if self.value != ParameterValue::Runtime {
            self.valid = false;
            return;
        }
        ident.sym = self.kind.canonical_name().into();
        ident.ctxt = self.canonical_ctxt;
        self.reads_runtime_value = true;
    }

    fn visit_item(&mut self, item: &mut ModuleItem) {
        if self.done() {
            return;
        }
        match item {
            ModuleItem::Stmt(stmt) => self.visit_stmt(stmt),
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
                self.visit_expr(&mut export.expr)
            }
            item => self.reject_mentions(item),
        }
    }

    fn visit_stmts(&mut self, stmts: &mut [Stmt]) {
        for stmt in stmts {
            self.visit_stmt(stmt);
        }
    }

    fn visit_stmt(&mut self, stmt: &mut Stmt) {
        if self.done() {
            return;
        }
        match stmt {
            Stmt::Empty(_) | Stmt::Debugger(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Expr(stmt) => self.visit_expr(&mut stmt.expr),
            Stmt::Decl(Decl::Var(var)) => self.visit_declarators(&mut var.decls),
            Stmt::Return(stmt) => self.visit_opt_expr(stmt.arg.as_deref_mut()),
            Stmt::Throw(stmt) => self.visit_expr(&mut stmt.arg),
            Stmt::Block(block) => self.visit_stmts(&mut block.stmts),
            Stmt::If(stmt) => {
                self.visit_expr(&mut stmt.test);
                let before = self.value;
                self.visit_stmt(&mut stmt.cons);
                let after_cons = std::mem::replace(&mut self.value, before);
                if let Some(alt) = &mut stmt.alt {
                    self.visit_stmt(alt);
                }
                self.value = self.value.join(after_cons);
            }
            Stmt::Labeled(stmt) => {
                // `break label` can leave from any point of the body.
                let before = self.value;
                self.visit_stmt(&mut stmt.body);
                self.value = self.value.join(before);
            }
            Stmt::Try(stmt) => {
                let before = self.value;
                self.visit_stmts(&mut stmt.block.stmts);
                let after_block = self.value;
                // The block can throw at any point.
                let mut exit = after_block;
                let thrown = before.join(after_block);
                if let Some(handler) = &mut stmt.handler {
                    self.value = thrown;
                    if let Some(param) = &handler.param {
                        self.reject_mentions(param);
                    }
                    self.visit_stmts(&mut handler.body.stmts);
                    exit = exit.join(self.value);
                }
                self.value = exit;
                if let Some(finalizer) = &mut stmt.finalizer {
                    self.value = exit.join(thrown);
                    self.visit_stmts(&mut finalizer.stmts);
                }
            }
            Stmt::Switch(stmt) => {
                self.visit_expr(&mut stmt.discriminant);
                self.visit_cases(&mut stmt.cases);
            }
            Stmt::While(stmt) => {
                let writes = self.writes(&stmt.test) || self.writes(&stmt.body);
                self.enter_repeated(writes);
                self.visit_expr(&mut stmt.test);
                let after_test = self.value;
                self.visit_stmt(&mut stmt.body);
                self.value = after_test;
            }
            Stmt::DoWhile(stmt) => {
                let writes = self.writes(&stmt.test) || self.writes(&stmt.body);
                self.enter_repeated(writes);
                let before = self.value;
                self.visit_stmt(&mut stmt.body);
                // `continue` reaches the test from any point of the body, and
                // `break` skips it.
                self.value = self.value.join(before);
                let before_test = self.value;
                self.visit_expr(&mut stmt.test);
                self.value = self.value.join(before_test);
            }
            Stmt::For(stmt) => {
                match &mut stmt.init {
                    Some(VarDeclOrExpr::VarDecl(var)) => self.visit_declarators(&mut var.decls),
                    Some(VarDeclOrExpr::Expr(expr)) => self.visit_expr(expr),
                    None => {}
                }
                if self.done() {
                    return;
                }
                let writes = stmt.test.as_ref().is_some_and(|expr| self.writes(expr))
                    || stmt.update.as_ref().is_some_and(|expr| self.writes(expr))
                    || self.writes(&stmt.body);
                self.enter_repeated(writes);
                self.visit_opt_expr(stmt.test.as_deref_mut());
                let after_test = self.value;
                self.visit_stmt(&mut stmt.body);
                self.value = self.value.join(after_test);
                self.visit_opt_expr(stmt.update.as_deref_mut());
                self.value = after_test;
            }
            Stmt::ForIn(stmt) => {
                self.visit_expr(&mut stmt.right);
                self.visit_for_each(&stmt.left, &mut stmt.body);
            }
            Stmt::ForOf(stmt) => {
                self.visit_expr(&mut stmt.right);
                self.visit_for_each(&stmt.left, &mut stmt.body);
            }
            // The caller rejects a function declaration that captures the
            // parameter. A class body and `with` are not modeled.
            stmt => self.reject_mentions(stmt),
        }
    }

    /// A repeated region that writes the parameter starts its later rounds
    /// with the written value.
    fn enter_repeated(&mut self, writes: bool) {
        if writes && self.value == ParameterValue::Runtime {
            self.value = ParameterValue::Either;
        }
    }

    fn visit_for_each(&mut self, head: &ForHead, body: &mut Stmt) {
        if self.done() {
            return;
        }
        let head_writes = match head {
            ForHead::VarDecl(var) => {
                matches!(&var.decls[..], [declarator] if self.is_target_pat(&declarator.name))
            }
            ForHead::Pat(pat) => self.is_target_pat(pat),
            ForHead::UsingDecl(_) => false,
        };
        if !head_writes {
            self.reject_mentions(head);
        }
        let writes = head_writes || self.writes(body);
        self.enter_repeated(writes);
        let around = self.value;
        if head_writes {
            self.value = ParameterValue::Local;
        }
        self.visit_stmt(body);
        self.value = around;
    }

    fn visit_cases(&mut self, cases: &mut [SwitchCase]) {
        // Any case can be entered directly, by falling through, or not at all.
        let writes = cases.iter().any(|case| self.writes(case));
        self.enter_repeated(writes);
        let around = self.value;
        for case in cases {
            self.value = around;
            self.visit_opt_expr(case.test.as_deref_mut());
            self.value = self.value.join(around);
            self.visit_stmts(&mut case.cons);
        }
        self.value = around;
    }

    fn is_target_pat(&self, pat: &Pat) -> bool {
        matches!(pat, Pat::Ident(binding) if self.is_target(&binding.id))
    }

    fn visit_declarators(&mut self, declarators: &mut [VarDeclarator]) {
        for declarator in declarators {
            if self.done() {
                return;
            }
            if self.is_target_pat(&declarator.name) {
                // A `var param;` without an initializer changes nothing.
                if let Some(init) = &mut declarator.init {
                    self.write(init);
                }
                continue;
            }
            self.reject_mentions(&declarator.name);
            self.visit_opt_expr(declarator.init.as_deref_mut());
        }
    }

    /// `param = value`: `value` still sees the old parameter, unless it is a
    /// function, whose body can only run after the write.
    fn write(&mut self, value: &mut Expr) {
        if !matches!(strip_parens(value), Expr::Fn(_) | Expr::Arrow(_)) {
            self.visit_expr(value);
        }
        self.value = ParameterValue::Local;
    }

    fn visit_opt_expr(&mut self, expr: Option<&mut Expr>) {
        if let Some(expr) = expr {
            self.visit_expr(expr);
        }
    }

    fn visit_conditional_expr(&mut self, expr: &mut Expr) {
        let before = self.value;
        self.visit_expr(expr);
        self.value = self.value.join(before);
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        if self.done() {
            return;
        }
        match expr {
            Expr::Ident(ident) => {
                if self.is_target(ident) {
                    // The `module` object and the loader have no standalone
                    // value in the recovered module.
                    if self.kind == FactoryRuntimeParameter::Exports {
                        self.read_runtime_value(ident);
                    } else {
                        self.valid = false;
                    }
                }
            }
            Expr::Lit(_) | Expr::This(_) | Expr::MetaProp(_) => {}
            Expr::Paren(paren) => self.visit_expr(&mut paren.expr),
            Expr::Seq(sequence) => {
                for expr in &mut sequence.exprs {
                    self.visit_expr(expr);
                }
            }
            Expr::Assign(assign) => self.visit_assign(assign),
            Expr::Update(UpdateExpr { arg, .. }) => {
                if matches!(strip_parens(arg), Expr::Ident(ident) if self.is_target(ident)) {
                    self.valid = false;
                } else {
                    self.visit_expr(arg);
                }
            }
            Expr::Unary(unary) => self.visit_expr(&mut unary.arg),
            Expr::Await(expr) => self.visit_expr(&mut expr.arg),
            Expr::Bin(binary) => {
                self.visit_expr(&mut binary.left);
                if matches!(
                    binary.op,
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr | BinaryOp::NullishCoalescing
                ) {
                    self.visit_conditional_expr(&mut binary.right);
                } else {
                    self.visit_expr(&mut binary.right);
                }
            }
            Expr::Cond(cond) => {
                self.visit_expr(&mut cond.test);
                let before = self.value;
                self.visit_expr(&mut cond.cons);
                let after_cons = std::mem::replace(&mut self.value, before);
                self.visit_expr(&mut cond.alt);
                self.value = self.value.join(after_cons);
            }
            Expr::Member(member) => self.visit_member(member),
            Expr::OptChain(chain) => {
                let before = self.value;
                match chain.base.as_mut() {
                    OptChainBase::Member(member) => self.visit_member(member),
                    OptChainBase::Call(call) => {
                        self.visit_expr(&mut call.callee);
                        self.visit_args(&mut call.args);
                    }
                }
                self.value = self.value.join(before);
            }
            Expr::Call(call) => self.visit_call(call),
            Expr::New(new) => {
                self.visit_expr(&mut new.callee);
                if let Some(args) = &mut new.args {
                    self.visit_args(args);
                }
            }
            Expr::Array(array) => {
                for element in array.elems.iter_mut().flatten() {
                    self.visit_expr(&mut element.expr);
                }
            }
            Expr::Object(object) => {
                for prop in &mut object.props {
                    self.visit_prop(prop);
                }
            }
            Expr::Tpl(template) => {
                for expr in &mut template.exprs {
                    self.visit_expr(expr);
                }
            }
            Expr::TaggedTpl(tagged) => {
                self.visit_expr(&mut tagged.tag);
                for expr in &mut tagged.tpl.exprs {
                    self.visit_expr(expr);
                }
            }
            expr => self.reject_mentions(expr),
        }
    }

    fn visit_assign(&mut self, assign: &mut AssignExpr) {
        match &mut assign.left {
            AssignTarget::Simple(SimpleAssignTarget::Ident(binding))
                if self.is_target(&binding.id) =>
            {
                if assign.op == AssignOp::Assign {
                    self.write(&mut assign.right);
                } else {
                    // A compound assignment reads the old value.
                    self.valid = false;
                }
                return;
            }
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => self.visit_member(member),
            left => self.reject_mentions(left),
        }
        if matches!(
            assign.op,
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign
        ) {
            self.visit_conditional_expr(&mut assign.right);
        } else {
            self.visit_expr(&mut assign.right);
        }
    }

    fn visit_member(&mut self, member: &mut MemberExpr) {
        if self.done() {
            return;
        }
        match member.obj.as_mut() {
            Expr::Ident(object) if self.is_target(object) => self.read_runtime_value(object),
            object => self.visit_expr(object),
        }
        if let MemberProp::Computed(computed) = &mut member.prop {
            self.visit_expr(&mut computed.expr);
        }
    }

    fn visit_call(&mut self, call: &mut CallExpr) {
        let passes_runtime_values = is_amd_factory_call(call);
        if self.kind == FactoryRuntimeParameter::Loader
            && self.value == ParameterValue::Runtime
            && names_loader_callee(call, self.target)
        {
            if !canonicalize_static_loader_call(
                call,
                self.target,
                self.canonical_ctxt,
                self.module_ids,
            ) {
                self.valid = false;
                return;
            }
            self.reads_runtime_value = true;
        }
        if let Callee::Expr(callee) = &mut call.callee {
            self.visit_expr(callee);
        }
        if !passes_runtime_values {
            self.visit_args(&mut call.args);
            return;
        }
        for arg in &mut call.args {
            if self.done() {
                return;
            }
            if let Expr::Ident(ident) = arg.expr.as_mut() {
                if self.is_target(ident) {
                    self.read_runtime_value(ident);
                }
            }
        }
    }

    fn visit_args(&mut self, args: &mut [ExprOrSpread]) {
        for arg in args {
            self.visit_expr(&mut arg.expr);
        }
    }

    fn visit_prop(&mut self, prop: &mut PropOrSpread) {
        if self.done() {
            return;
        }
        match prop {
            PropOrSpread::Spread(spread) => self.visit_expr(&mut spread.expr),
            PropOrSpread::Prop(prop) => match prop.as_mut() {
                Prop::KeyValue(prop) => {
                    if let PropName::Computed(key) = &mut prop.key {
                        self.visit_expr(&mut key.expr);
                    }
                    self.visit_expr(&mut prop.value);
                }
                // A shorthand spells its key too, and the rest are closures.
                prop => self.reject_mentions(prop),
            },
        }
    }
}

/// `load(…)` or `load.member(…)`.
fn names_loader_callee(call: &CallExpr, loader: &BindingId) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let ident = match callee.as_ref() {
        Expr::Ident(ident) => ident,
        Expr::Member(member) => match member.obj.as_ref() {
            Expr::Ident(ident) => ident,
            _ => return false,
        },
        _ => return false,
    };
    ident.sym == loader.0 && ident.ctxt == loader.1
}

/// webpack compiles `define(factory)` to
/// `factory.call(exports, require, exports, module)`. The recovered module
/// keeps that call, so its runtime values may stand as plain arguments.
fn is_amd_factory_call(call: &CallExpr) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Member(MemberExpr {
        prop: MemberProp::Ident(prop),
        ..
    }) = strip_parens(callee)
    else {
        return false;
    };
    let args = call
        .args
        .iter()
        .map(|arg| match arg.expr.as_ref() {
            Expr::Ident(ident) if arg.spread.is_none() => Some((&ident.sym, ident.ctxt)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    prop.sym.as_ref() == "call"
        && matches!(args.as_deref(), Some([this, load, exports, module])
            if this == exports && load != exports && module != exports && load != module)
}

struct ParameterWriteFinder<'a> {
    target: &'a BindingId,
    found: bool,
}

impl ParameterWriteFinder<'_> {
    fn record<N>(&mut self, node: &N)
    where
        for<'b> N: VisitWith<BindingFinder<'b>>,
    {
        let mut finder = BindingFinder {
            target: self.target,
            found: false,
        };
        node.visit_with(&mut finder);
        self.found |= finder.found;
    }
}

impl Visit for ParameterWriteFinder<'_> {
    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        // A member target only reads the parameter.
        if !matches!(
            &assign.left,
            AssignTarget::Simple(SimpleAssignTarget::Member(_))
        ) {
            self.record(&assign.left);
        }
        assign.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        if matches!(strip_parens(&update.arg), Expr::Ident(_)) {
            self.record(&update.arg);
        }
        update.visit_children_with(self);
    }

    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        if declarator.init.is_some() {
            self.record(&declarator.name);
        }
        declarator.visit_children_with(self);
    }

    fn visit_for_head(&mut self, head: &ForHead) {
        self.record(head);
        head.visit_children_with(self);
    }
}
