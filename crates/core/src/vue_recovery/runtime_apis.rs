//! Vue's public functions in a module that contains the Vue runtime.
//!
//! A bundle can put the runtime and the components in one module, where a
//! component calls `ref` as a local function with a minified name. The original
//! component imports it from `vue`, so [`import_runtime_apis`] replaces the
//! definitions of the public functions with that import.
//!
//! A definition is recognized by what only the runtime has: the internal classes
//! and functions that it uses, which Vue does not export, or the names of
//! internal properties such as `__v_isRef`. A function that is not recognized
//! stays a local function, which is correct but longer.

use swc_core::atoms::Atom;
use swc_core::common::{SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowExpr, ArrowFunctionBody, BinExpr, BinaryOp, CallExpr, Callee, Class, Decl, ExportDecl,
    Expr, ExprOrSpread, ForInStmt, Function, Ident, IdentName, ImportDecl, ImportNamedSpecifier,
    ImportPhase, ImportSpecifier, KeyValueProp, Lit, MemberExpr, MemberProp, Module, ModuleDecl,
    ModuleExportName, ModuleItem, NewExpr, ObjectLit, ObjectPatProp, Pat, Prop, PropName,
    PropOrSpread, Stmt, ThisExpr, Tpl, UnaryOp,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use super::context::unwrap_paren_expr;
use super::syntax::{prop_name, string_lit};
use crate::analysis::{binding_id, BindingId};
use crate::collections::{HashMap, HashSet};
use crate::rules::rename_utils::{
    collect_module_names, rename_bindings_in_module, BindingRename, RenameShadowIndex,
};

/// Replace the definitions of Vue's public functions with an import from `vue`,
/// under the public name where that name is free.
///
/// `builtins` are the bindings of the components Vue itself provides.
pub(super) fn import_runtime_apis(
    module: &mut Module,
    builtins: &HashMap<Atom, String>,
    unresolved_ctxt: SyntaxContext,
) {
    let mut apis = RuntimeDefinitions::collect(module).public_apis();
    apis.extend(builtin_component_bindings(module, builtins));
    if apis.is_empty() {
        return;
    }

    remove_definitions(module, &apis);
    free_public_names_in_options_api(module, &apis, unresolved_ctxt);
    let renames = public_name_renames(module, &apis, unresolved_ctxt);
    rename_bindings_in_module(module, &renames);

    let renamed = renames
        .into_iter()
        .map(|rename| rename.old)
        .collect::<HashSet<_>>();
    let mut specifiers = apis
        .into_iter()
        .map(|(id, api)| {
            let local = if renamed.contains(&id) {
                Atom::from(api.as_str())
            } else {
                id.0
            };
            (api, local, id.1)
        })
        .collect::<Vec<_>>();
    specifiers.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    specifiers.dedup_by(|left, right| left.1 == right.1);
    module.body.insert(0, vue_import(specifiers));
}

/// Whether `object` is Vue's `vShow` directive, which has a `name` only since Vue
/// 3.5. It sets `style.display` around the calls of a transition.
pub(super) fn is_v_show(object: &ObjectLit) -> bool {
    let mut facts = Facts::default();
    object.visit_with(&mut facts);
    facts.mentions(&["beforeMount", "mounted", "updated", "beforeUnmount"])
        && facts.mentions(&["beforeEnter", "enter", "leave", "style", "display"])
        && facts.has_strings(&["none"])
}

fn vue_import(specifiers: Vec<(String, Atom, SyntaxContext)>) -> ModuleItem {
    ModuleItem::ModuleDecl(ModuleDecl::Import(ImportDecl {
        span: DUMMY_SP,
        specifiers: specifiers
            .into_iter()
            .map(|(api, local, ctxt)| {
                ImportSpecifier::Named(ImportNamedSpecifier {
                    span: DUMMY_SP,
                    imported: (api != local.as_ref()).then(|| {
                        ModuleExportName::Ident(Ident::new_no_ctxt(api.as_str().into(), DUMMY_SP))
                    }),
                    local: Ident::new(local, DUMMY_SP, ctxt),
                    is_type_only: false,
                })
            })
            .collect(),
        src: Box::new("vue".into()),
        type_only: false,
        with: None,
        phase: ImportPhase::Evaluation,
    }))
}

/// The local definitions of the components Vue provides. Those that unpacking
/// split off are imports already. A single-file component, whose compiled options
/// have `__name`, can have the same name but is not one of them.
fn builtin_component_bindings(
    module: &Module,
    builtins: &HashMap<Atom, String>,
) -> Vec<(BindingId, String)> {
    let mut bindings = Vec::new();
    let mut app_components = HashSet::default();
    for decl in top_level_decls(module) {
        let Decl::Var(var) = decl else {
            continue;
        };
        for declarator in &var.decls {
            if let Pat::Ident(binding) = &declarator.name {
                let Some(name) = builtins.get(&binding.id.sym) else {
                    continue;
                };
                let mut facts = Facts::default();
                declarator.init.visit_with(&mut facts);
                let is_app_component = facts.props.contains("__name")
                    || matches!(
                        declarator.init.as_deref().map(Value::of),
                        Some(Value::Ident(target)) if app_components.contains(&target)
                    );
                if is_app_component {
                    app_components.insert(binding_id(&binding.id));
                } else {
                    bindings.push((binding_id(&binding.id), name.clone()));
                }
            }
        }
    }
    bindings
}

fn top_level_decls(module: &Module) -> impl Iterator<Item = &Decl> {
    module.body.iter().filter_map(|item| match item {
        ModuleItem::Stmt(Stmt::Decl(decl))
        | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl { decl, .. })) => Some(decl),
        _ => None,
    })
}

fn remove_definitions(module: &mut Module, apis: &[(BindingId, String)]) {
    let ids = apis.iter().map(|(id, _)| id).collect::<HashSet<_>>();
    module.body.retain_mut(|item| {
        let (ModuleItem::Stmt(Stmt::Decl(decl))
        | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl { decl, .. }))) = item
        else {
            return true;
        };
        match decl {
            Decl::Fn(function) => !ids.contains(&binding_id(&function.ident)),
            Decl::Var(var) => {
                var.decls.retain(|declarator| {
                    !matches!(&declarator.name, Pat::Ident(binding) if ids.contains(&binding_id(&binding.id)))
                });
                !var.decls.is_empty()
            }
            _ => true,
        }
    });
}

