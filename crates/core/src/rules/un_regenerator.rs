use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;
use swc_core::common::{Mark, Span, Spanned, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrayLit, ArrowExpr, ArrowFunctionBody, AssignExpr, AssignOp, AssignTarget, AwaitExpr,
    BindingIdent, BlockStmt, CallExpr, Callee, Decl, Expr, ExprOrSpread, ExprStmt, FnDecl, FnExpr,
    ForStmt, Function, FunctionBody, Ident, ImportSpecifier, Lit, MemberExpr, MemberProp, Module,
    ModuleDecl, ModuleItem, Number, ObjectLit, Param, ParenExpr, Pat, Prop, PropName, PropOrSpread,
    ReturnStmt, SimpleAssignTarget, Stmt, SwitchCase, VarDecl, VarDeclKind, VarDeclarator,
    WhileStmt, YieldExpr,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::facts::{HelperKind, ModuleFactsMap};

use super::await_spill_temps::fold_await_spill_temps;
use super::binding_facts::BodyTempIsolation;
use super::decl_utils::{
    collect_decl_binding_ids, collect_pat_names, collect_var_decl_binding_ids, fresh_binding_ident,
    BindingId,
};
use super::eval_utils::module_has_with_stmt;
use super::helper_matcher::{
    binding_key, expr_matches_binding, for_each_initialized_declarator, member_prop_name,
    remove_unused_helper_declarations, DeclaratorScope,
};
use super::remove_void::finalize_synthesized_undefined;
use super::state_machine::{
    invert_condition, stmts_contain_state_opcode_return, CatchBindings, ForwardJumpJoin,
    IndexLoopContinueMode, OpcodeReturnScan, StateMachineProgram,
};
use super::transpiler_helper_utils::{
    remove_unused_helper_imports, BindingKey, LocalHelperContext, TranspilerHelperKind,
};
use super::un_async_await::{
    hygienically_move_callback_locals, try_transform_ts_generator_body, AsyncHelperContext,
};

use crate::js_names::is_likely_generated_alias;
use crate::utils::paren::strip_parens;

pub struct UnRegenerator<'a> {
    unresolved_mark: Mark,
    module_facts: Option<&'a ModuleFactsMap>,
    current_filename: Option<&'a str>,
}

impl UnRegenerator<'_> {
    pub fn new(unresolved_mark: Mark) -> Self {
        Self {
            unresolved_mark,
            module_facts: None,
            current_filename: None,
        }
    }
}

impl<'a> UnRegenerator<'a> {
    pub fn new_with_facts(unresolved_mark: Mark, module_facts: &'a ModuleFactsMap) -> Self {
        Self {
            unresolved_mark,
            module_facts: Some(module_facts),
            current_filename: None,
        }
    }

    pub(crate) fn run_with_helpers(
        module: &mut Module,
        unresolved_mark: Mark,
        module_facts: Option<&ModuleFactsMap>,
        current_filename: Option<&str>,
        local_helpers: &LocalHelperContext,
    ) {
        run_un_regenerator(
            module,
            unresolved_mark,
            module_facts,
            current_filename,
            local_helpers,
        );
    }
}

impl VisitMut for UnRegenerator<'_> {
    fn visit_mut_module(&mut self, module: &mut Module) {
        let local_helpers = LocalHelperContext::collect_with_mark(module, self.unresolved_mark);
        run_un_regenerator(
            module,
            self.unresolved_mark,
            self.module_facts,
            self.current_filename,
            &local_helpers,
        );
        finalize_synthesized_undefined(module, self.unresolved_mark);
    }
}

fn run_un_regenerator(
    module: &mut Module,
    unresolved_mark: Mark,
    module_facts: Option<&ModuleFactsMap>,
    current_filename: Option<&str>,
    local_helpers: &LocalHelperContext,
) {
    // Phase 1: Detect _asyncToGenerator helper bindings (scope-aware)
    let helpers = local_helpers.helpers();
    let mut async_to_gen_bindings: Vec<BindingKey> = helpers
        .iter()
        .filter(|(_, kind)| **kind == TranspilerHelperKind::AsyncToGenerator)
        .map(|((sym, ctxt), _)| (sym.clone(), *ctxt))
        .collect();
    let mut swc_members: Vec<_> = local_helpers
        .swc_member_helpers_of_kind(TranspilerHelperKind::AsyncToGenerator)
        .into_keys()
        .collect();
    if !swc_members.is_empty() {
        let mut eval = super::eval_utils::DirectEvalPresence::default();
        module.visit_with(&mut eval);
        if eval.found || module_has_with_stmt(module) {
            swc_members.clear();
        } else {
            let uses = crate::analysis::binding_uses::BindingUseIndex::collect(module);
            swc_members.retain(|key| {
                uses.has_single_declaration(key) && uses.has_only_static_member_reads(key, "_")
            });
        }
    }
    let mut async_to_gen_default_members = Vec::new();
    let mut imported_esbuild_async = Vec::new();
    if let Some(module_facts) = module_facts {
        let imported_helpers = collect_cross_module_async_helpers(
            module,
            module_facts,
            current_filename,
            unresolved_mark,
        );
        async_to_gen_bindings.extend(imported_helpers.direct);
        async_to_gen_default_members.extend(imported_helpers.default_members);
        imported_esbuild_async = imported_helpers.esbuild_async;
    }
    let imported_esbuild_async_keys = imported_esbuild_async.clone();
    let async_to_gen_callees = AsyncToGenCallees {
        direct: &async_to_gen_bindings,
        default_members: &async_to_gen_default_members,
        swc_members: &swc_members,
    };
    let mut generator_helpers =
        AsyncHelperContext::from_local_helpers(local_helpers, Some(unresolved_mark));
    generator_helpers.record_module_hazards(module);
    let regenerator_runtime_helpers = collect_regenerator_runtime_helpers(module);
    let local_esbuild_async_helpers = collect_esbuild_async_helpers(module, unresolved_mark);
    let mut esbuild_async_helpers = local_esbuild_async_helpers.clone();
    esbuild_async_helpers.extend(imported_esbuild_async);
    let esbuild_yield_star_helpers = collect_esbuild_yield_star_helpers(module);

    // Phase 2: Transform functions containing regeneratorRuntime.wrap()
    // and _asyncToGenerator() calls. Track consumed mark bindings.
    let mut consumed_marks: Vec<BindingKey> = Vec::new();

    transform_babel_async_trampolines(
        module,
        &async_to_gen_callees,
        &generator_helpers,
        &mut consumed_marks,
    );

    let mut transformer = FunctionTransformer {
        unresolved_mark,
        async_to_gen_callees: &async_to_gen_callees,
        generator_helpers: &generator_helpers,
        esbuild_async_helpers: &esbuild_async_helpers,
        esbuild_yield_star_helpers: &esbuild_yield_star_helpers,
        consumed_marks: &mut consumed_marks,
    };
    module.visit_mut_with(&mut transformer);
    collapse_async_trampoline_iifes(module);
    collapse_async_trampoline_sequences(module);
    collapse_async_trampoline_assignments(module);

    // Post-pass: strip the `_regeneratorValues` iterator wrapper from recovered
    // `yield*` delegations. Decode already handles the canonical name, but
    // top-level mangling renames the helper, so match the detected binding too.
    let regenerator_values_helpers = collect_regenerator_values_helpers(module);
    if !regenerator_values_helpers.is_empty() {
        let mut unwrapper = RegeneratorValuesUnwrapper {
            helpers: &regenerator_values_helpers,
        };
        module.visit_mut_with(&mut unwrapper);
        remove_unused_helper_decls(module, &regenerator_values_helpers);
    }

    // Phase 3: Remove only the mark declarations that were consumed
    remove_consumed_mark_declarations(module, &consumed_marks);

    // Phase 4: Remove _asyncToGenerator helper if no longer referenced
    if !async_to_gen_bindings.is_empty() || !swc_members.is_empty() {
        let mut roots: HashMap<BindingKey, TranspilerHelperKind> = helpers
            .iter()
            .filter(|(key, kind)| {
                **kind == TranspilerHelperKind::AsyncToGenerator
                    && async_to_gen_bindings.contains(key)
            })
            .map(|(key, kind)| (key.clone(), *kind))
            .collect();
        roots.extend(
            swc_members
                .into_iter()
                .map(|key| (key, TranspilerHelperKind::AsyncToGenerator)),
        );
        local_helpers.remove_helpers_with_dependencies(module, roots);
    }
    if !regenerator_runtime_helpers.is_empty() {
        local_helpers.remove_helpers_with_dependencies(module, regenerator_runtime_helpers);
    }

    remove_unused_helper_decls(module, &local_esbuild_async_helpers);
    remove_unused_helper_imports(module, &imported_esbuild_async_keys);
    remove_unused_helper_decls(module, &esbuild_yield_star_helpers);
}

struct AsyncToGenCallees<'a> {
    direct: &'a [BindingKey],
    default_members: &'a [BindingKey],
    swc_members: &'a [BindingKey],
}

#[derive(Default)]
struct CrossModuleAsyncHelpers {
    direct: Vec<BindingKey>,
    default_members: Vec<BindingKey>,
    /// Named imports of an export the provider's facts prove is esbuild's
    /// `__async`.
    esbuild_async: Vec<BindingKey>,
}

fn collect_cross_module_async_helpers(
    module: &Module,
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
    unresolved_mark: Mark,
) -> CrossModuleAsyncHelpers {
    let mut helpers = CrossModuleAsyncHelpers::default();

    for item in &module.body {
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => {
                let source = str_to_atom(&import.src.value);
                for specifier in &import.specifiers {
                    let ImportSpecifier::Named(named) = specifier else {
                        continue;
                    };
                    let imported = named
                        .imported
                        .as_ref()
                        .map_or_else(|| named.local.sym.clone(), export_name_atom);
                    if module_exports_helper(
                        module_facts,
                        current_filename,
                        &source,
                        imported.as_ref(),
                        HelperKind::EsbuildAsync,
                    ) {
                        helpers
                            .esbuild_async
                            .push((named.local.sym.clone(), named.local.ctxt));
                    }
                }

                if !module_exports_helper(
                    module_facts,
                    current_filename,
                    &source,
                    "default",
                    HelperKind::AsyncToGenerator,
                ) {
                    continue;
                }

                for specifier in &import.specifiers {
                    match specifier {
                        ImportSpecifier::Default(default) => {
                            helpers
                                .direct
                                .push((default.local.sym.clone(), default.local.ctxt));
                        }
                        ImportSpecifier::Namespace(namespace) => {
                            helpers
                                .default_members
                                .push((namespace.local.sym.clone(), namespace.local.ctxt));
                        }
                        ImportSpecifier::Named(named)
                            if named
                                .imported
                                .as_ref()
                                .is_some_and(|imported| export_name_is(imported, "default")) =>
                        {
                            helpers
                                .direct
                                .push((named.local.sym.clone(), named.local.ctxt));
                        }
                        _ => {}
                    }
                }
            }
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => {
                for decl in &var.decls {
                    let Pat::Ident(binding) = &decl.name else {
                        continue;
                    };
                    let Some(init) = &decl.init else {
                        continue;
                    };
                    let Some(source) = require_source_from_interop_init(init, unresolved_mark)
                    else {
                        continue;
                    };
                    if module_exports_helper(
                        module_facts,
                        current_filename,
                        &source,
                        "default",
                        HelperKind::AsyncToGenerator,
                    ) {
                        helpers
                            .default_members
                            .push((binding.id.sym.clone(), binding.id.ctxt));
                    }
                }
            }
            _ => {}
        }
    }

    helpers
}

fn module_exports_helper(
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
    source: &Atom,
    exported: &str,
    kind: HelperKind,
) -> bool {
    module_facts
        .get_from(current_filename, source.as_ref())
        .is_some_and(|facts| {
            facts
                .helper_exports
                .iter()
                .any(|helper| helper.exported.as_ref() == exported && helper.kind == kind)
        })
}

fn collect_regenerator_runtime_helpers(
    module: &Module,
) -> HashMap<BindingKey, TranspilerHelperKind> {
    let mut helpers = HashMap::default();
    for item in &module.body {
        match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl)))
                if is_regenerator_runtime_helper_fn(&fn_decl.function) =>
            {
                helpers.insert(
                    (fn_decl.ident.sym.clone(), fn_decl.ident.ctxt),
                    TranspilerHelperKind::HelperDependency,
                );
            }
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => {
                for decl in &var.decls {
                    let Pat::Ident(binding) = &decl.name else {
                        continue;
                    };
                    let Some(init) = &decl.init else {
                        continue;
                    };
                    if is_regenerator_runtime_helper_expr(init) {
                        helpers.insert(
                            (binding.id.sym.clone(), binding.id.ctxt),
                            TranspilerHelperKind::HelperDependency,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    helpers
}

fn is_regenerator_runtime_helper_expr(expr: &Expr) -> bool {
    match strip_parens(expr) {
        Expr::Fn(fn_expr) => is_regenerator_runtime_helper_fn(&fn_expr.function),
        Expr::Arrow(arrow) => is_regenerator_runtime_helper_arrow(arrow),
        _ => false,
    }
}

fn is_regenerator_runtime_helper_fn(function: &Function) -> bool {
    if !function.params.is_empty() {
        return false;
    }
    let Some(body) = &function.body else {
        return false;
    };
    let mut finder = RegeneratorRuntimeHelperFinder::default();
    body.visit_with(&mut finder);
    finder.is_match()
}

fn is_regenerator_runtime_helper_arrow(arrow: &ArrowExpr) -> bool {
    if !arrow.params.is_empty() {
        return false;
    }
    let ArrowFunctionBody::FunctionBody(body) = arrow.body.as_ref() else {
        return false;
    };
    let mut finder = RegeneratorRuntimeHelperFinder::default();
    body.visit_with(&mut finder);
    finder.is_match()
}

#[derive(Default)]
struct RegeneratorRuntimeHelperFinder {
    found_runtime_exports: bool,
    found_invoke_marker: bool,
    found_generator_marker: bool,
}

impl RegeneratorRuntimeHelperFinder {
    fn is_match(&self) -> bool {
        self.found_runtime_exports && (self.found_invoke_marker || self.found_generator_marker)
    }
}

impl Visit for RegeneratorRuntimeHelperFinder {
    fn visit_object_lit(&mut self, obj: &ObjectLit) {
        if object_lit_has_regenerator_runtime_exports(obj) {
            self.found_runtime_exports = true;
        }
        obj.visit_children_with(self);
    }

    fn visit_lit(&mut self, lit: &Lit) {
        let Lit::Str(str_lit) = lit else {
            return;
        };
        match str_lit.value.as_str() {
            Some("_invoke") => self.found_invoke_marker = true,
            Some("GeneratorFunction") | Some("Generator is already running") => {
                self.found_generator_marker = true;
            }
            _ => {}
        }
    }
}

fn object_lit_has_regenerator_runtime_exports(obj: &ObjectLit) -> bool {
    let mut has_wrap = false;
    let mut has_mark = false;
    for prop in &obj.props {
        let PropOrSpread::Prop(prop) = prop else {
            continue;
        };
        let name = match prop.as_ref() {
            Prop::KeyValue(kv) => prop_name_static(&kv.key),
            Prop::Method(method) => prop_name_static(&method.key),
            Prop::Getter(getter) => prop_name_static(&getter.key),
            Prop::Setter(setter) => prop_name_static(&setter.key),
            Prop::Shorthand(ident) => Some(ident.sym.as_ref()),
            Prop::Assign(assign) => Some(assign.key.sym.as_ref()),
        };
        match name {
            Some("wrap" | "w") => has_wrap = true,
            Some("mark" | "m") => has_mark = true,
            _ => {}
        }
    }
    has_wrap && has_mark
}

fn prop_name_static(name: &PropName) -> Option<&str> {
    match name {
        PropName::Ident(ident) => Some(ident.sym.as_ref()),
        PropName::Str(str_lit) => str_lit.value.as_str(),
        PropName::Computed(computed) => match computed.expr.as_ref() {
            Expr::Lit(Lit::Str(str_lit)) => str_lit.value.as_str(),
            _ => None,
        },
        PropName::Num(_) | PropName::BigInt(_) => None,
    }
}

fn require_source_from_interop_init(expr: &Expr, unresolved_mark: Mark) -> Option<Atom> {
    if let Some(source) = require_source(expr, unresolved_mark) {
        return Some(source);
    }

    let Expr::Call(call) = expr else {
        return None;
    };
    if call.args.len() != 1 || call.args[0].spread.is_some() {
        return None;
    }
    require_source(&call.args[0].expr, unresolved_mark)
}

fn require_source(expr: &Expr, unresolved_mark: Mark) -> Option<Atom> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if call.args.len() != 1 || call.args[0].spread.is_some() {
        return None;
    }
    let callee = call.callee.as_expr()?;
    if !matches!(callee.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "require" && id.ctxt.outer() == unresolved_mark)
    {
        return None;
    }
    let Expr::Lit(Lit::Str(source)) = call.args[0].expr.as_ref() else {
        return None;
    };
    Some(str_to_atom(&source.value))
}

fn transform_babel_async_trampolines(
    module: &mut Module,
    async_to_gen_callees: &AsyncToGenCallees,
    generator_helpers: &AsyncHelperContext,
    consumed_marks: &mut Vec<BindingKey>,
) {
    let mut index = 0;
    while index + 1 < module.body.len() {
        let Some((public_name, private_key)) = extract_public_trampoline_fn(&module.body[index])
        else {
            index += 1;
            continue;
        };

        if binding_used_outside_pair(&module.body, index, index + 1, &private_key) {
            index += 1;
            continue;
        }

        let Some((params, mut stmts, mark_key)) = extract_private_trampoline_body(
            &module.body[index + 1],
            &private_key,
            async_to_gen_callees,
            generator_helpers,
        ) else {
            index += 1;
            continue;
        };

        let Some(public_decl) = public_fn_decl_from_module_item_mut(&mut module.body[index]) else {
            index += 1;
            continue;
        };
        if public_decl.ident.sym != public_name.0 || public_decl.ident.ctxt != public_name.1 {
            index += 1;
            continue;
        }

        replace_yield_with_await(&mut stmts);
        public_decl.function.params = params;
        public_decl.function.body = Some(FunctionBody {
            span: DUMMY_SP,
            stmts,
        });
        public_decl.function.is_async = true;
        public_decl.function.is_generator = false;

        if let Some(mark_key) = mark_key {
            consumed_marks.push(mark_key);
        }

        module.body.remove(index + 1);
        index += 1;
    }
}

fn extract_public_trampoline_fn(item: &ModuleItem) -> Option<(BindingKey, BindingKey)> {
    let fn_decl = public_fn_decl_from_module_item(item)?;
    let private_ident = private_apply_return_ident(fn_decl)?;
    Some((
        (fn_decl.ident.sym.clone(), fn_decl.ident.ctxt),
        (private_ident.sym.clone(), private_ident.ctxt),
    ))
}

fn public_fn_decl_from_module_item(item: &ModuleItem) -> Option<&FnDecl> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) => Some(fn_decl),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => match &export.decl {
            Decl::Fn(fn_decl) => Some(fn_decl),
            _ => None,
        },
        _ => None,
    }
}

fn public_fn_decl_from_module_item_mut(item: &mut ModuleItem) -> Option<&mut FnDecl> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) => Some(fn_decl),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => match &mut export.decl {
            Decl::Fn(fn_decl) => Some(fn_decl),
            _ => None,
        },
        _ => None,
    }
}

