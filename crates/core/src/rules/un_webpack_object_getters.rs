use crate::collections::{HashMap, HashSet};
use crate::utils::matchers::{static_member_prop_name, static_prop_str, ComputedPropKey};

use swc_core::common::{Mark, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrayLit, ArrowFunctionBody, Bool, CallExpr, Callee, Decl, DefaultDecl, Expr, ExprStmt, FnExpr,
    Function, FunctionBody, GetterProp, Ident, Lit, MemberExpr, MemberProp, Module, ModuleDecl,
    ModuleItem, ObjectLit, Pat, Prop, PropName, PropOrSpread, ReturnStmt, Stmt, Str, VarDeclKind,
    VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use super::decl_utils::BindingId;
use super::expr_utils::{is_constant_literal, is_unresolved_ident};
use super::un_esm::esmodule_marker_call;

pub struct UnWebpackObjectGetters {
    unresolved_mark: Mark,
}

impl UnWebpackObjectGetters {
    pub fn new(unresolved_mark: Mark) -> Self {
        Self { unresolved_mark }
    }
}

impl VisitMut for UnWebpackObjectGetters {
    fn visit_mut_module(&mut self, module: &mut Module) {
        // Every rewrite reads `Object` or `require` as the global; a `with`
        // statement or a direct eval anywhere in the module can rebind them,
        // so the module is left as is (docs/rewrite-assumptions.md,
        // dynamic-scope skip).
        if super::eval_utils::has_dynamic_scope_construct(module) {
            return;
        }
        module.visit_mut_children_with(self);
        rewrite_module_items(&mut module.body, self.unresolved_mark);
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);
        rewrite_stmts(stmts, self.unresolved_mark);
    }
}

fn rewrite_module_items(items: &mut Vec<ModuleItem>, unresolved_mark: Mark) {
    let mut original = std::mem::take(items);
    let (mut replacements, removed) = plan_webpack_namespace_rewrites(&original, unresolved_mark);
    let mut rewritten = Vec::with_capacity(original.len());
    let mut i = 0;

    while i < original.len() {
        if removed.contains(&i) {
            i += 1;
            continue;
        }
        if let Some(item) = replacements.remove(&i) {
            rewritten.push(item);
            i += 1;
            continue;
        }

        if i + 1 < original.len() {
            if let Some(item) =
                maybe_rewrite_module_item_pair(&original[i], &original[i + 1], unresolved_mark)
            {
                rewritten.push(item);
                i += 2;
                continue;
            }
        }

        rewritten.push(std::mem::replace(
            &mut original[i],
            ModuleItem::Stmt(Stmt::Empty(swc_core::ecma::ast::EmptyStmt {
                span: DUMMY_SP,
            })),
        ));
        i += 1;
    }

    *items = rewritten;
}

fn plan_webpack_namespace_rewrites(
    items: &[ModuleItem],
    unresolved_mark: Mark,
) -> (HashMap<usize, ModuleItem>, HashSet<usize>) {
    let mut replacements = HashMap::default();
    let mut removed = HashSet::default();

    for index in 0..items.len() {
        if removed.contains(&index) {
            continue;
        }
        let Some(binding) = extract_empty_object_binding_from_module_item(&items[index]) else {
            continue;
        };
        let Some((getters, mut remove_indices)) =
            plan_webpack_namespace(items, index, &binding, unresolved_mark)
        else {
            continue;
        };
        let mut replacement = items[index].clone();
        if replace_module_item_init_with_getters(&mut replacement, getters).is_none() {
            continue;
        }

        let marker = kept_marker(items, &binding, &remove_indices, unresolved_mark);
        if let Some((marker_index, marker)) = marker {
            remove_indices.retain(|index| *index != marker_index);
            replacements.insert(marker_index, ModuleItem::Stmt(marker));
        }
        replacements.insert(index, replacement);
        removed.extend(remove_indices);
    }

    (replacements, removed)
}