/// Rename the variables of the runtime's Options API that have the name of an API.
///
/// The runtime reads the `computed`, `watch`, `provide`, and `inject` options of a
/// component into variables, and has a table of functions that merge each option.
fn free_public_names_in_options_api(
    module: &mut Module,
    apis: &[(BindingId, String)],
    unresolved_ctxt: SyntaxContext,
) {
    let api_ids = apis.iter().map(|(id, _)| id).collect::<HashSet<_>>();
    let api_names = apis
        .iter()
        .map(|(_, api)| api.as_str())
        .collect::<HashSet<_>>();
    let mut conflicts = HashSet::default();
    for decl in top_level_decls(module) {
        let mut facts = Facts::default();
        decl.visit_with(&mut facts);
        if !facts.mentions(&["beforeCreate", "serverPrefetch"]) {
            continue;
        }
        let mut idents = Idents::default();
        decl.visit_with(&mut idents);
        conflicts.extend(idents.ids.into_iter().filter(|id| {
            id.1 != unresolved_ctxt && !api_ids.contains(id) && api_names.contains(id.0.as_ref())
        }));
    }
    if conflicts.is_empty() {
        return;
    }

    let mut idents = Idents::default();
    module.visit_with(&mut idents);
    let taken = idents
        .ids
        .into_iter()
        .map(|(name, _)| name)
        .collect::<HashSet<_>>();
    let renames = conflicts
        .into_iter()
        .filter_map(|old| {
            let new = (1..)
                .map(|suffix| Atom::from(format!("{}_{suffix}", old.0)))
                .find(|name| !taken.contains(name))?;
            Some(BindingRename { old, new })
        })
        .collect::<Vec<_>>();
    rename_bindings_in_module(module, &renames);
}

#[derive(Default)]
struct Idents {
    ids: HashSet<BindingId>,
}

impl Visit for Idents {
    fn visit_ident(&mut self, ident: &Ident) {
        self.ids.insert(binding_id(ident));
    }
}

/// The renames of the APIs whose public name is free: no other binding or global
/// has it where the API is used, and no component has a prop with it, because
/// templates refer to props by bare names.
fn public_name_renames(
    module: &Module,
    apis: &[(BindingId, String)],
    unresolved_ctxt: SyntaxContext,
) -> Vec<BindingRename> {
    let bindings = apis
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<HashSet<_>>();
    let shadow_index = RenameShadowIndex::for_bindings(module, &bindings);
    let mut taken = collect_module_names(module);
    module.visit_with(&mut TakenNames {
        unresolved_ctxt,
        names: &mut taken,
    });

    let blocked = apis
        .iter()
        .filter(|(id, api)| {
            let name = Atom::from(api.as_str());
            id.0 != name
                && (taken.contains(&name) || shadow_index.rename_causes_shadowing(id, &name))
        })
        .map(|(_, api)| api.as_str())
        .collect::<HashSet<_>>();
    apis.iter()
        .filter(|(id, api)| id.0 != api.as_str() && !blocked.contains(api.as_str()))
        .map(|(id, api)| BindingRename {
            old: id.clone(),
            new: Atom::from(api.as_str()),
        })
        .collect()
}

/// Names of globals and of component props.
struct TakenNames<'a> {
    unresolved_ctxt: SyntaxContext,
    names: &'a mut HashSet<Atom>,
}

impl Visit for TakenNames<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.ctxt == self.unresolved_ctxt {
            self.names.insert(ident.sym.clone());
        }
    }

    fn visit_key_value_prop(&mut self, prop: &KeyValueProp) {
        if prop_name(&prop.key).as_deref() == Some("props") {
            prop.value.visit_with(&mut PropNames { names: self.names });
        }
        prop.visit_children_with(self);
    }
}

struct PropNames<'a> {
    names: &'a mut HashSet<Atom>,
}

impl Visit for PropNames<'_> {
    fn visit_prop_name(&mut self, name: &PropName) {
        if let Some(name) = prop_name(name) {
            self.names.insert(name.into());
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if let Some(name) = string_lit(expr) {
            self.names.insert(name.into());
        }
        expr.visit_children_with(self);
    }
}

/// What an expression is, as far as the definitions of the runtime tell each
/// other apart by the arguments that they pass.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Ident(BindingId),
    Null,
    Undefined,
    Bool(bool),
    Str(String),
    Function,
    Other,
}

impl Value {
    fn of(expr: &Expr) -> Self {
        let expr = unwrap_paren_expr(expr);
        if let Some(value) = string_lit(expr) {
            return Self::Str(value);
        }
        match expr {
            Expr::Ident(ident) if ident.sym == "undefined" => Self::Undefined,
            Expr::Unary(unary) if unary.op == UnaryOp::Void => Self::Undefined,
            Expr::Ident(ident) => Self::Ident(binding_id(ident)),
            Expr::Lit(Lit::Null(_)) => Self::Null,
            Expr::Lit(Lit::Bool(value)) => Self::Bool(value.value),
            Expr::Fn(_) | Expr::Arrow(_) => Self::Function,
            _ => Self::Other,
        }
    }

    fn is(&self, id: Option<&BindingId>) -> bool {
        matches!(self, Self::Ident(ident) if Some(ident) == id)
    }

    fn is_str(&self, value: &str) -> bool {
        matches!(self, Self::Str(string) if string == value)
    }
}

/// A call or `new` whose callee is an identifier.
#[derive(Debug)]
struct Invocation {
    callee: BindingId,
    is_new: bool,
    args: Vec<Value>,
}

impl Invocation {
    fn of_call(call: &CallExpr) -> Option<Self> {
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        Self::new(callee, &call.args, false)
    }

    fn of_expr(expr: &Expr) -> Option<Self> {
        match unwrap_paren_expr(expr) {
            Expr::Call(call) => Self::of_call(call),
            Expr::New(new) => Self::of_new(new),
            _ => None,
        }
    }

    fn of_new(new: &NewExpr) -> Option<Self> {
        Self::new(&new.callee, new.args.as_deref().unwrap_or_default(), true)
    }

    fn new(callee: &Expr, args: &[ExprOrSpread], is_new: bool) -> Option<Self> {
        let Expr::Ident(callee) = unwrap_paren_expr(callee) else {
            return None;
        };
        Some(Self {
            callee: binding_id(callee),
            is_new,
            args: args
                .iter()
                .map(|arg| match arg.spread {
                    Some(_) => Value::Other,
                    None => Value::of(&arg.expr),
                })
                .collect(),
        })
    }

    fn arg_is(&self, index: usize, id: Option<&BindingId>) -> bool {
        self.args.get(index).is_some_and(|arg| arg.is(id))
    }