fn private_apply_return_ident(fn_decl: &FnDecl) -> Option<Ident> {
    let body = fn_decl.function.body.as_ref()?;
    if body.stmts.len() != 1 {
        return None;
    }
    let Stmt::Return(ret) = &body.stmts[0] else {
        return None;
    };
    let arg = ret.arg.as_deref()?;
    extract_apply_this_arguments_callee(arg)
}

fn extract_apply_this_arguments_callee(expr: &Expr) -> Option<Ident> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if call.args.len() != 2 {
        return None;
    }
    if !matches!(call.args[0].expr.as_ref(), Expr::This(_)) {
        return None;
    }
    if !matches!(call.args[1].expr.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "arguments") {
        return None;
    }

    let callee = call.callee.as_expr()?;
    let Expr::Member(apply_member) = callee.as_ref() else {
        return None;
    };
    if !member_prop_name(&apply_member.prop, "apply") {
        return None;
    }
    let Expr::Ident(id) = apply_member.obj.as_ref() else {
        return None;
    };
    Some(id.clone())
}

fn extract_private_trampoline_body(
    item: &ModuleItem,
    private_key: &BindingKey,
    async_to_gen_callees: &AsyncToGenCallees,
    generator_helpers: &AsyncHelperContext,
) -> Option<(Vec<Param>, Vec<Stmt>, Option<BindingKey>)> {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) = item else {
        return None;
    };
    if fn_decl.ident.sym != private_key.0 || fn_decl.ident.ctxt != private_key.1 {
        return None;
    }
    let body = fn_decl.function.body.as_ref()?;
    let gen_arg = match body.stmts.as_slice() {
        [assign_stmt, return_stmt]
            if apply_return_ident_from_stmt(return_stmt)
                .is_some_and(|id| id.sym == private_key.0 && id.ctxt == private_key.1) =>
        {
            extract_async_assignment_arg(assign_stmt, private_key, async_to_gen_callees)?
        }
        [return_stmt] => extract_async_assignment_arg_from_returned_apply(
            return_stmt,
            private_key,
            async_to_gen_callees,
        )?,
        _ => return None,
    };
    extract_async_to_gen_body_with_params(gen_arg, generator_helpers)
}

fn apply_return_ident_from_stmt(stmt: &Stmt) -> Option<Ident> {
    let Stmt::Return(ret) = stmt else {
        return None;
    };
    let arg = ret.arg.as_deref()?;
    extract_apply_this_arguments_callee(arg)
}

fn extract_async_assignment_arg(
    stmt: &Stmt,
    private_key: &BindingKey,
    async_to_gen_callees: &AsyncToGenCallees,
) -> Option<Expr> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(left)) = &assign.left else {
        return None;
    };
    if left.id.sym != private_key.0 || left.id.ctxt != private_key.1 {
        return None;
    }

    let Expr::Call(call) = assign.right.as_ref() else {
        return None;
    };
    if call.args.len() != 1 {
        return None;
    }
    let callee = call.callee.as_expr()?;
    if !is_async_to_gen_callee(callee, async_to_gen_callees) {
        return None;
    }

    Some(*call.args[0].expr.clone())
}

fn extract_async_assignment_arg_from_returned_apply(
    stmt: &Stmt,
    private_key: &BindingKey,
    async_to_gen_callees: &AsyncToGenCallees,
) -> Option<Expr> {
    let Stmt::Return(ret) = stmt else {
        return None;
    };
    let Expr::Call(apply_call) = ret.arg.as_deref()? else {
        return None;
    };
    if apply_call.args.len() != 2 {
        return None;
    }
    if !matches!(apply_call.args[0].expr.as_ref(), Expr::This(_)) {
        return None;
    }
    if !matches!(apply_call.args[1].expr.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "arguments")
    {
        return None;
    }

    let apply_callee = apply_call.callee.as_expr()?;
    let Expr::Member(apply_member) = apply_callee.as_ref() else {
        return None;
    };
    if !member_prop_name(&apply_member.prop, "apply") {
        return None;
    }

    let Expr::Assign(assign) = strip_parens(&apply_member.obj) else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(left)) = &assign.left else {
        return None;
    };
    if left.id.sym != private_key.0 || left.id.ctxt != private_key.1 {
        return None;
    }

    let Expr::Call(helper_call) = assign.right.as_ref() else {
        return None;
    };
    if helper_call.args.len() != 1 {
        return None;
    }
    let helper_callee = helper_call.callee.as_expr()?;
    if !is_async_to_gen_callee(helper_callee, async_to_gen_callees) {
        return None;
    }

    Some(*helper_call.args[0].expr.clone())
}

fn extract_async_to_gen_body_with_params(
    gen_fn_arg: Expr,
    generator_helpers: &AsyncHelperContext,
) -> Option<(Vec<Param>, Vec<Stmt>, Option<BindingKey>)> {
    match gen_fn_arg {
        Expr::Fn(fn_expr) => {
            let params = fn_expr.function.params.clone();
            if fn_expr.function.is_generator {
                return Some((params, fn_expr.function.body?.stmts, None));
            }
            let reserved_names = binding_names_from_params(&params);
            let mut body = fn_expr.function.body?;
            let mark_key = if let Some(mark_key) =
                try_transform_regenerator_wrap_with_reserved(&mut body, &reserved_names)
            {
                mark_key
            } else if try_transform_ts_generator_body(&mut body, generator_helpers, &reserved_names)
            {
                None
            } else {
                return None;
            };
            Some((params, body.stmts, mark_key))
        }
        Expr::Call(mark_call) => {
            let callee_expr = mark_call.callee.as_expr()?;
            let Expr::Member(member) = callee_expr.as_ref() else {
                return None;
            };
            if !is_mark_prop(&member.prop) || mark_call.args.len() != 1 {
                return None;
            }
            let Expr::Fn(fn_expr) = *mark_call.args.into_iter().next()?.expr else {
                return None;
            };
            let params = fn_expr.function.params.clone();
            let reserved_names = binding_names_from_params(&params);
            let mut body = fn_expr.function.body?;
            let mark_key = if let Some(mark_key) =
                try_transform_regenerator_wrap_with_reserved(&mut body, &reserved_names)
            {
                mark_key
            } else if try_transform_ts_generator_body(&mut body, generator_helpers, &reserved_names)
            {
                None
            } else {
                return None;
            };
            Some((params, body.stmts, mark_key))
        }
        _ => None,
    }
}

fn binding_used_outside_pair(
    items: &[ModuleItem],
    first: usize,
    second: usize,
    key: &BindingKey,
) -> bool {
    items.iter().enumerate().any(|(index, item)| {
        if index == first || index == second {
            return false;
        }
        let mut finder = BindingUseFinder {
            key: key.clone(),
            found: false,
        };
        item.visit_with(&mut finder);
        finder.found
    })
}

struct BindingUseFinder {
    key: BindingKey,
    found: bool,
}

impl Visit for BindingUseFinder {
    fn visit_var_declarator(&mut self, decl: &VarDeclarator) {
        if let Some(init) = &decl.init {
            init.visit_with(self);
        }
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == self.key.0 && ident.ctxt == self.key.1 {
            self.found = true;
        }
    }
}

struct FunctionTransformer<'a> {
    unresolved_mark: Mark,
    async_to_gen_callees: &'a AsyncToGenCallees<'a>,
    generator_helpers: &'a AsyncHelperContext,
    esbuild_async_helpers: &'a [BindingKey],
    esbuild_yield_star_helpers: &'a [BindingKey],
    consumed_marks: &'a mut Vec<BindingKey>,
}

impl VisitMut for FunctionTransformer<'_> {
    fn visit_mut_assign_expr(&mut self, assign: &mut AssignExpr) {
        assign.visit_mut_children_with(self);
        if let Some((expr, mark_key)) = try_transform_async_to_generator_expr(
            *assign.right.clone(),
            self.async_to_gen_callees,
            self.generator_helpers,
        ) {
            *assign.right = expr;
            if let Some(mark_key) = mark_key {
                self.consumed_marks.push(mark_key);
            }
        }
    }

    fn visit_mut_var_declarator(&mut self, decl: &mut VarDeclarator) {
        decl.visit_mut_children_with(self);
        let Some(init) = decl.init.take() else {
            return;
        };
        if let Some((expr, mark_key)) = try_transform_async_to_generator_expr(
            *init.clone(),
            self.async_to_gen_callees,
            self.generator_helpers,
        ) {
            decl.init = Some(Box::new(expr));
            if let Some(mark_key) = mark_key {
                self.consumed_marks.push(mark_key);
            }
        } else if let Some(expr) = try_collapse_async_trampoline_iife(&init) {
            decl.init = Some(Box::new(expr));
        } else {
            decl.init = Some(init);
        }
    }

    fn visit_mut_function(&mut self, func: &mut Function) {
        if let Some(body) = func.body.as_mut() {
            if try_transform_esbuild_async_function(body, self.esbuild_async_helpers) {
                func.is_async = true;
                func.visit_mut_children_with(self);
                return;
            }
        }

        // Try _asyncToGenerator BEFORE recursing — the inner function hasn't
        // been transformed yet, so we can still detect the full pattern.
        if let Some(body) = func.body.as_mut() {
            if try_transform_async_to_generator(
                &func.params,
                body,
                self.async_to_gen_callees,
                self.generator_helpers,
                self.unresolved_mark,
            ) {
                func.is_async = true;
                // Still recurse into the (now-rewritten) body for nested cases
                func.visit_mut_children_with(self);
                return;
            }
        }

        func.visit_mut_children_with(self);

        let reserved_names = binding_names_from_params(&func.params);
        let body = match func.body.as_mut() {
            Some(body) => body,
            None => return,
        };

        // Try regeneratorRuntime.wrap() transform
        if let Some(mark_key) = try_transform_regenerator_wrap_with_reserved(body, &reserved_names)
        {
            func.is_generator = true;
            if let Some(key) = mark_key {
                self.consumed_marks.push(key);
            }
        }
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        if try_transform_esbuild_async_arrow(arrow, self.esbuild_async_helpers) {
            arrow.visit_mut_children_with(self);
            return;
        }

        arrow.visit_mut_children_with(self);
    }

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);

        if let Some(function) = take_marked_self_named_generator(expr, self.consumed_marks) {
            *expr = function;
            return;
        }

        if let Expr::Call(call) = expr {
            // _asyncToGenerator(fn)() IIFE
            if call.args.is_empty() {
                if let Callee::Expr(callee_expr) = &mut call.callee {
                    if is_paramless_async_to_gen_iife(callee_expr, self.async_to_gen_callees) {
                        if let Some((transformed, mark_key)) = try_transform_async_to_generator_expr(
                            callee_expr.as_ref().clone(),
                            self.async_to_gen_callees,
                            self.generator_helpers,
                        ) {
                            let callee_span = callee_expr.span();
                            **callee_expr = Expr::Paren(ParenExpr {
                                span: callee_span,
                                expr: Box::new(transformed),
                            });
                            if let Some(mark_key) = mark_key {
                                self.consumed_marks.push(mark_key);
                            }
                        }
                        return;
                    }
                }
            }

            // __async(this, null, fn*(){…}) standalone expression
            if let Some(mut stmts) =
                extract_esbuild_async_call_body(expr, self.esbuild_async_helpers)
            {
                let original_span = expr.span();
                replace_yield_with_await(&mut stmts);
                *expr = Expr::Call(CallExpr {
                    span: original_span,
                    ctxt: Default::default(),
                    callee: Callee::Expr(Box::new(Expr::Paren(ParenExpr {
                        span: DUMMY_SP,
                        expr: Box::new(Expr::Fn(FnExpr {
                            ident: None,
                            function: Box::new(Function {
                                params: vec![],
                                decorators: vec![],
                                span: DUMMY_SP,
                                ctxt: Default::default(),
                                this_param: None,
                                body: Some(FunctionBody {
                                    span: DUMMY_SP,
                                    stmts,
                                }),
                                is_generator: false,
                                is_async: true,
                                type_params: None,
                                return_type: None,
                            }),
                        })),
                    }))),
                    args: vec![],
                    type_args: None,
                });
            }
        }
    }

    fn visit_mut_yield_expr(&mut self, yield_expr: &mut YieldExpr) {
        yield_expr.visit_mut_children_with(self);

        if !yield_expr.delegate {
            return;
        }

        let Some(arg) = yield_expr.arg.take() else {
            return;
        };
        if let Some(unwrapped) =
            unwrap_esbuild_yield_star_arg(&arg, self.esbuild_yield_star_helpers)
        {
            yield_expr.arg = Some(unwrapped);
        } else {
            yield_expr.arg = Some(arg);
        }
    }
}

/// `runtime.mark(function* f() {…})` (or `.m(…)`) whose function this pass
/// just turned into a native generator: Babel's inline form
/// `_regenerator().m(function f() { return _regenerator().w(…, f); })`,
/// e.g. an `export default` generator expression or an `_asyncToGenerator`
/// argument. The `.w(…, f)` named the function's own binding as its mark, so
/// that binding is in `consumed_marks`. `mark` rewires the function's
/// prototype chain to the runtime's generator prototype, whose `next` needs
/// the runtime's `_invoke` slot that a native generator object lacks, so the
/// wrapper has to go together with the body.
fn take_marked_self_named_generator(expr: &Expr, consumed_marks: &[BindingKey]) -> Option<Expr> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let Expr::Member(member) = call.callee.as_expr()?.as_ref() else {
        return None;
    };
    if !is_mark_prop(&member.prop) {
        return None;
    }
    let [arg] = call.args.as_slice() else {
        return None;
    };
    if arg.spread.is_some() {
        return None;
    }
    let Expr::Fn(fn_expr) = strip_parens(&arg.expr) else {
        return None;
    };
    let ident = fn_expr.ident.as_ref()?;
    if !fn_expr.function.is_generator || !consumed_marks.contains(&binding_key(ident)) {
        return None;
    }
    Some(Expr::Fn(fn_expr.clone()))
}

// ============================================================
// regeneratorRuntime.wrap() → function*
// ============================================================

/// Returns the consumed mark binding key (sym + ctxt) on success.
fn try_transform_regenerator_wrap(body: &mut FunctionBody) -> Option<Option<BindingKey>> {
    try_transform_regenerator_wrap_with_reserved(body, &HashSet::default())
}

fn try_transform_regenerator_wrap_with_reserved(
    body: &mut FunctionBody,
    reserved_names: &HashSet<Atom>,
) -> Option<Option<BindingKey>> {
    let mut outer_names = reserved_names.clone();
    let return_idx = body.stmts.iter().position(is_regenerator_wrap_return)?;

    // P1-1: Pre-check for nested control flow before extracting.
    if has_nested_control_flow_in_stmt(&body.stmts[return_idx]) {
        return None;
    }

    // Extract the mark binding key (2nd arg to .wrap()) before consuming
    let mark_name = extract_wrap_mark_key(&body.stmts[return_idx]);

    let ret_stmt = body.stmts[return_idx].clone();
    let (state_param, cases, try_regions, hoisted_locals) = extract_wrap_args(ret_stmt)?;

    let mut name_collector = IdentifierNameCollector::default();
    for (idx, stmt) in body.stmts.iter().enumerate() {
        if idx != return_idx {
            stmt.visit_with(&mut name_collector);
        }
    }
    outer_names.extend(name_collector.names);
    if let Some(mark_key) = &mark_name {
        outer_names.insert(mark_key.0.clone());
    }

    let mut local_names = HashSet::default();
    for stmt in &hoisted_locals {
        let Stmt::Decl(Decl::Var(var)) = stmt else {
            unreachable!("state-machine locals are restricted to var declarations")
        };
        for decl in &var.decls {
            collect_pat_names(&decl.name, &mut local_names);
        }
    }
    if local_names.iter().any(|name| outer_names.contains(name)) {
        return None;
    }

    let mut new_stmts = hoisted_locals;
    new_stmts.extend(decode_babel_state_machine(&state_param, cases, try_regions));
    // Values that must survive a yield are parked in `_ctx.tN` slots. The
    // state callback and its parameter are gone once the machine is decoded,
    // so each slot becomes a local of the recovered function. Any other
    // surviving reference to the state parameter has no object to reach;
    // leave the function un-recovered rather than emit it.
    let mut used_names = outer_names.clone();
    used_names.extend(local_names.iter().cloned());
    let mut body_names = IdentifierNameCollector::default();
    new_stmts.visit_with(&mut body_names);
    used_names.extend(body_names.names);
    let mut slot_locals = HashSet::default();
    if !lower_state_temp_slots(
        &state_param,
        &mut new_stmts,
        &mut used_names,
        &mut slot_locals,
    ) {
        return None;
    }
    // Safety net: if a forward conditional jump could not be structured, an
    // opcode goto (`return [3, N]`) leaks into the output. Rather than emit
    // broken control flow, leave the function un-recovered.
    if stmts_contain_state_opcode_return(&new_stmts, OpcodeReturnScan::IncludeNestedFunctions) {
        return None;
    }
    body.stmts.remove(return_idx);
    let spliced_end = return_idx + new_stmts.len();
    body.stmts.splice(return_idx..return_idx, new_stmts);
    fold_spliced_local_temp_member_calls(&mut body.stmts, return_idx..spliced_end, reserved_names);
    fold_await_spill_temps(&mut body.stmts, &slot_locals);
    Some(mark_name)
}

/// Turn every `state.tN` slot in the decoded statements into a fresh local
/// declared with `var` at the front of `stmts`, and record each new local in
/// `slot_locals`. Returns `false` when a reference to the state parameter
/// other than a slot survives.
fn lower_state_temp_slots(
    state_param: &Ident,
    stmts: &mut Vec<Stmt>,
    used_names: &mut HashSet<Atom>,
    slot_locals: &mut HashSet<BindingKey>,
) -> bool {
    struct SlotCollector<'a> {
        state_param: &'a Ident,
        slots: Vec<Atom>,
        other_state_reference: bool,
    }

    impl Visit for SlotCollector<'_> {
        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if is_state_param_ref(&member.obj, self.state_param) {
                match &member.prop {
                    MemberProp::Ident(prop) if is_state_temp_slot_name(&prop.sym) => {
                        if !self.slots.contains(&prop.sym) {
                            self.slots.push(prop.sym.clone());
                        }
                    }
                    MemberProp::Computed(computed) => {
                        self.other_state_reference = true;
                        computed.visit_with(self);
                    }
                    _ => self.other_state_reference = true,
                }
                return;
            }
            member.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            if ident.sym == self.state_param.sym && ident.ctxt == self.state_param.ctxt {
                self.other_state_reference = true;
            }
        }
    }

    let mut collector = SlotCollector {
        state_param,
        slots: Vec::new(),
        other_state_reference: false,
    };
    stmts.visit_with(&mut collector);
    if collector.other_state_reference {
        return false;
    }
    if collector.slots.is_empty() {
        return true;
    }

    let locals: HashMap<Atom, Ident> = collector
        .slots
        .iter()
        .map(|slot| {
            let mut candidate = slot.clone();
            let mut counter = 1usize;
            while used_names.contains(&candidate) {
                candidate = Atom::from(format!("{slot}_{counter}"));
                counter += 1;
            }
            used_names.insert(candidate.clone());
            (slot.clone(), fresh_binding_ident(candidate, DUMMY_SP))
        })
        .collect();
    slot_locals.extend(locals.values().map(|local| (local.sym.clone(), local.ctxt)));

    struct SlotRewriter<'a> {
        state_param: &'a Ident,
        locals: &'a HashMap<Atom, Ident>,
    }

    impl SlotRewriter<'_> {
        fn local_for(&self, member: &MemberExpr) -> Option<&Ident> {
            if !is_state_param_ref(&member.obj, self.state_param) {
                return None;
            }
            let MemberProp::Ident(prop) = &member.prop else {
                return None;
            };
            self.locals.get(&prop.sym)
        }
    }

    impl VisitMut for SlotRewriter<'_> {
        fn visit_mut_expr(&mut self, expr: &mut Expr) {
            expr.visit_mut_children_with(self);
            if let Expr::Member(member) = expr {
                if let Some(local) = self.local_for(member) {
                    *expr = Expr::Ident(local.clone());
                }
            }
        }

        fn visit_mut_simple_assign_target(&mut self, target: &mut SimpleAssignTarget) {
            target.visit_mut_children_with(self);
            if let SimpleAssignTarget::Member(member) = target {
                if let Some(local) = self.local_for(member) {
                    *target = SimpleAssignTarget::Ident(BindingIdent {
                        id: local.clone(),
                        type_ann: None,
                    });
                }
            }
        }
    }

    stmts.visit_mut_with(&mut SlotRewriter {
        state_param,
        locals: &locals,
    });

    let decls = collector
        .slots
        .iter()
        .map(|slot| VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent {
                id: locals[slot].clone(),
                type_ann: None,
            }),
            init: None,
            definite: false,
        })
        .collect();
    stmts.insert(
        0,
        Stmt::Decl(Decl::Var(Box::new(VarDecl {
            span: DUMMY_SP,
            ctxt: Default::default(),
            kind: VarDeclKind::Var,
            declare: false,
            decls,
        }))),
    );
    true
}

