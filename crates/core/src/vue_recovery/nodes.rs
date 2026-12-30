use crate::collections::HashSet;

use anyhow::Result;
use swc_core::atoms::Atom;
use swc_core::common::{Spanned, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowFunctionBody, AssignOp, BinaryOp, Callee, Expr, ExprOrSpread, Ident, Lit, MemberProp,
    ObjectPatProp, Pat, ReturnStmt, Stmt, Str, Tpl, UnaryOp,
};

use super::attrs::{recover_attrs, recover_component_attrs};
use super::context::unwrap_paren_expr;
use super::directives::{directive_modifiers, recover_directive_tuple};
use super::expressions::{
    clean_attr_expr, clean_expr, print_expr, printed_vue_expr, raw_expr,
    unsupported_vnode_children_expr,
};
use super::helpers::{helper_name, is_fragment_tag, VueHelper};
use super::scope_ids::remove_scope_id_attrs;
use super::slots::{
    recover_called_slot, recover_component_children as recover_slot_component_children,
    recover_direct_slot, recover_slot, recover_slot_binding, slot_pat,
};
use super::syntax::{string_lit, wtf8_to_string};
use super::usage::VueTemplateUsage;
use super::{RenderSource, VueRecoveryContext, VueRenderChildListSource};
use crate::vue_template::{
    VueAttr, VueDirective, VueDirectiveArg, VueElement, VueExpr, VueFor, VueIfBranch, VueNode,
    VueTemplateScope,
};

pub(super) fn recover_render_root(
    render: RenderSource<'_>,
    ctx: &VueRecoveryContext,
) -> Result<Option<VueNode>> {
    if let Some(stmts) = render_stmts(render) {
        if let Some(node) = recover_render_if_chain(stmts, ctx)? {
            return Ok(Some(node));
        }
    }
    let Some(root_expr) = find_render_return(render) else {
        return Ok(None);
    };
    recover_node(root_expr, ctx)
}

fn recover_render_if_chain(stmts: &[Stmt], ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    let mut branches = Vec::new();
    let mut in_chain = false;

    for stmt in stmts {
        match stmt {
            Stmt::If(if_stmt) => {
                let Some(expr) = return_expr_from_stmt(if_stmt.cons.as_ref()) else {
                    return Ok(None);
                };
                let Some(mut node) = recover_node(expr, ctx)? else {
                    continue;
                };
                strip_generated_branch_key(&mut node);
                branches.push(VueIfBranch {
                    condition: Some(VueExpr::new(clean_condition_expr(
                        if_stmt.test.as_ref(),
                        ctx,
                    )?)),
                    node: Box::new(node),
                });
                in_chain = true;
            }
            Stmt::Return(ReturnStmt {
                arg: Some(expr), ..
            }) if in_chain => {
                if let Some(mut node) = recover_node(expr.as_ref(), ctx)? {
                    strip_generated_branch_key(&mut node);
                    branches.push(VueIfBranch {
                        condition: None,
                        node: Box::new(node),
                    });
                }
                return Ok(Some(VueNode::If(branches)));
            }
            _ if in_chain => return Ok(None),
            _ => {}
        }
    }

    Ok(None)
}

fn render_stmts(render: RenderSource<'_>) -> Option<&[Stmt]> {
    match render {
        RenderSource::Function { render, .. } => render
            .function
            .body
            .as_ref()
            .map(|body| body.stmts.as_slice()),
        RenderSource::SetupArrow { render, .. } => match render.body.as_ref() {
            ArrowFunctionBody::FunctionBody(block) => Some(block.stmts.as_slice()),
            ArrowFunctionBody::Expr(_) => None,
        },
    }
}

fn return_expr_from_stmt(stmt: &Stmt) -> Option<&Expr> {
    match stmt {
        Stmt::Return(ReturnStmt {
            arg: Some(expr), ..
        }) => Some(expr.as_ref()),
        Stmt::Block(block) => block.stmts.iter().find_map(|stmt| match stmt {
            Stmt::Return(ReturnStmt {
                arg: Some(expr), ..
            }) => Some(expr.as_ref()),
            _ => None,
        }),
        _ => None,
    }
}

fn find_render_return(render: RenderSource<'_>) -> Option<&Expr> {
    match render {
        RenderSource::Function { render, .. } => {
            let body = render.function.body.as_ref()?;
            body.stmts.iter().rev().find_map(|stmt| match stmt {
                Stmt::Return(ReturnStmt {
                    arg: Some(expr), ..
                }) => Some(expr.as_ref()),
                _ => None,
            })
        }
        RenderSource::SetupArrow { render, .. } => arrow_return_expr(&render.body),
    }
}