    fn arg_is_str(&self, index: usize, value: &str) -> bool {
        self.args.get(index).is_some_and(|arg| arg.is_str(value))
    }
}

/// What a definition mentions, including in nested functions.
#[derive(Default)]
struct Facts {
    /// Names of properties that it reads, writes, or defines.
    props: HashSet<String>,
    strings: HashSet<String>,
    invocations: Vec<Invocation>,
    uses_this: bool,
    uses_arguments: bool,
    uses_in: bool,
}

impl Facts {
    /// Whether it mentions each of `names`, as a property or in a string.
    fn mentions(&self, names: &[&str]) -> bool {
        names
            .iter()
            .all(|name| self.props.contains(*name) || self.strings.contains(*name))
    }

    /// Whether `names` are the only properties that it mentions.
    fn has_only_props(&self, names: &[&str]) -> bool {
        self.props.len() == names.len() && names.iter().all(|name| self.props.contains(*name))
    }

    fn has_strings(&self, strings: &[&str]) -> bool {
        strings.iter().all(|string| self.strings.contains(*string))
    }

    fn invokes(&self, predicate: impl Fn(&Invocation) -> bool) -> bool {
        self.invocations.iter().any(predicate)
    }

    fn calls(&self, callee: &BindingId) -> bool {
        self.invokes(|call| !call.is_new && call.callee == *callee)
    }

    fn constructs(&self, classes: &HashSet<BindingId>) -> bool {
        self.invokes(|call| call.is_new && classes.contains(&call.callee))
    }
}

impl Visit for Facts {
    fn visit_ident_name(&mut self, name: &IdentName) {
        self.props.insert(name.sym.to_string());
    }

    fn visit_member_prop(&mut self, prop: &MemberProp) {
        if let MemberProp::Computed(computed) = prop {
            if let Some(name) = string_lit(&computed.expr) {
                self.props.insert(name);
            }
        }
        prop.visit_children_with(self);
    }

    fn visit_prop(&mut self, prop: &Prop) {
        if let Prop::Shorthand(ident) = prop {
            self.props.insert(ident.sym.to_string());
        }
        prop.visit_children_with(self);
    }

    fn visit_object_pat_prop(&mut self, prop: &ObjectPatProp) {
        if let ObjectPatProp::Assign(assign) = prop {
            self.props.insert(assign.key.id.sym.to_string());
        }
        prop.visit_children_with(self);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if let Some(string) = string_lit(expr) {
            self.strings.insert(string);
        }
        expr.visit_children_with(self);
    }

    fn visit_tpl(&mut self, tpl: &Tpl) {
        self.strings
            .extend(tpl.quasis.iter().map(|quasi| quasi.raw.to_string()));
        tpl.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        self.uses_arguments |= ident.sym == "arguments";
    }

    fn visit_this_expr(&mut self, _: &ThisExpr) {
        self.uses_this = true;
    }

    fn visit_bin_expr(&mut self, bin: &BinExpr) {
        self.uses_in |= bin.op == BinaryOp::In;
        bin.visit_children_with(self);
    }

    fn visit_for_in_stmt(&mut self, stmt: &ForInStmt) {
        self.uses_in = true;
        stmt.visit_children_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        self.invocations
            .extend(Invocation::of_call(call).filter(|call| call.callee.0 != "Boolean"));
        call.visit_children_with(self);
    }

    fn visit_new_expr(&mut self, new: &NewExpr) {
        self.invocations.extend(Invocation::of_new(new));
        new.visit_children_with(self);
    }
}

#[derive(Clone, Copy)]
enum FunctionNode<'a> {
    Function(&'a Function),
    Arrow(&'a ArrowExpr),
}

impl FunctionNode<'_> {
    fn visit_with(self, visitor: &mut impl Visit) {
        match self {
            Self::Function(function) => function.visit_with(visitor),
            Self::Arrow(arrow) => arrow.visit_with(visitor),
        }
    }
}

struct RuntimeFunction<'a> {
    id: BindingId,
    node: FunctionNode<'a>,
    params: Vec<Option<BindingId>>,
    defaults: Vec<Option<Value>>,
    has_rest: bool,
    /// The expression that is the whole body, returned or not.
    result: Option<&'a Expr>,
    facts: Facts,
}

impl<'a> RuntimeFunction<'a> {
    fn of_function(id: BindingId, function: &'a Function) -> Option<Self> {
        let body = function.body.as_ref()?;
        Some(Self::new(
            id,
            FunctionNode::Function(function),
            function.params.iter().map(|param| &param.pat),
            single_expr(&body.stmts),
        ))
    }

    fn of_arrow(id: BindingId, arrow: &'a ArrowExpr) -> Self {
        let result = match arrow.body.as_ref() {
            ArrowFunctionBody::Expr(expr) => Some(expr.as_ref()),
            ArrowFunctionBody::FunctionBody(body) => single_expr(&body.stmts),
        };
        Self::new(id, FunctionNode::Arrow(arrow), arrow.params.iter(), result)
    }

    fn new(
        id: BindingId,
        node: FunctionNode<'a>,
        patterns: impl Iterator<Item = &'a Pat>,
        result: Option<&'a Expr>,
    ) -> Self {
        let mut facts = Facts::default();
        node.visit_with(&mut facts);
        let mut params = Vec::new();
        let mut defaults = Vec::new();
        let mut has_rest = false;
        for pattern in patterns {
            let (pattern, default) = match pattern {
                Pat::Assign(assign) => (assign.left.as_ref(), Some(Value::of(&assign.right))),
                Pat::Rest(rest) => {
                    has_rest = true;
                    (rest.arg.as_ref(), None)
                }
                pattern => (pattern, None),
            };
            params.push(match pattern {
                Pat::Ident(binding) => Some(binding_id(&binding.id)),
                _ => None,
            });
            defaults.push(default);
        }
        Self {
            id,
            node,
            params,
            defaults,
            has_rest,
            result: result.map(unwrap_paren_expr),
            facts,
        }
    }

    fn param(&self, index: usize) -> Option<&BindingId> {
        self.params.get(index)?.as_ref()
    }

    fn arity(&self) -> usize {
        self.params.len()
    }

    /// The call or `new` that is the whole body.
    fn delegate(&self) -> Option<Invocation> {
        Invocation::of_expr(self.result?)
    }

    fn calls_itself(&self) -> bool {
        self.facts.calls(&self.id)
    }
}