/// The state callback's parameter by resolver identity: a nested generator
/// whose state parameter shares the minified name is a different binding.
fn is_state_param_ref(expr: &Expr, state_param: &Ident) -> bool {
    matches!(expr, Expr::Ident(id) if id.sym == state_param.sym && id.ctxt == state_param.ctxt)
}

/// Regenerator temp slots are spelled `t0`, `t1`, ...
fn is_state_temp_slot_name(name: &Atom) -> bool {
    let rest = name.strip_prefix('t').unwrap_or("");
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn binding_names_from_params(params: &[Param]) -> HashSet<Atom> {
    let mut names = HashSet::default();
    for param in params {
        collect_pat_names(&param.pat, &mut names);
    }
    names
}

#[derive(Default)]
struct IdentifierNameCollector {
    names: HashSet<Atom>,
}

impl Visit for IdentifierNameCollector {
    fn visit_ident(&mut self, ident: &Ident) {
        self.names.insert(ident.sym.clone());
    }
}

/// Extract the mark binding key (sym + ctxt) from the 2nd argument of .wrap(fn, markIdent, ...)
fn extract_wrap_mark_key(stmt: &Stmt) -> Option<BindingKey> {
    let Stmt::Return(ret) = stmt else { return None };
    let arg = ret.arg.as_ref()?;
    let Expr::Call(call) = arg.as_ref() else {
        return None;
    };
    if call.args.len() < 2 {
        return None;
    }
    let Expr::Ident(id) = call.args[1].expr.as_ref() else {
        return None;
    };
    Some((id.sym.clone(), id.ctxt))
}

/// Check if the regenerator.wrap() state machine contains nested control flow
/// (if/else blocks with state transitions) that we can't safely linearize.
fn has_nested_control_flow_in_stmt(stmt: &Stmt) -> bool {
    let Stmt::Return(ret) = stmt else {
        return false;
    };
    let Some(arg) = &ret.arg else { return false };
    let Expr::Call(call) = arg.as_ref() else {
        return false;
    };
    if call.args.is_empty() {
        return false;
    }
    let wrap_try_regions = extract_wrap_try_regions_from_call(call);
    let fn_expr = &call.args[0].expr;
    let cases = match fn_expr.as_ref() {
        Expr::Fn(f) => {
            let state_param = match f.function.params.first().map(|p| &p.pat) {
                Some(Pat::Ident(bi)) => bi.id.clone(),
                _ => return false,
            };
            let Some(body) = &f.function.body else {
                return false;
            };
            extract_switch_cases_ref(body).map(|c| (state_param, c))
        }
        Expr::Arrow(a) => {
            let state_param = match a.params.first() {
                Some(Pat::Ident(bi)) => bi.id.clone(),
                _ => return false,
            };
            match a.body.as_ref() {
                swc_core::ecma::ast::ArrowFunctionBody::FunctionBody(body) => {
                    extract_switch_cases_ref(body).map(|c| (state_param, c))
                }
                _ => None,
            }
        }
        _ => None,
    };
    let Some((state_param, cases)) = cases else {
        return false;
    };
    // Check each case's top-level statements for nested blocks that
    // contain state machine operations (_ctx.next or break). A supported
    // forward state-jump (`if (cond) { _ctx.next = N; break; }`) is decoded
    // structurally, so it does not count as unsupported control flow.
    for case in cases {
        for stmt in &case.cons {
            if has_state_ops_in_nested_block(&state_param, stmt)
                && !is_supported_nested_state_jump(&state_param, stmt)
            {
                return true;
            }
        }
    }
    // `_ctx.catch(...)` is only safe when Babel also supplied the try-region list
    // as the 4th .wrap() argument.
    if wrap_try_regions.is_empty() {
        for case in cases {
            if case_uses_catch(&state_param, case) {
                return true;
            }
        }
    }
    false
}

fn is_supported_nested_state_jump(state_param: &Ident, stmt: &Stmt) -> bool {
    let Stmt::If(if_stmt) = stmt else {
        return false;
    };
    if if_stmt.alt.is_some() {
        return false;
    }
    extract_next_break_target(state_param, &if_stmt.cons).is_some()
}

/// Check if a statement contains _ctx.next assignments or break statements
/// inside nested blocks (if/else, block statements, etc.) — not at the top level.
fn has_state_ops_in_nested_block(state_param: &Ident, stmt: &Stmt) -> bool {
    match stmt {
        Stmt::If(if_stmt) => {
            has_state_ops_deep(state_param, &if_stmt.cons)
                || if_stmt
                    .alt
                    .as_ref()
                    .is_some_and(|alt| has_state_ops_deep(state_param, alt))
        }
        Stmt::Block(block) => block
            .stmts
            .iter()
            .any(|s| has_state_ops_deep(state_param, s)),
        _ => false,
    }
}

fn has_state_ops_deep(state_param: &Ident, stmt: &Stmt) -> bool {
    struct Finder {
        state_param: Ident,
        found: bool,
    }
    impl swc_core::ecma::visit::Visit for Finder {
        fn visit_assign_expr(&mut self, assign: &swc_core::ecma::ast::AssignExpr) {
            if let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) {
                if is_state_param_ref(&left_member.obj, &self.state_param)
                    && is_next_prop(&left_member.prop)
                {
                    self.found = true;
                    return;
                }
            }
            assign.visit_children_with(self);
        }
        fn visit_break_stmt(&mut self, _: &swc_core::ecma::ast::BreakStmt) {
            self.found = true;
        }
    }
    let mut f = Finder {
        state_param: state_param.clone(),
        found: false,
    };
    stmt.visit_with(&mut f);
    f.found
}

/// Check if a switch case contains `_ctx.catch(...)` calls — signals try/catch.
fn case_uses_catch(state_param: &Ident, case: &SwitchCase) -> bool {
    struct CatchFinder {
        state_param: Ident,
        found: bool,
    }
    impl swc_core::ecma::visit::Visit for CatchFinder {
        fn visit_call_expr(&mut self, call: &swc_core::ecma::ast::CallExpr) {
            if let Some(callee) = call.callee.as_expr() {
                if let Expr::Member(member) = callee.as_ref() {
                    if is_state_param_ref(&member.obj, &self.state_param)
                        && member_prop_name(&member.prop, "catch")
                    {
                        self.found = true;
                        return;
                    }
                }
            }
            call.visit_children_with(self);
        }
    }
    let mut f = CatchFinder {
        state_param: state_param.clone(),
        found: false,
    };
    for stmt in &case.cons {
        stmt.visit_with(&mut f);
        if f.found {
            return true;
        }
    }
    false
}