fn recover_node(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    match expr {
        Expr::Paren(paren) => recover_node(paren.expr.as_ref(), ctx),
        Expr::Seq(seq) => {
            let Some(last) = seq.exprs.last() else {
                return Ok(None);
            };
            recover_node(last.as_ref(), ctx)
        }
        Expr::Bin(bin) if bin.op == BinaryOp::LogicalOr => recover_node(bin.right.as_ref(), ctx),
        Expr::Bin(bin) if bin.op == BinaryOp::LogicalAnd => {
            recover_logical_and_node(bin.left.as_ref(), bin.right.as_ref(), ctx)
        }
        Expr::Bin(bin) if bin.op == BinaryOp::Add => {
            if let Some(node) = recover_text_concat(expr, ctx)? {
                return Ok(Some(node));
            }
            Ok(Some(raw_expr(clean_expr(&print_expr(expr, ctx)?, ctx))))
        }
        Expr::Assign(assign) if matches!(assign.op, AssignOp::Assign | AssignOp::OrAssign) => {
            recover_cached_node(assign.right.as_ref(), ctx)
        }
        Expr::Cond(cond) => recover_conditional_chain(
            cond.test.as_ref(),
            cond.cons.as_ref(),
            cond.alt.as_ref(),
            ctx,
        )
        .map(Some),
        Expr::Tpl(tpl) => recover_template_literal(tpl, ctx).map(Some),
        Expr::Call(call) => {
            if let Some(slot) = recover_called_slot(call, ctx)? {
                return Ok(Some(slot));
            }
            let Some(helper) = helper_name(&call.callee, ctx) else {
                return recover_unsupported_vnode_children(expr, ctx).map(Some);
            };
            match helper {
                // Vue 3.0 and 3.1 create elements and components with the same
                // function. Where its name is unknown, its calls for elements make
                // it look like `createElementVNode`.
                VueHelper::CreateElementBlock | VueHelper::CreateElementVNode
                    if is_vue_helper_candidate_call(call, ctx)
                        && call.args.first().is_some_and(|tag| {
                            string_lit(tag.expr.as_ref()).is_none()
                                && !is_fragment_tag(tag.expr.as_ref(), ctx)
                        }) =>
                {
                    recover_component_vnode(&call.args, ctx).map(Some)
                }
                VueHelper::CreateElementBlock | VueHelper::CreateElementVNode => {
                    recover_element(&call.args, ctx)
                }
                VueHelper::CreateBlock | VueHelper::CreateVNode
                    if call
                        .args
                        .first()
                        .is_some_and(|arg| string_lit(arg.expr.as_ref()).is_some()) =>
                {
                    recover_element(&call.args, ctx)
                }
                VueHelper::CreateBlock | VueHelper::CreateVNode => {
                    recover_component_vnode(&call.args, ctx).map(Some)
                }
                VueHelper::CreateCommentVNode => Ok(recover_comment_vnode(&call.args)),
                VueHelper::CreateStaticVNode => recover_static_vnode(&call.args, ctx).map(Some),
                VueHelper::CreateTextVNode => recover_text_vnode(&call.args, ctx).map(Some),
                VueHelper::RenderSlot => recover_slot(&call.args, ctx).map(Some),
                VueHelper::RenderList => recover_render_list(&call.args, ctx).map(Some),
                VueHelper::WithDirectives => recover_with_directives(&call.args, ctx).map(Some),
                VueHelper::WithMemo => recover_with_memo(&call.args, ctx).map(Some),
                VueHelper::ToDisplayString => {
                    let Some(arg) = call.args.first() else {
                        return Ok(None);
                    };
                    Ok(Some(VueNode::Interpolation(VueExpr::new(clean_expr(
                        &print_expr(arg.expr.as_ref(), ctx)?,
                        ctx,
                    )))))
                }
                _ => recover_unsupported_vnode_children(expr, ctx).map(Some),
            }
        }
        Expr::Ident(ident) if ctx.render_child_list_bindings.contains_key(&ident.sym) => {
            recover_unsupported_vnode_children(expr, ctx).map(Some)
        }
        Expr::Ident(ident) if ctx.render_slot_bindings.contains_key(&ident.sym) => {
            let binding = ctx
                .render_slot_bindings
                .get(&ident.sym)
                .expect("checked render slot binding");
            recover_slot_binding(binding, ctx).map(Some)
        }
        Expr::Ident(ident) if hoisted_vnode_init(ident, ctx).is_some() => {
            let init = hoisted_vnode_init(ident, ctx).expect("checked hoisted vnode");
            recover_cached_node(init, ctx)
        }
        Expr::Member(member) => {
            if let Some(slot) = recover_direct_slot(member, ctx)? {
                return Ok(Some(slot));
            }
            Ok(Some(raw_expr(clean_expr(&print_expr(expr, ctx)?, ctx))))
        }
        expr if string_lit(expr).is_some() => Ok(Some(VueNode::Text(
            string_lit(expr).expect("checked string literal"),
        ))),
        _ => Ok(Some(raw_expr(clean_expr(&print_expr(expr, ctx)?, ctx)))),
    }
}

fn recover_unsupported_vnode_children(expr: &Expr, ctx: &VueRecoveryContext) -> Result<VueNode> {
    if let Some((_binding, source)) = render_child_list_source_expr(expr, ctx) {
        return Ok(render_local_vnode_children_node(source));
    }
    let printed = clean_expr(&print_expr(expr, ctx)?, ctx);
    Ok(unsupported_vnode_children_expr(printed))
}

/// The initializer of the hoisted static vnode (or list of them) that `ident`
/// refers to. The initializer must end before the reference, which is how the
/// compiler emits them and which keeps the lookup from following a cycle.
fn hoisted_vnode_init<'a>(ident: &Ident, ctx: &'a VueRecoveryContext) -> Option<&'a Expr> {
    if !ctx.resolves_to_import(ident) {
        return None;
    }
    let init = unwrap_paren_expr(ctx.hoisted_vnodes.get(&ident.sym)?);
    if init.span().hi > ident.span.lo {
        return None;
    }
    let is_vnode = match init {
        Expr::Call(call) => matches!(
            helper_name(&call.callee, ctx),
            Some(
                VueHelper::CreateElementBlock
                    | VueHelper::CreateElementVNode
                    | VueHelper::CreateStaticVNode
                    | VueHelper::CreateTextVNode
                    | VueHelper::CreateVNode
            )
        ),
        _ => true,
    };
    is_vnode.then_some(init)
}

fn recover_cached_node(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    match expr {
        Expr::Array(_) => Ok(Some(nodes_to_node(recover_children(expr, ctx)?))),
        _ => recover_node(expr, ctx),
    }
}

fn render_child_list_source_expr<'a>(
    expr: &Expr,
    ctx: &'a VueRecoveryContext,
) -> Option<(&'a Atom, VueRenderChildListSource)> {
    match expr {
        Expr::Paren(paren) => render_child_list_source_expr(paren.expr.as_ref(), ctx),
        Expr::Seq(seq) => seq
            .exprs
            .last()
            .and_then(|expr| render_child_list_source_expr(expr.as_ref(), ctx)),
        Expr::Assign(assign) => render_child_list_source_expr(assign.right.as_ref(), ctx),
        Expr::Ident(ident) => ctx
            .render_child_list_bindings
            .get_key_value(&ident.sym)
            .map(|(binding, source)| (binding, source.source)),
        Expr::Call(call) => call
            .args
            .iter()
            .find_map(|arg| render_child_list_source_expr(arg.expr.as_ref(), ctx)),
        _ => None,
    }
}

fn render_local_vnode_children_node(source: VueRenderChildListSource) -> VueNode {
    match source {
        VueRenderChildListSource::SlotPartitionChildren => {
            VueNode::Element(VueElement::new("slot"))
        }
    }
}

fn recover_logical_and_node(
    test: &Expr,
    value: &Expr,
    ctx: &VueRecoveryContext,
) -> Result<Option<VueNode>> {
    let mut node = match value {
        Expr::Array(_) => nodes_to_node(recover_children(value, ctx)?),
        _ => {
            let Some(node) = recover_node(value, ctx)? else {
                return Ok(None);
            };
            node
        }
    };
    strip_generated_branch_key(&mut node);
    Ok(Some(VueNode::If(vec![VueIfBranch {
        condition: Some(VueExpr::new(clean_condition_expr(test, ctx)?)),
        node: Box::new(node),
    }])))
}