fn single_expr(stmts: &[Stmt]) -> Option<&Expr> {
    let mut stmts = stmts.iter().filter(|stmt| !matches!(stmt, Stmt::Empty(_)));
    let expr = match stmts.next()? {
        Stmt::Return(stmt) => stmt.arg.as_deref()?,
        Stmt::Expr(stmt) => stmt.expr.as_ref(),
        _ => return None,
    };
    stmts.next().is_none().then_some(expr)
}

struct RuntimeClass {
    id: BindingId,
    base: Option<BindingId>,
    facts: Facts,
}

/// The top-level definitions of a module that contains the Vue runtime.
#[derive(Default)]
struct RuntimeDefinitions<'a> {
    functions: Vec<RuntimeFunction<'a>>,
    classes: Vec<RuntimeClass>,
    /// Constants initialized by a call or by an object.
    calls: Vec<(BindingId, Invocation)>,
    objects: HashMap<BindingId, &'a ObjectLit>,
    strings: HashMap<BindingId, String>,
    /// `Symbol.for("…")` constants.
    symbols: HashMap<BindingId, String>,
    weak_maps: HashSet<BindingId>,
    aliases: Vec<(BindingId, BindingId)>,
}

impl<'a> RuntimeDefinitions<'a> {
    fn collect(module: &'a Module) -> Self {
        let mut definitions = Self::default();
        for decl in top_level_decls(module) {
            match decl {
                Decl::Fn(function) => definitions.functions.extend(RuntimeFunction::of_function(
                    binding_id(&function.ident),
                    &function.function,
                )),
                Decl::Class(class) => definitions.add_class(binding_id(&class.ident), &class.class),
                Decl::Var(var) => {
                    for declarator in &var.decls {
                        if let (Pat::Ident(binding), Some(init)) =
                            (&declarator.name, declarator.init.as_deref())
                        {
                            definitions.add_constant(binding_id(&binding.id), init);
                        }
                    }
                }
                _ => {}
            }
        }
        definitions
    }

    fn add_class(&mut self, id: BindingId, class: &Class) {
        let mut facts = Facts::default();
        class.visit_with(&mut facts);
        let base = match class.super_class.as_deref().map(Value::of) {
            Some(Value::Ident(base)) => Some(base),
            _ => None,
        };
        self.classes.push(RuntimeClass { id, base, facts });
    }

    fn add_constant(&mut self, id: BindingId, init: &'a Expr) {
        let init = unwrap_paren_expr(init);
        if let Some(string) = string_lit(init) {
            self.strings.insert(id, string);
            return;
        }
        match init {
            Expr::Fn(function) => self
                .functions
                .extend(RuntimeFunction::of_function(id, &function.function)),
            Expr::Arrow(arrow) => self.functions.push(RuntimeFunction::of_arrow(id, arrow)),
            Expr::Class(class) => self.add_class(id, &class.class),
            Expr::Object(object) => {
                self.objects.insert(id, object);
            }
            Expr::Ident(target) => self.aliases.push((id, binding_id(target))),
            Expr::New(new) if matches!(new.callee.as_ref(), Expr::Ident(class) if class.sym == "WeakMap") =>
            {
                self.weak_maps.insert(id);
            }
            Expr::Call(call) => {
                if let Some(key) = symbol_key(call) {
                    self.symbols.insert(id, key);
                } else if let Some(call) = Invocation::of_call(call) {
                    self.calls.push((id, call));
                }
            }
            _ => {}
        }
    }

    fn classes_that(&self, predicate: impl Fn(&Facts) -> bool) -> HashSet<BindingId> {
        self.classes
            .iter()
            .filter(|class| predicate(&class.facts))
            .map(|class| class.id.clone())
            .collect()
    }

    fn functions_that(
        &self,
        predicate: impl Fn(&RuntimeFunction<'a>) -> bool,
    ) -> HashSet<BindingId> {
        self.functions
            .iter()
            .filter(|function| predicate(function))
            .map(|function| function.id.clone())
            .collect()
    }

    /// The string that `value` is, directly or through a constant.
    fn string<'s>(&'s self, value: &'s Value) -> Option<&'s str> {
        match value {
            Value::Str(string) => Some(string),
            Value::Ident(id) => self.strings.get(id).map(String::as_str),
            _ => None,
        }
    }

    /// The bindings of Vue's public functions, with the names that `vue` exports
    /// them as.
    fn public_apis(&self) -> Vec<(BindingId, String)> {
        let internals = Internals::find(self);
        let mut found = HashMap::<&'static str, Vec<BindingId>>::default();
        for function in &self.functions {
            if let Some(api) = self.function_api(function, &internals) {
                found.entry(api).or_default().push(function.id.clone());
            }
        }
        for (id, call) in &self.calls {
            if let Some(api) = lifecycle_api(call, &internals) {
                found.entry(api).or_default().push(id.clone());
            }
        }
        // Since Vue 3.6, a function passes its parameters to the hook.
        if let Some([hook]) = found.get("onServerPrefetch").map(Vec::as_slice) {
            let forwarders = self.functions_that(|function| {
                function.delegate().is_some_and(|call| {
                    call.callee == *hook
                        && call.args.len() == 2
                        && call.arg_is(0, function.param(0))
                        && call.arg_is(1, function.param(1))
                })
            });
            if !forwarders.is_empty() {
                found.insert("onServerPrefetch", forwarders.into_iter().collect());
            }
        }
        for (id, key) in &self.symbols {
            let api = match key.as_str() {
                "v-fgt" => "Fragment",
                "v-txt" => "Text",
                "v-cmt" => "Comment",
                "v-stc" => "Static",
                _ => continue,
            };
            found.entry(api).or_default().push(id.clone());
        }

        // The runtime defines each API once, except `isRef`, of which Vue's shared
        // utilities have a copy. When two functions look like the same API, at
        // least one of them is something else.
        let mut apis = found
            .into_iter()
            .filter(|(api, ids)| ids.len() == 1 || *api == "isRef")
            .flat_map(|(api, ids)| ids.into_iter().map(move |id| (id, api)))
            .collect::<HashMap<_, _>>();
        loop {
            let aliases = self
                .aliases
                .iter()
                .filter(|(alias, _)| !apis.contains_key(alias))
                .filter_map(|(alias, target)| Some((alias.clone(), *apis.get(target)?)))
                .collect::<Vec<_>>();
            if aliases.is_empty() {
                break;
            }
            apis.extend(aliases);
        }
        apis.into_iter()
            .map(|(id, api)| (id, api.to_string()))
            .collect()
    }

    fn function_api(
        &self,
        function: &RuntimeFunction<'_>,
        internals: &Internals,
    ) -> Option<&'static str> {
        self.reactivity_api(function, internals)
            .or_else(|| self.composition_api(function, internals))
            .or_else(|| self.vnode_api(function, internals))
    }