fn extract_switch_cases_ref(body: &FunctionBody) -> Option<&[SwitchCase]> {
    for stmt in &body.stmts {
        match stmt {
            Stmt::While(while_stmt) => {
                if let Some(cases) = switch_cases_from_loop_body_ref(while_stmt.body.as_ref()) {
                    return Some(cases);
                }
            }
            Stmt::For(for_stmt) => {
                if let Some(cases) = switch_cases_from_loop_body_ref(for_stmt.body.as_ref()) {
                    return Some(cases);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_regenerator_wrap_return(stmt: &Stmt) -> bool {
    let Stmt::Return(ret) = stmt else {
        return false;
    };
    let Some(arg) = &ret.arg else { return false };
    is_wrap_call(arg)
}

/// Check if expr is `<something>.wrap(stateMachineFn, ...)` or Babel 7.27+
/// `<something>.w(stateMachineFn, ...)`.
/// where stateMachineFn contains the distinctive `while(true) { switch(param.prev = param.next) }` pattern.
fn is_wrap_call(expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Some(callee_expr) = call.callee.as_expr() else {
        return false;
    };
    let Expr::Member(member) = callee_expr.as_ref() else {
        return false;
    };
    if !is_wrap_prop(&member.prop) {
        return false;
    }
    if call.args.is_empty() {
        return false;
    }
    if !wrap_call_operands_are_canonical(call, member) {
        return false;
    }
    // Validate that the first argument is a state machine function
    is_state_machine_fn(&call.args[0].expr)
}

/// Recovery drops the wrap receiver and the marker/`this` operands and never
/// evaluates the try-region argument, so every dropped operand must match the
/// canonical generated shape. Anything else is not proven regenerator output,
/// and rewriting it could delete a side effect.
fn wrap_call_operands_are_canonical(call: &CallExpr, member: &MemberExpr) -> bool {
    // Generated arity is at most (stateMachineFn, marker, thisArg, tryLocs).
    if call.args.len() > 4 {
        return false;
    }
    if call.args.iter().any(|arg| arg.spread.is_some()) {
        return false;
    }
    if !is_canonical_wrap_receiver(&member.obj) {
        return false;
    }
    // args[1] (marker) and args[2] (thisArg) are dropped without evaluation.
    if !call
        .args
        .iter()
        .skip(1)
        .take(2)
        .all(|arg| is_effect_free_dropped_operand(arg.expr.as_ref()))
    {
        return false;
    }
    // args[3] is the try-region table; require the complete canonical shape,
    // not just an array shell — a non-canonical entry would be dropped
    // without evaluation.
    match call.args.get(3) {
        None => true,
        Some(arg) => match arg.expr.as_ref() {
            Expr::Array(arr) => is_canonical_try_locs_table(arr),
            _ => false,
        },
    }
}

/// The canonical regenerator tryLocs table: an array of region arrays whose
/// slots are numeric literals or holes (Babel emits holes for absent
/// catch/finally slots, e.g. `[[0, , 5]]`). Any other entry — a call, spread,
/// or non-array element — would be discarded without evaluation, so the whole
/// recovery fails closed.
fn is_canonical_try_locs_table(arr: &ArrayLit) -> bool {
    arr.elems.iter().all(|elem| {
        let Some(entry) = elem else {
            return false;
        };
        if entry.spread.is_some() {
            return false;
        }
        let Expr::Array(region) = entry.expr.as_ref() else {
            return false;
        };
        (2..=4).contains(&region.elems.len())
            // The leading tryLoc slot is mandatory; only the later
            // catch/finally/after slots may be holes.
            && region.elems.first().is_some_and(|slot| slot.is_some())
            && region.elems.iter().all(|slot| match slot {
                None => true,
                Some(slot) => {
                    // Region slots are statement indices: non-negative
                    // integers small enough to convert exactly. An
                    // out-of-range value would saturate through the `usize`
                    // cast downstream instead of failing closed here.
                    slot.spread.is_none()
                        && matches!(
                            slot.expr.as_ref(),
                            Expr::Lit(Lit::Num(n)) if n.value >= 0.0
                                && n.value.fract() == 0.0
                                && n.value <= u32::MAX as f64
                        )
                }
            })
    })
}

/// Canonical wrap receivers: the runtime binding (`regeneratorRuntime`, a
/// minified alias), an ident member chain (`runtime.default`), or the Babel
/// 7.18+ lazy runtime call (`_regeneratorRuntime()` / minified `t()`), which
/// takes no arguments. A receiver with arguments or any other effectful shape
/// is rejected: recovery drops its evaluation.
fn is_canonical_wrap_receiver(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_) => true,
        Expr::Member(member) => {
            is_canonical_wrap_receiver(&member.obj) && matches!(&member.prop, MemberProp::Ident(_))
        }
        Expr::Call(call) => {
            call.args.is_empty()
                && call
                    .callee
                    .as_expr()
                    .is_some_and(|callee| matches!(callee.as_ref(), Expr::Ident(_)))
        }
        Expr::Paren(paren) => is_canonical_wrap_receiver(&paren.expr),
        _ => false,
    }
}

/// Side-effect-free shapes Babel emits for the dropped marker/`this`
/// operands: an identifier (`_marked`, `_callee`), an ident member chain with
/// literal computed keys (Babel 6's `_marked[0]`), `this`, a literal
/// (`null`), or `void <literal>`.
fn is_effect_free_dropped_operand(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_) | Expr::This(_) | Expr::Lit(_) => true,
        Expr::Unary(unary) if unary.op == swc_core::ecma::ast::UnaryOp::Void => {
            matches!(unary.arg.as_ref(), Expr::Lit(_))
        }
        Expr::Member(member) => {
            is_effect_free_dropped_operand(&member.obj)
                && match &member.prop {
                    MemberProp::Ident(_) => true,
                    MemberProp::Computed(computed) => {
                        matches!(computed.expr.as_ref(), Expr::Lit(_))
                    }
                    MemberProp::PrivateName(_) => false,
                }
        }
        Expr::Paren(paren) => is_effect_free_dropped_operand(&paren.expr),
        _ => false,
    }
}

/// Check if an expression is a state machine function:
/// `function(param) { while(true) { switch(param.prev = param.next) { ... } } }`
/// or arrow: `(param) => { while(true) { switch(...) { ... } } }`
fn is_state_machine_fn(expr: &Expr) -> bool {
    match expr {
        Expr::Fn(fn_expr) => {
            if fn_expr.function.params.len() != 1 {
                return false;
            }
            let state_param = match &fn_expr.function.params[0].pat {
                Pat::Ident(bi) => &bi.id,
                _ => return false,
            };
            let Some(body) = &fn_expr.function.body else {
                return false;
            };
            has_state_machine_structure(body, state_param)
        }
        Expr::Arrow(arrow) => {
            if arrow.params.len() != 1 {
                return false;
            }
            let state_param = match &arrow.params[0] {
                Pat::Ident(bi) => &bi.id,
                _ => return false,
            };
            match arrow.body.as_ref() {
                swc_core::ecma::ast::ArrowFunctionBody::FunctionBody(body) => {
                    has_state_machine_structure(body, state_param)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Check for `while(true) { switch(param.prev = param.next) { ... case "end": ... } }`
/// or `for(;;) { switch(...) { ... } }`
fn has_state_machine_structure(body: &FunctionBody, state_param: &Ident) -> bool {
    // Look for a while(true) or for(;;) loop containing the switch
    for stmt in &body.stmts {
        match stmt {
            Stmt::While(while_stmt) => {
                if !is_true_expr(&while_stmt.test) {
                    continue;
                }
                if loop_body_has_state_switch(while_stmt.body.as_ref(), state_param) {
                    return true;
                }
            }
            Stmt::For(for_stmt) => {
                // for(;;) — init, test, update all None
                if for_stmt.init.is_some() || for_stmt.test.is_some() || for_stmt.update.is_some() {
                    continue;
                }
                if loop_body_has_state_switch(for_stmt.body.as_ref(), state_param) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_true_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(Lit::Bool(b)) => b.value,
        Expr::Lit(Lit::Num(n)) => n.value != 0.0,
        _ => false,
    }
}

/// Check if a block contains `switch(param.prev = param.next) { ... }` or
/// Babel 7.27+ `switch(param.n) { ... }`.
fn has_state_switch(block: &BlockStmt, state_param: &Ident) -> bool {
    for stmt in &block.stmts {
        if let Stmt::Switch(sw) = stmt {
            if is_state_switch_discriminant(&sw.discriminant, state_param) {
                return true;
            }
        }
    }
    false
}

fn loop_body_has_state_switch(stmt: &Stmt, state_param: &Ident) -> bool {
    match stmt {
        Stmt::Switch(sw) => is_state_switch_discriminant(&sw.discriminant, state_param),
        Stmt::Block(block) => has_state_switch(block, state_param),
        _ => false,
    }
}

fn switch_cases_from_loop_body_ref(stmt: &Stmt) -> Option<&[SwitchCase]> {
    match stmt {
        Stmt::Switch(sw) => Some(&sw.cases),
        Stmt::Block(block) => {
            for inner in &block.stmts {
                if let Stmt::Switch(sw) = inner {
                    return Some(&sw.cases);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_state_switch_discriminant(expr: &Expr, state_param: &Ident) -> bool {
    if let Expr::Member(member) = expr {
        return is_state_param_ref(&member.obj, state_param) && is_next_prop(&member.prop);
    }

    let Expr::Assign(assign) = expr else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    // Left: param.prev or Babel 7.27+ param.p
    let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
        return false;
    };
    if !is_state_param_ref(&left_member.obj, state_param) || !is_prev_prop(&left_member.prop) {
        return false;
    }
    let Expr::Member(right_member) = assign.right.as_ref() else {
        return false;
    };
    is_state_param_ref(&right_member.obj, state_param) && is_next_prop(&right_member.prop)
}

fn extract_wrap_args(
    stmt: Stmt,
) -> Option<(Ident, Vec<SwitchCase>, Vec<[Option<usize>; 4]>, Vec<Stmt>)> {
    let Stmt::Return(ret) = stmt else { return None };
    let arg = *ret.arg?;
    let Expr::Call(call) = arg else { return None };
    let callee_expr = call.callee.as_expr()?;
    let Expr::Member(member) = callee_expr.as_ref() else {
        return None;
    };
    if !is_wrap_prop(&member.prop) {
        return None;
    }
    if call.args.is_empty() {
        return None;
    }
    if !wrap_call_operands_are_canonical(&call, member) {
        return None;
    }

    let try_regions = extract_wrap_try_regions_from_call(&call);
    let fn_arg = *call.args.into_iter().next()?.expr;
    let (state_param, cases, hoisted_locals) = extract_state_machine_parts(fn_arg)?;
    Some((state_param, cases, try_regions, hoisted_locals))
}

fn extract_wrap_try_regions_from_call(
    call: &swc_core::ecma::ast::CallExpr,
) -> Vec<[Option<usize>; 4]> {
    let Some(arg4) = call.args.get(3) else {
        return Vec::new();
    };
    let Expr::Array(arr) = arg4.expr.as_ref() else {
        return Vec::new();
    };
    arr.elems
        .iter()
        .filter_map(|elem| {
            let elem = elem.as_ref()?;
            let Expr::Array(region) = elem.expr.as_ref() else {
                return None;
            };
            parse_try_region_array(region)
        })
        .collect()
}

fn parse_try_region_array(arr: &ArrayLit) -> Option<[Option<usize>; 4]> {
    if arr.elems.len() < 2 {
        return None;
    }
    let mut region = [None; 4];
    for (i, elem) in arr.elems.iter().enumerate().take(4) {
        region[i] = elem.as_ref().and_then(|e| {
            if let Expr::Lit(Lit::Num(n)) = e.expr.as_ref() {
                Some(n.value as usize)
            } else {
                None
            }
        });
    }
    Some(region)
}

fn extract_state_machine_parts(expr: Expr) -> Option<(Ident, Vec<SwitchCase>, Vec<Stmt>)> {
    match expr {
        Expr::Fn(fn_expr) => {
            let state_param = match &fn_expr.function.params.first()?.pat {
                Pat::Ident(bi) => bi.id.clone(),
                _ => return None,
            };
            let body = fn_expr.function.body?;
            let (cases, hoisted_locals) = extract_switch_cases_from_body(body)?;
            Some((state_param, cases, hoisted_locals))
        }
        Expr::Arrow(arrow) => {
            let state_param = match &arrow.params.first()? {
                Pat::Ident(bi) => bi.id.clone(),
                _ => return None,
            };
            let body = match *arrow.body {
                swc_core::ecma::ast::ArrowFunctionBody::FunctionBody(b) => b,
                _ => return None,
            };
            let (cases, hoisted_locals) = extract_switch_cases_from_body(body)?;
            Some((state_param, cases, hoisted_locals))
        }
        _ => None,
    }
}

fn extract_switch_cases_from_body(body: FunctionBody) -> Option<(Vec<SwitchCase>, Vec<Stmt>)> {
    // The state callback may carry trailing uninitialized `var` declarations.
    // They are runtime no-ops but their bindings scope assignments in the
    // switch, so preserve them when the callback is folded into the recovered
    // generator. Any other sibling statement has observable execution timing;
    // fail closed instead of silently dropping it.
    let mut cases = None;
    let mut hoisted_locals = Vec::new();
    for stmt in body.stmts {
        match stmt {
            Stmt::While(while_stmt) => {
                let found = switch_cases_from_loop_body(*while_stmt.body)?;
                if cases.replace(found).is_some() {
                    return None;
                }
            }
            Stmt::For(for_stmt) => {
                let found = switch_cases_from_loop_body(*for_stmt.body)?;
                if cases.replace(found).is_some() {
                    return None;
                }
            }
            Stmt::Decl(Decl::Var(var))
                if var.kind == swc_core::ecma::ast::VarDeclKind::Var
                    && var.decls.iter().all(|decl| decl.init.is_none()) =>
            {
                hoisted_locals.push(Stmt::Decl(Decl::Var(var)));
            }
            Stmt::Empty(_) => {}
            _ => return None,
        }
    }
    Some((cases?, hoisted_locals))
}

fn switch_cases_from_loop_body(stmt: Stmt) -> Option<Vec<SwitchCase>> {
    match stmt {
        Stmt::Switch(sw) => Some(sw.cases),
        Stmt::Block(block) => {
            for inner in block.stmts {
                if let Stmt::Switch(sw) = inner {
                    return Some(sw.cases);
                }
            }
            None
        }
        _ => None,
    }
}

// ============================================================
// Babel state machine decoder
// ============================================================

fn decode_babel_state_machine(
    state_param: &Ident,
    cases: Vec<SwitchCase>,
    mut trys: Vec<[Option<usize>; 4]>,
) -> Vec<Stmt> {
    infer_try_region_nexts(&mut trys, &cases);
    let folded_aliases: HashSet<Atom> = cases
        .iter()
        .flat_map(|case| case.cons.iter())
        .filter_map(|stmt| match extract_catch_value_alias(state_param, stmt)? {
            CatchValueAlias::LocalIdent((name, _)) => Some(name),
            CatchValueAlias::StateMember(_) => None,
        })
        .collect();
    let mut catch_bindings = CatchBindings::for_cases(&cases, &folded_aliases);
    // Collect (label_idx, stmt) pairs
    let mut flat: Vec<(usize, Stmt)> = Vec::new();
    let mut skip_delegate_result_assignments: HashSet<(usize, usize)> = HashSet::default();

    for case in &cases {
        let idx = match case_label_index(case) {
            Some(n) => n,
            None => continue, // skip "end" case
        };
        let next_case_label = next_numeric_case_label(&cases, idx);

        let mut catch_aliases = Vec::new();
        let catch_binding = catch_bindings.for_label(idx, &trys);
        let stmts = &case.cons;
        // The label the decoded statements belong to. Regenerator numbers
        // every instruction but only emits a `case` for jump targets, so a try
        // entry that nothing jumps to (`_ctx.prev = N` after a guard in the
        // same case) starts mid-case: statements after it sit at label N of the
        // try table, not at the case label.
        let mut label = idx;
        let mut i = 0;
        while i < stmts.len() {
            let stmt = &stmts[i];

            if skip_delegate_result_assignments.contains(&(idx, i)) {
                i += 1;
                continue;
            }

            // Detect _ctx.next = N; break; pairs. When N < idx (a back-edge),
            // preserve the goto as `return [3, N]` so `recover_index_loops`
            // can reconstruct for-loops. Forward/fallthrough gotos are dropped.
            if is_next_assign(state_param, stmt) {
                if let Some(target) = extract_state_next_assign_target(state_param, stmt) {
                    if i + 1 < stmts.len() && matches!(stmts[i + 1], Stmt::Break(_)) {
                        if next_break_is_kept_jump(label, target, next_case_label, &trys) {
                            flat.push((label, jump_return_stmt(target)));
                        }
                        i += 2;
                        continue;
                    }
                }
                i += 1;
                continue;
            }

            // Babel's `_ctx.prev = N` / `_ctx.p = N` bookkeeping. A try entry
            // past the case label relabels the rest of the case (see `label`).
            if is_prev_assign(state_param, stmt) {
                if let Some(entry) = extract_prev_assign_target(state_param, stmt) {
                    if entry > label && trys.iter().any(|region| region[0] == Some(entry)) {
                        label = entry;
                    }
                }
                i += 1;
                continue;
            }

            // Skip _ctx.label = N (tslib-style, shouldn't appear but be safe)
            if is_label_assign(state_param, stmt) {
                i += 1;
                continue;
            }

            // Handle _ctx.trys.push([...]) for try/catch regions
            if let Some(region) = extract_trys_push(state_param, stmt) {
                trys.push(region);
                i += 1;
                continue;
            }

            if catch_binding.is_some() {
                if let Some(alias) = extract_catch_value_alias(state_param, stmt) {
                    catch_aliases.push(alias);
                    i += 1;
                    continue;
                }
                // A minifier drops the unused temp of `_t = _ctx.v` and keeps
                // the bare read. It hands over the caught value and is not
                // part of the catch body.
                if is_discarded_catch_value_read(state_param, stmt) {
                    i += 1;
                    continue;
                }
            }

            let mut stmt = stmt.clone();
            if let Some(catch_binding) = &catch_binding {
                let mut replacer = CatchValueReplacer {
                    state_param: state_param.clone(),
                    aliases: catch_aliases.clone(),
                    replacement: Box::new(Expr::Ident(catch_binding.clone())),
                };
                stmt.visit_mut_with(&mut replacer);
            }

            if let Some((decoded, consumed)) = decode_nested_state_jump(state_param, &stmts[i..]) {
                flat.push((label, decoded));
                i += consumed;
                continue;
            }

            // Handle return statements (yields, abrupt returns, stop)
            if let Stmt::Return(ret) = &stmt {
                if let Some(decoded) = decode_return(state_param, ret) {
                    match decoded {
                        DecodedReturn::Return(expr) => {
                            flat.push((
                                label,
                                Stmt::Return(ReturnStmt {
                                    span: DUMMY_SP,
                                    arg: Some(expr),
                                }),
                            ));
                        }
                        // A value-less `_ctx.a(2)` that ends the last case
                        // is the machine's end, the same as `stop()`.
                        DecodedReturn::ReturnVoid
                            if next_case_label.is_none()
                                && i + 1 == stmts.len()
                                && ret.arg.as_deref().is_some_and(|arg| {
                                    is_value_less_short_return(state_param, arg)
                                }) => {}
                        DecodedReturn::ReturnVoid => {
                            flat.push((
                                label,
                                Stmt::Return(ReturnStmt {
                                    span: DUMMY_SP,
                                    arg: None,
                                }),
                            ));
                        }
                        DecodedReturn::Throw(expr) => {
                            flat.push((
                                label,
                                Stmt::Throw(swc_core::ecma::ast::ThrowStmt {
                                    span: DUMMY_SP,
                                    arg: expr,
                                }),
                            ));
                        }
                        DecodedReturn::Stop => {} // end of generator, drop
                        DecodedReturn::CommaYield {
                            effects,
                            value: expr,
                        } => {
                            // return _ctx.next = N, a(), value → a(); yield value
                            for effect in effects {
                                flat.push((
                                    label,
                                    Stmt::Expr(ExprStmt {
                                        span: DUMMY_SP,
                                        expr: effect,
                                    }),
                                ));
                            }
                            flat.push((
                                label,
                                Stmt::Expr(ExprStmt {
                                    span: DUMMY_SP,
                                    expr: Box::new(Expr::Yield(YieldExpr {
                                        span: DUMMY_SP,
                                        delegate: false,
                                        arg: Some(expr),
                                    })),
                                }),
                            ));
                        }
                        DecodedReturn::DelegateYield {
                            expr,
                            result_name,
                            next_loc,
                        } => {
                            if let (Some(result_name), Some(next_loc)) =
                                (result_name.as_ref(), next_loc)
                            {
                                if let Some((assign_index, assign_stmt)) =
                                    extract_delegate_result_assignment(
                                        state_param,
                                        &cases,
                                        next_loc,
                                        result_name,
                                        expr.clone(),
                                    )
                                {
                                    skip_delegate_result_assignments
                                        .insert((next_loc, assign_index));
                                    flat.push((label, assign_stmt));
                                } else {
                                    flat.push((
                                        label,
                                        Stmt::Expr(ExprStmt {
                                            span: DUMMY_SP,
                                            expr: delegate_yield_expr(expr),
                                        }),
                                    ));
                                }
                            } else {
                                flat.push((
                                    label,
                                    Stmt::Expr(ExprStmt {
                                        span: DUMMY_SP,
                                        expr: delegate_yield_expr(expr),
                                    }),
                                ));
                            }
                        }
                    }
                    i += 1;
                    continue;
                }
                // Plain return with non-pattern expression: treat as yield
                if let Some(arg) = &ret.arg {
                    if !is_stop_call(state_param, arg) {
                        flat.push((
                            label,
                            Stmt::Expr(ExprStmt {
                                span: DUMMY_SP,
                                expr: Box::new(Expr::Yield(YieldExpr {
                                    span: DUMMY_SP,
                                    delegate: false,
                                    arg: Some(arg.clone()),
                                })),
                            }),
                        ));
                        i += 1;
                        continue;
                    }
                }
                i += 1;
                continue;
            }

            // Handle break — if the last _ctx.next pointed back to case 0 this is a loop,
            // otherwise it's just a goto (skip it)
            if matches!(stmt, Stmt::Break(_)) {
                i += 1;
                continue;
            }

            // Regular statement — emit as-is
            flat.push((label, stmt));
            i += 1;
        }
    }

    // Phase 2: merge _ctx.sent with previous yield
    let mut output: Vec<(usize, Stmt)> = Vec::new();
    for (idx, stmt) in flat {
        if is_standalone_sent(state_param, &stmt) {
            continue;
        }
        if stmt_uses_sent(state_param, &stmt) {
            if let Some(catch_binding) = catch_bindings.for_label(idx, &trys) {
                let mut replacer = SentReplacer {
                    state_param: state_param.clone(),
                    replacement: Box::new(Expr::Ident(catch_binding)),
                };
                let mut s = stmt;
                s.visit_mut_with(&mut replacer);
                output.push((idx, s));
                continue;
            }
            let merged = if let Some((_, prev)) = output.last() {
                extract_yield_from_stmt(prev).map(|(arg, delegate)| {
                    // Keep `yield*`: Babel 7.27+ reads a delegate's result
                    // through `_ctx.v` like any other resume value.
                    let yield_expr = Box::new(Expr::Yield(YieldExpr {
                        span: DUMMY_SP,
                        delegate,
                        arg: Some(arg),
                    }));
                    let mut replacer = SentReplacer {
                        state_param: state_param.clone(),
                        replacement: yield_expr,
                    };
                    let mut s = stmt.clone();
                    s.visit_mut_with(&mut replacer);
                    s
                })
            } else {
                None
            };
            if let Some(merged_stmt) = merged {
                output.pop();
                output.push((idx, merged_stmt));
            } else {
                let mut replacer = SentReplacer {
                    state_param: state_param.clone(),
                    replacement: Box::new(Expr::Ident(Ident::new_no_ctxt(
                        "undefined".into(),
                        DUMMY_SP,
                    ))),
                };
                let mut s = stmt;
                s.visit_mut_with(&mut replacer);
                output.push((idx, s));
            }
        } else {
            output.push((idx, stmt));
        }
    }

    // Phase 3: Detect infinite loops (case 0 → ... → goto 0 pattern)
    let has_back_edge_to_zero = detect_back_edge_to_zero(state_param, &cases);

    // A forward guard may fold up to a mid-machine join only when every edge
    // the decoder dropped lands on the statement that follows it in label
    // order. A regenerator yield resumes at the `_ctx.next` label set before
    // it, which need not be the next case; folding up to a join could then
    // keep blocks the original machine skips (the `bail_on_nested_control_flow`
    // test in un_regenerator_rule.rs). Otherwise only guards that jump past
    // every remaining block fold.
    let join_mode = if dropped_edges_fall_through(state_param, &cases, &trys) {
        ForwardJumpJoin::MidMachine
    } else {
        ForwardJumpJoin::EndOfMachine
    };

    let mut result = StateMachineProgram::from_labeled_stmts(output, trys)
        .with_catch_bindings(catch_bindings)
        .with_index_loops(IndexLoopContinueMode::SingleBodyJumpTarget)
        .recover_conditional_assignments()
        .recover_conditional_branches(OpcodeReturnScan::IncludeNestedFunctions)
        .resolve_labeled_forward_jumps(OpcodeReturnScan::IncludeNestedFunctions, join_mode)
        .into_reconstructed_stmts_with_index_loops(IndexLoopContinueMode::SingleBodyJumpTarget);
    fold_state_temp_member_calls(state_param, &mut result);

    // Wrap in while(true) if we detected a back-edge to case 0
    if has_back_edge_to_zero && !result.is_empty() {
        result = vec![Stmt::While(WhileStmt {
            span: DUMMY_SP,
            test: Box::new(Expr::Lit(Lit::Bool(swc_core::ecma::ast::Bool {
                span: DUMMY_SP,
                value: true,
            }))),
            body: Box::new(Stmt::Block(BlockStmt {
                span: DUMMY_SP,
                ctxt: Default::default(),
                stmts: result,
            })),
        })];
    }

    result
}

/// Whether the decoded machine falls through wherever the decoder dropped a
/// transfer, which is what makes a mid-machine guard fold sound
/// (`ForwardJumpJoin::MidMachine`). The decoder drops three kinds of edge:
///
/// - a `_ctx.next = N; break;` that `next_break_is_kept_jump` does not keep:
///   allowed here only when it goes to the next case, which is fallthrough, or
///   out of a try region, which try-region reconstruction rebuilds (a dropped
///   back-edge to label 0 fails); a kept jump stays an explicit
///   `return [3, N]` that the fold's body scan rejects;
/// - a yield's resume label (`_ctx.next = N; return value;`, the comma form
///   `return _ctx.next = N, value;`, or a delegate yield's location operand):
///   required here to be the next case label, with the yield ending its case;
/// - `return _ctx.stop()` (and the 7.27+ value-less `_ctx.a(2)`): required
///   here to sit in the last numeric case or the "end" case, where nothing
///   follows it.
///
/// A guard may also not jump to a catch label: the runtime enters a catch only
/// by a throw, and a rebuilt `try` statement cannot express entering it by a
/// jump. (A jump to a finally label is how Babel leaves a try or catch body,
/// and a fold up to it stays inside that body.) Any other top-level
/// shape (a bare `break`, a `_ctx.next` assignment followed by anything but
/// `break` or a yield, a return the decoder does not recognize) fails closed.
fn dropped_edges_fall_through(
    state_param: &Ident,
    cases: &[SwitchCase],
    trys: &[[Option<usize>; 4]],
) -> bool {
    let catch_labels: HashSet<usize> = trys.iter().filter_map(|region| region[1]).collect();
    let last_label = cases.iter().filter_map(case_label_index).max();
    for case in cases {
        let Some(idx) = case_label_index(case) else {
            // The "end" case: only the final `stop()` may live there.
            let only_stop = case.cons.iter().all(|stmt| {
                matches!(stmt, Stmt::Return(ret)
                    if ret.arg.as_deref().is_some_and(|arg| is_stop_call(state_param, arg)))
            });
            if !only_stop {
                return false;
            }
            continue;
        };
        let next_label = next_numeric_case_label(cases, idx);
        let stmts = &case.cons;
        // Tracks the decoder's label, which a mid-case try entry advances.
        let mut label = idx;
        let mut i = 0;
        while i < stmts.len() {
            let stmt = &stmts[i];
            let ends_case = i + 1 == stmts.len();
            if is_prev_assign(state_param, stmt) {
                if let Some(entry) = extract_prev_assign_target(state_param, stmt) {
                    if entry > label && trys.iter().any(|region| region[0] == Some(entry)) {
                        label = entry;
                    }
                }
                i += 1;
                continue;
            }
            if is_next_assign(state_param, stmt) {
                let Some(target) = extract_state_next_assign_target(state_param, stmt) else {
                    return false;
                };
                match stmts.get(i + 1) {
                    // A kept jump, fallthrough to the next case, or a try
                    // exit. Any other dropped goto (the back-edge to label 0
                    // that the caller rebuilds as `while (true)`, a goto to
                    // its own label) does not fall through.
                    Some(Stmt::Break(_)) => {
                        if !next_break_is_kept_jump(label, target, next_label, trys)
                            && Some(target) != next_label
                            && !is_try_region_exit(label, target, trys)
                        {
                            return false;
                        }
                    }
                    Some(Stmt::Return(ret))
                        if i + 2 == stmts.len()
                            && ret.arg.is_some()
                            && decode_return(state_param, ret).is_none() =>
                    {
                        // `_ctx.next = N; return value;` is a yield.
                        if Some(target) != next_label {
                            return false;
                        }
                    }
                    _ => return false,
                }
                i += 2;
                continue;
            }
            match stmt {
                Stmt::Break(_) => return false,
                Stmt::If(if_stmt) => {
                    if let Some(target) = extract_next_break_target(state_param, &if_stmt.cons) {
                        if catch_labels.contains(&target) {
                            return false;
                        }
                        // `if (c) { _ctx.next = N; break; }` followed by
                        // `return _ctx.abrupt("continue", M);` decodes as one
                        // guard to M (see `decode_nested_state_jump`).
                        if let Some(continue_target) = stmts
                            .get(i + 1)
                            .and_then(|next| extract_continue_target(state_param, next))
                            .filter(|continue_target| *continue_target != target)
                        {
                            if catch_labels.contains(&continue_target) {
                                return false;
                            }
                            i += 2;
                            continue;
                        }
                    }
                }
                Stmt::Return(ret) => {
                    let Some(arg) = ret.arg.as_deref() else {
                        return false;
                    };
                    match decode_return(state_param, ret) {
                        Some(DecodedReturn::CommaYield { .. }) => {
                            let target = match arg {
                                Expr::Seq(seq) => seq
                                    .exprs
                                    .first()
                                    .and_then(|first| next_assign_expr_target(state_param, first)),
                                _ => None,
                            };
                            if !ends_case || target.is_none() || target != next_label {
                                return false;
                            }
                        }
                        Some(DecodedReturn::DelegateYield { next_loc, .. }) => {
                            if !ends_case || next_loc.is_none() || next_loc != next_label {
                                return false;
                            }
                        }
                        Some(DecodedReturn::Stop) => {
                            if !is_finish_call(state_param, arg) && Some(idx) != last_label {
                                return false;
                            }
                        }
                        Some(
                            DecodedReturn::Return(_)
                            | DecodedReturn::ReturnVoid
                            | DecodedReturn::Throw(_),
                        ) => {}
                        // A value return with no resume label set before it.
                        None => return false,
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    true
}

fn detect_back_edge_to_zero(state_param: &Ident, cases: &[SwitchCase]) -> bool {
    for case in cases {
        let idx = match case_label_index(case) {
            Some(n) => n,
            None => continue,
        };
        if idx == 0 {
            continue;
        }
        for stmt in &case.cons {
            if is_next_assign_to(state_param, stmt, 0) {
                return true;
            }
            // Check comma operator: return _ctx.next = 0, ...
            if let Stmt::Return(ret) = stmt {
                if let Some(arg) = &ret.arg {
                    if is_comma_next_assign_to(state_param, arg, 0) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn decode_nested_state_jump(state_param: &Ident, stmts: &[Stmt]) -> Option<(Stmt, usize)> {
    let Stmt::If(if_stmt) = stmts.first()? else {
        return None;
    };
    if if_stmt.alt.is_some() {
        return None;
    }
    let goto_target = extract_next_break_target(state_param, &if_stmt.cons)?;

    if let Some(continue_target) = stmts
        .get(1)
        .and_then(|stmt| extract_continue_target(state_param, stmt))
    {
        if continue_target != goto_target {
            return Some((
                jump_if_stmt(invert_condition(&if_stmt.test), continue_target),
                2,
            ));
        }
    }

    Some((jump_if_stmt(if_stmt.test.clone(), goto_target), 1))
}

fn extract_next_break_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    let Stmt::Block(block) = stmt else {
        return None;
    };
    if block.stmts.len() != 2 || !matches!(block.stmts[1], Stmt::Break(_)) {
        return None;
    }
    extract_state_next_assign_target(state_param, &block.stmts[0])
}

fn extract_state_next_assign_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    next_assign_expr_target(state_param, expr)
}

/// The label `N` of a `_ctx.next = N` / `_ctx.n = N` expression.
fn next_assign_expr_target(state_param: &Ident, expr: &Expr) -> Option<usize> {
    let Expr::Assign(assign) = expr else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let left_member = assign.left.as_simple().and_then(|s| s.as_member())?;
    if !is_state_param_ref(&left_member.obj, state_param) || !is_next_prop(&left_member.prop) {
        return None;
    }
    number_lit_usize(&assign.right)
}

fn extract_continue_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    extract_abrupt_continue_target(state_param, stmt)
        .or_else(|| extract_short_continue_target(state_param, stmt))
}

fn extract_abrupt_continue_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    let Stmt::Return(ret) = stmt else {
        return None;
    };
    let Expr::Call(call) = ret.arg.as_deref()? else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param) || !member_prop_name(&member.prop, "abrupt") {
        return None;
    }
    let Expr::Lit(Lit::Str(kind)) = call.args.first()?.expr.as_ref() else {
        return None;
    };
    if kind.value.as_str() != Some("continue") {
        return None;
    }
    number_lit_usize(&call.args.get(1)?.expr)
}

fn extract_short_continue_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    let Stmt::Return(ret) = stmt else {
        return None;
    };
    let Expr::Call(call) = ret.arg.as_deref()? else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param) || !member_prop_name(&member.prop, "a") {
        return None;
    }
    let Expr::Lit(Lit::Num(kind)) = call.args.first()?.expr.as_ref() else {
        return None;
    };
    if kind.value as u8 != 3 {
        return None;
    }
    number_lit_usize(&call.args.get(1)?.expr)
}

fn jump_if_stmt(test: Box<Expr>, target: usize) -> Stmt {
    Stmt::If(swc_core::ecma::ast::IfStmt {
        span: DUMMY_SP,
        test,
        cons: Box::new(jump_return_stmt(target)),
        alt: None,
    })
}

fn jump_return_stmt(target: usize) -> Stmt {
    Stmt::Return(ReturnStmt {
        span: DUMMY_SP,
        arg: Some(Box::new(Expr::Array(ArrayLit {
            span: DUMMY_SP,
            elems: vec![
                Some(number_array_elem(3.0)),
                Some(number_array_elem(target as f64)),
            ],
        }))),
    })
}

fn number_array_elem(value: f64) -> ExprOrSpread {
    ExprOrSpread {
        spread: None,
        expr: Box::new(Expr::Lit(Lit::Num(Number {
            span: DUMMY_SP,
            value,
            raw: None,
        }))),
    }
}

fn infer_try_region_nexts(trys: &mut [[Option<usize>; 4]], cases: &[SwitchCase]) {
    for region in trys.iter_mut() {
        if region[3].is_some() {
            continue;
        }
        let Some(start) = region[0] else {
            continue;
        };
        let Some(region_body_end) = region[1].or(region[2]) else {
            continue;
        };
        let next = cases
            .iter()
            .filter_map(|case| {
                let idx = case_label_index(case)?;
                if idx < start || idx >= region_body_end {
                    return None;
                }
                case.cons
                    .iter()
                    .filter_map(extract_next_assign_target)
                    .filter(|target| *target > region_body_end)
                    .min()
            })
            .min();
        region[3] = next;
    }
}

/// Whether the decoder keeps a top-level `_ctx.next = target; break;` at
/// `label` as an explicit `return [3, target]` jump. It drops the rest: a
/// back-edge to label 0 (rebuilt as `while (true)` around the machine), a goto
/// to its own label, fallthrough to the next case, and a try-region exit.
fn next_break_is_kept_jump(
    label: usize,
    target: usize,
    next_case_label: Option<usize>,
    trys: &[[Option<usize>; 4]],
) -> bool {
    target > 0
        && (target < label || (target > label && Some(target) != next_case_label))
        && !is_try_region_exit(label, target, trys)
}

fn is_try_region_exit(label: usize, target: usize, trys: &[[Option<usize>; 4]]) -> bool {
    trys.iter().any(|region| {
        let Some(start) = region[0] else {
            return false;
        };
        let Some(end) = region[3].or(region[2]).or(region[1]) else {
            return false;
        };
        if label < start || label >= end {
            return false;
        }
        region[3].is_some_and(|next| target == next)
            || region[2].is_some_and(|finally_start| target == finally_start)
    })
}

fn is_next_assign_to(state_param: &Ident, stmt: &Stmt, target: usize) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
        return false;
    };
    if !is_state_param_ref(&left_member.obj, state_param) || !is_next_prop(&left_member.prop) {
        return false;
    }
    if let Expr::Lit(Lit::Num(n)) = assign.right.as_ref() {
        return n.value as usize == target;
    }
    false
}

fn is_comma_next_assign_to(state_param: &Ident, expr: &Expr, target: usize) -> bool {
    let Expr::Seq(seq) = expr else {
        return false;
    };
    for e in &seq.exprs {
        if let Expr::Assign(assign) = e.as_ref() {
            if assign.op != AssignOp::Assign {
                continue;
            }
            let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
                continue;
            };
            if is_state_param_ref(&left_member.obj, state_param) && is_next_prop(&left_member.prop)
            {
                if let Expr::Lit(Lit::Num(n)) = assign.right.as_ref() {
                    if n.value as usize == target {
                        return true;
                    }
                }
            }
        }
    }
    false
}

enum DecodedReturn {
    Return(Box<Expr>),
    ReturnVoid,
    Throw(Box<Expr>),
    Stop,
    /// `return _ctx.next = N, ...effects, value`: the effects run before the
    /// yield, in order.
    CommaYield {
        effects: Vec<Box<Expr>>,
        value: Box<Expr>,
    },
    DelegateYield {
        expr: Box<Expr>,
        result_name: Option<Atom>,
        next_loc: Option<usize>,
    },
}

fn decode_return(state_param: &Ident, ret: &ReturnStmt) -> Option<DecodedReturn> {
    let arg = ret.arg.as_ref()?;

    // return _ctx.stop()
    if is_stop_call(state_param, arg) || is_finish_call(state_param, arg) {
        return Some(DecodedReturn::Stop);
    }

    if let Some(decoded) = decode_delegate_yield(state_param, arg) {
        return Some(decoded);
    }

    // return _ctx.abrupt("return", value)
    if let Some(decoded) = decode_abrupt(state_param, arg) {
        return Some(decoded);
    }

    // Babel 7.27+: return _ctx.a(2, value)
    if let Some(decoded) = decode_short_abrupt(state_param, arg) {
        return Some(decoded);
    }

    // return (_ctx.next = N, value) — comma operator form
    if let Expr::Seq(seq) = arg.as_ref() {
        if seq.exprs.len() >= 2 {
            // Check if first expression is _ctx.next = N
            if is_next_assign_expr(state_param, &seq.exprs[0]) {
                let value = seq.exprs.last().unwrap().clone();
                let effects = seq.exprs[1..seq.exprs.len() - 1].to_vec();
                return Some(DecodedReturn::CommaYield { effects, value });
            }
        }
    }

    None
}

fn decode_delegate_yield(state_param: &Ident, expr: &Expr) -> Option<DecodedReturn> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param)
        || !(member_prop_name(&member.prop, "delegateYield") || member_prop_name(&member.prop, "d"))
    {
        return None;
    }
    let arg = call.args.first()?.expr.clone();
    let result_name = call.args.get(1).and_then(|arg| {
        if let Expr::Lit(Lit::Str(str_lit)) = arg.expr.as_ref() {
            str_lit.value.as_str().map(Atom::from)
        } else {
            None
        }
    });
    let next_arg = if result_name.is_some() {
        call.args.get(2)
    } else {
        call.args.get(1)
    };
    let next_loc = next_arg.and_then(|arg| number_lit_usize(&arg.expr));
    Some(DecodedReturn::DelegateYield {
        // Name-based unwrap during decode; the post-pass handles minified
        // aliases via detected helper bindings.
        expr: unwrap_regenerator_values(arg, &[]),
        result_name,
        next_loc,
    })
}

fn extract_delegate_result_assignment(
    state_param: &Ident,
    cases: &[SwitchCase],
    next_loc: usize,
    result_name: &Atom,
    yielded: Box<Expr>,
) -> Option<(usize, Stmt)> {
    let case = cases
        .iter()
        .find(|case| case_label_index(case) == Some(next_loc))?;
    for (stmt_index, stmt) in case.cons.iter().enumerate() {
        if is_next_assign(state_param, stmt)
            || is_prev_assign(state_param, stmt)
            || is_label_assign(state_param, stmt)
        {
            continue;
        }
        return rewrite_delegate_result_assignment(state_param, result_name, yielded, stmt)
            .map(|stmt| (stmt_index, stmt));
    }
    None
}

fn rewrite_delegate_result_assignment(
    state_param: &Ident,
    result_name: &Atom,
    yielded: Box<Expr>,
    stmt: &Stmt,
) -> Option<Stmt> {
    match stmt {
        Stmt::Expr(ExprStmt { expr, .. }) => {
            let Expr::Assign(assign) = expr.as_ref() else {
                return None;
            };
            if assign.op != AssignOp::Assign
                || !is_state_result_expr(state_param, &assign.right, result_name)
            {
                return None;
            }
            let mut assign = assign.clone();
            assign.right = delegate_yield_expr(yielded);
            Some(Stmt::Expr(ExprStmt {
                span: DUMMY_SP,
                expr: Box::new(Expr::Assign(assign)),
            }))
        }
        Stmt::Decl(Decl::Var(var_decl)) => {
            let mut changed = false;
            let mut var_decl = var_decl.clone();
            for decl in &mut var_decl.decls {
                if decl
                    .init
                    .as_deref()
                    .is_some_and(|init| is_state_result_expr(state_param, init, result_name))
                {
                    decl.init = Some(delegate_yield_expr(yielded.clone()));
                    changed = true;
                }
            }
            changed.then_some(Stmt::Decl(Decl::Var(var_decl)))
        }
        _ => None,
    }
}

fn delegate_yield_expr(expr: Box<Expr>) -> Box<Expr> {
    Box::new(Expr::Yield(YieldExpr {
        span: DUMMY_SP,
        delegate: true,
        arg: Some(expr),
    }))
}

fn is_state_result_expr(state_param: &Ident, expr: &Expr, result_name: &Atom) -> bool {
    let Expr::Member(member) = strip_parens(expr) else {
        return false;
    };
    is_state_param_ref(&member.obj, state_param)
        && member_prop_atom(&member.prop).as_ref() == Some(result_name)
}

fn unwrap_regenerator_values(expr: Box<Expr>, helpers: &[BindingKey]) -> Box<Expr> {
    let Expr::Call(call) = expr.as_ref() else {
        return expr;
    };
    let Some(callee) = call.callee.as_expr() else {
        return expr;
    };
    let Expr::Ident(id) = callee.as_ref() else {
        return expr;
    };
    // Match the canonical `_regeneratorValues` name, or a detected helper
    // binding (robust to minified/top-level-mangled aliases).
    let is_values_helper = id.sym.as_ref().contains("regeneratorValues")
        || helpers
            .iter()
            .any(|(sym, ctxt)| id.sym == *sym && id.ctxt == *ctxt);
    if is_values_helper {
        return call
            .args
            .first()
            .map(|arg| arg.expr.clone())
            .unwrap_or(expr);
    }
    expr
}

fn is_stop_call(state_param: &Ident, expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Some(callee) = call.callee.as_expr() else {
        return false;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return false;
    };
    is_state_param_ref(&member.obj, state_param) && member_prop_name(&member.prop, "stop")
}

fn is_finish_call(state_param: &Ident, expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Some(callee) = call.callee.as_expr() else {
        return false;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return false;
    };
    is_state_param_ref(&member.obj, state_param)
        && (member_prop_name(&member.prop, "finish") || member_prop_name(&member.prop, "f"))
}

fn decode_abrupt(state_param: &Ident, expr: &Expr) -> Option<DecodedReturn> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param) || !member_prop_name(&member.prop, "abrupt") {
        return None;
    }
    if call.args.is_empty() {
        return None;
    }
    let Expr::Lit(Lit::Str(kind)) = call.args[0].expr.as_ref() else {
        return None;
    };
    let kind_str = kind.value.as_str().unwrap_or("");
    match kind_str {
        "return" => {
            if call.args.len() >= 2 {
                Some(DecodedReturn::Return(call.args[1].expr.clone()))
            } else {
                Some(DecodedReturn::ReturnVoid)
            }
        }
        "throw" => {
            if call.args.len() >= 2 {
                Some(DecodedReturn::Throw(call.args[1].expr.clone()))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `_ctx.a(2)` with no value: Babel 7.27+'s bare `return;`.
fn is_value_less_short_return(state_param: &Ident, expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Some(Expr::Member(member)) = call.callee.as_expr().map(|callee| callee.as_ref()) else {
        return false;
    };
    is_state_param_ref(&member.obj, state_param)
        && member_prop_name(&member.prop, "a")
        && call.args.len() == 1
        && matches!(call.args[0].expr.as_ref(), Expr::Lit(Lit::Num(kind)) if kind.value == 2.0)
}

fn decode_short_abrupt(state_param: &Ident, expr: &Expr) -> Option<DecodedReturn> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param) || !member_prop_name(&member.prop, "a") {
        return None;
    }
    let Expr::Lit(Lit::Num(kind)) = call.args.first()?.expr.as_ref() else {
        return None;
    };
    match kind.value as u8 {
        1 => call
            .args
            .get(1)
            .map(|arg| DecodedReturn::Throw(arg.expr.clone())),
        // A value-less `a(2)` is a bare `return;`, wherever it sits, like
        // `abrupt("return")`. It is not `stop()`: a mid-machine one has
        // cases after it that it skips.
        2 => Some(
            call.args
                .get(1)
                .map(|arg| DecodedReturn::Return(arg.expr.clone()))
                .unwrap_or(DecodedReturn::ReturnVoid),
        ),
        _ => None,
    }
}

fn is_next_assign(state_param: &Ident, stmt: &Stmt) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    is_next_assign_expr(state_param, expr)
}

fn extract_next_assign_target(stmt: &Stmt) -> Option<usize> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let left_member = assign.left.as_simple().and_then(|s| s.as_member())?;
    if !is_next_prop(&left_member.prop) {
        return None;
    }
    let Expr::Lit(Lit::Num(n)) = assign.right.as_ref() else {
        return None;
    };
    Some(n.value as usize)
}

fn is_next_assign_expr(state_param: &Ident, expr: &Expr) -> bool {
    let Expr::Assign(assign) = expr else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
        return false;
    };
    is_state_param_ref(&left_member.obj, state_param) && is_next_prop(&left_member.prop)
}

fn is_next_prop(prop: &MemberProp) -> bool {
    member_prop_name(prop, "next") || member_prop_name(prop, "n")
}

fn is_wrap_prop(prop: &MemberProp) -> bool {
    member_prop_name(prop, "wrap") || member_prop_name(prop, "w")
}

fn is_mark_prop(prop: &MemberProp) -> bool {
    member_prop_name(prop, "mark") || member_prop_name(prop, "m")
}

fn is_label_assign(state_param: &Ident, stmt: &Stmt) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
        return false;
    };
    is_state_param_ref(&left_member.obj, state_param)
        && member_prop_name(&left_member.prop, "label")
}

fn is_prev_assign(state_param: &Ident, stmt: &Stmt) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let Some(left_member) = assign.left.as_simple().and_then(|s| s.as_member()) else {
        return false;
    };
    is_state_param_ref(&left_member.obj, state_param) && is_prev_prop(&left_member.prop)
}

/// The label a `_ctx.prev = N` / `_ctx.p = N` statement records.
fn extract_prev_assign_target(state_param: &Ident, stmt: &Stmt) -> Option<usize> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let left_member = assign.left.as_simple().and_then(|s| s.as_member())?;
    if !is_state_param_ref(&left_member.obj, state_param) || !is_prev_prop(&left_member.prop) {
        return None;
    }
    number_lit_usize(&assign.right)
}

fn is_prev_prop(prop: &MemberProp) -> bool {
    member_prop_name(prop, "prev") || member_prop_name(prop, "p")
}

fn case_label_index(case: &SwitchCase) -> Option<usize> {
    let test = case.test.as_ref()?;
    if let Expr::Lit(Lit::Num(n)) = test.as_ref() {
        Some(n.value as usize)
    } else {
        None // "end" case
    }
}

fn next_numeric_case_label(cases: &[SwitchCase], current: usize) -> Option<usize> {
    cases
        .iter()
        .filter_map(case_label_index)
        .filter(|label| *label > current)
        .min()
}

fn extract_trys_push(state_param: &Ident, stmt: &Stmt) -> Option<[Option<usize>; 4]> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let callee_expr = call.callee.as_expr()?;
    let Expr::Member(callee_mem) = callee_expr.as_ref() else {
        return None;
    };
    let Expr::Member(outer_mem) = callee_mem.obj.as_ref() else {
        return None;
    };
    if !is_state_param_ref(&outer_mem.obj, state_param) {
        return None;
    }
    if !member_prop_name(&outer_mem.prop, "trys") {
        return None;
    }
    if !member_prop_name(&callee_mem.prop, "push") {
        return None;
    }
    if call.args.len() != 1 {
        return None;
    }
    let Expr::Array(arr) = call.args[0].expr.as_ref() else {
        return None;
    };
    parse_try_region_array(arr)
}

fn is_standalone_sent(state_param: &Ident, stmt: &Stmt) -> bool {
    if let Stmt::Expr(ExprStmt { expr, .. }) = stmt {
        return is_sent_access(state_param, expr);
    }
    false
}

fn is_sent_access(state_param: &Ident, expr: &Expr) -> bool {
    // _ctx.sent (property access, not method call like tslib)
    if let Expr::Member(member) = expr {
        return is_state_param_ref(&member.obj, state_param) && is_sent_prop(&member.prop);
    }
    // Also handle _ctx.sent() (some versions use method call)
    if let Expr::Call(call) = expr {
        if let Some(callee) = call.callee.as_expr() {
            if let Expr::Member(member) = callee.as_ref() {
                return is_state_param_ref(&member.obj, state_param) && is_sent_prop(&member.prop);
            }
        }
    }
    false
}

fn stmt_uses_sent(state_param: &Ident, stmt: &Stmt) -> bool {
    struct Finder {
        state_param: Ident,
        found: bool,
    }
    impl swc_core::ecma::visit::Visit for Finder {
        fn visit_function(&mut self, _func: &Function) {}

        fn visit_arrow_expr(&mut self, _arrow: &ArrowExpr) {}

        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if is_state_param_ref(&member.obj, &self.state_param) && is_sent_prop(&member.prop) {
                self.found = true;
                return;
            }
            member.visit_children_with(self);
        }
    }
    let mut f = Finder {
        state_param: state_param.clone(),
        found: false,
    };
    stmt.visit_with(&mut f);
    f.found
}

/// The argument of an expression-statement yield, and whether it is a
/// `yield*`.
fn extract_yield_from_stmt(stmt: &Stmt) -> Option<(Box<Expr>, bool)> {
    if let Stmt::Expr(ExprStmt { expr, .. }) = stmt {
        if let Expr::Yield(y) = expr.as_ref() {
            return y.arg.clone().map(|arg| (arg, y.delegate));
        }
    }
    None
}

struct SentReplacer {
    state_param: Ident,
    replacement: Box<Expr>,
}

#[derive(Clone)]
enum CatchValueAlias {
    StateMember(Atom),
    LocalIdent(BindingKey),
}

fn extract_catch_value_alias(state_param: &Ident, stmt: &Stmt) -> Option<CatchValueAlias> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }

    if is_state_catch_call(state_param, &assign.right) {
        let left_member = assign.left.as_simple()?.as_member()?;
        if !is_state_param_ref(&left_member.obj, state_param) {
            return None;
        }
        return member_prop_atom(&left_member.prop).map(CatchValueAlias::StateMember);
    }

    if is_sent_access(state_param, &assign.right) {
        let ident = assign.left.as_simple()?.as_ident()?;
        return Some(CatchValueAlias::LocalIdent((ident.sym.clone(), ident.ctxt)));
    }

    None
}