fn recover_conditional_chain(
    test: &Expr,
    cons: &Expr,
    alt: &Expr,
    ctx: &VueRecoveryContext,
) -> Result<VueNode> {
    let mut branches = Vec::new();
    let cons_node = recover_node(cons, ctx)?;
    if let Some(mut node) = cons_node {
        strip_generated_branch_key(&mut node);
        branches.push(VueIfBranch {
            condition: Some(VueExpr::new(clean_condition_expr(test, ctx)?)),
            node: Box::new(node),
        });
    }

    match alt {
        Expr::Cond(cond) => {
            let node = recover_conditional_chain(
                cond.test.as_ref(),
                cond.cons.as_ref(),
                cond.alt.as_ref(),
                ctx,
            )?;
            match node {
                VueNode::If(mut nested_branches) => branches.append(&mut nested_branches),
                mut node => {
                    strip_generated_branch_key(&mut node);
                    branches.push(VueIfBranch {
                        condition: None,
                        node: Box::new(node),
                    });
                }
            }
        }
        _ => {
            if let Some(mut node) = recover_node(alt, ctx)? {
                strip_generated_branch_key(&mut node);
                branches.push(VueIfBranch {
                    condition: branches
                        .is_empty()
                        .then(|| clean_negated_condition_expr(test, ctx))
                        .transpose()?
                        .map(VueExpr::new),
                    node: Box::new(node),
                });
            }
        }
    }

    Ok(VueNode::If(branches))
}

fn strip_generated_branch_key(node: &mut VueNode) {
    match node {
        VueNode::Element(element) => {
            element.attrs.retain(|attr| !is_generated_branch_key(attr));
        }
        VueNode::Fragment(children) if children.len() == 1 => {
            strip_generated_branch_key(&mut children[0]);
        }
        VueNode::Fragment(_)
        | VueNode::If(_)
        | VueNode::For(_)
        | VueNode::Text(_)
        | VueNode::Interpolation(_)
        | VueNode::Comment(_)
        | VueNode::RawHtml(_)
        | VueNode::RawExpr(_)
        | VueNode::Unsupported(_) => {}
    }
}

fn is_generated_branch_key(attr: &VueAttr) -> bool {
    match attr {
        VueAttr::Bind { name, expr } if name == "key" => {
            !expr.as_str().is_empty() && expr.as_str().chars().all(|ch| ch.is_ascii_digit())
        }
        VueAttr::Static {
            name,
            value: Some(value),
        } if name == "key" => !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()),
        _ => false,
    }
}