/// Statement-list counterpart of [`plan_webpack_namespace_rewrites`]: a
/// minified entry keeps its namespace object inside the startup IIFE
/// (`var r = {}; require.r(r); require.d(r, { ... })`).
fn plan_webpack_namespace_stmt_rewrites(
    stmts: &[Stmt],
    unresolved_mark: Mark,
) -> (HashMap<usize, Stmt>, HashSet<usize>) {
    let mut replacements = HashMap::default();
    let mut removed = HashSet::default();

    for index in 0..stmts.len() {
        if removed.contains(&index) {
            continue;
        }
        let Some(binding) = extract_empty_object_binding_from_stmt(&stmts[index]) else {
            continue;
        };
        let Some((getters, mut remove_indices)) =
            plan_webpack_namespace(stmts, index, &binding, unresolved_mark)
        else {
            continue;
        };
        let Some(replacement) = rewrite_stmt_init_with_getters(stmts[index].clone(), getters)
        else {
            continue;
        };

        let marker = kept_marker(stmts, &binding, &remove_indices, unresolved_mark);
        if let Some((marker_index, marker)) = marker {
            remove_indices.retain(|index| *index != marker_index);
            replacements.insert(marker_index, marker);
        }
        replacements.insert(index, replacement);
        removed.extend(remove_indices);
    }

    (replacements, removed)
}

/// A statement position that the namespace planner can inspect: module items
/// carry statements and module declarations, function bodies only statements.
trait NamespaceItem:
    VisitWith<BindingRefFinder>
    + for<'a> VisitWith<DefinitionFinder<'a>>
    + for<'a> VisitWith<MarkerReadFinder<'a>>
{
    fn as_stmt(&self) -> Option<&Stmt>;

    /// An import, a re-export or a list of export specifiers: it links
    /// bindings and runs nothing at its position.
    fn is_linking_declaration(&self) -> bool {
        false
    }

    /// A function declaration, exported or not.
    fn is_function_declaration(&self) -> bool {
        matches!(self.as_stmt(), Some(Stmt::Decl(Decl::Fn(_))))
    }
}

impl NamespaceItem for ModuleItem {
    fn as_stmt(&self) -> Option<&Stmt> {
        match self {
            ModuleItem::Stmt(stmt) => Some(stmt),
            ModuleItem::ModuleDecl(_) => None,
        }
    }

    fn is_linking_declaration(&self) -> bool {
        matches!(
            self,
            ModuleItem::ModuleDecl(
                ModuleDecl::Import(_) | ModuleDecl::ExportNamed(_) | ModuleDecl::ExportAll(_)
            )
        )
    }

    fn is_function_declaration(&self) -> bool {
        match self {
            ModuleItem::Stmt(stmt) => matches!(stmt, Stmt::Decl(Decl::Fn(_))),
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
                matches!(export.decl, Decl::Fn(_))
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                matches!(export.decl, DefaultDecl::Fn(_))
            }
            ModuleItem::ModuleDecl(_) => false,
        }
    }
}

impl NamespaceItem for Stmt {
    fn as_stmt(&self) -> Option<&Stmt> {
        Some(self)
    }
}