fn is_discarded_catch_value_read(state_param: &Ident, stmt: &Stmt) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    matches!(expr.as_ref(), Expr::Member(_)) && is_sent_access(state_param, expr)
}

fn is_state_catch_call(state_param: &Ident, expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Some(callee) = call.callee.as_expr() else {
        return false;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return false;
    };
    is_state_param_ref(&member.obj, state_param) && member_prop_name(&member.prop, "catch")
}

struct CatchValueReplacer {
    state_param: Ident,
    aliases: Vec<CatchValueAlias>,
    replacement: Box<Expr>,
}

impl VisitMut for CatchValueReplacer {
    fn visit_mut_function(&mut self, _func: &mut Function) {}

    fn visit_mut_arrow_expr(&mut self, _arrow: &mut ArrowExpr) {}

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if is_sent_access(&self.state_param, expr) {
            *expr = *self.replacement.clone();
            return;
        }

        if let Expr::Ident(id) = expr {
            if self.aliases.iter().any(|alias| {
                matches!(alias, CatchValueAlias::LocalIdent((sym, ctxt)) if id.sym == *sym && id.ctxt == *ctxt)
            }) {
                *expr = *self.replacement.clone();
                return;
            }
        }

        if let Expr::Member(member) = expr {
            if is_state_param_ref(&member.obj, &self.state_param) {
                if let Some(prop) = member_prop_atom(&member.prop) {
                    if self.aliases.iter().any(|alias| {
                        matches!(alias, CatchValueAlias::StateMember(alias_prop) if *alias_prop == prop)
                    }) {
                        *expr = *self.replacement.clone();
                        return;
                    }
                }
            }
        }