    fn reactivity_api(
        &self,
        function: &RuntimeFunction<'_>,
        internals: &Internals,
    ) -> Option<&'static str> {
        let facts = &function.facts;
        let first = function.param(0);
        if function.arity() == 1 && !function.has_rest {
            if facts.invocations.is_empty() {
                if facts.has_only_props(&["__v_isRef"]) {
                    return Some("isRef");
                }
                if facts.has_only_props(&["__v_isReadonly"]) {
                    return Some("isReadonly");
                }
                if facts.has_only_props(&["__v_isShallow"]) {
                    return Some("isShallow");
                }
                if facts.has_only_props(&["__v_raw"]) {
                    return Some("isProxy");
                }
                if facts.has_only_props(&["__v_isRef", "value"]) {
                    return Some("unref");
                }
            }
            if function.calls_itself() {
                if facts.has_only_props(&["__v_raw"]) {
                    return Some("toRaw");
                }
                if facts.mentions(&["__v_isReactive", "__v_raw"]) {
                    return Some("isReactive");
                }
            }
            if facts.strings.contains("__v_skip")
                && facts.invokes(|call| call.arg_is(0, first) && call.arg_is_str(1, "__v_skip"))
            {
                return Some("markRaw");
            }
            let calls_only = |callees: &HashSet<BindingId>| {
                !facts.invocations.is_empty()
                    && facts
                        .invocations
                        .iter()
                        .all(|call| callees.contains(&call.callee) && call.arg_is(0, first))
            };
            if facts.has_only_props(&["value"]) && calls_only(&internals.is_ref) {
                return Some("unref");
            }
            if facts.props.is_empty()
                && facts.invocations.len() == 2
                && calls_only(&internals.is_reactive_or_readonly)
                && matches!(function.result, Some(Expr::Bin(_)))
            {
                return Some("isProxy");
            }
            if facts.has_only_props(&["dep", "trigger"])
                || function.delegate().is_some_and(|call| {
                    internals.trigger_ref_value.contains(&call.callee) && call.arg_is(0, first)
                })
            {
                return Some("triggerRef");
            }
            if facts.invocations.is_empty() && facts.has_only_props(&["effect", "stop"]) {
                return Some("stop");
            }
            if facts.props.is_empty()
                && facts.invocations.len() == 2
                && facts.invokes(|call| first == Some(&call.callee) && call.args.is_empty())
                && facts.invokes(|call| internals.unref.contains(&call.callee))
            {
                return Some("toValue");
            }
            if facts.uses_in
                && facts.invokes(|call| internals.property_to_ref.contains(&call.callee))
            {
                return Some("toRefs");
            }
        }

        if let Some(call) = facts.invocations.iter().find(|call| {
            (call.is_new && internals.ref_classes.contains(&call.callee)
                || internals.create_ref.contains(&call.callee))
                && call.arg_is(0, first)
        }) {
            if function.arity() == 1 && !internals.create_ref.contains(&function.id) {
                match call.args.get(1) {
                    None | Some(Value::Bool(false) | Value::Undefined) => return Some("ref"),
                    Some(Value::Bool(true)) => return Some("shallowRef"),
                    _ => {}
                }
            }
        }
        if function.arity() == 1
            && facts.invokes(|call| {
                call.is_new
                    && internals.shallow_ref_classes.contains(&call.callee)
                    && call.arg_is(0, first)
            })
        {
            return Some("shallowRef");
        }
        if internals.computed.contains(&function.id) {
            return Some("computed");
        }
        if facts.constructs(&internals.getter_ref_classes)
            || (internals.getter_ref_classes.is_empty()
                && internals.property_to_ref.contains(&function.id))
        {
            return Some("toRef");
        }

        let delegate = function.delegate();
        if let Some(call) = &delegate {
            if call.is_new && call.args.len() == 1 && call.arg_is(0, first) {
                if internals.custom_ref_classes.contains(&call.callee) {
                    return Some("customRef");
                }
                if internals.effect_scope_classes.contains(&call.callee) {
                    return Some("effectScope");
                }
            }
        }
        if let Some(call) = facts
            .invocations
            .iter()
            .find(|call| internals.create_reactive_object.contains(&call.callee))
        {
            if function.arity() != 1 || !call.arg_is(0, first) {
                return None;
            }
            return match call.args.get(1) {
                Some(Value::Bool(false)) if delegate.is_some() => Some("shallowReactive"),
                Some(Value::Bool(false)) => Some("reactive"),
                Some(Value::Bool(true)) => match self.has_shallow_handlers(call.args.get(3)?)? {
                    true => Some("shallowReadonly"),
                    false => Some("readonly"),
                },
                _ => None,
            };
        }