/// The getters for the empty object declared at `decl_index` and the indices
/// of the marker and definition statements they replace.
///
/// The definitions move up to the declaration, so nothing in between may see
/// the object while it is still empty. A function declaration that reads it
/// does so only when called: it is allowed as long as no statement in between
/// runs code. webpack 5 may define the exports in several `require.d` calls,
/// and none when the module has no exports: then only the marker goes. It
/// leaves the marker out when nothing reads `__esModule`, as for a library
/// that stores only its default export.
fn plan_webpack_namespace<T: NamespaceItem>(
    items: &[T],
    decl_index: usize,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<(Vec<GetterProp>, Vec<usize>)> {
    let mut require_r_indices = Vec::new();
    let mut named_getters = Vec::new();
    let mut map_getters: Option<Vec<GetterProp>> = None;
    let mut seen_names: HashSet<String> = HashSet::default();
    let mut odp_getters = Vec::new();
    let mut odp_indices = Vec::new();
    let mut seen_non_marker = false;
    let mut function_reads_target = false;
    let mut runs_code = false;

    for (index, item) in items.iter().enumerate().skip(decl_index + 1) {
        if item.is_linking_declaration() {
            continue;
        }
        let stmt = item.as_stmt();
        if stmt.is_some_and(|stmt| require_r_call(stmt, target, unresolved_mark).is_some()) {
            require_r_indices.push(index);
            continue;
        }

        if let Some(getters) = stmt.and_then(|stmt| {
            let constant = |expr: &Expr| {
                is_constant_literal(expr, unresolved_mark)
                    || matches!(expr, Expr::Ident(id) if declares_const(&items[..index], id))
            };
            extract_require_d_getters(stmt, target, unresolved_mark, constant)
        }) {
            let read_before = function_reads_target && runs_code;
            // `require.d` keeps the first definition of a name.
            let mut repeated = false;
            for (name, _) in &getters {
                repeated |= !seen_names.insert(name.clone());
            }
            if map_getters.is_none() && (read_before || !named_getters.is_empty()) {
                return None;
            }
            if read_before || repeated {
                break;
            }
            map_getters
                .get_or_insert_default()
                .extend(getters.into_iter().map(|(_, getter)| getter));
            require_r_indices.push(index);
            continue;
        }

        // webpack 4 writes one `require.d(ns, "name", getter)` per export.
        if let Some((name, getter)) = stmt
            .filter(|_| map_getters.is_none())
            .and_then(|stmt| extract_require_d_named_getter(stmt, target, unresolved_mark))
        {
            if require_r_indices.is_empty() || !seen_names.insert(name) {
                return None;
            }
            named_getters.push(getter);
            require_r_indices.push(index);
            continue;
        }
        if !named_getters.is_empty() {
            break;
        }

        if !seen_non_marker && map_getters.is_none() {
            if let Some(getter) = stmt.and_then(|stmt| {
                extract_single_define_property_getter_from_stmt(stmt, target, unresolved_mark)
            }) {
                odp_getters.push(getter);
                odp_indices.push(index);
                continue;
            }
        }

        if !odp_getters.is_empty() {
            break;
        }

        if item.is_function_declaration() {
            function_reads_target |= item_references_binding(item, target);
        } else if item_references_binding(item, target) {
            break;
        } else {
            runs_code |= !stmt.is_some_and(|stmt| stmt_runs_no_code(stmt, unresolved_mark));
        }
        seen_non_marker = true;
    }

    if let Some(getters) = map_getters {
        return Some((getters, require_r_indices));
    }

    if !named_getters.is_empty() {
        if function_reads_target && runs_code {
            return None;
        }
        return Some((named_getters, require_r_indices));
    }

    if odp_getters.len() >= 2 {
        let mut removed = require_r_indices;
        removed.extend(odp_indices);
        return Some((odp_getters, removed));
    }

    if odp_getters.is_empty()
        && !require_r_indices.is_empty()
        && !defines_exports_on(&items[decl_index + 1..], target, unresolved_mark)
    {
        return Some((Vec::new(), require_r_indices));
    }

    None
}

/// The marker statement among `removed` and the definition that takes its
/// place, when `items` read `target.__esModule`: a library that copies its
/// exports onto another object does (`if (ns.__esModule) …`). The property is
/// not enumerable, as `require.r` defines it, so a `for…in` copy skips it.
fn kept_marker<T: NamespaceItem>(
    items: &[T],
    target: &BindingId,
    removed: &[usize],
    unresolved_mark: Mark,
) -> Option<(usize, Stmt)> {
    let (index, call) = removed.iter().find_map(|&index| {
        let stmt = items[index].as_stmt()?;
        Some((index, require_r_call(stmt, target, unresolved_mark)?))
    })?;
    let mut finder = MarkerReadFinder {
        target,
        found: false,
    };
    for item in items {
        item.visit_with(&mut finder);
    }
    finder.found.then(|| {
        let object = call.args[0].expr.clone();
        let stmt = Stmt::Expr(ExprStmt {
            span: call.span,
            expr: Box::new(esmodule_marker_call(object, unresolved_mark)),
        });
        (index, stmt)
    })
}

struct MarkerReadFinder<'a> {
    target: &'a BindingId,
    found: bool,
}
impl Visit for MarkerReadFinder<'_> {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        self.found |= static_member_prop_name(&member.prop) == Some("__esModule")
            && matches!(&*member.obj, Expr::Ident(id)
                if id.sym == self.target.0 && id.ctxt == self.target.1);
        member.visit_children_with(self);
    }
}