        expr.visit_mut_children_with(self);
    }
}

impl VisitMut for SentReplacer {
    fn visit_mut_function(&mut self, _func: &mut Function) {}

    fn visit_mut_arrow_expr(&mut self, _arrow: &mut ArrowExpr) {}

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        // Replace _ctx.sent property access
        if let Expr::Member(member) = expr {
            if is_state_param_ref(&member.obj, &self.state_param) && is_sent_prop(&member.prop) {
                let original_span = expr.span();
                let mut replacement = *self.replacement.clone();
                propagate_span(&mut replacement, original_span);
                *expr = replacement;
                return;
            }
        }
        // Replace _ctx.sent() method call
        if let Expr::Call(call) = expr {
            if let Some(callee) = call.callee.as_expr() {
                if let Expr::Member(member) = callee.as_ref() {
                    if is_state_param_ref(&member.obj, &self.state_param)
                        && is_sent_prop(&member.prop)
                    {
                        let original_span = expr.span();
                        let mut replacement = *self.replacement.clone();
                        propagate_span(&mut replacement, original_span);
                        *expr = replacement;
                        return;
                    }
                }
            }
        }
        expr.visit_mut_children_with(self);
    }
}

fn is_sent_prop(prop: &MemberProp) -> bool {
    member_prop_name(prop, "sent") || member_prop_name(prop, "v")
}

fn fold_state_temp_member_calls(state_param: &Ident, stmts: &mut Vec<Stmt>) {
    let mut folded = Vec::new();
    let mut index = 0usize;

    while index < stmts.len() {
        if let Some((stmt, consumed)) =
            try_fold_state_temp_member_call(state_param, &stmts[index..])
        {
            folded.push(stmt);
            index += consumed;
        } else {
            let mut stmt = stmts[index].clone();
            fold_state_temp_member_calls_in_stmt(state_param, &mut stmt);
            folded.push(stmt);
            index += 1;
        }
    }

    *stmts = folded;
}

fn fold_state_temp_member_calls_in_stmt(state_param: &Ident, stmt: &mut Stmt) {
    match stmt {
        Stmt::Block(block) => fold_state_temp_member_calls(state_param, &mut block.stmts),
        Stmt::For(ForStmt { body, .. }) | Stmt::While(WhileStmt { body, .. }) => {
            if let Stmt::Block(block) = body.as_mut() {
                fold_state_temp_member_calls(state_param, &mut block.stmts);
            }
        }
        Stmt::Try(try_stmt) => {
            fold_state_temp_member_calls(state_param, &mut try_stmt.block.stmts);
            if let Some(handler) = &mut try_stmt.handler {
                fold_state_temp_member_calls(state_param, &mut handler.body.stmts);
            }
            if let Some(finalizer) = &mut try_stmt.finalizer {
                fold_state_temp_member_calls(state_param, &mut finalizer.stmts);
            }
        }
        Stmt::If(if_stmt) => {
            fold_state_temp_member_calls_in_stmt(state_param, &mut if_stmt.cons);
            if let Some(alt) = &mut if_stmt.alt {
                fold_state_temp_member_calls_in_stmt(state_param, alt);
            }
        }
        _ => {}
    }
}

fn try_fold_state_temp_member_call(state_param: &Ident, stmts: &[Stmt]) -> Option<(Stmt, usize)> {
    let (receiver_key, receiver) = extract_state_member_assign(state_param, stmts.first()?)?;
    let (arg_key, arg) = extract_state_member_assign(state_param, stmts.get(1)?)?;
    let call = extract_bound_state_member_call(
        state_param,
        stmts.get(2)?,
        &receiver_key,
        receiver,
        &arg_key,
        arg,
    )?;
    Some((
        Stmt::Expr(ExprStmt {
            span: DUMMY_SP,
            expr: Box::new(Expr::Call(call)),
        }),
        3,
    ))
}

/// Fold `_t = o; _t.m.call(_t, args)` back into `o.m(args)` within the
/// statements a decoded state machine spliced into `stmts`. This runs once
/// the decoded body is back in its function, so the temp's declaration and
/// every use it has in the function reach the isolation proof.
fn fold_spliced_local_temp_member_calls(
    stmts: &mut Vec<Stmt>,
    spliced: std::ops::Range<usize>,
    params: &HashSet<Atom>,
) {
    let isolation = BodyTempIsolation::collect(stmts, params);
    let mut tail = stmts.split_off(spliced.end);
    let mut decoded = stmts.split_off(spliced.start);
    fold_local_temp_member_calls(&mut decoded, &isolation);
    stmts.append(&mut decoded);
    stmts.append(&mut tail);
}

fn fold_local_temp_member_calls(stmts: &mut Vec<Stmt>, isolation: &BodyTempIsolation) {
    let mut folded = Vec::new();
    let mut index = 0usize;

    while index < stmts.len() {
        if let Some((stmt, consumed)) = try_fold_local_temp_member_call(&stmts[index..], isolation)
        {
            folded.push(stmt);
            index += consumed;
        } else {
            let mut stmt = stmts[index].clone();
            fold_local_temp_member_calls_in_stmt(&mut stmt, isolation);
            folded.push(stmt);
            index += 1;
        }
    }

    *stmts = folded;
}

fn fold_local_temp_member_calls_in_stmt(stmt: &mut Stmt, isolation: &BodyTempIsolation) {
    match stmt {
        Stmt::Block(block) => fold_local_temp_member_calls(&mut block.stmts, isolation),
        Stmt::For(ForStmt { body, .. }) | Stmt::While(WhileStmt { body, .. }) => {
            if let Stmt::Block(block) = body.as_mut() {
                fold_local_temp_member_calls(&mut block.stmts, isolation);
            }
        }
        Stmt::Try(try_stmt) => {
            fold_local_temp_member_calls(&mut try_stmt.block.stmts, isolation);
            if let Some(handler) = &mut try_stmt.handler {
                fold_local_temp_member_calls(&mut handler.body.stmts, isolation);
            }
            if let Some(finalizer) = &mut try_stmt.finalizer {
                fold_local_temp_member_calls(&mut finalizer.stmts, isolation);
            }
        }
        Stmt::If(if_stmt) => {
            fold_local_temp_member_calls_in_stmt(&mut if_stmt.cons, isolation);
            if let Some(alt) = &mut if_stmt.alt {
                fold_local_temp_member_calls_in_stmt(alt, isolation);
            }
        }
        _ => {}
    }
}

fn try_fold_local_temp_member_call(
    stmts: &[Stmt],
    isolation: &BodyTempIsolation,
) -> Option<(Stmt, usize)> {
    let (receiver_key, receiver) = extract_local_temp_assign(stmts.first()?)?;
    let call = extract_bound_local_member_call(stmts.get(1)?, &receiver_key, receiver)?;
    if !isolation.is_isolated_to(&receiver_key, &stmts[..2]) {
        return None;
    }
    Some((
        Stmt::Expr(ExprStmt {
            span: DUMMY_SP,
            expr: Box::new(Expr::Call(call)),
        }),
        2,
    ))
}

fn extract_local_temp_assign(stmt: &Stmt) -> Option<(BindingKey, Box<Expr>)> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let ident = assign.left.as_simple()?.as_ident()?;
    if !is_likely_generated_alias(&ident.sym) {
        return None;
    }
    Some(((ident.sym.clone(), ident.ctxt), assign.right.clone()))
}

fn extract_bound_local_member_call(
    stmt: &Stmt,
    receiver_key: &BindingKey,
    receiver: Box<Expr>,
) -> Option<CallExpr> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(call_member) = callee.as_ref() else {
        return None;
    };
    if !member_prop_name(&call_member.prop, "call") {
        return None;
    }
    let Expr::Member(method_member) = call_member.obj.as_ref() else {
        return None;
    };
    if local_temp_key(&method_member.obj).as_ref() != Some(receiver_key) {
        return None;
    }
    if call.args.is_empty() || local_temp_key(&call.args[0].expr).as_ref() != Some(receiver_key) {
        return None;
    }

    let mut next = call.clone();
    next.callee = Callee::Expr(Box::new(Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: receiver,
        prop: method_member.prop.clone(),
    })));
    next.args.remove(0);
    Some(next)
}

fn local_temp_key(expr: &Expr) -> Option<BindingKey> {
    let Expr::Ident(id) = strip_parens(expr) else {
        return None;
    };
    Some((id.sym.clone(), id.ctxt))
}

fn extract_state_member_assign(state_param: &Ident, stmt: &Stmt) -> Option<(Atom, Box<Expr>)> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let left_member = assign.left.as_simple().and_then(|s| s.as_member())?;
    if !is_state_param_ref(&left_member.obj, state_param) {
        return None;
    }
    let key = member_prop_atom(&left_member.prop)?;
    Some((key, assign.right.clone()))
}

fn extract_bound_state_member_call(
    state_param: &Ident,
    stmt: &Stmt,
    receiver_key: &Atom,
    receiver: Box<Expr>,
    arg_key: &Atom,
    arg: Box<Expr>,
) -> Option<CallExpr> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let callee = call.callee.as_expr()?;
    let Expr::Member(call_member) = callee.as_ref() else {
        return None;
    };
    if !member_prop_name(&call_member.prop, "call") {
        return None;
    }
    let Expr::Member(method_member) = call_member.obj.as_ref() else {
        return None;
    };
    if state_member_key(state_param, &method_member.obj).as_ref() != Some(receiver_key) {
        return None;
    }
    if call.args.len() != 2
        || state_member_key(state_param, &call.args[0].expr).as_ref() != Some(receiver_key)
        || state_member_key(state_param, &call.args[1].expr).as_ref() != Some(arg_key)
    {
        return None;
    }

    let mut next = call.clone();
    next.callee = Callee::Expr(Box::new(Expr::Member(MemberExpr {
        span: DUMMY_SP,
        obj: receiver,
        prop: method_member.prop.clone(),
    })));
    next.args = vec![ExprOrSpread {
        spread: None,
        expr: arg,
    }];
    Some(next)
}

fn state_member_key(state_param: &Ident, expr: &Expr) -> Option<Atom> {
    let Expr::Member(member) = strip_parens(expr) else {
        return None;
    };
    if !is_state_param_ref(&member.obj, state_param) {
        return None;
    }
    member_prop_atom(&member.prop)
}

// ============================================================
// Babel async arrow trampoline cleanup
// ============================================================

fn try_collapse_async_trampoline_iife(expr: &Expr) -> Option<Expr> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if !call.args.is_empty() {
        return None;
    }
    let callee = call.callee.as_expr()?;

    let body = match strip_parens(callee) {
        Expr::Fn(fn_expr) => fn_expr.function.body.as_ref()?,
        Expr::Arrow(arrow) => match arrow.body.as_ref() {
            ArrowFunctionBody::FunctionBody(block) => block,
            ArrowFunctionBody::Expr(_) => return None,
        },
        _ => return None,
    };

    match body.stmts.as_slice() {
        [decl_stmt, return_stmt] => {
            let (binding, async_fn) = async_fn_binding_from_decl_stmt(decl_stmt)?;
            if !return_stmt_applies_binding(return_stmt, &binding) {
                return None;
            }
            Some(anonymous_async_fn_expr(async_fn))
        }
        [private_decl, public_decl, return_stmt] => {
            let (private_binding, async_fn) = async_fn_binding_from_decl_stmt(private_decl)?;
            let public_binding = forwarding_fn_decl_binding(public_decl, &private_binding)?;
            if !return_stmt_returns_binding(return_stmt, &public_binding) {
                return None;
            }
            Some(anonymous_async_fn_expr(async_fn))
        }
        _ => None,
    }
}

fn collapse_async_trampoline_iifes(module: &mut Module) {
    module.visit_mut_with(&mut AsyncTrampolineIifeCollapser);
}

struct AsyncTrampolineIifeCollapser;

impl VisitMut for AsyncTrampolineIifeCollapser {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        if let Some(mut collapsed) = try_collapse_async_trampoline_iife(expr) {
            let original_span = expr.span();
            propagate_span(&mut collapsed, original_span);
            *expr = collapsed;
        }
    }
}

fn collapse_async_trampoline_sequences(module: &mut Module) {
    let binding_ref_counts = collect_binding_ref_counts(module);
    let mut collapser = AsyncTrampolineSequenceCollapser { binding_ref_counts };
    module.visit_mut_with(&mut collapser);
}

struct AsyncTrampolineSequenceCollapser {
    binding_ref_counts: HashMap<BindingKey, usize>,
}

impl VisitMut for AsyncTrampolineSequenceCollapser {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        if let Some(mut collapsed) =
            try_collapse_async_trampoline_sequence(expr, &self.binding_ref_counts)
        {
            let original_span = expr.span();
            propagate_span(&mut collapsed, original_span);
            *expr = collapsed;
        }
    }
}

fn try_collapse_async_trampoline_sequence(
    expr: &Expr,
    binding_ref_counts: &HashMap<BindingKey, usize>,
) -> Option<Expr> {
    let Expr::Seq(seq) = expr else {
        return None;
    };
    let [assignment, wrapper] = seq.exprs.as_slice() else {
        return None;
    };

    let (binding, async_fn) = async_fn_assignment_from_expr(assignment)?;
    if binding_ref_counts.get(&binding).copied() != Some(2) {
        return None;
    }
    if !expr_applies_binding(wrapper, &binding) {
        return None;
    }

    Some(anonymous_async_fn_expr(async_fn))
}

fn collapse_async_trampoline_assignments(module: &mut Module) {
    let mut index = 0;
    while index + 1 < module.body.len() {
        let Some((binding, async_fn)) = async_fn_assignment_from_item(&module.body[index]) else {
            index += 1;
            continue;
        };
        if !var_item_init_applies_binding(&module.body[index + 1], &binding) {
            index += 1;
            continue;
        }
        if binding_used_outside_pair(&module.body, index, index + 1, &binding) {
            index += 1;
            continue;
        }

        if let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = &mut module.body[index + 1] {
            for decl in &mut var.decls {
                if let Some(init) = &decl.init {
                    if expr_applies_binding(init, &binding) {
                        decl.init = Some(Box::new(anonymous_async_fn_expr(async_fn.clone())));
                    }
                }
            }
        }
        module.body.remove(index);
    }
}