        let scope = internals.active_effect_scope.as_ref()?;
        if internals.on_scope_dispose.contains(&function.id) {
            return Some("onScopeDispose");
        }
        if function.arity() == 0 && Value::of(function.result?).is(Some(scope)) {
            return Some("getCurrentScope");
        }
        None
    }

    /// Whether the collection handlers that `createReactiveObject` gets, which are
    /// `{ get: createInstrumentationGetter(isReadonly, isShallow) }`, are the
    /// shallow ones.
    fn has_shallow_handlers(&self, handlers: &Value) -> Option<bool> {
        let Value::Ident(id) = handlers else {
            return None;
        };
        let getter = object_value(self.objects.get(id)?, "get")?;
        match Invocation::of_expr(getter)?.args.get(1)? {
            Value::Bool(shallow) => Some(*shallow),
            _ => None,
        }
    }

    fn composition_api(
        &self,
        function: &RuntimeFunction<'_>,
        internals: &Internals,
    ) -> Option<&'static str> {
        let facts = &function.facts;
        let (first, second, third) = (function.param(0), function.param(1), function.param(2));

        if let Some(call) = function.delegate() {
            if internals.do_watch.contains(&call.callee) && call.arg_is(0, first) {
                match call.args.get(1) {
                    Some(callback) if callback.is(second) && call.arg_is(2, third) => {
                        return Some("watch");
                    }
                    Some(Value::Null) if call.arg_is(2, second) => return Some("watchEffect"),
                    Some(Value::Null) if facts.has_strings(&["post"]) => {
                        return Some("watchPostEffect");
                    }
                    Some(Value::Null) if facts.has_strings(&["sync"]) => {
                        return Some("watchSyncEffect");
                    }
                    _ => {}
                }
            }
            if call.arg_is_str(0, "ec") && call.arg_is(1, first) && function.arity() == 2 {
                return Some("onErrorCaptured");
            }
            if internals.register_keep_alive_hook.contains(&call.callee) && call.arg_is(0, first) {
                if call.arg_is_str(1, "a") {
                    return Some("onActivated");
                }
                if call.arg_is_str(1, "da") {
                    return Some("onDeactivated");
                }
            }
            if function.arity() == 0
                && matches!(call.args.as_slice(), [Value::Ident(key)] if self.symbols.get(key).is_some_and(|key| key == "v-scx"))
            {
                return Some("useSSRContext");
            }
        }

        if function.arity() == 0 {
            if internals.public_get_current_instance.contains(&function.id) {
                return Some("getCurrentInstance");
            }
            if let Some(Expr::Member(member)) = function.result {
                let context = Invocation::of_expr(&member.obj)
                    .is_some_and(|call| internals.get_context.contains(&call.callee));
                if let (true, MemberProp::Ident(prop)) = (context, &member.prop) {
                    match prop.sym.as_ref() {
                        "slots" => return Some("useSlots"),
                        "attrs" => return Some("useAttrs"),
                        _ => {}
                    }
                }
            }
            if facts.mentions(&["idPrefix", "ids"]) {
                return Some("useId");
            }
        }

        if function.arity() == 1 {
            if facts.uses_this && facts.has_only_props(&["then", "bind"]) {
                return Some("nextTick");
            }
            if facts.mentions(&["ut", "proxy"]) {
                return Some("useCssVars");
            }
            if facts.mentions(&["refs", "defineProperty"])
                && facts.invokes(|call| internals.is_get_current_instance(&call.callee))
            {
                return Some("useTemplateRef");
            }
            if facts.has_only_props(&["catch"])
                && facts.invokes(|call| first == Some(&call.callee) && call.args.is_empty())
                && facts.invokes(|call| internals.is_get_current_instance(&call.callee))
            {
                return Some("withAsyncContext");
            }
        }
        if function.arity() == 2 && facts.has_only_props(&["provides", "parent", "create"]) {
            return Some("provide");
        }
        if function.arity() == 3 && facts.props.contains("provides") && facts.uses_in {
            return Some("inject");
        }
        if matches!(function.arity(), 2 | 3)
            && facts.props.contains("iterator")
            && facts.invokes(|call| {
                internals.custom_ref_classes.contains(&call.callee)
                    || internals.custom_ref.contains(&call.callee)
            })
        {
            return Some("useModel");
        }
        None
    }

    fn vnode_api(
        &self,
        function: &RuntimeFunction<'_>,
        internals: &Internals,
    ) -> Option<&'static str> {
        let facts = &function.facts;
        let first = function.param(0);
        if internals.create_element_vnode.contains(&function.id) {
            return Some("createElementVNode");
        }
        if internals.clone_vnode.contains(&function.id) {
            return Some("cloneVNode");
        }
        if internals.create_vnode.contains(&function.id) {
            return Some("createVNode");
        }
        if function.has_rest {
            if function.arity() == 1 && facts.has_strings(&["class", "style"]) && facts.uses_in {
                return Some("mergeProps");
            }
            if function.arity() == 1 && facts.mentions(&["createApp", "mount", "_component"]) {
                return Some("createApp");
            }
            if function.arity() == 1
                && facts.has_only_props(&["render"])
                && matches!(facts.invocations.as_slice(), [renderer] if renderer.args.is_empty())
            {
                return Some("render");
            }
            return None;
        }
        if function.arity() == 1 {
            if facts.invocations.is_empty() && facts.has_only_props(&["__v_isVNode"]) {
                return Some("isVNode");
            }
            if facts.strings.contains("AsyncComponentWrapper") {
                return Some("defineAsyncComponent");
            }
        }
        if matches!(function.arity(), 1 | 2)
            && (facts.has_only_props(&["name", "setup"])
                || facts.has_only_props(&["name", "setup", "assign"]))
        {
            return Some("defineComponent");
        }

        // `h` normalizes its arguments for `createVNode`.
        let creates_from_first = |index: usize, value: &Value| {
            facts.invokes(|call| {
                internals.is_create_vnode(&call.callee, self)
                    && call.arg_is(0, first)
                    && call.args.get(index) == Some(value)
            })
        };
        if function.arity() == 3
            && facts.uses_arguments
            && facts.mentions(&["slice", "length"])
            && creates_from_first(1, &Value::Null)
        {
            return Some("h");
        }

        if function.arity() == 2
            && function.defaults[0]
                .as_ref()
                .is_some_and(|text| text.is_str(""))
            && function.defaults[1] == Some(Value::Bool(false))
            && facts.invokes(|call| {
                internals.is_create_vnode(&call.callee, self)
                    && call.args.get(1) == Some(&Value::Null)
                    && call.arg_is(2, first)
            })
        {
            return Some("createCommentVNode");
        }

        if let Some(call) = function.delegate() {
            if internals.is_create_vnode(&call.callee, self)
                && function.arity() == 2
                && function.defaults[0]
                    .as_ref()
                    .is_some_and(|text| text.is_str(" "))
                && call.args.get(1) == Some(&Value::Null)
                && call.arg_is(2, first)
            {
                return Some("createTextVNode");
            }
            if function.arity() == 1
                && call.arg_is(1, first)
                && self.string(call.args.first()?) == Some("directives")
            {
                return Some("resolveDirective");
            }
        }
        // `resolveAsset(type, name, warnMissing, maybeSelfReference) || name`
        let asset = facts.invocations.iter().find(|call| {
            call.arg_is(1, first)
                && call
                    .args
                    .first()
                    .and_then(|kind| self.string(kind))
                    .is_some_and(|kind| kind == "components")
        })?;
        match asset.args.get(2)? {
            Value::Bool(true) => Some("resolveComponent"),
            Value::Bool(false) => Some("resolveDynamicComponent"),
            _ => None,
        }
    }
}

/// The key of a `Symbol.for("key")` call.
fn symbol_key(call: &CallExpr) -> Option<String> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(member) = unwrap_paren_expr(callee) else {
        return None;
    };
    let is_symbol_for = matches!(member.obj.as_ref(), Expr::Ident(object) if object.sym == "Symbol")
        && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "for");
    match call.args.as_slice() {
        [key] if is_symbol_for => string_lit(&key.expr),
        _ => None,
    }
}