/// Whether one of `items` is a `const` declaration of `ident`.
fn declares_const<T: NamespaceItem>(items: &[T], ident: &Ident) -> bool {
    items.iter().any(|item| {
        matches!(item.as_stmt(), Some(Stmt::Decl(Decl::Var(var)))
        if var.kind == VarDeclKind::Const
            && var.decls.iter().any(|declarator| {
                matches!(&declarator.name, Pat::Ident(name) if name.id.to_id() == ident.to_id())
            }))
    })
}

struct DefinitionFinder<'a> {
    target: &'a BindingId,
    unresolved_mark: Mark,
    found: bool,
}
impl Visit for DefinitionFinder<'_> {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        self.found |= is_require_member_call(call, "d", self.unresolved_mark)
            && call.args.first().is_some_and(|arg| {
                matches!(&*arg.expr, Expr::Ident(id)
                    if id.sym == self.target.0 && id.ctxt == self.target.1)
            });
        call.visit_children_with(self);
    }
}

/// Whether `items` contain a `require.d(target, …)` call of any form.
fn defines_exports_on<T: NamespaceItem>(
    items: &[T],
    target: &BindingId,
    unresolved_mark: Mark,
) -> bool {
    let mut finder = DefinitionFinder {
        target,
        unresolved_mark,
        found: false,
    };
    for item in items {
        item.visit_with(&mut finder);
    }
    finder.found
}

/// The statement calls no module code: a declaration whose initializers only
/// create or copy a value, or a `require.r` / `require.d` call that defines
/// another object.
fn stmt_runs_no_code(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    match stmt {
        Stmt::Empty(_) => true,
        Stmt::Decl(Decl::Var(var)) => var.decls.iter().all(|declarator| {
            matches!(declarator.name, Pat::Ident(_))
                && declarator
                    .init
                    .as_deref()
                    .is_none_or(creates_or_copies_value)
        }),
        Stmt::Expr(ExprStmt { expr, .. }) => {
            let Expr::Call(call) = expr.as_ref() else {
                return matches!(expr.as_ref(), Expr::Lit(_));
            };
            (is_require_member_call(call, "r", unresolved_mark)
                || is_require_member_call(call, "d", unresolved_mark))
                && call
                    .args
                    .iter()
                    .all(|arg| arg.spread.is_none() && creates_or_copies_value(&arg.expr))
        }
        _ => false,
    }
}

fn creates_or_copies_value(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(_) | Expr::Ident(_) | Expr::Fn(_) | Expr::Arrow(_) => true,
        Expr::Object(object) => object.props.iter().all(|prop| {
            let PropOrSpread::Prop(prop) = prop else {
                return false;
            };
            match prop.as_ref() {
                Prop::Shorthand(_) => true,
                Prop::KeyValue(entry) => {
                    !matches!(entry.key, PropName::Computed(_))
                        && creates_or_copies_value(&entry.value)
                }
                Prop::Method(method) => !matches!(method.key, PropName::Computed(_)),
                Prop::Getter(getter) => !matches!(getter.key, PropName::Computed(_)),
                _ => false,
            }
        }),
        _ => false,
    }
}