fn async_fn_assignment_from_expr(expr: &Expr) -> Option<(BindingKey, FnExpr)> {
    let Expr::Assign(assign) = expr else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(left)) = &assign.left else {
        return None;
    };
    let async_fn = async_fn_from_expr(&assign.right)?;
    Some(((left.id.sym.clone(), left.id.ctxt), async_fn.clone()))
}

fn async_fn_binding_from_decl_stmt(stmt: &Stmt) -> Option<(BindingKey, FnExpr)> {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return None;
    };
    if var.decls.len() != 1 {
        return None;
    }
    let decl = &var.decls[0];
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    let async_fn = async_fn_from_expr(decl.init.as_deref()?)?;
    Some(((binding.id.sym.clone(), binding.id.ctxt), async_fn.clone()))
}

fn async_fn_assignment_from_item(item: &ModuleItem) -> Option<(BindingKey, FnExpr)> {
    let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = item else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Ident(left)) = &assign.left else {
        return None;
    };
    let async_fn = async_fn_from_expr(&assign.right)?;
    Some(((left.id.sym.clone(), left.id.ctxt), async_fn.clone()))
}

fn async_fn_from_expr(expr: &Expr) -> Option<&FnExpr> {
    let Expr::Fn(fn_expr) = expr else {
        return None;
    };
    if fn_expr.function.is_async && !fn_expr.function.is_generator {
        Some(fn_expr)
    } else {
        None
    }
}

fn return_stmt_applies_binding(stmt: &Stmt, binding: &BindingKey) -> bool {
    let Stmt::Return(ret) = stmt else {
        return false;
    };
    let Some(arg) = ret.arg.as_deref() else {
        return false;
    };
    expr_applies_binding(arg, binding)
}

fn return_stmt_returns_binding(stmt: &Stmt, binding: &BindingKey) -> bool {
    let Stmt::Return(ret) = stmt else {
        return false;
    };
    let Some(Expr::Ident(id)) = ret.arg.as_deref() else {
        return false;
    };
    id.sym == binding.0 && id.ctxt == binding.1
}

fn forwarding_fn_decl_binding(stmt: &Stmt, target: &BindingKey) -> Option<BindingKey> {
    let Stmt::Decl(Decl::Fn(fn_decl)) = stmt else {
        return None;
    };
    let body = fn_decl.function.body.as_ref()?;
    let [return_stmt] = body.stmts.as_slice() else {
        return None;
    };
    if !return_stmt_applies_binding(return_stmt, target) {
        return None;
    }
    Some((fn_decl.ident.sym.clone(), fn_decl.ident.ctxt))
}

fn var_item_init_applies_binding(item: &ModuleItem, binding: &BindingKey) -> bool {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return false;
    };
    var.decls.iter().any(|decl| {
        decl.init
            .as_deref()
            .is_some_and(|init| expr_applies_binding(init, binding))
    })
}

fn expr_applies_binding(expr: &Expr, binding: &BindingKey) -> bool {
    if extract_apply_this_arguments_callee(expr)
        .is_some_and(|id| id.sym == binding.0 && id.ctxt == binding.1)
    {
        return true;
    }

    let Expr::Fn(fn_expr) = expr else {
        return false;
    };
    let Some(body) = &fn_expr.function.body else {
        return false;
    };
    let [stmt] = body.stmts.as_slice() else {
        return false;
    };
    return_stmt_applies_binding(stmt, binding)
}

fn anonymous_async_fn_expr(mut fn_expr: FnExpr) -> Expr {
    fn_expr.ident = None;
    Expr::Fn(fn_expr)
}

fn collect_binding_ref_counts(module: &Module) -> HashMap<BindingKey, usize> {
    let mut counter = BindingRefCounter {
        counts: HashMap::default(),
    };
    module.visit_with(&mut counter);
    counter.counts
}

struct BindingRefCounter {
    counts: HashMap<BindingKey, usize>,
}

impl Visit for BindingRefCounter {
    fn visit_var_declarator(&mut self, decl: &VarDeclarator) {
        if let Some(init) = &decl.init {
            init.visit_with(self);
        }
    }

    fn visit_fn_decl(&mut self, fn_decl: &FnDecl) {
        fn_decl.function.visit_with(self);
    }

    fn visit_fn_expr(&mut self, fn_expr: &FnExpr) {
        fn_expr.function.visit_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        *self
            .counts
            .entry((ident.sym.clone(), ident.ctxt))
            .or_default() += 1;
    }
}

// ============================================================
// esbuild __async → async function
// ============================================================

/// Strips a `_regeneratorValues(...)` wrapper from `yield*` delegations whose
/// callee is a detected values-helper binding (post-decode, mangle-safe).
struct RegeneratorValuesUnwrapper<'a> {
    helpers: &'a [BindingKey],
}

impl VisitMut for RegeneratorValuesUnwrapper<'_> {
    fn visit_mut_yield_expr(&mut self, yield_expr: &mut YieldExpr) {
        yield_expr.visit_mut_children_with(self);
        if !yield_expr.delegate {
            return;
        }
        if let Some(arg) = yield_expr.arg.take() {
            yield_expr.arg = Some(unwrap_regenerator_values(arg, self.helpers));
        }
    }
}

/// Collect top-level `_regeneratorValues` helper bindings by canonical name or
/// by body shape (single iterable param, `Symbol.iterator` / `@@iterator`
/// lookup, `TypeError` on non-iterable), which survives minification.
fn collect_regenerator_values_helpers(module: &Module) -> Vec<BindingKey> {
    let mut helpers = Vec::new();
    for item in &module.body {
        match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Fn(fn_decl))) => {
                let name = fn_decl.ident.sym.as_ref();
                if (name.contains("regeneratorValues") || is_likely_generated_alias(name))
                    && fn_is_regenerator_values_helper(&fn_decl.function)
                {
                    helpers.push(binding_key(&fn_decl.ident));
                }
            }
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => {
                for decl in &var.decls {
                    let Pat::Ident(binding) = &decl.name else {
                        continue;
                    };
                    let name = binding.id.sym.as_ref();
                    if !name.contains("regeneratorValues") && !is_likely_generated_alias(name) {
                        continue;
                    }
                    if decl
                        .init
                        .as_deref()
                        .is_some_and(is_regenerator_values_helper_expr)
                    {
                        helpers.push(binding_key(&binding.id));
                    }
                }
            }
            _ => {}
        }
    }
    helpers
}

fn is_regenerator_values_helper_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Fn(fn_expr) => fn_is_regenerator_values_helper(&fn_expr.function),
        Expr::Arrow(arrow) => {
            if arrow.params.len() != 1 {
                return false;
            }
            let mut finder = RegeneratorValuesHelperFinder::default();
            arrow.body.visit_with(&mut finder);
            finder.has_shape()
        }
        _ => false,
    }
}

fn fn_is_regenerator_values_helper(function: &Function) -> bool {
    if function.params.len() != 1 {
        return false;
    }
    let Some(body) = &function.body else {
        return false;
    };
    let mut finder = RegeneratorValuesHelperFinder::default();
    body.visit_with(&mut finder);
    finder.has_shape()
}

#[derive(Default)]
struct RegeneratorValuesHelperFinder {
    found_symbol_iterator: bool,
    found_at_iterator: bool,
    found_type_error: bool,
}

impl RegeneratorValuesHelperFinder {
    fn has_shape(&self) -> bool {
        self.found_symbol_iterator && self.found_at_iterator && self.found_type_error
    }
}

impl Visit for RegeneratorValuesHelperFinder {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if let Expr::Ident(obj) = member.obj.as_ref() {
            if obj.sym.as_ref() == "Symbol" && member_prop_name(&member.prop, "iterator") {
                self.found_symbol_iterator = true;
            }
        }
        member.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym.as_ref() == "TypeError" {
            self.found_type_error = true;
        }
    }

    fn visit_lit(&mut self, lit: &Lit) {
        if let Lit::Str(str_lit) = lit {
            if str_lit.value.as_str() == Some("@@iterator") {
                self.found_at_iterator = true;
            }
        }
    }
}

fn collect_esbuild_yield_star_helpers(module: &Module) -> Vec<BindingKey> {
    module
        .body
        .iter()
        .flat_map(|item| {
            let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
                return Vec::new();
            };
            var.decls
                .iter()
                .filter_map(|decl| {
                    let Pat::Ident(binding) = &decl.name else {
                        return None;
                    };
                    let name = binding.id.sym.as_ref();
                    if name != "__yieldStar" && !is_likely_generated_alias(name) {
                        return None;
                    }
                    let init = decl.init.as_deref()?;
                    if is_esbuild_yield_star_helper_expr(init) {
                        Some((binding.id.sym.clone(), binding.id.ctxt))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn is_esbuild_yield_star_helper_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Arrow(arrow) => {
            let mut finder = EsbuildYieldStarHelperFinder::default();
            arrow.body.visit_with(&mut finder);
            finder.has_shape()
        }
        Expr::Fn(fn_expr) => {
            let Some(body) = &fn_expr.function.body else {
                return false;
            };
            let mut finder = EsbuildYieldStarHelperFinder::default();
            body.visit_with(&mut finder);
            finder.has_shape()
        }
        _ => false,
    }
}

#[derive(Default)]
struct EsbuildYieldStarHelperFinder {
    found_async_iterator: bool,
    found_iterator: bool,
    found_await_wrapper: bool,
}

impl EsbuildYieldStarHelperFinder {
    fn has_shape(&self) -> bool {
        self.found_async_iterator && self.found_iterator && self.found_await_wrapper
    }
}

impl Visit for EsbuildYieldStarHelperFinder {
    fn visit_lit(&mut self, lit: &Lit) {
        if let Lit::Str(str_lit) = lit {
            if str_lit.value.as_str() == Some("asyncIterator") {
                self.found_async_iterator = true;
            }
            if str_lit.value.as_str() == Some("iterator") {
                self.found_iterator = true;
            }
        }
    }

    fn visit_new_expr(&mut self, new_expr: &swc_core::ecma::ast::NewExpr) {
        if new_expr
            .args
            .as_ref()
            .is_some_and(|args| args.len() == 2 && is_number_lit(&args[1].expr, 1.0))
        {
            self.found_await_wrapper = true;
        }
        new_expr.visit_children_with(self);
    }
}

fn unwrap_esbuild_yield_star_arg(
    expr: &Expr,
    esbuild_yield_star_helpers: &[BindingKey],
) -> Option<Box<Expr>> {
    let Expr::Call(call) = strip_parens(expr) else {
        return None;
    };
    if call.args.len() != 1 {
        return None;
    }
    let callee = call.callee.as_expr()?;
    let Expr::Ident(id) = callee.as_ref() else {
        return None;
    };
    if !esbuild_yield_star_helpers
        .iter()
        .any(|(sym, ctxt)| id.sym == *sym && id.ctxt == *ctxt)
    {
        return None;
    }
    Some(call.args[0].expr.clone())
}

/// esbuild's `__async` declarations that are never written. An IIFE bundle
/// keeps the helper in the IIFE's function body, so declarations in nested
/// scopes count too; there the loose top-level shape (a `new Promise` and
/// some `.apply`) is not enough, and the body must step its own third
/// parameter as `generator.apply(__this, __arguments)`.
fn collect_esbuild_async_helpers(module: &Module, unresolved_mark: Mark) -> Vec<BindingKey> {
    let mut helpers = Vec::new();
    for_each_initialized_declarator(module, |binding, init, scope| {
        if is_esbuild_async_helper_binding(&binding.sym, init, unresolved_mark)
            && (scope == DeclaratorScope::Module || esbuild_async_helper_applies_own_params(init))
        {
            helpers.push(binding_key(binding));
        }
    });
    if !helpers.is_empty() {
        let written =
            crate::analysis::binding_uses::BindingUseIndex::collect_direct_write_bindings(module);
        helpers.retain(|key| !written.contains(key));
    }
    helpers
}

/// `(a, b, g) => … g.apply(a, b) …`: the helper's three plain parameters,
/// with the third applied to the first two.
fn esbuild_async_helper_applies_own_params(init: &Expr) -> bool {
    let params: Vec<&Pat> = match strip_parens(init) {
        Expr::Arrow(arrow) => arrow.params.iter().collect(),
        Expr::Fn(fn_expr) => fn_expr.function.params.iter().map(|p| &p.pat).collect(),
        _ => return false,
    };
    let [Pat::Ident(this_arg), Pat::Ident(args), Pat::Ident(generator)] = params.as_slice() else {
        return false;
    };
    struct ApplyFinder {
        this_arg: BindingKey,
        args: BindingKey,
        generator: BindingKey,
        found: bool,
    }
    impl Visit for ApplyFinder {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            let is = |expr: &Expr, key: &BindingKey| expr_matches_binding(strip_parens(expr), key);
            if let Some(Expr::Member(member)) = call.callee.as_expr().map(|c| strip_parens(c)) {
                if member_prop_name(&member.prop, "apply")
                    && is(&member.obj, &self.generator)
                    && matches!(
                        call.args.as_slice(),
                        [first, second]
                            if first.spread.is_none()
                                && second.spread.is_none()
                                && is(&first.expr, &self.this_arg)
                                && is(&second.expr, &self.args)
                    )
                {
                    self.found = true;
                }
            }
            call.visit_children_with(self);
        }
    }
    let mut finder = ApplyFinder {
        this_arg: binding_key(&this_arg.id),
        args: binding_key(&args.id),
        generator: binding_key(&generator.id),
        found: false,
    };
    init.visit_with(&mut finder);
    finder.found
}

/// Whether `name = init` declares esbuild's `__async` helper: the name is
/// `__async` (or a deconflicted copy) or a minified one, and the body builds a
/// `new Promise` that steps a generator through `.apply`. Unpack facts use it
/// to prove a helper exported from another module.
pub(crate) fn is_esbuild_async_helper_binding(
    name: &str,
    init: &Expr,
    unresolved_mark: Mark,
) -> bool {
    (is_esbuild_async_helper_name(name) || is_likely_generated_alias(name))
        && is_esbuild_async_helper_expr(init, unresolved_mark)
}

/// `__async`, or a deconflicted copy when a bundle holds several: esbuild
/// renames it to `__async2`, rollup to `__async$1`.
fn is_esbuild_async_helper_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("__async") else {
        return false;
    };
    let digits = rest.strip_prefix('$').unwrap_or(rest);
    rest.is_empty() || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// esbuild's `__async` returns `new Promise(...)` straight away and steps the
/// generator it built with `.apply` inside that executor. `__asyncGenerator`
/// also calls `.apply` and builds promises, but returns an iterator object, so
/// requiring the returned value to be the Promise keeps it out.
fn is_esbuild_async_helper_expr(expr: &Expr, unresolved_mark: Mark) -> bool {
    let returned = match expr {
        Expr::Arrow(arrow) => match arrow.body.as_ref() {
            ArrowFunctionBody::Expr(expr) => Some(expr.as_ref()),
            ArrowFunctionBody::FunctionBody(block) => single_returned_expr(&block.stmts),
        },
        Expr::Fn(fn_expr) => fn_expr
            .function
            .body
            .as_ref()
            .and_then(|body| single_returned_expr(&body.stmts)),
        _ => None,
    };
    let Some(Expr::New(new_expr)) = returned.map(strip_parens) else {
        return false;
    };
    if !matches!(
        new_expr.callee.as_ref(),
        Expr::Ident(id) if id.sym.as_ref() == "Promise" && id.ctxt.outer() == unresolved_mark
    ) {
        return false;
    }
    let mut finder = GeneratorApplyFinder::default();
    new_expr.args.visit_with(&mut finder);
    finder.found
}

fn single_returned_expr(stmts: &[Stmt]) -> Option<&Expr> {
    let [Stmt::Return(ret)] = stmts else {
        return None;
    };
    ret.arg.as_deref()
}

#[derive(Default)]
struct GeneratorApplyFinder {
    found: bool,
}

impl Visit for GeneratorApplyFinder {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Some(callee) = call.callee.as_expr() {
            if let Expr::Member(member) = callee.as_ref() {
                if member_prop_name(&member.prop, "apply") {
                    self.found = true;
                }
            }
        }
        call.visit_children_with(self);
    }
}

fn try_transform_esbuild_async_function(
    body: &mut FunctionBody,
    esbuild_async_helpers: &[BindingKey],
) -> bool {
    if body.stmts.len() != 1 {
        return false;
    }
    let Stmt::Return(ret) = &body.stmts[0] else {
        return false;
    };
    let Some(arg) = ret.arg.as_deref() else {
        return false;
    };
    let Some(mut stmts) = extract_esbuild_async_call_body(arg, esbuild_async_helpers) else {
        return false;
    };
    replace_yield_with_await(&mut stmts);
    body.stmts = stmts;
    true
}

fn try_transform_esbuild_async_arrow(
    arrow: &mut ArrowExpr,
    esbuild_async_helpers: &[BindingKey],
) -> bool {
    let Some(mut stmts) = (match arrow.body.as_ref() {
        ArrowFunctionBody::Expr(expr) => {
            extract_esbuild_async_call_body(expr, esbuild_async_helpers)
        }
        ArrowFunctionBody::FunctionBody(block) if block.stmts.len() == 1 => {
            let Stmt::Return(ret) = &block.stmts[0] else {
                return false;
            };
            let Some(arg) = ret.arg.as_deref() else {
                return false;
            };
            extract_esbuild_async_call_body(arg, esbuild_async_helpers)
        }
        _ => None,
    }) else {
        return false;
    };

    replace_yield_with_await(&mut stmts);
    arrow.is_async = true;
    *arrow.body = ArrowFunctionBody::FunctionBody(FunctionBody {
        span: DUMMY_SP,
        stmts,
    });
    true
}

fn extract_esbuild_async_call_body(
    expr: &Expr,
    esbuild_async_helpers: &[BindingKey],
) -> Option<Vec<Stmt>> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if call.args.len() != 3 {
        return None;
    }
    let callee = call.callee.as_expr()?;
    if !is_esbuild_async_callee(callee, esbuild_async_helpers) {
        return None;
    }
    if !is_esbuild_async_this_arg(&call.args[0].expr)
        || !is_esbuild_async_arguments_arg(&call.args[1].expr)
    {
        return None;
    }

    let Expr::Fn(fn_expr) = call.args[2].expr.as_ref() else {
        return None;
    };
    if !fn_expr.function.is_generator || !fn_expr.function.params.is_empty() {
        return None;
    }
    Some(fn_expr.function.body.as_ref()?.stmts.clone())
}

fn is_esbuild_async_this_arg(expr: &Expr) -> bool {
    matches!(strip_parens(expr), Expr::This(_) | Expr::Lit(Lit::Null(_)))
}

fn is_esbuild_async_arguments_arg(expr: &Expr) -> bool {
    match strip_parens(expr) {
        Expr::Ident(id) => id.sym.as_ref() == "arguments",
        Expr::Lit(Lit::Null(_)) => true,
        _ => false,
    }
}

fn is_esbuild_async_callee(expr: &Expr, esbuild_async_helpers: &[BindingKey]) -> bool {
    let Expr::Ident(id) = expr else {
        return false;
    };
    esbuild_async_helpers
        .iter()
        .any(|(sym, ctxt)| id.sym == *sym && id.ctxt == *ctxt)
}

// ============================================================
// _asyncToGenerator → async function
// ============================================================