fn object_value<'a>(object: &'a ObjectLit, name: &str) -> Option<&'a Expr> {
    object.props.iter().find_map(|prop| match prop {
        PropOrSpread::Prop(prop) => match prop.as_ref() {
            Prop::KeyValue(key_value) if prop_name(&key_value.key).as_deref() == Some(name) => {
                Some(key_value.value.as_ref())
            }
            _ => None,
        },
        PropOrSpread::Spread(_) => None,
    })
}

fn lifecycle_api(call: &Invocation, internals: &Internals) -> Option<&'static str> {
    if !internals.create_hook.contains(&call.callee) {
        return None;
    }
    let [Value::Str(code)] = call.args.as_slice() else {
        return None;
    };
    Some(match code.as_str() {
        "bm" => "onBeforeMount",
        "m" => "onMounted",
        "bu" => "onBeforeUpdate",
        "u" => "onUpdated",
        "bum" => "onBeforeUnmount",
        "um" => "onUnmounted",
        "sp" => "onServerPrefetch",
        "rtg" => "onRenderTriggered",
        "rtc" => "onRenderTracked",
        _ => return None,
    })
}

/// What the public functions are recognized by: the classes and functions of the
/// runtime that `vue` does not export, and the public functions that other public
/// functions call.
#[derive(Default)]
struct Internals {
    ref_classes: HashSet<BindingId>,
    /// The base class of `RefImpl`, for `shallowRef`, since Vue 3.6.
    shallow_ref_classes: HashSet<BindingId>,
    custom_ref_classes: HashSet<BindingId>,
    getter_ref_classes: HashSet<BindingId>,
    effect_scope_classes: HashSet<BindingId>,
    create_ref: HashSet<BindingId>,
    is_ref: HashSet<BindingId>,
    unref: HashSet<BindingId>,
    property_to_ref: HashSet<BindingId>,
    custom_ref: HashSet<BindingId>,
    computed: HashSet<BindingId>,
    is_reactive_or_readonly: HashSet<BindingId>,
    trigger_ref_value: HashSet<BindingId>,
    create_reactive_object: HashSet<BindingId>,
    on_scope_dispose: HashSet<BindingId>,
    active_effect_scope: Option<BindingId>,
    create_hook: HashSet<BindingId>,
    register_keep_alive_hook: HashSet<BindingId>,
    get_current_instance: HashSet<BindingId>,
    public_get_current_instance: HashSet<BindingId>,
    get_context: HashSet<BindingId>,
    do_watch: HashSet<BindingId>,
    create_element_vnode: HashSet<BindingId>,
    clone_vnode: HashSet<BindingId>,
    create_vnode: HashSet<BindingId>,
}

impl Internals {
    fn find(definitions: &RuntimeDefinitions<'_>) -> Self {
        let mut internals = Self {
            ref_classes: definitions.classes_that(|facts| facts.mentions(&["_rawValue"])),
            shallow_ref_classes: definitions
                .classes
                .iter()
                .filter(|class| class.facts.mentions(&["_rawValue"]))
                .filter_map(|class| class.base.clone())
                .collect(),
            custom_ref_classes: definitions
                .classes_that(|facts| facts.mentions(&["__v_isRef", "_get", "_set"])),
            getter_ref_classes: definitions
                .classes_that(|facts| facts.mentions(&["__v_isRef", "_getter"])),
            effect_scope_classes: definitions.classes_that(|facts| {
                facts.mentions(&["effects", "cleanups", "scopes"])
                    || facts.mentions(&["active", "cleanups", "cleanupsLength"])
            }),
            ..Self::default()
        };
        internals.find_reactivity(definitions);
        internals.find_composition(definitions);
        internals.find_vnode(definitions);
        internals
    }

    fn find_reactivity(&mut self, definitions: &RuntimeDefinitions<'_>) {
        self.create_ref = definitions.functions_that(|function| {
            function.arity() == 2
                && function.facts.invokes(|call| {
                    call.is_new
                        && self.ref_classes.contains(&call.callee)
                        && call.arg_is(0, function.param(0))
                        && call.arg_is(1, function.param(1))
                })
        });
        self.is_ref = definitions.functions_that(|function| {
            function.arity() == 1
                && function.facts.invocations.is_empty()
                && function.facts.has_only_props(&["__v_isRef"])
        });
        self.unref = definitions.functions_that(|function| {
            function.arity() == 1
                && function.facts.props.contains("value")
                && (function.facts.has_only_props(&["__v_isRef", "value"])
                    && function.facts.invocations.is_empty()
                    || function.facts.has_only_props(&["value"])
                        && matches!(function.facts.invocations.as_slice(), [call] if self.is_ref.contains(&call.callee)))
        });

        let object_ref_classes =
            definitions.classes_that(|facts| facts.mentions(&["__v_isRef", "_object", "_key"]));
        self.property_to_ref = definitions.functions_that(|function| {
            function.arity() == 3 && function.facts.constructs(&object_ref_classes)
        });
        self.custom_ref = definitions.functions_that(|function| {
            function
                .delegate()
                .is_some_and(|call| call.is_new && self.custom_ref_classes.contains(&call.callee))
        });

        let computed_classes = definitions.classes_that(|facts| {
            facts.mentions(&["__v_isRef", "__v_isReadonly"])
                && (facts.mentions(&["_setter"]) || facts.mentions(&["setter"]))
        });
        let cores =
            definitions.functions_that(|function| function.facts.constructs(&computed_classes));
        let wrappers = definitions.functions_that(|function| {
            function.arity() <= 2
                && function.facts.invocations.len() <= 2
                && function.facts.invokes(|call| {
                    cores.contains(&call.callee) && call.arg_is(0, function.param(0))
                })
        });
        self.computed = if wrappers.is_empty() { cores } else { wrappers };

        self.is_reactive_or_readonly = definitions.functions_that(|function| {
            function.arity() == 1
                && (function.facts.has_only_props(&["__v_isReadonly"])
                    || function.calls_itself()
                        && function.facts.mentions(&["__v_isReactive", "__v_raw"]))
        });
        self.trigger_ref_value = definitions.functions_that(|function| {
            function.arity() >= 2 && function.facts.has_only_props(&["dep"])
        });
        // `createReactiveObject(target, isReadonly, handlers, collectionHandlers,
        // proxyMap)`, which can be an import from another file.
        self.create_reactive_object = definitions
            .functions
            .iter()
            .filter(|function| function.arity() == 1)
            .flat_map(|function| &function.facts.invocations)
            .filter(|call| {
                matches!(
                    call.args.as_slice(),
                    [_, Value::Bool(_), _, _, Value::Ident(map)] if definitions.weak_maps.contains(map)
                )
            })
            .map(|call| call.callee.clone())
            .collect();

        for function in &definitions.functions {
            if let Some(scope) = disposed_scope(function) {
                self.on_scope_dispose.insert(function.id.clone());
                self.active_effect_scope = Some(scope);
            }
        }
    }