fn rewrite_stmts(stmts: &mut Vec<Stmt>, unresolved_mark: Mark) {
    let mut original = std::mem::take(stmts);
    let (mut replacements, removed) =
        plan_webpack_namespace_stmt_rewrites(&original, unresolved_mark);
    let mut rewritten = Vec::with_capacity(original.len());
    let mut skip_until = 0;
    let mut i = 0;

    while i < original.len() {
        if i < skip_until || removed.contains(&i) {
            i += 1;
            continue;
        }
        if let Some(stmt) = replacements.remove(&i) {
            rewritten.push(stmt);
            i += 1;
            continue;
        }

        if i + 1 < original.len() {
            if let Some(stmt) =
                maybe_rewrite_stmt_pair(&original[i], &original[i + 1], unresolved_mark)
            {
                rewritten.push(stmt);
                i += 2;
                continue;
            }
        }

        if let Some(binding) = extract_empty_object_binding_from_stmt(&original[i]) {
            let mut getters = Vec::new();
            let mut j = i + 1;
            while j < original.len() {
                if let Some(getter) = extract_single_define_property_getter_from_stmt(
                    &original[j],
                    &binding,
                    unresolved_mark,
                ) {
                    getters.push(getter);
                    j += 1;
                } else {
                    break;
                }
            }
            if getters.len() >= 2 {
                if let Some(stmt) = rewrite_stmt_init_with_getters(original[i].clone(), getters) {
                    rewritten.push(stmt);
                    skip_until = j;
                    i = j;
                    continue;
                }
            }
        }

        rewritten.push(std::mem::replace(
            &mut original[i],
            Stmt::Empty(swc_core::ecma::ast::EmptyStmt { span: DUMMY_SP }),
        ));
        i += 1;
    }

    *stmts = rewritten;
}

fn maybe_rewrite_module_item_pair(
    current: &ModuleItem,
    next: &ModuleItem,
    unresolved_mark: Mark,
) -> Option<ModuleItem> {
    let binding = extract_empty_object_binding_from_module_item(current)?;
    let ModuleItem::Stmt(next_stmt) = next else {
        return None;
    };
    let getters = extract_define_properties_getters(next_stmt, &binding, unresolved_mark)?;
    if getters.len() < 2 {
        return None;
    }

    match current {
        ModuleItem::Stmt(stmt) => Some(ModuleItem::Stmt(rewrite_stmt_init_with_getters(
            stmt.clone(),
            getters,
        )?)),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export_decl)) => {
            let mut export_decl = export_decl.clone();
            let Decl::Var(var_decl) = &mut export_decl.decl else {
                return None;
            };
            replace_var_decl_init_with_getters(&mut var_decl.decls, getters)?;
            Some(ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export_decl)))
        }
        _ => None,
    }
}

fn replace_module_item_init_with_getters(
    item: &mut ModuleItem,
    getters: Vec<GetterProp>,
) -> Option<()> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) => {
            replace_var_decl_init_with_getters(&mut var_decl.decls, getters)
        }
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export_decl)) => {
            let Decl::Var(var_decl) = &mut export_decl.decl else {
                return None;
            };
            replace_var_decl_init_with_getters(&mut var_decl.decls, getters)
        }
        _ => None,
    }
}

fn maybe_rewrite_stmt_pair(current: &Stmt, next: &Stmt, unresolved_mark: Mark) -> Option<Stmt> {
    let binding = extract_empty_object_binding_from_stmt(current)?;
    let getters = extract_define_properties_getters(next, &binding, unresolved_mark)?;
    if getters.len() < 2 {
        return None;
    }

    rewrite_stmt_init_with_getters(current.clone(), getters)
}

fn rewrite_stmt_init_with_getters(stmt: Stmt, getters: Vec<GetterProp>) -> Option<Stmt> {
    let Stmt::Decl(Decl::Var(mut var_decl)) = stmt else {
        return None;
    };
    replace_var_decl_init_with_getters(&mut var_decl.decls, getters)?;
    Some(Stmt::Decl(Decl::Var(var_decl)))
}

fn replace_var_decl_init_with_getters(
    decls: &mut [VarDeclarator],
    getters: Vec<GetterProp>,
) -> Option<()> {
    if decls.len() != 1 {
        return None;
    }
    let decl = &mut decls[0];
    let Pat::Ident(_) = &decl.name else {
        return None;
    };

    decl.init = Some(Box::new(Expr::Object(ObjectLit {
        span: DUMMY_SP,
        props: getters
            .into_iter()
            .map(|getter| PropOrSpread::Prop(Box::new(Prop::Getter(getter))))
            .collect(),
    })));

    Some(())
}