fn is_paramless_async_to_gen_iife(expr: &Expr, async_to_gen_callees: &AsyncToGenCallees) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    if call.args.len() != 1 {
        return false;
    }
    let Some(callee) = call.callee.as_expr() else {
        return false;
    };
    if !is_async_to_gen_callee(callee, async_to_gen_callees) {
        return false;
    }
    match call.args[0].expr.as_ref() {
        Expr::Fn(fn_expr) => fn_expr.function.params.is_empty(),
        Expr::Call(mark_call) => {
            let Some(callee_expr) = mark_call.callee.as_expr() else {
                return false;
            };
            let Expr::Member(member) = callee_expr.as_ref() else {
                return false;
            };
            if !is_mark_prop(&member.prop) || mark_call.args.len() != 1 {
                return false;
            }
            matches!(mark_call.args[0].expr.as_ref(), Expr::Fn(fn_expr) if fn_expr.function.params.is_empty())
        }
        _ => false,
    }
}

fn try_transform_async_to_generator_expr(
    expr: Expr,
    async_to_gen_callees: &AsyncToGenCallees,
    generator_helpers: &AsyncHelperContext,
) -> Option<(Expr, Option<BindingKey>)> {
    let Expr::Call(mut call) = expr else {
        return None;
    };
    if call.args.len() != 1 {
        return None;
    }
    let callee = call.callee.as_expr()?;
    if !is_async_to_gen_callee(callee, async_to_gen_callees) {
        return None;
    }

    let gen_fn_arg = *call.args.remove(0).expr;
    let (mut fn_expr, mark_key) = build_async_fn_expr_from_gen_arg(gen_fn_arg, generator_helpers)?;
    let body = fn_expr.function.body.as_mut()?;
    replace_yield_with_await(&mut body.stmts);
    fn_expr.function.is_async = true;
    fn_expr.function.is_generator = false;
    Some((Expr::Fn(fn_expr), mark_key))
}

fn build_async_fn_expr_from_gen_arg(
    gen_fn_arg: Expr,
    generator_helpers: &AsyncHelperContext,
) -> Option<(FnExpr, Option<BindingKey>)> {
    match gen_fn_arg {
        Expr::Fn(fn_expr) => {
            let mut function = *fn_expr.function;
            let mark_key = if function.is_generator {
                None
            } else {
                let reserved_names = binding_names_from_params(&function.params);
                let body = function.body.as_mut()?;
                if let Some(mark_key) =
                    try_transform_regenerator_wrap_with_reserved(body, &reserved_names)
                {
                    mark_key
                } else if try_transform_ts_generator_body(body, generator_helpers, &reserved_names)
                {
                    None
                } else {
                    return None;
                }
            };
            Some((
                FnExpr {
                    ident: fn_expr.ident,
                    function: Box::new(function),
                },
                mark_key,
            ))
        }
        Expr::Call(mark_call) => {
            let callee_expr = mark_call.callee.as_expr()?;
            let Expr::Member(member) = callee_expr.as_ref() else {
                return None;
            };
            if !is_mark_prop(&member.prop) || mark_call.args.len() != 1 {
                return None;
            }
            let Expr::Fn(fn_expr) = *mark_call.args.into_iter().next()?.expr else {
                return None;
            };
            let mut function = *fn_expr.function;
            let mark_key = if function.is_generator {
                None
            } else {
                let reserved_names = binding_names_from_params(&function.params);
                let body = function.body.as_mut()?;
                if let Some(mark_key) =
                    try_transform_regenerator_wrap_with_reserved(body, &reserved_names)
                {
                    mark_key
                } else if try_transform_ts_generator_body(body, generator_helpers, &reserved_names)
                {
                    None
                } else {
                    return None;
                }
            };
            Some((
                FnExpr {
                    ident: fn_expr.ident,
                    function: Box::new(function),
                },
                mark_key,
            ))
        }
        _ => None,
    }
}

fn try_transform_async_to_generator(
    params: &[Param],
    body: &mut FunctionBody,
    async_to_gen_callees: &AsyncToGenCallees,
    generator_helpers: &AsyncHelperContext,
    _unresolved_mark: Mark,
) -> bool {
    let return_idx = body
        .stmts
        .iter()
        .position(|s| is_async_to_gen_return(s, async_to_gen_callees));
    let return_idx = match return_idx {
        Some(i) => i,
        None => return false,
    };

    // Extract from a clone so a decoder rollback leaves the original return
    // statement intact.
    let Some(mut inner_stmts) = extract_async_to_gen_body(
        body.stmts[return_idx].clone(),
        async_to_gen_callees,
        generator_helpers,
    ) else {
        return false;
    };
    // The generator body and the outer function become one scope. Minifiers
    // reuse names across the two, so rename moved bindings that collide with
    // an outer parameter or identifier, or leave the function alone when a
    // rename is not safe.
    let moved_ids = collect_function_scope_binding_ids(&inner_stmts);
    if !hygienically_move_callback_locals(
        &mut inner_stmts,
        &moved_ids,
        &body.stmts,
        return_idx,
        &binding_names_from_params(params),
    ) {
        return false;
    }
    body.stmts.remove(return_idx);
    replace_yield_with_await(&mut inner_stmts);

    body.stmts.splice(return_idx..return_idx, inner_stmts);
    true
}

/// Bindings of `stmts` that belong to the enclosing function's scope:
/// top-level declarations, plus `var` declarations at any depth outside
/// nested functions and classes.
fn collect_function_scope_binding_ids(stmts: &[Stmt]) -> HashSet<BindingId> {
    struct VarCollector {
        ids: HashSet<BindingId>,
    }

    impl Visit for VarCollector {
        fn visit_var_decl(&mut self, var: &VarDecl) {
            if var.kind == VarDeclKind::Var {
                collect_var_decl_binding_ids(var, &mut self.ids);
            }
            var.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}

        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

        fn visit_class(&mut self, _: &swc_core::ecma::ast::Class) {}
    }

    let mut collector = VarCollector {
        ids: HashSet::default(),
    };
    for stmt in stmts {
        if let Stmt::Decl(decl) = stmt {
            collect_decl_binding_ids(decl, &mut collector.ids);
        }
        stmt.visit_with(&mut collector);
    }
    collector.ids
}

fn is_async_to_gen_return(stmt: &Stmt, async_to_gen_callees: &AsyncToGenCallees) -> bool {
    let Stmt::Return(ret) = stmt else {
        return false;
    };
    let Some(arg) = &ret.arg else { return false };
    is_async_to_gen_call(arg, async_to_gen_callees)
}

/// Check for `_asyncToGenerator(fn)()` — IIFE pattern with scope-aware matching
fn is_async_to_gen_call(expr: &Expr, async_to_gen_callees: &AsyncToGenCallees) -> bool {
    let Expr::Call(outer_call) = expr else {
        return false;
    };
    let Some(outer_callee) = outer_call.callee.as_expr() else {
        return false;
    };
    let Expr::Call(inner_call) = outer_callee.as_ref() else {
        return false;
    };
    let Some(inner_callee) = inner_call.callee.as_expr() else {
        return false;
    };
    is_async_to_gen_callee(inner_callee, async_to_gen_callees)
}

fn is_async_to_gen_callee(expr: &Expr, async_to_gen_callees: &AsyncToGenCallees) -> bool {
    if let Expr::Ident(id) = expr {
        return async_to_gen_callees
            .direct
            .iter()
            .any(|(sym, ctxt)| id.sym == *sym && id.ctxt == *ctxt);
    }

    let Expr::Member(member) = expr else {
        return false;
    };
    let Expr::Ident(obj) = member.obj.as_ref() else {
        return false;
    };
    let candidates = if member_prop_name(&member.prop, "_") {
        async_to_gen_callees.swc_members
    } else if member_prop_name(&member.prop, "default") {
        async_to_gen_callees.default_members
    } else {
        return false;
    };
    candidates.iter().any(|key| binding_key(obj) == *key)
}

fn extract_async_to_gen_body(
    stmt: Stmt,
    async_to_gen_callees: &AsyncToGenCallees,
    generator_helpers: &AsyncHelperContext,
) -> Option<Vec<Stmt>> {
    let Stmt::Return(ret) = stmt else { return None };
    let arg = *ret.arg?;
    // _asyncToGenerator(fn)()
    let Expr::Call(outer_call) = arg else {
        return None;
    };
    // P1-2: Bail out if the outer IIFE call has arguments
    if !outer_call.args.is_empty() {
        return None;
    }
    let Expr::Call(mut inner_call) = *outer_call.callee.expect_expr() else {
        return None;
    };
    let inner_callee = inner_call.callee.as_expr()?;
    if !is_async_to_gen_callee(inner_callee, async_to_gen_callees) {
        return None;
    }
    if inner_call.args.len() != 1 {
        return None;
    }

    let gen_fn_arg = *inner_call.args.remove(0).expr;

    // The argument could be:
    // 1. function*() { ... } — native generator
    // 2. regeneratorRuntime.mark(function _callee() { ... }) — babel wrapped
    match gen_fn_arg {
        Expr::Fn(fn_expr) => {
            // P1-2: Bail out if inner generator has params — real Babel output
            // never has params here (they're on the outer function via closure)
            if !fn_expr.function.params.is_empty() {
                return None;
            }
            if fn_expr.function.is_generator {
                // Native generator: just extract body
                return fn_expr.function.body.map(|b| b.stmts);
            }
            // Non-generator function that contains regeneratorRuntime.wrap
            let mut body = fn_expr.function.body?;
            if try_transform_regenerator_wrap(&mut body).is_some()
                || try_transform_ts_generator_body(
                    &mut body,
                    generator_helpers,
                    &HashSet::default(),
                )
            {
                return Some(body.stmts);
            }
            None
        }
        Expr::Call(mark_call) => {
            // regeneratorRuntime.mark(function _callee() { ... })
            let callee_expr = mark_call.callee.as_expr()?;
            let Expr::Member(member) = callee_expr.as_ref() else {
                return None;
            };
            if !is_mark_prop(&member.prop) {
                return None;
            }
            if mark_call.args.len() != 1 {
                return None;
            }
            let inner_fn = *mark_call.args.into_iter().next()?.expr;
            let Expr::Fn(fn_expr) = inner_fn else {
                return None;
            };
            let mut body = fn_expr.function.body?;
            if try_transform_regenerator_wrap(&mut body).is_some()
                || try_transform_ts_generator_body(
                    &mut body,
                    generator_helpers,
                    &HashSet::default(),
                )
            {
                return Some(body.stmts);
            }
            None
        }
        _ => None,
    }
}

fn replace_yield_with_await(stmts: &mut Vec<Stmt>) {
    struct YieldToAwait;
    impl VisitMut for YieldToAwait {
        fn visit_mut_function(&mut self, _func: &mut Function) {}

        fn visit_mut_arrow_expr(&mut self, _arrow: &mut ArrowExpr) {}

        fn visit_mut_expr(&mut self, expr: &mut Expr) {
            if let Expr::Yield(y) = expr {
                let yield_span = y.span;
                let arg = y.arg.take().unwrap_or_else(|| {
                    Box::new(Expr::Ident(Ident::new_no_ctxt(
                        "undefined".into(),
                        DUMMY_SP,
                    )))
                });
                *expr = Expr::Await(AwaitExpr {
                    span: yield_span,
                    arg,
                });
                expr.visit_mut_children_with(self);
                return;
            }
            expr.visit_mut_children_with(self);
        }
    }
    let mut v = YieldToAwait;
    for s in stmts.iter_mut() {
        s.visit_mut_with(&mut v);
    }
}

// ============================================================
// Module-level cleanup: remove regeneratorRuntime.mark() decls
// ============================================================

/// Remove only the mark declarations whose bindings were consumed by
/// successful `.wrap()` transforms. Only removes `var x = <expr>.mark(fn)`
/// where `(x.sym, x.ctxt)` matches a consumed mark key.
fn remove_consumed_mark_declarations(module: &mut Module, consumed_marks: &[BindingKey]) {
    if consumed_marks.is_empty() {
        return;
    }
    module.body.retain_mut(|item| {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            return true;
        };
        var.decls.retain(|decl| {
            let Pat::Ident(bi) = &decl.name else {
                return true;
            };
            if !consumed_marks
                .iter()
                .any(|(sym, ctxt)| bi.id.sym == *sym && bi.id.ctxt == *ctxt)
            {
                return true;
            }
            // Only remove if the initializer is a .mark() call
            let Some(init) = &decl.init else {
                return true;
            };
            let Expr::Call(call) = init.as_ref() else {
                return true;
            };
            let Some(callee) = call.callee.as_expr() else {
                return true;
            };
            let Expr::Member(member) = callee.as_ref() else {
                return true;
            };
            !is_mark_prop(&member.prop)
        });
        !var.decls.is_empty()
    });
}

fn remove_unused_helper_decls(module: &mut Module, helpers: &[BindingKey]) {
    let candidates = helpers.iter().cloned().collect();
    remove_unused_helper_declarations(module, &candidates);
}

// ============================================================
// Shared helpers
// ============================================================

/// Set the span on the outermost node of a replacement expression, covering the
/// expr types this rule produces at replacement sites. Only touches the outer
/// wrapper -- inner sub-nodes keep their original (or DUMMY) spans.
fn propagate_span(expr: &mut Expr, span: Span) {
    if span.lo.0 == 0 {
        return;
    }
    match expr {
        Expr::Call(e) => e.span = span,
        Expr::Fn(e) => e.function.span = span,
        Expr::Await(e) => e.span = span,
        Expr::Yield(e) => e.span = span,
        Expr::Paren(e) => e.span = span,
        Expr::Member(e) => e.span = span,
        _ => {}
    }
}

fn member_prop_atom(prop: &MemberProp) -> Option<Atom> {
    match prop {
        MemberProp::Ident(id) => Some(id.sym.clone()),
        MemberProp::Computed(c) => {
            if let Expr::Lit(Lit::Str(s)) = c.expr.as_ref() {
                s.value.as_str().map(Atom::from)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_number_lit(expr: &Expr, expected: f64) -> bool {
    matches!(strip_parens(expr), Expr::Lit(Lit::Num(num)) if num.value == expected)
}

fn number_lit_usize(expr: &Expr) -> Option<usize> {
    let Expr::Lit(Lit::Num(num)) = strip_parens(expr) else {
        return None;
    };
    Some(num.value as usize)
}

fn export_name_is(name: &swc_core::ecma::ast::ModuleExportName, expected: &str) -> bool {
    match name {
        swc_core::ecma::ast::ModuleExportName::Ident(id) => id.sym.as_ref() == expected,
        swc_core::ecma::ast::ModuleExportName::Str(s) => s.value.as_str() == Some(expected),
    }
}

fn export_name_atom(name: &swc_core::ecma::ast::ModuleExportName) -> Atom {
    match name {
        swc_core::ecma::ast::ModuleExportName::Ident(id) => id.sym.clone(),
        swc_core::ecma::ast::ModuleExportName::Str(s) => str_to_atom(&s.value),
    }
}

fn str_to_atom(value: &swc_core::atoms::Wtf8Atom) -> Atom {
    Atom::from(value.as_str().unwrap_or(""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use swc_core::common::{sync::Lrc, FileName, Globals, SourceMap, GLOBALS};
    use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax};
    use swc_core::ecma::transforms::base::resolver;

    #[test]
    fn catch_binding_and_its_references_share_one_context() {
        let source = r#"
var _marked = regeneratorRuntime.mark(g);
function g() {
  return regeneratorRuntime.wrap(function(_ctx) {
    while (true) {
      switch (_ctx.prev = _ctx.next) {
        case 0:
          _ctx.prev = 0;
          _ctx.next = 3;
          return doThing();
        case 3:
          _ctx.next = 8;
          break;
        case 5:
          _ctx.prev = 5;
          _ctx.t0 = _ctx.catch(0);
          handle(_ctx.t0);
        case 8:
        case "end":
          return _ctx.stop();
      }
    }
  }, _marked, null, [[0, 5]]);
}
"#;
        GLOBALS.set(&Globals::new(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let mut module = crate::unpacker::parse_es_module(source, "fixture.js", cm)
                .expect("fixture should parse");
            let unresolved_mark = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));

            module.visit_mut_with(&mut UnRegenerator::new(unresolved_mark));

            #[derive(Default)]
            struct Errors(Vec<Ident>);
            impl Visit for Errors {
                fn visit_ident(&mut self, ident: &Ident) {
                    if ident.sym == "error" {
                        self.0.push(ident.clone());
                    }
                }
            }
            let mut errors = Errors::default();
            module.visit_with(&mut errors);
            assert_eq!(
                errors.0.len(),
                2,
                "catch parameter plus one reference: {:?}",
                errors.0
            );
            assert_eq!(errors.0[0].ctxt, errors.0[1].ctxt);
            assert_ne!(errors.0[0].ctxt, swc_core::common::SyntaxContext::empty());
            assert_ne!(errors.0[0].ctxt.outer(), unresolved_mark);
        });
    }

    #[test]
    fn ts_decoder_handoff_resolves_canonical_values_and_preserves_shadowing() {
        // Test the generator decoder before async yield-to-await conversion.
        // Opcode 5 means yield*, not an await; wrapping this synthetic shape
        // in an async helper would not model compiler-lowered async source.
        for name in ["__values", "_ts_values"] {
            for shadowed in [false, true] {
                GLOBALS.set(&Globals::new(), || {
                    let parameter = if shadowed { name } else { "items" };
                    let source = format!(
                        r#"
import {{ __generator as generator }} from "tslib";
function inner({parameter}) {{
    return generator(this, function(state) {{
        switch (state.label) {{
            case 0: return [5, {name}(items)];
            case 1: state.sent(); return [2];
        }}
    }});
}}
"#
                    );
                    let cm: Lrc<SourceMap> = Default::default();
                    let file = cm.new_source_file(Lrc::new(FileName::Anon), source);
                    let lexer = Lexer::new(
                        Syntax::Es(EsSyntax::default()),
                        Default::default(),
                        StringInput::from(&*file),
                        None,
                    );
                    let mut module = Parser::new_from(lexer).parse_module().unwrap();
                    let unresolved_mark = Mark::new();
                    module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
                    let local_helpers =
                        LocalHelperContext::collect_with_mark(&module, unresolved_mark);
                    let mut helpers = AsyncHelperContext::from_local_helpers(
                        &local_helpers,
                        Some(unresolved_mark),
                    );
                    helpers.record_module_hazards(&module);
                    let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(inner))) = &module.body[1] else {
                        panic!("expected inner function");
                    };
                    let (_, statements, _) = extract_async_to_gen_body_with_params(
                        Expr::Fn(FnExpr {
                            ident: None,
                            function: inner.function.clone(),
                        }),
                        &helpers,
                    )
                    .expect("shared TS decoder should recover the generator body");
                    let Stmt::Expr(statement) = &statements[0] else {
                        panic!("expected delegated yield");
                    };
                    let Expr::Yield(yielded) = statement.expr.as_ref() else {
                        panic!("expected yield expression");
                    };
                    assert!(yielded.delegate);
                    let arg = yielded.arg.as_deref().unwrap();
                    if shadowed {
                        let Expr::Call(call) = arg else {
                            panic!("a shadowed values function must still be called");
                        };
                        assert!(matches!(call.callee.as_expr().map(|e| e.as_ref()),
                            Some(Expr::Ident(id)) if id.sym == name));
                    } else {
                        assert!(matches!(arg, Expr::Ident(id) if id.sym == "items"));
                    }
                });
            }
        }
    }
}