    fn find_composition(&mut self, definitions: &RuntimeDefinitions<'_>) {
        // `(lifecycle) => (hook, target = currentInstance) => { … }`, which skips
        // every hook but `serverPrefetch` in a server render.
        let mut current_instance = None;
        for function in &definitions.functions {
            if function.arity() != 1 || !function.facts.strings.contains("sp") {
                continue;
            }
            let Some(Expr::Arrow(hook)) = function.result else {
                continue;
            };
            if let [_, Pat::Assign(target)] = hook.params.as_slice() {
                if let Value::Ident(instance) = Value::of(&target.right) {
                    current_instance = Some(instance);
                    self.create_hook.insert(function.id.clone());
                }
            }
        }
        self.get_current_instance = definitions.functions_that(|function| {
            function.arity() == 0
                && current_instance.is_some()
                && matches!(
                    function.result,
                    Some(Expr::Bin(BinExpr { op: BinaryOp::LogicalOr, left, .. }))
                        if Value::of(left).is(current_instance.as_ref())
                )
        });
        // Since Vue 3.6, that is an internal function, and `getCurrentInstance`
        // leaves out the instances of Vapor components.
        self.public_get_current_instance = definitions.functions_that(|function| {
            function.arity() == 0
                && function.facts.invocations.is_empty()
                && function.facts.has_only_props(&["vapor"])
        });
        if self.public_get_current_instance.is_empty() {
            self.public_get_current_instance = self.get_current_instance.clone();
        }
        self.register_keep_alive_hook =
            definitions.functions_that(|function| function.facts.props.contains("__wdc"));
        self.get_context = definitions.functions_that(|function| {
            function.arity() <= 1
                && function.facts.props.contains("setupContext")
                && function
                    .facts
                    .invokes(|call| self.is_get_current_instance(&call.callee))
        });
        self.do_watch = definitions.functions_that(|function| {
            function.arity() >= 2
                && function.facts.has_strings(&["post", "sync"])
                && function.facts.props.contains("flush")
        });
    }

    fn find_vnode(&mut self, definitions: &RuntimeDefinitions<'_>) {
        for function in &definitions.functions {
            match vnode_type_source(function) {
                Some(VNodeTypeSource::Param) => {
                    self.create_element_vnode.insert(function.id.clone());
                }
                Some(VNodeTypeSource::VNode) => {
                    self.clone_vnode.insert(function.id.clone());
                }
                None => {}
            }
        }
        self.create_vnode = definitions.functions_that(|function| {
            let calls_with_first = |callees: &HashSet<BindingId>| {
                function.facts.invokes(|call| {
                    callees.contains(&call.callee) && call.arg_is(0, function.param(0))
                })
            };
            // Before Vue 3.2, `createVNode` creates the vnode object itself.
            let creates_vnode = self.create_element_vnode.contains(&function.id)
                || calls_with_first(&self.create_element_vnode);
            function.arity() >= 5 && creates_vnode && calls_with_first(&self.clone_vnode)
        });
        self.create_element_vnode
            .retain(|id| !self.create_vnode.contains(id));
    }

    fn is_get_current_instance(&self, id: &BindingId) -> bool {
        self.get_current_instance.contains(id) || self.public_get_current_instance.contains(id)
    }

    fn is_create_vnode(&self, id: &BindingId, definitions: &RuntimeDefinitions<'_>) -> bool {
        self.create_vnode.contains(id)
            || definitions
                .aliases
                .iter()
                .any(|(alias, target)| alias == id && self.create_vnode.contains(target))
    }
}

/// The active scope if `function` is `onScopeDispose`, which adds its first
/// parameter to the `cleanups` of that variable.
fn disposed_scope(function: &RuntimeFunction<'_>) -> Option<BindingId> {
    #[derive(Default)]
    struct Finder {
        scope: Option<BindingId>,
    }

    impl Visit for Finder {
        fn visit_member_expr(&mut self, member: &MemberExpr) {
            member.visit_children_with(self);
            if matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "cleanups") {
                if let Value::Ident(scope) = Value::of(&member.obj) {
                    self.scope = Some(scope);
                }
            }
        }
    }

    let facts = &function.facts;
    if !matches!(function.arity(), 1 | 2)
        || facts.uses_this
        || !facts.props.iter().all(|prop| {
            matches!(
                prop.as_str(),
                "active" | "cleanups" | "cleanupsLength" | "push"
            )
        })
    {
        return None;
    }
    let mut finder = Finder::default();
    function.node.visit_with(&mut finder);
    finder
        .scope
        .filter(|scope| Some(scope) != function.param(0))
}

enum VNodeTypeSource {
    /// `type` is the first parameter, as in `createElementVNode`.
    Param,
    /// `type` is that of the first parameter, as in `cloneVNode`.
    VNode,
}

/// Where the `type` of the vnode object that a function creates comes from.
fn vnode_type_source(function: &RuntimeFunction<'_>) -> Option<VNodeTypeSource> {
    struct Finder<'a> {
        first: &'a BindingId,
        source: Option<VNodeTypeSource>,
    }

    impl Visit for Finder<'_> {
        fn visit_object_lit(&mut self, object: &ObjectLit) {
            object.visit_children_with(self);
            if object_value(object, "__v_isVNode").is_none() {
                return;
            }
            let shorthand = object.props.iter().any(|prop| {
                matches!(prop, PropOrSpread::Prop(prop) if matches!(prop.as_ref(), Prop::Shorthand(ident) if ident.sym == "type" && binding_id(ident) == *self.first))
            });
            if shorthand {
                self.source = Some(VNodeTypeSource::Param);
                return;
            }
            self.source = match object_value(object, "type").map(unwrap_paren_expr) {
                Some(Expr::Member(member)) if Value::of(&member.obj).is(Some(self.first)) => {
                    Some(VNodeTypeSource::VNode)
                }
                Some(value) if Value::of(value).is(Some(self.first)) => {
                    Some(VNodeTypeSource::Param)
                }
                _ => return,
            };
        }
    }

    if !function.facts.props.contains("__v_isVNode") {
        return None;
    }
    let mut finder = Finder {
        first: function.param(0)?,
        source: None,
    };
    function.node.visit_with(&mut finder);
    finder.source
}