fn extract_empty_object_binding_from_module_item(item: &ModuleItem) -> Option<BindingId> {
    match item {
        ModuleItem::Stmt(stmt) => extract_empty_object_binding_from_stmt(stmt),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export_decl)) => {
            let Decl::Var(var_decl) = &export_decl.decl else {
                return None;
            };
            extract_empty_object_binding_from_var_decl(&var_decl.decls)
        }
        _ => None,
    }
}

fn extract_empty_object_binding_from_stmt(stmt: &Stmt) -> Option<BindingId> {
    let Stmt::Decl(Decl::Var(var_decl)) = stmt else {
        return None;
    };
    extract_empty_object_binding_from_var_decl(&var_decl.decls)
}

fn extract_empty_object_binding_from_var_decl(decls: &[VarDeclarator]) -> Option<BindingId> {
    if decls.len() != 1 {
        return None;
    }
    let decl = &decls[0];
    let Pat::Ident(binding) = &decl.name else {
        return None;
    };
    let Expr::Object(obj) = decl.init.as_deref()? else {
        return None;
    };
    if !obj.props.is_empty() {
        return None;
    }
    Some((binding.id.sym.clone(), binding.id.ctxt))
}

/// Extract a getter from `Object.defineProperty(target, "name", { enumerable: true, get: ... })`.
fn extract_single_define_property_getter_from_stmt(
    stmt: &Stmt,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<GetterProp> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    extract_single_define_property_getter_from_expr(expr.as_ref(), target, unresolved_mark)
}

fn extract_single_define_property_getter_from_expr(
    expr: &Expr,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<GetterProp> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    let Expr::Ident(object_ident) = member.obj.as_ref() else {
        return None;
    };
    if !is_unresolved_ident(object_ident, "Object", unresolved_mark) {
        return None;
    }
    let MemberProp::Ident(prop) = &member.prop else {
        return None;
    };
    if prop.sym.as_ref() != "defineProperty" || call.args.len() != 3 {
        return None;
    }
    if call.args.iter().any(|a| a.spread.is_some()) {
        return None;
    }

    let Expr::Ident(target_ident) = call.args[0].expr.as_ref() else {
        return None;
    };
    if target_ident.sym != target.0 || target_ident.ctxt != target.1 {
        return None;
    }

    let prop_name = match call.args[1].expr.as_ref() {
        Expr::Lit(Lit::Str(s)) => str_to_prop_name(s),
        _ => return None,
    };

    extract_getter_descriptor(&prop_name, call.args[2].expr.as_ref())
}

fn extract_define_properties_getters(
    stmt: &Stmt,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<Vec<GetterProp>> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    let Expr::Ident(object_ident) = member.obj.as_ref() else {
        return None;
    };
    if !is_unresolved_ident(object_ident, "Object", unresolved_mark) {
        return None;
    }
    let MemberProp::Ident(prop) = &member.prop else {
        return None;
    };
    if prop.sym.as_ref() != "defineProperties" || call.args.len() != 2 {
        return None;
    }

    let Expr::Ident(target_ident) = call.args[0].expr.as_ref() else {
        return None;
    };
    if target_ident.sym != target.0 || target_ident.ctxt != target.1 {
        return None;
    }

    let Expr::Object(descriptor_map) = call.args[1].expr.as_ref() else {
        return None;
    };

    let mut getters = Vec::with_capacity(descriptor_map.props.len());
    for prop in &descriptor_map.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let Prop::KeyValue(entry) = prop.as_ref() else {
            return None;
        };
        getters.push(extract_getter_descriptor(&entry.key, entry.value.as_ref())?);
    }

    Some(getters)
}

/// The call in the statement `require.r(target);`.
fn require_r_call<'a>(
    stmt: &'a Stmt,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<&'a CallExpr> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    (is_require_member_call(call, "r", unresolved_mark)
        && matches!(call.args.as_slice(), [arg]
            if matches!(&*arg.expr, Expr::Ident(id) if id.sym == target.0 && id.ctxt == target.1)))
    .then_some(call)
}