fn recover_render_list(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(source_arg) = args.first() else {
        return Ok(unsupported_vnode_children_expr("renderList()"));
    };
    let Some(callback_arg) = args.get(1) else {
        return Ok(raw_expr(clean_expr(
            &print_expr(source_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Expr::Arrow(callback) = callback_arg.expr.as_ref() else {
        return Ok(raw_expr(clean_expr(
            &print_expr(callback_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Some(mut for_params) = recover_for_params(&callback.params, "item", ctx)? else {
        return Ok(raw_expr(clean_expr(
            &print_expr(callback_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Some(item_expr) = arrow_return_expr(&callback.body) else {
        return Ok(raw_expr(clean_expr(
            &print_expr(callback_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };

    let source = VueExpr::new(clean_attr_expr(
        &print_expr(source_arg.expr.as_ref(), ctx)?,
        ctx,
    ));
    let item_ctx = list_item_context(ctx, &for_params);
    let Some(mut item_node) = recover_node(item_expr, &item_ctx)? else {
        return Ok(raw_expr(clean_expr(
            &print_expr(item_expr, &item_ctx)?,
            &item_ctx,
        )));
    };
    avoid_for_param_rename_collisions(&mut for_params, &item_node);
    apply_for_param_renames(&mut item_node, &for_params);

    let scope = for_params.template_scope();
    let value = for_params.value;
    Ok(VueNode::For(VueFor {
        value,
        source,
        node: Box::new(item_node),
        scope,
    }))
}

pub(super) struct RecoveredForParams {
    pub(super) value: String,
    renames: Vec<(Atom, String)>,
    bindings: Vec<Atom>,
    values: Vec<String>,
}

impl RecoveredForParams {
    fn shadows(&self, name: &Atom) -> bool {
        self.bindings.iter().any(|binding| binding == name)
    }

    pub(super) fn template_scope(&self) -> VueTemplateScope {
        VueTemplateScope::from_locals(self.bindings.iter().map(|binding| {
            self.renames
                .iter()
                .find_map(|(from, to)| (from == binding).then(|| to.clone()))
                .unwrap_or_else(|| binding.to_string())
        }))
    }
}

pub(super) fn recover_for_params(
    params: &[Pat],
    first_fallback: &'static str,
    ctx: &VueRecoveryContext,
) -> Result<Option<RecoveredForParams>> {
    if params.is_empty() {
        return Ok(None);
    }

    let fallback_names = for_param_fallback_names(params.len(), first_fallback);
    let mut values = Vec::new();
    let mut renames = Vec::new();
    let mut bindings = Vec::new();
    let mut used_names = ctx.for_param_names.clone();

    for (param, fallback) in params.iter().take(3).zip(fallback_names) {
        collect_pat_bindings(param, &mut bindings);
        match param {
            Pat::Ident(binding) => {
                let emitted = unique_for_param_fallback(&fallback, &mut used_names);
                values.push(emitted.clone());
                renames.push((binding.id.sym.clone(), emitted));
            }
            _ => {
                let Some(value) = for_param_pat(param, ctx)? else {
                    return Ok(None);
                };
                let mut preserved_bindings = Vec::new();
                collect_pat_bindings(param, &mut preserved_bindings);
                used_names.extend(preserved_bindings.into_iter().map(|name| name.to_string()));
                values.push(value);
            }
        }
    }

    let value = format_for_value(&values);

    Ok(Some(RecoveredForParams {
        value,
        renames,
        bindings,
        values,
    }))
}

fn for_param_fallback_names(count: usize, first: &'static str) -> Vec<String> {
    let bases = match count {
        0 => Vec::new(),
        1 => vec![first],
        2 => vec![first, "index"],
        _ => vec![first, "key", "index"],
    };
    bases.into_iter().map(str::to_string).collect()
}

fn format_for_value(values: &[String]) -> String {
    if values.len() == 1 {
        values[0].clone()
    } else {
        format!("({})", values.join(", "))
    }
}

fn avoid_for_param_rename_collisions(params: &mut RecoveredForParams, node: &VueNode) {
    if params.renames.is_empty() {
        return;
    }

    let usage = VueTemplateUsage::new(node);
    let mut used = usage
        .expr_refs
        .iter()
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    for binding in &params.bindings {
        used.remove(binding.as_ref());
    }

    let mut changed = false;
    for (_, to) in &mut params.renames {
        if !used.contains(to) {
            used.insert(to.clone());
            continue;
        }
        let old = to.clone();
        let next = unique_for_param_fallback(&old, &mut used);
        for value in &mut params.values {
            if *value == old {
                *value = next.clone();
            }
        }
        *to = next;
        changed = true;
    }
    if changed {
        params.value = format_for_value(&params.values);
    }
}

fn unique_for_param_fallback(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    for index in 1.. {
        let candidate = format!("{base}_{index}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded fallback name search")
}

fn for_param_pat(pat: &Pat, ctx: &VueRecoveryContext) -> Result<Option<String>> {
    match pat {
        Pat::Array(array) => {
            let mut elems = Vec::new();
            for elem in &array.elems {
                let Some(elem) = elem else {
                    elems.push(String::new());
                    continue;
                };
                let Some(value) = for_param_pat(elem, ctx)? else {
                    return Ok(None);
                };
                elems.push(value);
            }
            Ok(Some(format!("[{}]", elems.join(", "))))
        }
        Pat::Object(_) => slot_pat(pat, ctx),
        Pat::Ident(binding) => Ok(Some(binding.id.sym.to_string())),
        _ => Ok(None),
    }
}

pub(super) fn apply_for_param_renames(node: &mut VueNode, params: &RecoveredForParams) {
    for (from, to) in &params.renames {
        rename_node_expr_prefix(node, from.as_ref(), to);
    }
}

pub(super) fn list_item_context(
    ctx: &VueRecoveryContext,
    params: &RecoveredForParams,
) -> VueRecoveryContext {
    let mut item_ctx = ctx.clone();
    item_ctx
        .for_param_names
        .extend(params.bindings.iter().map(|binding| {
            params
                .renames
                .iter()
                .find_map(|(from, to)| (from == binding).then(|| to.clone()))
                .unwrap_or_else(|| binding.to_string())
        }));
    if item_ctx
        .render_context
        .as_ref()
        .is_some_and(|name| params.shadows(name))
    {
        item_ctx.render_context = None;
    }
    if item_ctx
        .setup_props_context
        .as_ref()
        .is_some_and(|name| params.shadows(name))
    {
        item_ctx.setup_props_context = None;
    }
    item_ctx
        .setup_props_aliases
        .retain(|alias| !params.shadows(alias));
    item_ctx
        .bindings
        .refs
        .retain(|binding| !params.shadows(binding));
    item_ctx
        .bindings
        .template_refs
        .retain(|binding| !params.shadows(binding));
    let unsafe_values = item_ctx
        .bindings
        .values
        .iter()
        .filter_map(|(binding, value)| {
            let mut refs = HashSet::default();
            super::collect_js_unshadowed_read_refs(&value.value, &mut refs);
            refs.iter()
                .any(|name| params.shadows(name))
                .then_some(binding.clone())
        })
        .collect::<Vec<_>>();
    for binding in unsafe_values {
        item_ctx.bindings.values.remove(&binding);
        item_ctx.bindings.refs.insert(binding);
    }
    item_ctx
}

fn collect_pat_bindings(pat: &Pat, bindings: &mut Vec<Atom>) {
    match pat {
        Pat::Ident(binding) => bindings.push(binding.id.sym.clone()),
        Pat::Array(array) => {
            for elem in array.elems.iter().flatten() {
                collect_pat_bindings(elem, bindings);
            }
        }
        Pat::Rest(rest) => collect_pat_bindings(rest.arg.as_ref(), bindings),
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::KeyValue(key_value) => {
                        collect_pat_bindings(key_value.value.as_ref(), bindings);
                    }
                    ObjectPatProp::Assign(assign) => bindings.push(assign.key.sym.clone()),
                    ObjectPatProp::Rest(rest) => collect_pat_bindings(rest.arg.as_ref(), bindings),
                }
            }
        }
        Pat::Assign(assign) => collect_pat_bindings(assign.left.as_ref(), bindings),
        Pat::Expr(_) | Pat::Invalid(_) => {}
    }
}

fn recover_component_vnode(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(component_arg) = args.first() else {
        return Ok(unsupported_vnode_children_expr("createVNode()"));
    };
    let Some(component) = recover_component_tag(component_arg.expr.as_ref(), ctx)? else {
        return Ok(raw_expr(clean_expr(
            &print_expr(component_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let mut attrs = component.attrs;
    attrs.extend(
        args.get(1)
            .map(|arg| recover_component_attrs(arg.expr.as_ref(), ctx))
            .transpose()?
            .unwrap_or_default(),
    );
    let children = args
        .get(2)
        .map(|arg| recover_component_children(arg.expr.as_ref(), ctx))
        .transpose()?
        .unwrap_or_default();

    let mut element = VueElement::new(component.tag).with_attrs(attrs);
    if let Some(import_ref) = component.import_ref {
        element = element.with_component_import_ref(import_ref.to_string());
    }
    Ok(VueNode::Element(element.with_children(children)))
}

fn recover_component_children(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Vec<VueNode>> {
    recover_slot_component_children(expr, ctx)?
        .map(Ok)
        .unwrap_or_else(|| recover_children(expr, ctx))
}

pub(super) fn is_undefined_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(ident) if ident.sym.as_ref() == "undefined" => true,
        Expr::Lit(Lit::Null(_)) => true,
        Expr::Paren(paren) => is_undefined_expr(paren.expr.as_ref()),
        _ => false,
    }
}

fn recover_text_vnode(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(text_arg) = args.first() else {
        return Ok(VueNode::Text(String::new()));
    };
    if let Some(text) = string_lit(text_arg.expr.as_ref()) {
        return Ok(VueNode::Text(text));
    }
    if let Expr::Tpl(tpl) = text_arg.expr.as_ref() {
        return recover_template_literal(tpl, ctx);
    }
    if let Some(node) = recover_text_concat(text_arg.expr.as_ref(), ctx)? {
        return Ok(node);
    }
    if let Expr::Call(call) = text_arg.expr.as_ref() {
        if helper_name(&call.callee, ctx) == Some(VueHelper::ToDisplayString) {
            let Some(arg) = call.args.first() else {
                return Ok(VueNode::Interpolation(VueExpr::new(String::new())));
            };
            return Ok(VueNode::Interpolation(VueExpr::new(clean_expr(
                &print_expr(arg.expr.as_ref(), ctx)?,
                ctx,
            ))));
        }
    }
    Ok(raw_expr(clean_expr(
        &print_expr(text_arg.expr.as_ref(), ctx)?,
        ctx,
    )))
}

fn recover_text_concat(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    let Some(nodes) = collect_text_concat_nodes(expr, ctx)? else {
        return Ok(None);
    };
    if nodes.len() <= 1 {
        return Ok(None);
    }
    Ok(Some(nodes_to_node(nodes)))
}

fn collect_text_concat_nodes(
    expr: &Expr,
    ctx: &VueRecoveryContext,
) -> Result<Option<Vec<VueNode>>> {
    match expr {
        Expr::Paren(paren) => collect_text_concat_nodes(paren.expr.as_ref(), ctx),
        Expr::Bin(bin) if bin.op == BinaryOp::Add => {
            let Some(mut nodes) = collect_text_concat_nodes(bin.left.as_ref(), ctx)? else {
                return Ok(None);
            };
            let Some(mut right) = collect_text_concat_nodes(bin.right.as_ref(), ctx)? else {
                return Ok(None);
            };
            nodes.append(&mut right);
            Ok(Some(nodes))
        }
        expr if string_lit(expr).is_some() => Ok(Some(vec![VueNode::Text(
            string_lit(expr).expect("checked string literal"),
        )])),
        Expr::Call(call) if helper_name(&call.callee, ctx) == Some(VueHelper::ToDisplayString) => {
            let Some(arg) = call.args.first() else {
                return Ok(Some(vec![VueNode::Interpolation(VueExpr::new(
                    String::new(),
                ))]));
            };
            Ok(Some(vec![VueNode::Interpolation(VueExpr::new(
                clean_expr(&print_expr(arg.expr.as_ref(), ctx)?, ctx),
            ))]))
        }
        _ => Ok(None),
    }
}

fn recover_template_literal(tpl: &Tpl, ctx: &VueRecoveryContext) -> Result<VueNode> {
    let mut nodes = Vec::new();
    for (index, quasi) in tpl.quasis.iter().enumerate() {
        // Template text cannot hold a lone surrogate (see `string_lit`); keep
        // such a quasi as a string-literal interpolation.
        if let Some(cooked) = quasi.cooked.as_ref().filter(|c| c.as_str().is_none()) {
            let literal = Expr::Lit(Lit::Str(Str {
                span: DUMMY_SP,
                value: cooked.clone(),
                raw: None,
            }));
            nodes.push(VueNode::Interpolation(VueExpr::new(print_expr(
                &literal, ctx,
            )?)));
        } else {
            let text = quasi
                .cooked
                .as_ref()
                .map(wtf8_to_string)
                .unwrap_or_else(|| quasi.raw.to_string());
            if keep_template_text(&text, index, tpl.quasis.len()) {
                nodes.push(VueNode::Text(text));
            }
        }
        if let Some(expr) = tpl.exprs.get(index) {
            nodes.push(recover_template_literal_expr(expr.as_ref(), ctx)?);
        }
    }
    Ok(nodes_to_node(nodes))
}

fn recover_template_literal_expr(expr: &Expr, ctx: &VueRecoveryContext) -> Result<VueNode> {
    let expr = if let Expr::Call(call) = expr {
        if helper_name(&call.callee, ctx) == Some(VueHelper::ToDisplayString) {
            call.args
                .first()
                .map(|arg| arg.expr.as_ref())
                .unwrap_or(expr)
        } else {
            expr
        }
    } else {
        expr
    };

    Ok(VueNode::Interpolation(VueExpr::new(clean_expr(
        &print_expr(expr, ctx)?,
        ctx,
    ))))
}

fn keep_template_text(text: &str, index: usize, quasi_count: usize) -> bool {
    !text.is_empty() && !(text.trim().is_empty() && (index == 0 || index + 1 == quasi_count))
}

fn nodes_to_node(mut nodes: Vec<VueNode>) -> VueNode {
    if nodes.len() == 1 {
        nodes.remove(0)
    } else {
        VueNode::Fragment(nodes)
    }
}

fn recover_static_vnode(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(html_arg) = args.first() else {
        return Ok(unsupported_vnode_children_expr("createStaticVNode()"));
    };
    if let Some(html) = string_lit(html_arg.expr.as_ref()) {
        return Ok(VueNode::RawHtml(remove_scope_id_attrs(&html)));
    }
    Ok(raw_expr(clean_expr(
        &print_expr(html_arg.expr.as_ref(), ctx)?,
        ctx,
    )))
}

fn recover_comment_vnode(args: &[ExprOrSpread]) -> Option<VueNode> {
    let comment_arg = args.first()?;
    let comment = string_lit(comment_arg.expr.as_ref())?;
    if comment.is_empty() || comment == "v-if" {
        return None;
    }
    Some(VueNode::Comment(comment))
}

fn recover_with_directives(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(base_arg) = args.first() else {
        return Ok(unsupported_vnode_children_expr("withDirectives()"));
    };
    let Some(mut node) = recover_node(base_arg.expr.as_ref(), ctx)? else {
        return Ok(raw_expr(clean_expr(
            &print_expr(base_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Some(directives_arg) = args.get(1) else {
        return Ok(node);
    };
    let Expr::Array(directives) = directives_arg.expr.as_ref() else {
        return Ok(node);
    };

    for directive in directives.elems.iter().flatten() {
        let attr = match recover_directive_tuple(directive.expr.as_ref(), ctx)? {
            Some(attr) => Some(attr),
            None => recover_implicit_model_directive(directive.expr.as_ref(), &node, ctx)?,
        };
        let Some(attr) = attr else {
            continue;
        };
        push_attr_to_node(&mut node, attr);
    }

    Ok(node)
}

fn recover_implicit_model_directive(
    expr: &Expr,
    node: &VueNode,
    ctx: &VueRecoveryContext,
) -> Result<Option<VueAttr>> {
    if !node_has_model_update_event(node) {
        return Ok(None);
    }
    let Expr::Array(tuple) = expr else {
        return Ok(None);
    };
    let Some(value) = tuple.elems.get(1).and_then(|elem| elem.as_ref()) else {
        return Ok(None);
    };
    let modifiers = tuple
        .elems
        .get(3)
        .and_then(|elem| elem.as_ref())
        .map(|elem| directive_modifiers(elem.expr.as_ref()))
        .unwrap_or_default();

    Ok(Some(VueAttr::Directive(VueDirective {
        name: "model".to_string(),
        arg: None,
        expr: Some(printed_vue_expr(value.expr.as_ref(), ctx)?),
        modifiers,
        scope: Default::default(),
    })))
}

fn node_has_model_update_event(node: &VueNode) -> bool {
    match node {
        VueNode::Element(element) => element.attrs.iter().any(|attr| {
            matches!(
                attr,
                VueAttr::On { name, .. } if name == "update:modelValue"
            )
        }),
        VueNode::Fragment(children) => children.iter().any(node_has_model_update_event),
        VueNode::If(branches) => branches
            .iter()
            .any(|branch| node_has_model_update_event(&branch.node)),
        VueNode::For(for_node) => node_has_model_update_event(&for_node.node),
        VueNode::Text(_)
        | VueNode::Interpolation(_)
        | VueNode::Comment(_)
        | VueNode::RawHtml(_)
        | VueNode::RawExpr(_)
        | VueNode::Unsupported(_) => false,
    }
}

fn recover_with_memo(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<VueNode> {
    let Some(deps_arg) = args.first() else {
        return Ok(unsupported_vnode_children_expr("withMemo()"));
    };
    let Some(render_arg) = args.get(1) else {
        return Ok(raw_expr(clean_expr(
            &print_expr(deps_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Expr::Arrow(render_fn) = render_arg.expr.as_ref() else {
        return Ok(raw_expr(clean_expr(
            &print_expr(render_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Some(render_expr) = arrow_return_expr(&render_fn.body) else {
        return Ok(raw_expr(clean_expr(
            &print_expr(render_arg.expr.as_ref(), ctx)?,
            ctx,
        )));
    };
    let Some(mut node) = recover_node(render_expr, ctx)? else {
        return Ok(raw_expr(clean_expr(&print_expr(render_expr, ctx)?, ctx)));
    };
    push_attr_to_node(
        &mut node,
        VueAttr::Directive(VueDirective {
            name: "memo".to_string(),
            arg: None,
            expr: Some(printed_vue_expr(deps_arg.expr.as_ref(), ctx)?),
            modifiers: Vec::new(),
            scope: Default::default(),
        }),
    );
    Ok(node)
}

fn push_attr_to_node(node: &mut VueNode, attr: VueAttr) {
    match node {
        VueNode::Element(element) => push_attr_to_element(element, attr),
        VueNode::Fragment(children) => {
            if let Some(first) = children.first_mut() {
                push_attr_to_node(first, attr);
            }
        }
        VueNode::If(branches) => {
            if let Some(first) = branches.first_mut() {
                push_attr_to_node(&mut first.node, attr);
            }
        }
        VueNode::For(for_node) => push_attr_to_node(&mut for_node.node, attr),
        VueNode::Text(_)
        | VueNode::Interpolation(_)
        | VueNode::Comment(_)
        | VueNode::RawHtml(_)
        | VueNode::RawExpr(_)
        | VueNode::Unsupported(_) => {}
    }
}

fn push_attr_to_element(element: &mut VueElement, attr: VueAttr) {
    if let Some(model_prop) = model_directive_prop(&attr) {
        let update_event = format!("update:{model_prop}");
        element.attrs.retain(
            |existing| !matches!(existing, VueAttr::On { name, .. } if name == &update_event),
        );
    }
    element.attrs.push(attr);
}

fn model_directive_prop(attr: &VueAttr) -> Option<String> {
    let VueAttr::Directive(VueDirective { name, arg, .. }) = attr else {
        return None;
    };
    if name != "model" {
        return None;
    }
    match arg {
        Some(VueDirectiveArg::Static(arg)) => Some(arg.clone()),
        Some(VueDirectiveArg::Dynamic(_)) => None,
        None => Some("modelValue".to_string()),
    }
}

pub(super) fn arrow_return_expr(body: &ArrowFunctionBody) -> Option<&Expr> {
    match body {
        ArrowFunctionBody::Expr(expr) => Some(expr.as_ref()),
        ArrowFunctionBody::FunctionBody(block) => block.stmts.iter().find_map(|stmt| match stmt {
            Stmt::Return(ReturnStmt {
                arg: Some(expr), ..
            }) => Some(expr.as_ref()),
            _ => None,
        }),
    }
}

fn rename_node_expr_prefix(node: &mut VueNode, from: &str, to: &str) {
    match node {
        VueNode::Element(element) => {
            for attr in &mut element.attrs {
                rename_attr_expr_prefix(attr, from, to);
            }
            for child in &mut element.children {
                rename_node_expr_prefix(child, from, to);
            }
        }
        VueNode::Fragment(children) => {
            for child in children {
                rename_node_expr_prefix(child, from, to);
            }
        }
        VueNode::If(branches) => {
            for branch in branches {
                if let Some(condition) = &mut branch.condition {
                    condition.replace_prefix(from, to);
                }
                rename_node_expr_prefix(&mut branch.node, from, to);
            }
        }
        VueNode::For(for_node) => {
            for_node.source.replace_prefix(from, to);
            rename_node_expr_prefix(&mut for_node.node, from, to);
        }
        VueNode::Interpolation(expr) | VueNode::RawExpr(expr) => expr.replace_prefix(from, to),
        VueNode::Unsupported(unsupported) => unsupported.expr.replace_prefix(from, to),
        VueNode::Text(_) | VueNode::Comment(_) | VueNode::RawHtml(_) => {}
    }
}

fn rename_attr_expr_prefix(attr: &mut VueAttr, from: &str, to: &str) {
    match attr {
        VueAttr::Bind { expr, .. } | VueAttr::On { expr, .. } | VueAttr::Spread(expr) => {
            expr.replace_prefix(from, to);
        }
        VueAttr::Directive(directive) => {
            if let Some(VueDirectiveArg::Dynamic(arg)) = &mut directive.arg {
                arg.replace_prefix(from, to);
            }
            if let Some(expr) = &mut directive.expr {
                expr.replace_prefix(from, to);
            }
        }
        VueAttr::Static { .. } => {}
    }
}

fn recover_element(args: &[ExprOrSpread], ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    let Some(tag_arg) = args.first() else {
        return Ok(None);
    };
    if is_fragment_tag(tag_arg.expr.as_ref(), ctx) {
        let children = args
            .get(2)
            .map(|arg| recover_children(arg.expr.as_ref(), ctx))
            .transpose()?
            .unwrap_or_default();
        return Ok(Some(VueNode::Fragment(children)));
    }
    let Some(tag) = string_lit(tag_arg.expr.as_ref()) else {
        return Ok(Some(raw_expr(clean_expr(
            &format!("create element {}", print_expr(tag_arg.expr.as_ref(), ctx)?),
            ctx,
        ))));
    };

    let attrs = args
        .get(1)
        .map(|arg| recover_attrs(arg.expr.as_ref(), ctx))
        .transpose()?
        .unwrap_or_default();

    let children = recover_element_children(args, ctx)?;

    Ok(Some(VueNode::Element(
        VueElement::new(tag)
            .with_attrs(attrs)
            .with_children(children),
    )))
}

fn recover_element_children(
    args: &[ExprOrSpread],
    ctx: &VueRecoveryContext,
) -> Result<Vec<VueNode>> {
    let Some(children_arg) = args.get(2) else {
        return Ok(Vec::new());
    };
    if is_text_patch_flag(args.get(3).map(|arg| arg.expr.as_ref())) {
        if let Some(child) = recover_dynamic_text_child(children_arg.expr.as_ref(), ctx)? {
            return Ok(recovered_node_children(Some(child)));
        }
    }
    recover_children(children_arg.expr.as_ref(), ctx)
}

fn recover_dynamic_text_child(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Option<VueNode>> {
    match unwrap_paren_expr(expr) {
        Expr::Lit(Lit::Null(_)) | Expr::Array(_) | Expr::Cond(_) => Ok(None),
        expr if string_lit(expr).is_some() => Ok(Some(VueNode::Text(
            string_lit(expr).expect("checked string literal"),
        ))),
        Expr::Tpl(tpl) => recover_template_literal(tpl, ctx).map(Some),
        Expr::Bin(bin) if bin.op == BinaryOp::Add => {
            if let Some(node) = recover_text_concat(expr, ctx)? {
                return Ok(Some(node));
            }
            Ok(Some(VueNode::Interpolation(VueExpr::new(clean_expr(
                &print_expr(expr, ctx)?,
                ctx,
            )))))
        }
        Expr::Call(call) if helper_name(&call.callee, ctx) == Some(VueHelper::ToDisplayString) => {
            let Some(arg) = call.args.first() else {
                return Ok(Some(VueNode::Interpolation(VueExpr::new(String::new()))));
            };
            Ok(Some(VueNode::Interpolation(VueExpr::new(clean_expr(
                &print_expr(arg.expr.as_ref(), ctx)?,
                ctx,
            )))))
        }
        expr => Ok(Some(VueNode::Interpolation(VueExpr::new(clean_expr(
            &print_expr(expr, ctx)?,
            ctx,
        ))))),
    }
}

fn is_text_patch_flag(expr: Option<&Expr>) -> bool {
    matches!(
        expr.map(unwrap_paren_expr),
        Some(Expr::Lit(Lit::Num(number))) if (number.value as i32) & 1 != 0
    )
}

pub(super) fn clean_condition_expr(expr: &Expr, ctx: &VueRecoveryContext) -> Result<String> {
    if let Expr::Paren(paren) = expr {
        return clean_condition_expr(paren.expr.as_ref(), ctx);
    }
    if let Expr::Bin(bin) = expr {
        if matches!(bin.op, BinaryOp::EqEq | BinaryOp::EqEqEq) {
            if let Some(left_str) = string_lit(bin.left.as_ref()) {
                let right = clean_attr_expr(&print_expr(bin.right.as_ref(), ctx)?, ctx);
                return Ok(format!("{right} === '{}'", left_str.replace('\'', "\\'")));
            }
            if let Some(right_str) = string_lit(bin.right.as_ref()) {
                let left = clean_attr_expr(&print_expr(bin.left.as_ref(), ctx)?, ctx);
                return Ok(format!("{left} === '{}'", right_str.replace('\'', "\\'")));
            }
        }
    }
    Ok(clean_attr_expr(&print_expr(expr, ctx)?, ctx))
}

fn clean_negated_condition_expr(expr: &Expr, ctx: &VueRecoveryContext) -> Result<String> {
    if let Expr::Paren(paren) = expr {
        return clean_negated_condition_expr(paren.expr.as_ref(), ctx);
    }
    if let Expr::Unary(unary) = expr {
        if unary.op == UnaryOp::Bang {
            return clean_condition_expr(unary.arg.as_ref(), ctx);
        }
    }

    let condition = clean_condition_expr(expr, ctx)?;
    if can_prefix_not(&condition) {
        Ok(format!("!{condition}"))
    } else {
        Ok(format!("!({condition})"))
    }
}

fn can_prefix_not(condition: &str) -> bool {
    !condition.is_empty()
        && condition
            .chars()
            .all(|ch| ch == '_' || ch == '$' || ch == '.' || ch.is_ascii_alphanumeric())
}

pub(super) fn recover_children(expr: &Expr, ctx: &VueRecoveryContext) -> Result<Vec<VueNode>> {
    match expr {
        Expr::Lit(Lit::Null(_)) => Ok(Vec::new()),
        expr if string_lit(expr).is_some() => Ok(vec![VueNode::Text(
            string_lit(expr).expect("checked string literal"),
        )]),
        Expr::Array(array) => {
            let mut children = Vec::new();
            for elem in array.elems.iter().flatten() {
                if let Some(child) = recover_node(elem.expr.as_ref(), ctx)? {
                    push_child(&mut children, child);
                }
            }
            Ok(children)
        }
        _ => recover_node(expr, ctx).map(recovered_node_children),
    }
}

fn recovered_node_children(node: Option<VueNode>) -> Vec<VueNode> {
    match node {
        Some(VueNode::Fragment(children)) => children,
        Some(node) => vec![node],
        None => Vec::new(),
    }
}

fn push_child(children: &mut Vec<VueNode>, child: VueNode) {
    match child {
        VueNode::Fragment(grandchildren) => children.extend(grandchildren),
        child => children.push(child),
    }
}

struct RecoveredComponentTag {
    tag: String,
    import_ref: Option<Atom>,
    attrs: Vec<VueAttr>,
}

fn recover_component_tag(
    expr: &Expr,
    ctx: &VueRecoveryContext,
) -> Result<Option<RecoveredComponentTag>> {
    if let Some(component) = recover_static_component_tag(expr, ctx) {
        return Ok(Some(component));
    }

    match expr {
        Expr::Ident(_) => recover_dynamic_component_tag(expr, ctx),
        Expr::Call(call)
            if helper_name(&call.callee, ctx) == Some(VueHelper::ResolveDynamicComponent) =>
        {
            let Some(target) = call.args.first() else {
                return Ok(None);
            };
            if !is_template_local(target.expr.as_ref(), ctx) {
                if let Some(component) = recover_static_component_tag(target.expr.as_ref(), ctx) {
                    return Ok(Some(component));
                }
            }
            let is = match string_lit(target.expr.as_ref()) {
                Some(name) => VueAttr::Static {
                    name: "is".to_string(),
                    value: Some(name),
                },
                None => VueAttr::Bind {
                    name: "is".to_string(),
                    expr: printed_vue_expr(target.expr.as_ref(), ctx)?,
                },
            };
            Ok(Some(RecoveredComponentTag {
                tag: "component".to_string(),
                import_ref: None,
                attrs: vec![is],
            }))
        }
        // The compiler wraps an imported component in `unref`, because the import
        // can be a ref.
        Expr::Call(call)
            if helper_name(&call.callee, ctx) == Some(VueHelper::Unref)
                || is_vue_helper_candidate_call(call, ctx) =>
        {
            let Some(target) = call.args.first() else {
                return Ok(None);
            };
            if let Some(component) = recover_static_component_tag(target.expr.as_ref(), ctx) {
                return Ok(Some(component));
            }
            recover_dynamic_component_tag(target.expr.as_ref(), ctx)
        }
        _ => recover_dynamic_component_tag(expr, ctx),
    }
}

/// Whether `expr` is a variable that only the template knows, such as a slot
/// prop. A template resolves a tag name from the script, so such a variable can
/// be the value of `:is` but not a tag.
fn is_template_local(expr: &Expr, ctx: &VueRecoveryContext) -> bool {
    let Expr::Ident(ident) = unwrap_paren_expr(expr) else {
        return false;
    };
    match ctx.top_level_binding_ctxts.get(&ident.sym) {
        Some(ctxt) => *ctxt != ident.ctxt,
        None => {
            !ctx.component_bindings.contains_key(&ident.sym)
                && !ctx.vue_helpers.contains_key(&ident.sym)
        }
    }
}

fn recover_static_component_tag(
    expr: &Expr,
    ctx: &VueRecoveryContext,
) -> Option<RecoveredComponentTag> {
    if let Some(name) = render_setup_component_name(expr, ctx) {
        return recover_named_component_tag(&name, ctx);
    }

    let ident = match expr {
        Expr::Ident(ident) => ident,
        Expr::Member(member) if is_default_member_prop(&member.prop) => {
            let Expr::Ident(ident) = member.obj.as_ref() else {
                return None;
            };
            ident
        }
        _ => return None,
    };

    recover_named_component_tag(&ident.sym, ctx)
}

fn render_setup_component_name(expr: &Expr, ctx: &VueRecoveryContext) -> Option<Atom> {
    let Expr::Member(member) = unwrap_paren_expr(expr) else {
        return None;
    };
    let Expr::Ident(object) = member.obj.as_ref() else {
        return None;
    };
    if ctx
        .render_setup_context
        .as_ref()
        .is_none_or(|setup| setup != &object.sym)
    {
        return None;
    }
    match &member.prop {
        MemberProp::Ident(prop) => Some(prop.sym.clone()),
        MemberProp::Computed(computed) => string_lit(computed.expr.as_ref()).map(Atom::from),
        MemberProp::PrivateName(_) => None,
    }
}

fn recover_named_component_tag(
    name: &Atom,
    ctx: &VueRecoveryContext,
) -> Option<RecoveredComponentTag> {
    ctx.component_bindings
        .get(name)
        .cloned()
        .map(|tag| RecoveredComponentTag {
            import_ref: component_import_ref(name, &tag, ctx),
            tag,
            attrs: Vec::new(),
        })
        .or_else(|| {
            ctx.vue_helpers.get(name).and_then(|helper| match helper {
                VueHelper::Other(name) if is_builtin_component(name) => {
                    Some(RecoveredComponentTag {
                        tag: name.clone(),
                        import_ref: None,
                        attrs: Vec::new(),
                    })
                }
                _ => None,
            })
        })
        .or_else(|| {
            is_pascal_case(name).then(|| RecoveredComponentTag {
                tag: name.to_string(),
                import_ref: ctx.script_imports.contains_key(name).then(|| name.clone()),
                attrs: Vec::new(),
            })
        })
}

fn component_import_ref(name: &Atom, tag: &str, ctx: &VueRecoveryContext) -> Option<Atom> {
    if ctx.script_imports.contains_key(name) {
        return Some(name.clone());
    }
    let mut matches = ctx
        .script_imports
        .keys()
        .filter(|local| {
            local.as_ref() == tag
                || ctx
                    .component_bindings
                    .get(*local)
                    .is_some_and(|component| component == tag)
        })
        .cloned();
    let import_ref = matches.next()?;
    matches.next().is_none().then_some(import_ref)
}

fn is_default_member_prop(prop: &MemberProp) -> bool {
    match prop {
        MemberProp::Ident(ident) => ident.sym.as_ref() == "default",
        MemberProp::Computed(computed) => {
            string_lit(computed.expr.as_ref()).as_deref() == Some("default")
        }
        MemberProp::PrivateName(_) => false,
    }
}

fn recover_dynamic_component_tag(
    expr: &Expr,
    ctx: &VueRecoveryContext,
) -> Result<Option<RecoveredComponentTag>> {
    if !is_dynamic_component_target(expr, ctx) {
        return Ok(None);
    }
    Ok(Some(RecoveredComponentTag {
        tag: "component".to_string(),
        import_ref: None,
        attrs: vec![VueAttr::Bind {
            name: "is".to_string(),
            expr: printed_vue_expr(expr, ctx)?,
        }],
    }))
}

fn is_dynamic_component_target(expr: &Expr, ctx: &VueRecoveryContext) -> bool {
    match expr {
        Expr::Paren(paren) => is_dynamic_component_target(paren.expr.as_ref(), ctx),
        Expr::Ident(ident) => !ctx.vue_helpers.contains_key(&ident.sym),
        Expr::Member(_)
        | Expr::OptChain(_)
        | Expr::Call(_)
        | Expr::Cond(_)
        | Expr::Bin(_)
        | Expr::Seq(_) => true,
        _ => false,
    }
}

fn is_vue_helper_candidate_call(
    call: &swc_core::ecma::ast::CallExpr,
    ctx: &VueRecoveryContext,
) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Ident(ident) = callee.as_ref() else {
        return false;
    };
    ctx.vue_helper_candidates.contains(&ident.sym)
}

fn is_pascal_case(value: &str) -> bool {
    value
        .chars()
        .next()
        .map(|ch| ch.is_ascii_uppercase())
        .unwrap_or(false)
}

pub(super) fn is_builtin_component(name: &str) -> bool {
    matches!(
        name,
        "KeepAlive" | "Suspense" | "Teleport" | "Transition" | "TransitionGroup"
    )
}