/// The export names and getters of `require.d(target, { name: getter })`, or
/// of webpack 5's array form,
/// `require.d(target, ["name", getter, "constant", 0, value])`, where `0`
/// says that a constant follows, which `is_constant` has to accept.
fn extract_require_d_getters(
    stmt: &Stmt,
    target: &BindingId,
    unresolved_mark: Mark,
    is_constant: impl Fn(&Expr) -> bool,
) -> Option<Vec<(String, GetterProp)>> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    if !is_require_member_call(call, "d", unresolved_mark) || call.args.len() != 2 {
        return None;
    }
    let Expr::Ident(target_ident) = call.args[0].expr.as_ref() else {
        return None;
    };
    if target_ident.sym != target.0 || target_ident.ctxt != target.1 {
        return None;
    }
    let getter_map = match call.args[1].expr.as_ref() {
        Expr::Object(getter_map) => getter_map,
        Expr::Array(definitions) => return extract_array_getters(definitions, is_constant),
        _ => return None,
    };

    let mut getters = Vec::with_capacity(getter_map.props.len());
    let mut seen = HashSet::default();
    for prop in &getter_map.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let (name, getter) = match prop.as_ref() {
            Prop::Method(method) => {
                let name = static_prop_str(&method.key, ComputedPropKey::Reject)?.to_string();
                if !seen.insert(name.clone())
                    || !method.function.params.is_empty()
                    || method.function.is_async
                    || method.function.is_generator
                {
                    return None;
                }
                let body = method.function.body.clone()?;
                let getter = GetterProp {
                    span: DUMMY_SP,
                    key: method.key.clone(),
                    function: getter_function(body),
                };
                (name, getter)
            }
            Prop::KeyValue(entry) => {
                let name = static_prop_str(&entry.key, ComputedPropKey::Reject)?.to_string();
                if !seen.insert(name.clone()) {
                    return None;
                }
                let getter = GetterProp {
                    span: DUMMY_SP,
                    key: entry.key.clone(),
                    function: getter_function(extract_getter_body(entry.value.as_ref())?),
                };
                (name, getter)
            }
            _ => return None,
        };
        getters.push((name, getter));
    }

    Some(getters)
}

fn extract_array_getters(
    definitions: &ArrayLit,
    is_constant: impl Fn(&Expr) -> bool,
) -> Option<Vec<(String, GetterProp)>> {
    let mut elements = definitions.elems.iter();
    let mut next = || -> Option<Option<&Expr>> {
        let Some(element) = elements.next() else {
            return Some(None);
        };
        let element = element.as_ref()?;
        element.spread.is_none().then_some(Some(&*element.expr))
    };
    let mut getters = Vec::new();
    let mut seen = HashSet::default();
    while let Some(key) = next()? {
        let Expr::Lit(Lit::Str(key)) = key else {
            return None;
        };
        let name = key.value.as_str()?.to_string();
        if !seen.insert(name.clone()) {
            return None;
        }
        let body = match next()?? {
            Expr::Lit(Lit::Num(zero)) if zero.value == 0.0 => {
                let value = next()??;
                if !is_constant(value) {
                    return None;
                }
                FunctionBody {
                    span: DUMMY_SP,
                    stmts: vec![Stmt::Return(ReturnStmt {
                        span: DUMMY_SP,
                        arg: Some(Box::new(value.clone())),
                    })],
                }
            }
            getter => extract_getter_body(getter)?,
        };
        let getter = GetterProp {
            span: DUMMY_SP,
            key: str_to_prop_name(key),
            function: getter_function(body),
        };
        getters.push((name, getter));
    }
    Some(getters)
}

/// The export name and getter of `require.d(target, "name", getter)`.
fn extract_require_d_named_getter(
    stmt: &Stmt,
    target: &BindingId,
    unresolved_mark: Mark,
) -> Option<(String, GetterProp)> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    if !is_require_member_call(call, "d", unresolved_mark) {
        return None;
    }
    let [object, name, getter] = call.args.as_slice() else {
        return None;
    };
    if !matches!(object.expr.as_ref(), Expr::Ident(id) if id.sym == target.0 && id.ctxt == target.1)
    {
        return None;
    }
    let Expr::Lit(Lit::Str(name)) = name.expr.as_ref() else {
        return None;
    };
    Some((
        name.value.as_str()?.to_string(),
        GetterProp {
            span: DUMMY_SP,
            key: str_to_prop_name(name),
            function: getter_function(extract_getter_body(getter.expr.as_ref())?),
        },
    ))
}

fn is_require_member_call(
    call: &swc_core::ecma::ast::CallExpr,
    prop_name: &str,
    unresolved_mark: Mark,
) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return false;
    };
    let Expr::Ident(require_ident) = member.obj.as_ref() else {
        return false;
    };
    if require_ident.sym.as_ref() != "require" || require_ident.ctxt.outer() != unresolved_mark {
        return false;
    }
    matches!(&member.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == prop_name)
}

fn item_references_binding<T: NamespaceItem>(item: &T, target: &BindingId) -> bool {
    let mut finder = BindingRefFinder {
        target: target.clone(),
        found: false,
    };
    item.visit_with(&mut finder);
    finder.found
}

struct BindingRefFinder {
    target: BindingId,
    found: bool,
}

impl Visit for BindingRefFinder {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.sym == self.target.0 && ident.ctxt == self.target.1 {
            self.found = true;
        }
    }
}

fn extract_getter_descriptor(key: &PropName, descriptor: &Expr) -> Option<GetterProp> {
    let Expr::Object(object) = descriptor else {
        return None;
    };

    let mut enumerable_true = false;
    let mut getter_body = None;

    for prop in &object.props {
        let PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let Prop::KeyValue(entry) = prop.as_ref() else {
            return None;
        };

        match static_prop_str(&entry.key, ComputedPropKey::Reject)? {
            "enumerable" => {
                let Expr::Lit(Lit::Bool(Bool { value: true, .. })) = entry.value.as_ref() else {
                    return None;
                };
                enumerable_true = true;
            }
            "get" => {
                getter_body = Some(extract_getter_body(entry.value.as_ref())?);
            }
            _ => return None,
        }
    }

    if !enumerable_true {
        return None;
    }

    Some(GetterProp {
        span: DUMMY_SP,
        key: key.clone(),
        function: getter_function(getter_body?),
    })
}

fn extract_getter_body(expr: &Expr) -> Option<FunctionBody> {
    match expr {
        Expr::Fn(FnExpr { ident, function }) => {
            if ident.is_some()
                || !function.params.is_empty()
                || function.is_async
                || function.is_generator
            {
                return None;
            }
            function.body.clone()
        }
        Expr::Arrow(arrow) => {
            if !arrow.params.is_empty() || arrow.is_async || arrow.is_generator {
                return None;
            }
            match arrow.body.as_ref() {
                ArrowFunctionBody::FunctionBody(block) => Some(block.clone()),
                ArrowFunctionBody::Expr(expr) => Some(FunctionBody {
                    span: DUMMY_SP,
                    stmts: vec![Stmt::Return(ReturnStmt {
                        span: DUMMY_SP,
                        arg: Some(expr.clone()),
                    })],
                }),
            }
        }
        _ => None,
    }
}

/// Wraps a recovered getter body in the parameterless `Function` node that
/// `GetterProp` carries since swc_ecma_ast 29.
fn getter_function(body: FunctionBody) -> Box<Function> {
    Box::new(Function {
        params: vec![],
        decorators: vec![],
        span: DUMMY_SP,
        ctxt: Default::default(),
        this_param: None,
        body: Some(body),
        is_generator: false,
        is_async: false,
        type_params: None,
        return_type: None,
    })
}

fn str_to_prop_name(s: &Str) -> PropName {
    match s.value.as_str() {
        Some(value) if is_valid_ident(value) => PropName::Ident(value.into()),
        _ => PropName::Str(s.clone()),
    }
}

fn is_valid_ident(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' && first != '$' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}
