use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;
use swc_core::common::{Mark, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrowExpr, ArrowFunctionBody, AssignOp, AssignTarget, CallExpr, Callee, Class, ClassDecl,
    ClassMember, ClassMethod, Constructor, Decl, Expr, ExprOrSpread, ExprStmt, FnExpr, Function,
    FunctionBody, Ident, IdentName, Lit, MemberProp, MethodKind, ModuleDecl, ModuleItem, Param,
    ParamOrTsParamProp, Pat, PropName, SimpleAssignTarget, Stmt, VarDeclKind,
};
use swc_core::ecma::utils::find_pat_ids;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::utils::matchers::{
    is_unresolved_or_unguarded_ident, static_prop_name, static_prop_str, ComputedPropKey,
};
use crate::utils::paren::strip_parens;

use super::callability::CallabilityIndex;
use super::decl_utils::{
    class_accessor_descriptor_attributes, class_method_has_invalid_signature,
    ensure_setter_has_value_param, has_duplicate_param_names, ClassAccessorDescriptorAttributes,
};
use super::helper_matcher::{binding_key, BindingKey};
use super::prototype_enumeration::EnumeratedConstructors;
use super::un_class_call_check::class_call_check_target;
use super::un_es6_class::constructor_calls_super;

#[derive(Default)]
pub struct UnPrototypeClass {
    /// Exported names that still need `[[Call]]` from another module.
    pin_exports: HashSet<Atom>,
    /// Whether any constructor became a class.
    converted: bool,
    /// Babel `_classCallCheck` bindings. UnClassCallCheck2 strips such a
    /// guard once the constructor is class syntax, so it does not count as a
    /// `this` read before the parent call.
    class_call_check_helpers: HashSet<BindingKey>,
    /// Recognizes `Object` as the global. `None` (the default) matches it by
    /// name, for callers that run without the resolver.
    unresolved_mark: Option<Mark>,
}

impl VisitMut for UnPrototypeClass {
    fn visit_mut_module_items(&mut self, items: &mut Vec<ModuleItem>) {
        self.converted |= transform_module_items_to_fixpoint(
            items,
            &self.pin_exports,
            &self.class_call_check_helpers,
            self.unresolved_mark,
        );
    }

    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        self.converted |= transform_stmts_to_fixpoint(
            stmts,
            &[],
            &self.class_call_check_helpers,
            self.unresolved_mark,
        );
    }

    fn visit_mut_function(&mut self, function: &mut Function) {
        let mut body = function.body.take();
        function.visit_mut_children_with(self);
        if let Some(body) = &mut body {
            self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&function.params));
        }
        function.body = body;
    }

    fn visit_mut_constructor(&mut self, constructor: &mut Constructor) {
        let mut body = constructor.body.take();
        constructor.visit_mut_children_with(self);
        if let Some(body) = &mut body {
            self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&constructor.params));
        }
        constructor.body = body;
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        arrow.params.visit_mut_with(self);
        match &mut *arrow.body {
            ArrowFunctionBody::FunctionBody(body) => {
                self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&arrow.params));
            }
            ArrowFunctionBody::Expr(expr) => expr.visit_mut_with(self),
        }
    }
}

impl UnPrototypeClass {
    pub(crate) fn with_pins(pin_exports: HashSet<Atom>) -> Self {
        Self {
            pin_exports,
            converted: false,
            class_call_check_helpers: HashSet::default(),
            unresolved_mark: None,
        }
    }

    pub(crate) fn with_class_call_check_helpers(mut self, helpers: HashSet<BindingKey>) -> Self {
        self.class_call_check_helpers = helpers;
        self
    }

    /// Recognize `Object` by resolver identity.
    pub fn with_unresolved_mark(mut self, unresolved_mark: Mark) -> Self {
        self.unresolved_mark = Some(unresolved_mark);
        self
    }

    /// Whether the last run turned any constructor into a class.
    pub(crate) fn converted(&self) -> bool {
        self.converted
    }

    fn visit_parameter_body(&mut self, body: &mut FunctionBody, parameters: &[BindingKey]) {
        // A function declaration may share a parameter's binding; a class in
        // the same body may not even reuse its emitted name. Visit nested
        // scopes normally, then guard only this body's direct declarations.
        self.converted |= transform_stmts_to_fixpoint(
            &mut body.stmts,
            parameters,
            &self.class_call_check_helpers,
            self.unresolved_mark,
        );
    }
}

struct UnPrototypeClassPass<'a> {
    callability: &'a CallabilityIndex,
    enumerated: &'a EnumeratedConstructors,
    guards: &'a HashSet<BindingKey>,
    unresolved_mark: Option<Mark>,
    converted_any: bool,
}

impl VisitMut for UnPrototypeClassPass<'_> {
    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.visit_mut_children_with(self);
        self.converted_any |= transform_stmts(
            stmts,
            &[],
            self.callability,
            self.enumerated,
            self.guards,
            self.unresolved_mark,
        );
    }

    fn visit_mut_function(&mut self, function: &mut Function) {
        let mut body = function.body.take();
        function.visit_mut_children_with(self);
        if let Some(body) = &mut body {
            self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&function.params));
        }
        function.body = body;
    }

    fn visit_mut_constructor(&mut self, constructor: &mut Constructor) {
        let mut body = constructor.body.take();
        constructor.visit_mut_children_with(self);
        if let Some(body) = &mut body {
            self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&constructor.params));
        }
        constructor.body = body;
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        arrow.params.visit_mut_with(self);
        match &mut *arrow.body {
            ArrowFunctionBody::FunctionBody(body) => {
                self.visit_parameter_body(body, &find_pat_ids::<_, BindingKey>(&arrow.params));
            }
            ArrowFunctionBody::Expr(expr) => expr.visit_mut_with(self),
        }
    }
}

impl UnPrototypeClassPass<'_> {
    fn visit_parameter_body(&mut self, body: &mut FunctionBody, parameters: &[BindingKey]) {
        body.stmts.visit_mut_children_with(self);
        self.converted_any |= transform_stmts(
            &mut body.stmts,
            parameters,
            self.callability,
            self.enumerated,
            self.guards,
            self.unresolved_mark,
        );
    }
}

fn transform_module_items_to_fixpoint(
    items: &mut Vec<ModuleItem>,
    pin_exports: &HashSet<Atom>,
    guards: &HashSet<BindingKey>,
    unresolved_mark: Option<Mark>,
) -> bool {
    let mut converted = false;
    loop {
        // Re-seed every pass. Alias propagation then marks the constructor the
        // exported IIFE returns, which is the binding this rule would class-ify.
        let roots = super::callability::pinned_binding_keys(items, pin_exports);
        let callability = CallabilityIndex::collect_module_items_with_roots(items, &roots);
        let enumerated = EnumeratedConstructors::collect_module_items(items);
        let mut pass = UnPrototypeClassPass {
            callability: &callability,
            enumerated: &enumerated,
            guards,
            unresolved_mark,
            converted_any: false,
        };
        items.visit_mut_children_with(&mut pass);
        pass.converted_any |=
            transform_module_items(items, &callability, &enumerated, guards, unresolved_mark);
        if !pass.converted_any {
            return converted;
        }
        converted = true;
    }
}

fn transform_stmts_to_fixpoint(
    stmts: &mut Vec<Stmt>,
    parameters: &[BindingKey],
    guards: &HashSet<BindingKey>,
    unresolved_mark: Option<Mark>,
) -> bool {
    let mut converted = false;
    loop {
        let callability = CallabilityIndex::collect_stmts(stmts);
        let enumerated = EnumeratedConstructors::collect_stmts(stmts);
        let mut pass = UnPrototypeClassPass {
            callability: &callability,
            enumerated: &enumerated,
            guards,
            unresolved_mark,
            converted_any: false,
        };
        stmts.visit_mut_children_with(&mut pass);
        pass.converted_any |= transform_stmts(
            stmts,
            parameters,
            &callability,
            &enumerated,
            guards,
            unresolved_mark,
        );
        if !pass.converted_any {
            return converted;
        }
        converted = true;
    }
}

// ============================================================
// Core transformation
// ============================================================

/// A constructor candidate with its associated prototype method assignments.
struct ClassCandidate {
    /// Index of the constructor declaration in the statement list.
    fn_decl_idx: usize,
    /// Whether the constructor came from a hoisted declaration or a variable initializer.
    constructor_kind: ConstructorKind,
    /// The constructor binding (e.g., `Foo` plus its resolved syntax context).
    binding: BindingKey,
    /// Super class expression, if inheritance is detected.
    super_class: Option<Box<Expr>>,
    /// Super class name for `Parent.call(this, ...)` → `super(...)` rewriting.
    super_class_binding: Option<BindingKey>,
    /// Indices of statements consumed by this class (prototype methods, inheritance, etc.).
    consumed_indices: HashSet<usize>,
    /// Statements before the fn decl that reference the function name (in order).
    /// Relocated to after the class declaration to avoid TDZ.
    pre_ref_indices: Vec<usize>,
    /// className value extracted from chained inheritance (e.g., "Root").
    /// Emitted as `Foo.className = "Root"` after the class declaration.
    class_name_value: Option<Atom>,
    /// Collected class members.
    members: Vec<ClassMember>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConstructorKind {
    FunctionDeclaration,
    VariableFunction,
}

fn transform_module_items(
    items: &mut Vec<ModuleItem>,
    callability: &CallabilityIndex,
    enumerated: &EnumeratedConstructors,
    guards: &HashSet<BindingKey>,
    unresolved_mark: Option<Mark>,
) -> bool {
    // Extract statements for analysis
    let stmts: Vec<Option<&Stmt>> = items
        .iter()
        .map(|item| match item {
            ModuleItem::Stmt(s) => Some(s),
            _ => None,
        })
        .collect();

    let candidates: Vec<_> =
        find_candidates(&stmts, true, callability, enumerated, unresolved_mark)
            .into_iter()
            .filter(|candidate| {
                candidate.constructor_kind != ConstructorKind::FunctionDeclaration
                    || !items
                        .iter()
                        .take(candidate.fn_decl_idx)
                        .any(|item| module_decl_references_binding(item, &candidate.binding))
            })
            .collect();
    let mut built = build_class_decls(&candidates, guards, |idx| stmts[idx]);
    if built.is_empty() {
        return false;
    }
    let all_consumed = consumed_indices(&built);

    let old: Vec<ModuleItem> = std::mem::take(items);
    for (i, item) in old.iter().enumerate() {
        if all_consumed.contains(&i) {
            continue;
        }
        let Some((candidate, class_decl)) = built.remove(&i) else {
            items.push(item.clone());
            continue;
        };
        debug_assert_candidate_points_to_function_decl(item);
        items.push(ModuleItem::Stmt(Stmt::Decl(Decl::Class(class_decl))));
        for &pre_idx in &candidate.pre_ref_indices {
            items.push(old[pre_idx].clone());
        }
        if let Some(cn) = &candidate.class_name_value {
            items.push(ModuleItem::Stmt(make_class_name_stmt(
                &candidate.binding,
                cn,
            )));
        }
    }
    true
}

/// Build every candidate's class first; only a candidate whose class builds
/// may consume its prototype statements; the rest keep them in place.
fn build_class_decls<'a, 's>(
    candidates: &'a [ClassCandidate],
    guards: &HashSet<BindingKey>,
    stmt_at: impl Fn(usize) -> Option<&'s Stmt>,
) -> HashMap<usize, (&'a ClassCandidate, ClassDecl)> {
    candidates
        .iter()
        .filter_map(|candidate| {
            let stmt = stmt_at(candidate.fn_decl_idx)?;
            let class_decl = build_class_decl(candidate, stmt, guards)?;
            Some((candidate.fn_decl_idx, (candidate, class_decl)))
        })
        .collect()
}

/// Statements a built class absorbs. Pre-ref statements are also skipped at
/// their original position (relocated after the class).
fn consumed_indices(built: &HashMap<usize, (&ClassCandidate, ClassDecl)>) -> HashSet<usize> {
    built
        .values()
        .flat_map(|(c, _)| c.consumed_indices.iter().chain(&c.pre_ref_indices).copied())
        .collect()
}

fn transform_stmts(
    stmts: &mut Vec<Stmt>,
    parameters: &[BindingKey],
    callability: &CallabilityIndex,
    enumerated: &EnumeratedConstructors,
    guards: &HashSet<BindingKey>,
    unresolved_mark: Option<Mark>,
) -> bool {
    let stmt_opts: Vec<Option<&Stmt>> = stmts.iter().map(Some).collect();
    let candidates: Vec<_> =
        find_candidates(&stmt_opts, false, callability, enumerated, unresolved_mark)
            .into_iter()
            .filter(|candidate| {
                !parameters
                    .iter()
                    .any(|(name, _)| *name == candidate.binding.0)
            })
            .collect();
    let mut built = build_class_decls(&candidates, guards, |idx| stmt_opts[idx]);
    if built.is_empty() {
        return false;
    }
    let all_consumed = consumed_indices(&built);

    let old: Vec<Stmt> = std::mem::take(stmts);
    for (i, stmt) in old.iter().enumerate() {
        if all_consumed.contains(&i) {
            continue;
        }
        let Some((candidate, class_decl)) = built.remove(&i) else {
            stmts.push(stmt.clone());
            continue;
        };
        debug_assert_stmt_is_function_decl(stmt);
        stmts.push(Stmt::Decl(Decl::Class(class_decl)));
        for &pre_idx in &candidate.pre_ref_indices {
            stmts.push(old[pre_idx].clone());
        }
        if let Some(cn) = &candidate.class_name_value {
            stmts.push(make_class_name_stmt(&candidate.binding, cn));
        }
    }
    true
}

fn debug_assert_candidate_points_to_function_decl(item: &ModuleItem) {
    debug_assert!(
        matches!(item, ModuleItem::Stmt(stmt) if extract_constructor(stmt, true).is_some()),
        "class candidate did not point to a supported constructor declaration"
    );
}

fn debug_assert_stmt_is_function_decl(stmt: &Stmt) {
    debug_assert!(
        extract_constructor(stmt, true).is_some(),
        "class candidate did not point to a supported constructor declaration"
    );
}

fn extract_constructor(
    stmt: &Stmt,
    allow_module_var: bool,
) -> Option<(&Ident, &Function, ConstructorKind)> {
    match stmt {
        Stmt::Decl(Decl::Fn(fn_decl)) => Some((
            &fn_decl.ident,
            &fn_decl.function,
            ConstructorKind::FunctionDeclaration,
        )),
        Stmt::Decl(Decl::Var(var_decl)) => {
            if var_decl.kind != VarDeclKind::Const
                && !(allow_module_var && var_decl.kind == VarDeclKind::Var)
            {
                return None;
            }
            let [declarator] = var_decl.decls.as_slice() else {
                return None;
            };
            let Pat::Ident(binding) = &declarator.name else {
                return None;
            };
            let Expr::Fn(fn_expr) = strip_parens(declarator.init.as_deref()?) else {
                return None;
            };
            // A named function expression has an additional inner binding whose
            // recursion semantics do not map directly to a class declaration.
            if fn_expr.ident.is_some() {
                return None;
            }
            Some((
                &binding.id,
                &fn_expr.function,
                ConstructorKind::VariableFunction,
            ))
        }
        _ => None,
    }
}

/// Find all class candidates in a list of statements.
fn find_candidates(
    stmts: &[Option<&Stmt>],
    allow_module_var: bool,
    callability: &CallabilityIndex,
    enumerated: &EnumeratedConstructors,
    unresolved_mark: Option<Mark>,
) -> Vec<ClassCandidate> {
    let len = stmts.len();
    let get_stmt = |i: usize| stmts[i];
    // Phase 1: Find function declarations and single-declarator anonymous
    // function initializers (`var Foo = function() {}`). Closure Compiler's
    // ES5 output uses the latter for classes.
    // A function is a constructor candidate if:
    // - It has `Foo.prototype.method = function` assignments somewhere in the scope
    // - Its body references `this` OR is empty (empty constructors are common for base classes)
    let mut fn_decls: Vec<(usize, BindingKey, ConstructorKind)> = Vec::new();
    for i in 0..len {
        let Some(stmt) = get_stmt(i) else { continue };
        let Some((ident, function, kind)) = extract_constructor(stmt, allow_module_var) else {
            continue;
        };
        if !has_duplicate_param_names(&function.params)
            && (has_this_reference(function) || is_empty_body(function))
        {
            fn_decls.push((i, binding_key(ident), kind));
        }
    }

    if fn_decls.is_empty() {
        return Vec::new();
    }

    // Collect the set of names that have prototype method assignments — this is the primary trigger
    let mut names_with_proto_methods: HashSet<BindingKey> = HashSet::default();
    for i in 0..len {
        let Some(stmt) = get_stmt(i) else { continue };
        let target = get_prototype_method_target(stmt)
            .or_else(|| get_define_property_target(stmt, unresolved_mark));
        if let Some(binding) = target {
            if fn_decls
                .iter()
                .any(|(_, candidate, _)| candidate == &binding)
            {
                names_with_proto_methods.insert(binding);
            }
        }
    }

    // Phase 2: For each candidate, collect all associated statements
    let mut candidates = Vec::new();
    let mut globally_consumed: HashSet<usize> = HashSet::default();

    for (fn_idx, binding, constructor_kind) in &fn_decls {
        if !names_with_proto_methods.contains(binding) || callability.requires_call(binding) {
            continue;
        }
        // Class methods are not enumerable. A scope that enumerates the
        // prototype, an instance, or the constructor keeps the function
        // (docs/rewrite-assumptions.md, `prototype_methods_not_enumerated`).
        if collect_constructor_aliases(stmts, binding)
            .iter()
            .any(|alias| enumerated.contains(alias))
        {
            continue;
        }

        // Collect pre-reference statements. Each must be either:
        // - A safe-to-relocate pattern (export alias, static string prop)
        // - A chained inheritance expression (consumed, super class extracted)
        // Any other reference to the name → skip candidate entirely.
        let mut pre_ref_indices: Vec<usize> = Vec::new();
        let mut pre_consumed_indices: HashSet<usize> = HashSet::default();
        let mut pre_super_class: Option<Box<Expr>> = None;
        let mut pre_super_class_name: Option<BindingKey> = None;
        let mut pre_class_name_value: Option<Atom> = None;
        let mut has_unsafe_pre_ref = false;

        for (i, slot) in stmts.iter().enumerate().take(*fn_idx) {
            if globally_consumed.contains(&i) {
                continue;
            }
            let Some(stmt) = slot else { continue };
            if !references_binding(
                stmt,
                binding,
                *constructor_kind == ConstructorKind::VariableFunction,
            ) {
                continue;
            }

            // Function-expression variables are not hoisted with an initialized
            // value. Relocating a pre-reference would change a TDZ/undefined
            // access into a valid class reference, so leave the whole shape alone.
            if *constructor_kind == ConstructorKind::VariableFunction {
                has_unsafe_pre_ref = true;
                break;
            }

            // Try chained inheritance pattern first:
            // ((Foo.prototype = Object.create(Bar.prototype)).constructor = Foo).className = "X"
            if let Some((sc, sn, cn)) = extract_chained_inheritance(stmt, binding, unresolved_mark)
            {
                pre_super_class = Some(sc);
                pre_super_class_name = sn;
                if let Some(v) = cn {
                    pre_class_name_value = Some(v);
                }
                pre_consumed_indices.insert(i);
                continue;
            }

            if !is_safe_to_relocate(stmt, binding) {
                has_unsafe_pre_ref = true;
                break;
            }
            pre_ref_indices.push(i);
        }

        if has_unsafe_pre_ref {
            continue;
        }

        let mut candidate = ClassCandidate {
            fn_decl_idx: *fn_idx,
            constructor_kind: *constructor_kind,
            binding: binding.clone(),
            super_class: pre_super_class,
            super_class_binding: pre_super_class_name,
            consumed_indices: pre_consumed_indices,
            pre_ref_indices,
            class_name_value: pre_class_name_value,
            members: Vec::new(),
        };

        // Scan statements AFTER the fn decl for ones belonging to this class.
        // Only consuming forward avoids reordering issues with function hoisting vs class TDZ.
        for i in (*fn_idx + 1)..len {
            if globally_consumed.contains(&i) {
                continue;
            }
            let Some(stmt) = get_stmt(i) else { continue };

            // Prototype method: Foo.prototype.method = function() {}
            if let Some((method_name, fn_expr, is_static)) =
                extract_method_assignment(stmt, binding)
            {
                // A method has no [[Construct]] or `prototype`. A member this
                // scope constructs (`new Foo.Inner()`, `Foo.Inner.prototype`)
                // keeps its assignment in place, after the class
                // (docs/rewrite-assumptions.md, `class_members_not_constructed`).
                if static_prop_str(&method_name, ComputedPropKey::Reject)
                    .is_some_and(|name| callability.member_constructed(binding, is_static, name))
                {
                    continue;
                }
                let method = build_class_method_from_fn(method_name, fn_expr, is_static);
                candidate.members.push(ClassMember::Method(method));
                candidate.consumed_indices.insert(i);
                continue;
            }

            // Foo.prototype.constructor = Foo (redundant — skip)
            if is_prototype_constructor_assign(stmt, binding) {
                candidate.consumed_indices.insert(i);
                continue;
            }

            // Foo.prototype = Object.create(Bar.prototype) — inheritance
            // Skip if already found via chained pre-reference.
            if candidate.super_class.is_none() {
                if let Some(super_expr) =
                    extract_object_create_inheritance(stmt, binding, unresolved_mark)
                {
                    candidate.super_class_binding = match super_expr.as_ref() {
                        Expr::Ident(id) => Some(binding_key(id)),
                        _ => None,
                    };
                    candidate.super_class = Some(super_expr);
                    candidate.consumed_indices.insert(i);
                    continue;
                }
            }

            // util.inherits(Foo, Bar) or inherits(Foo, Bar) — inheritance
            if candidate.super_class.is_none() {
                if let Some(super_expr) = extract_util_inherits(stmt, binding) {
                    candidate.super_class_binding = match super_expr.as_ref() {
                        Expr::Ident(id) => Some(binding_key(id)),
                        _ => None,
                    };
                    candidate.super_class = Some(super_expr);
                    candidate.consumed_indices.insert(i);
                    continue;
                }
            }

            // Object.defineProperty(Foo.prototype, "name", { get/set })
            if let Some(methods) = extract_define_property(stmt, binding, unresolved_mark) {
                for m in methods {
                    candidate.members.push(ClassMember::Method(m));
                }
                candidate.consumed_indices.insert(i);
                continue;
            }
        }

        // Moving a later prototype assignment into the class also moves it
        // ahead of every preserved statement between the constructor and that
        // assignment. An unrecognized helper call involving the constructor
        // may replace its prototype (for example `tm.inherit(Child, Base)`), so
        // preserve the original ordering. Ordinary reads and `new Child()` are
        // safe and are intentionally not blocked. Hoisted function declarations
        // need the same protection as variable-initialized constructors.
        let has_interleaved_constructor_call = candidate
            .consumed_indices
            .iter()
            .copied()
            .max()
            .is_some_and(|last_consumed| {
                ((*fn_idx + 1)..last_consumed).any(|i| {
                    !candidate.consumed_indices.contains(&i)
                        && get_stmt(i).is_some_and(|stmt| {
                            is_call_referencing_binding(stmt, binding)
                                && (*constructor_kind == ConstructorKind::VariableFunction
                                    || call_receives_constructor(stmt, binding))
                        })
                })
            });
        if has_interleaved_constructor_call {
            continue;
        }

        // A retained `Foo.prototype = <expr>` anywhere in the scope (including
        // inside a recovered method or closure that may run at any time) replaces the
        // whole prototype object. Recovering a class would bake the collected
        // methods into the class prototype instead of the replacement object,
        // and the leftover assignment would target a class's non-writable
        // `prototype` (a strict-mode TypeError). This hazard is independent
        // of the constructor's declaration shape.
        let constructor_aliases = collect_constructor_aliases(stmts, binding);
        let has_retained_prototype_replacement = (0..len).any(|i| {
            get_stmt(i).is_some_and(|stmt| {
                // These exact whole-prototype writes are consumed as recognized
                // inheritance and do not remain in the recovered class.
                let consumed_inheritance = candidate.consumed_indices.contains(&i)
                    && (extract_chained_inheritance(stmt, binding, unresolved_mark).is_some()
                        || extract_object_create_inheritance(stmt, binding, unresolved_mark)
                            .is_some());
                !consumed_inheritance
                    && constructor_aliases
                        .iter()
                        .any(|alias| contains_prototype_replacement(stmt, alias))
            })
        });
        if has_retained_prototype_replacement {
            continue;
        }

        // Only produce a candidate if we found at least one method
        if !candidate.members.is_empty() {
            globally_consumed.extend(&candidate.consumed_indices);
            globally_consumed.insert(*fn_idx);
            candidates.push(candidate);
        }
    }

    candidates
}

// Passing the constructor itself lets an unknown helper replace its prototype.
// For hoisted declarations, keep the existing recovery across calls that only
// receive a property such as Object.defineProperty(Foo.prototype, ...).
fn call_receives_constructor(stmt: &Stmt, binding: &BindingKey) -> bool {
    let Stmt::Expr(statement) = stmt else {
        return false;
    };
    let Expr::Call(call) = strip_parens(&statement.expr) else {
        return false;
    };
    call.args.iter().any(
        |arg| matches!(strip_parens(&arg.expr), Expr::Ident(id) if binding_key(id) == *binding),
    )
}

fn is_call_referencing_binding(stmt: &Stmt, binding: &BindingKey) -> bool {
    matches!(stmt, Stmt::Expr(expr_stmt) if matches!(expr_stmt.expr.as_ref(), Expr::Call(_)))
        && references_binding(stmt, binding, true)
}

/// Collect bindings reached by direct assignments such as `alias = Foo`.
/// A later whole-prototype write through any such alias may still target
/// Foo's prototype object and therefore prevents safe native-class recovery.
fn collect_constructor_aliases(
    stmts: &[Option<&Stmt>],
    constructor: &BindingKey,
) -> HashSet<BindingKey> {
    #[derive(Default)]
    struct AliasAssignments {
        pairs: Vec<(BindingKey, BindingKey)>,
    }

    impl Visit for AliasAssignments {
        fn visit_assign_expr(&mut self, assign: &swc_core::ecma::ast::AssignExpr) {
            if assign.op == AssignOp::Assign {
                if let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left {
                    if let Expr::Ident(source) = strip_parens(&assign.right) {
                        self.pairs
                            .push((binding_key(&target.id), binding_key(source)));
                    }
                }
            }
            assign.visit_children_with(self);
        }
    }

    let mut assignments = AliasAssignments::default();
    for stmt in stmts.iter().flatten() {
        stmt.visit_with(&mut assignments);
    }

    let mut aliases = HashSet::default();
    aliases.insert(constructor.clone());
    loop {
        let mut changed = false;
        for (target, source) in &assignments.pairs {
            if aliases.contains(source) {
                changed |= aliases.insert(target.clone());
            }
        }
        if !changed {
            return aliases;
        }
    }
}

/// Check if a statement contains an assignment that replaces the whole
/// prototype object (`Foo.prototype = <expr>`), in any position — top-level,
/// chained, or inside a nested function that may run at any time.
fn contains_prototype_replacement(stmt: &Stmt, ctor_binding: &BindingKey) -> bool {
    struct ReplacementFinder<'a> {
        binding: &'a BindingKey,
        found: bool,
    }
    impl Visit for ReplacementFinder<'_> {
        fn visit_assign_expr(&mut self, assign: &swc_core::ecma::ast::AssignExpr) {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left {
                if let Expr::Ident(obj) = lhs.obj.as_ref() {
                    if binding_key(obj) == *self.binding
                        && matches!(&lhs.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype")
                    {
                        self.found = true;
                    }
                }
            }
            assign.visit_children_with(self);
        }
    }

    let mut finder = ReplacementFinder {
        binding: ctor_binding,
        found: false,
    };
    stmt.visit_with(&mut finder);
    finder.found
}

/// Check if a statement references a binding. Variable-function candidates
/// include nested functions because an earlier closure can observe `var`
/// hoisting when it is invoked before the initializer.
fn references_binding(stmt: &Stmt, binding: &BindingKey, include_nested: bool) -> bool {
    struct BindingRefFinder<'a> {
        binding: &'a BindingKey,
        include_nested: bool,
        found: bool,
    }
    impl Visit for BindingRefFinder<'_> {
        fn visit_ident(&mut self, id: &Ident) {
            if binding_key(id) == *self.binding {
                self.found = true;
            }
        }

        fn visit_function(&mut self, function: &Function) {
            if self.include_nested {
                function.visit_children_with(self);
            }
        }

        fn visit_arrow_expr(&mut self, arrow: &swc_core::ecma::ast::ArrowExpr) {
            if self.include_nested {
                arrow.visit_children_with(self);
            }
        }
    }

    let mut finder = BindingRefFinder {
        binding,
        include_nested,
        found: false,
    };
    stmt.visit_with(&mut finder);
    finder.found
}

/// Return whether a module declaration before a constructor evaluates its
/// binding during module initialization. `export default Foo` and
/// `export const cached = Foo` both observe a hoisted function before its
/// declaration; recovering `Foo` as a class would turn that read into a TDZ
/// failure. References inside function and arrow bodies are deferred past
/// module initialization (matching the `include_nested: false` policy for
/// hoisted-constructor candidates in `references_binding`), so they do not
/// block recovery.
fn module_decl_references_binding(item: &ModuleItem, binding: &BindingKey) -> bool {
    let ModuleItem::ModuleDecl(decl) = item else {
        return false;
    };

    struct BindingRefFinder<'a> {
        binding: &'a BindingKey,
        found: bool,
    }
    impl Visit for BindingRefFinder<'_> {
        fn visit_ident(&mut self, id: &Ident) {
            if binding_key(id) == *self.binding {
                self.found = true;
            }
        }

        fn visit_function(&mut self, _: &Function) {}

        fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}
    }

    let mut finder = BindingRefFinder {
        binding,
        found: false,
    };
    match decl {
        ModuleDecl::ExportDefaultExpr(export) => export.expr.visit_with(&mut finder),
        ModuleDecl::TsExportAssignment(export) => export.expr.visit_with(&mut finder),
        ModuleDecl::ExportDecl(export) => {
            if let Decl::Var(var) = &export.decl {
                for declarator in &var.decls {
                    if let Some(init) = &declarator.init {
                        init.visit_with(&mut finder);
                    }
                }
            }
        }
        _ => {}
    }
    finder.found
}

/// Check if a pre-reference statement is safe to relocate after the class.
/// Exactly three patterns are allowed:
///   1. `<ident>.exports = Foo`  (e.g., `module.exports = Foo`, `fn4.exports = Foo`)
///   2. `exports.<ident> = Foo`  (e.g., `exports.default = Foo`)
///   3. `Foo.<ident> = <expr>` (static property/method, e.g., `Foo.className = "X"`,
///      `Foo.fromJSON = (K, _) => ...`)
fn is_safe_to_relocate(stmt: &Stmt, binding: &BindingKey) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return false;
    };
    let Expr::Ident(obj) = lhs.obj.as_ref() else {
        return false;
    };
    let MemberProp::Ident(prop) = &lhs.prop else {
        return false;
    };

    // Pattern 1: <ident>.exports = Foo
    if prop.sym.as_ref() == "exports" && binding_key(obj) != *binding {
        return matches!(assign.right.as_ref(), Expr::Ident(id) if binding_key(id) == *binding);
    }

    // Pattern 2: exports.<ident> = Foo
    if obj.sym.as_ref() == "exports" {
        return matches!(assign.right.as_ref(), Expr::Ident(id) if binding_key(id) == *binding);
    }

    // Pattern 3: Foo.<ident> = <expr> (static property/method assignment).
    // `Foo.prototype = <expr>` is excluded: relocating a prototype
    // replacement after the class would strand the recovered methods on the
    // class prototype (see contains_prototype_replacement).
    if binding_key(obj) == *binding {
        return prop.sym.as_ref() != "prototype";
    }

    false
}

/// Recognize protobuf.js-style chained inheritance expressions before the fn decl.
/// This is NOT a standard transpiler pattern — it's specific to protobuf.js codegen:
///   `((Foo.prototype = Object.create(Bar.prototype)).constructor = Foo).className = "X"`
///   `(Foo.prototype = Object.create(Bar.prototype)).constructor = Foo`
/// Returns (super_class, super_class_name, class_name_value).
fn extract_chained_inheritance(
    stmt: &Stmt,
    ctor_binding: &BindingKey,
    unresolved_mark: Option<Mark>,
) -> Option<(Box<Expr>, Option<BindingKey>, Option<Atom>)> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    extract_chained_inheritance_expr(expr, ctor_binding, unresolved_mark)
}

fn extract_chained_inheritance_expr(
    expr: &Expr,
    ctor_binding: &BindingKey,
    unresolved_mark: Option<Mark>,
) -> Option<(Box<Expr>, Option<BindingKey>, Option<Atom>)> {
    let expr = strip_parens(expr);
    let Expr::Assign(assign) = expr else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return None;
    };
    let MemberProp::Ident(prop) = &lhs.prop else {
        return None;
    };

    match prop.sym.as_ref() {
        "className" => {
            let Expr::Lit(swc_core::ecma::ast::Lit::Str(s)) = assign.right.as_ref() else {
                return None;
            };
            let (sc, sn, _) = extract_chained_inheritance_expr(
                strip_parens(lhs.obj.as_ref()),
                ctor_binding,
                unresolved_mark,
            )?;
            Some((sc, sn, Some(Atom::from(s.value.as_str().unwrap_or("")))))
        }
        "constructor" => {
            let Expr::Ident(rhs) = assign.right.as_ref() else {
                return None;
            };
            if binding_key(rhs) != *ctor_binding {
                return None;
            }
            extract_chained_inheritance_expr(
                strip_parens(lhs.obj.as_ref()),
                ctor_binding,
                unresolved_mark,
            )
        }
        "prototype" => {
            let Expr::Ident(obj) = lhs.obj.as_ref() else {
                return None;
            };
            if binding_key(obj) != *ctor_binding {
                return None;
            }
            let Expr::Call(call) = assign.right.as_ref() else {
                return None;
            };
            let Callee::Expr(callee) = &call.callee else {
                return None;
            };
            if !is_object_member(callee, "create", unresolved_mark) {
                return None;
            }
            if call.args.is_empty() {
                return None;
            }
            let super_class = extract_super_from_create_arg(&call.args[0].expr)?;
            let super_name = match super_class.as_ref() {
                Expr::Ident(id) => Some(binding_key(id)),
                _ => None,
            };
            Some((super_class, super_name, None))
        }
        _ => None,
    }
}

/// Synthesize `Foo.className = "X"` statement.
fn make_class_name_stmt(binding: &BindingKey, class_name_value: &Atom) -> Stmt {
    use swc_core::ecma::ast::{AssignExpr, Ident, MemberExpr, Str};
    Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Member(MemberExpr {
                span: DUMMY_SP,
                obj: Box::new(Expr::Ident(Ident::new(
                    binding.0.clone(),
                    DUMMY_SP,
                    binding.1,
                ))),
                prop: MemberProp::Ident(IdentName::new("className".into(), DUMMY_SP)),
            })),
            right: Box::new(Expr::Lit(swc_core::ecma::ast::Lit::Str(Str {
                span: DUMMY_SP,
                value: class_name_value.as_str().into(),
                raw: None,
            }))),
        })),
    })
}

/// Build a ClassDecl from a candidate and the original FnDecl statement.
fn build_class_decl(
    candidate: &ClassCandidate,
    original_stmt: &Stmt,
    guards: &HashSet<BindingKey>,
) -> Option<ClassDecl> {
    let (ident, function, kind) = extract_constructor(original_stmt, true)?;
    if kind != candidate.constructor_kind {
        return None;
    }

    let mut members = Vec::new();

    // Build constructor from the function
    let ctor = build_constructor_from_fn(function, candidate.super_class_binding.as_ref());
    if candidate.super_class.is_some()
        && !ctor.body.as_ref().is_some_and(|body| {
            constructor_calls_super(body)
                && derived_constructor_calls_super_first(body, &candidate.binding, guards)
        })
    {
        return None;
    }
    if !is_empty_body(function) {
        members.push(ClassMember::Constructor(ctor));
    }

    // Add collected methods
    members.extend(candidate.members.iter().cloned());

    let class_span = if function.span.lo.0 != 0 {
        function.span
    } else {
        DUMMY_SP
    };
    Some(ClassDecl {
        ident: ident.clone(),
        declare: false,
        class: Box::new(Class {
            span: class_span,
            ctxt: Default::default(),
            decorators: vec![],
            body: members,
            super_class: candidate.super_class.clone(),
            is_abstract: false,
            type_params: None,
            super_type_params: None,
            implements: vec![],
        }),
    })
}

// ============================================================
// Statement matchers
// ============================================================

/// Get the constructor name from `Object.defineProperty(Foo.prototype, ...)`.
fn get_define_property_target(stmt: &Stmt, unresolved_mark: Option<Mark>) -> Option<BindingKey> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    if !is_object_member(callee, "defineProperty", unresolved_mark) {
        return None;
    }
    if call.args.is_empty() {
        return None;
    }
    // First arg: Foo.prototype
    let Expr::Member(target) = call.args[0].expr.as_ref() else {
        return None;
    };
    let Expr::Ident(target_obj) = target.obj.as_ref() else {
        return None;
    };
    if !matches!(&target.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
        return None;
    }
    Some(binding_key(target_obj))
}

/// Get the constructor name from a `Foo.prototype.method = function` statement.
fn get_prototype_method_target(stmt: &Stmt) -> Option<BindingKey> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return None;
    };

    // Must be Foo.prototype.something
    let Expr::Member(obj_member) = lhs.obj.as_ref() else {
        return None;
    };
    let Expr::Ident(obj_id) = obj_member.obj.as_ref() else {
        return None;
    };
    if !matches!(&obj_member.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
        return None;
    }

    // RHS must be a function expression
    if !matches!(assign.right.as_ref(), Expr::Fn(_)) {
        return None;
    }

    Some(binding_key(obj_id))
}

/// Extract a method assignment: `Foo.prototype.method = function() {}` or `Foo.staticMethod = function() {}`.
/// Returns (PropName, &FnExpr, is_static).
fn extract_method_assignment<'a>(
    stmt: &'a Stmt,
    ctor_binding: &BindingKey,
) -> Option<(PropName, &'a FnExpr, bool)> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return None;
    };

    let Expr::Fn(fn_expr) = assign.right.as_ref() else {
        return None;
    };
    if has_duplicate_param_names(&fn_expr.function.params) {
        return None;
    }
    if fn_expr_references_own_name(fn_expr) {
        return None;
    }

    // Case 1: Foo.prototype.method = function() {}
    if let Expr::Member(obj_member) = lhs.obj.as_ref() {
        let Expr::Ident(obj_id) = obj_member.obj.as_ref() else {
            return None;
        };
        if binding_key(obj_id) != *ctor_binding {
            return None;
        }
        if !matches!(&obj_member.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
            return None;
        }
        let method_name = extract_prop_name(&lhs.prop)?;
        return Some((method_name, fn_expr, false));
    }

    // Case 2: Foo.staticMethod = function() {}
    if let Expr::Ident(obj_id) = lhs.obj.as_ref() {
        if binding_key(obj_id) != *ctor_binding {
            return None;
        }
        // Skip `Foo.prototype` (already handled above via member chain)
        if matches!(&lhs.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
            return None;
        }
        let method_name = extract_prop_name(&lhs.prop)?;
        return Some((method_name, fn_expr, true));
    }

    None
}

/// Check if stmt is `Foo.prototype.constructor = Foo`.
fn is_prototype_constructor_assign(stmt: &Stmt, ctor_binding: &BindingKey) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return false;
    };
    if assign.op != AssignOp::Assign {
        return false;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return false;
    };

    // LHS: Foo.prototype.constructor
    let Expr::Member(obj_member) = lhs.obj.as_ref() else {
        return false;
    };
    let Expr::Ident(obj_id) = obj_member.obj.as_ref() else {
        return false;
    };
    if binding_key(obj_id) != *ctor_binding {
        return false;
    }
    if !matches!(&obj_member.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
        return false;
    }
    if !matches!(&lhs.prop, MemberProp::Ident(n) if n.sym.as_ref() == "constructor") {
        return false;
    }

    // RHS: Foo
    matches!(assign.right.as_ref(), Expr::Ident(id) if binding_key(id) == *ctor_binding)
}

/// Extract inheritance from `Foo.prototype = Object.create(Bar.prototype)`.
fn extract_object_create_inheritance(
    stmt: &Stmt,
    ctor_binding: &BindingKey,
    unresolved_mark: Option<Mark>,
) -> Option<Box<Expr>> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Assign(assign) = expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(lhs)) = &assign.left else {
        return None;
    };

    // LHS: Foo.prototype
    let Expr::Ident(obj_id) = lhs.obj.as_ref() else {
        return None;
    };
    if binding_key(obj_id) != *ctor_binding {
        return None;
    }
    if !matches!(&lhs.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
        return None;
    }

    // RHS: Object.create(Bar.prototype) or Object.create(Bar.prototype, { ... })
    let Expr::Call(call) = assign.right.as_ref() else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    if !is_object_member(callee, "create", unresolved_mark) {
        return None;
    }
    if call.args.is_empty() {
        return None;
    }

    // First arg should be Bar.prototype or Bar && Bar.prototype
    extract_super_from_create_arg(&call.args[0].expr)
}

/// Extract super class from `Object.create(Bar.prototype)` or `Object.create(Bar && Bar.prototype)`.
fn extract_super_from_create_arg(expr: &Expr) -> Option<Box<Expr>> {
    // Direct: Bar.prototype
    if let Expr::Member(member) = expr {
        if matches!(&member.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
            return Some(member.obj.clone());
        }
    }
    // Guarded: Bar && Bar.prototype
    if let Expr::Bin(bin) = expr {
        if bin.op == swc_core::ecma::ast::BinaryOp::LogicalAnd {
            return extract_super_from_create_arg(&bin.right);
        }
    }
    None
}

/// Extract inheritance from `util.inherits(Child, Parent)` or `inherits(Child, Parent)`.
fn extract_util_inherits(stmt: &Stmt, ctor_binding: &BindingKey) -> Option<Box<Expr>> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };

    // Match `X.inherits(...)` or `inherits(...)`
    let is_inherits = match callee.as_ref() {
        Expr::Member(m) => {
            matches!(&m.prop, MemberProp::Ident(n) if n.sym.as_ref() == "inherits")
        }
        Expr::Ident(id) => id.sym.as_ref() == "inherits",
        _ => false,
    };
    if !is_inherits {
        return None;
    }

    if call.args.len() != 2 {
        return None;
    }

    // First arg must be the constructor name
    let Expr::Ident(first) = call.args[0].expr.as_ref() else {
        return None;
    };
    if binding_key(first) != *ctor_binding {
        return None;
    }

    // Second arg is the parent class
    Some(call.args[1].expr.clone())
}

/// Extract methods/accessors from `Object.defineProperty(Foo.prototype, "name", descriptor)`.
fn extract_define_property(
    stmt: &Stmt,
    ctor_binding: &BindingKey,
    unresolved_mark: Option<Mark>,
) -> Option<Vec<ClassMethod>> {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return None;
    };
    let Expr::Call(call) = expr.as_ref() else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };

    // Must be Object.defineProperty
    if !is_object_member(callee, "defineProperty", unresolved_mark) {
        return None;
    }

    if call.args.len() != 3 {
        return None;
    }

    // First arg: Foo.prototype
    let Expr::Member(target) = call.args[0].expr.as_ref() else {
        return None;
    };
    let Expr::Ident(target_obj) = target.obj.as_ref() else {
        return None;
    };
    if binding_key(target_obj) != *ctor_binding {
        return None;
    }
    if !matches!(&target.prop, MemberProp::Ident(n) if n.sym.as_ref() == "prototype") {
        return None;
    }

    // Second arg: property name string
    let Expr::Lit(swc_core::ecma::ast::Lit::Str(s)) = call.args[1].expr.as_ref() else {
        return None;
    };
    let sym: Atom = s.value.as_str().unwrap_or("").into();

    // Third arg: descriptor object
    let Expr::Object(obj) = call.args[2].expr.as_ref() else {
        return None;
    };

    let mut methods = Vec::new();
    let value_fn = descriptor_value_method_fn(obj);
    let accessor_descriptor_is_compatible = matches!(
        class_accessor_descriptor_attributes(obj),
        Some(ClassAccessorDescriptorAttributes::ClassCompatible)
    );
    if value_fn.is_some_and(|fn_expr| {
        has_duplicate_param_names(&fn_expr.function.params) || fn_expr_references_own_name(fn_expr)
    }) {
        return None;
    }

    for prop in &obj.props {
        let swc_core::ecma::ast::PropOrSpread::Prop(prop) = prop else {
            continue;
        };
        let (key, function) = match prop.as_ref() {
            swc_core::ecma::ast::Prop::KeyValue(kv) => {
                let Expr::Fn(fn_expr) = kv.value.as_ref() else {
                    continue;
                };
                if fn_expr_references_own_name(fn_expr) {
                    return None;
                }
                (&kv.key, fn_expr.function.as_ref())
            }
            // Descriptor callbacks written with method syntax (`get() {}`)
            // are method props.
            swc_core::ecma::ast::Prop::Method(method) => (&method.key, method.function.as_ref()),
            _ => continue,
        };
        let key_name = match key {
            PropName::Ident(i) => i.sym.clone(),
            PropName::Str(s) => s.value.as_str().unwrap_or("").into(),
            _ => continue,
        };
        let kind = match key_name.as_ref() {
            "get" => MethodKind::Getter,
            "set" => MethodKind::Setter,
            _ => continue,
        };
        if !accessor_descriptor_is_compatible {
            return None;
        }
        let method_key = PropName::Ident(IdentName::new(sym.clone(), DUMMY_SP));
        let mut method = build_class_method_from_function(method_key, function, false);
        method.kind = kind;
        if kind == MethodKind::Setter {
            ensure_setter_has_value_param(&mut method.function);
        }
        if class_method_has_invalid_signature(&method.function, kind) {
            return None;
        }
        methods.push(method);
    }

    if let Some(fn_expr) = value_fn {
        let method_key = PropName::Ident(IdentName::new(sym, DUMMY_SP));
        methods.push(build_class_method_from_fn(method_key, fn_expr, false));
    }

    if methods.is_empty() {
        None
    } else {
        Some(methods)
    }
}

fn descriptor_value_method_fn(obj: &swc_core::ecma::ast::ObjectLit) -> Option<&FnExpr> {
    let mut value_fn = None;
    let mut writable = false;
    let mut configurable = false;

    for prop in &obj.props {
        let swc_core::ecma::ast::PropOrSpread::Prop(prop) = prop else {
            return None;
        };
        let swc_core::ecma::ast::Prop::KeyValue(kv) = prop.as_ref() else {
            return None;
        };
        let key_name = static_prop_name(&kv.key)?;
        match key_name.as_ref() {
            "value" => match strip_parens(&kv.value) {
                Expr::Fn(fn_expr) => value_fn = Some(fn_expr),
                _ => return None,
            },
            "writable" => {
                if !is_bool_literal(&kv.value, true) {
                    return None;
                }
                writable = true;
            }
            "configurable" => {
                if !is_bool_literal(&kv.value, true) {
                    return None;
                }
                configurable = true;
            }
            "enumerable" => {
                if !is_bool_literal(&kv.value, false) {
                    return None;
                }
            }
            _ => return None,
        }
    }

    if writable && configurable {
        value_fn
    } else {
        None
    }
}

fn is_bool_literal(expr: &Expr, value: bool) -> bool {
    matches!(strip_parens(expr), Expr::Lit(Lit::Bool(bool_lit)) if bool_lit.value == value)
}

// ============================================================
// Helpers
// ============================================================

/// `Object.<prop>`, with `Object` the global. Without a mark, `Object` is
/// matched by name.
fn is_object_member(expr: &Expr, prop: &str, unresolved_mark: Option<Mark>) -> bool {
    matches!(expr, Expr::Member(m)
        if matches!(m.obj.as_ref(), Expr::Ident(obj)
            if is_unresolved_or_unguarded_ident(obj, "Object", unresolved_mark))
            && matches!(&m.prop, MemberProp::Ident(name) if name.sym == prop))
}

fn extract_prop_name(prop: &MemberProp) -> Option<PropName> {
    match prop {
        MemberProp::Ident(name) => {
            Some(PropName::Ident(IdentName::new(name.sym.clone(), DUMMY_SP)))
        }
        MemberProp::Computed(c) => {
            match strip_parens(&c.expr) {
                Expr::Lit(Lit::Str(s)) => Some(PropName::Str(swc_core::ecma::ast::Str {
                    span: DUMMY_SP,
                    value: s.value.clone(),
                    raw: None,
                })),
                Expr::Lit(Lit::Num(number)) => Some(PropName::Num(number.clone())),
                Expr::Lit(Lit::BigInt(bigint)) => Some(PropName::BigInt(bigint.clone())),
                // A dynamic key is evaluated at the prototype assignment's
                // original position. Moving it into the class body can read an
                // uninitialized binding or reorder an effectful expression.
                _ => None,
            }
        }
        _ => None,
    }
}

/// Check if a function body references `this`.
fn has_this_reference(func: &Function) -> bool {
    struct ThisFinder {
        found: bool,
    }
    impl Visit for ThisFinder {
        fn visit_this_expr(&mut self, _: &swc_core::ecma::ast::ThisExpr) {
            self.found = true;
        }
        // Don't descend into nested functions/arrows (they have their own `this`)
        fn visit_function(&mut self, _: &Function) {}
        fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}
    }

    let mut finder = ThisFinder { found: false };
    // Visit the body directly, not the Function node, because we override
    // visit_function to skip nested functions.
    if let Some(body) = &func.body {
        body.visit_with(&mut finder);
    }
    finder.found
}

fn is_empty_body(func: &Function) -> bool {
    match &func.body {
        None => true,
        Some(body) => body.stmts.is_empty(),
    }
}

fn build_constructor_from_fn(
    func: &Function,
    super_class_binding: Option<&BindingKey>,
) -> Constructor {
    let mut body = func.body.clone().unwrap_or(FunctionBody {
        span: DUMMY_SP,
        stmts: vec![],
    });

    // Rewrite `Parent.call(this, ...)` → `super(...)` if inherited
    if let Some(parent_binding) = super_class_binding {
        body.visit_mut_with(&mut ParentCallRewriter { parent_binding });
    }

    let params: Vec<ParamOrTsParamProp> = func
        .params
        .iter()
        .map(|p| {
            ParamOrTsParamProp::Param(Param {
                span: DUMMY_SP,
                decorators: vec![],
                pat: p.pat.clone(),
            })
        })
        .collect();

    Constructor {
        span: DUMMY_SP,
        ctxt: Default::default(),
        key: PropName::Ident(IdentName::new("constructor".into(), DUMMY_SP)),
        params,
        body: Some(body),
        accessibility: None,
        is_optional: false,
    }
}

/// Whether a derived constructor rebuilt from `Parent.call(this, ...)` runs
/// its one `super(...)` before anything can see `this` or leave the
/// constructor.
///
/// An ES5 constructor may touch `this` before it calls the parent
/// (`this.init(); Parent.call(this)`, or an `instanceof` guard), may call the
/// parent only on some paths, or may return before it. In a derived class each
/// of these throws: `this` is uninitialized until `super()` returns, a second
/// `super()` throws, and a constructor that ends without `super()` throws. So
/// the constructor is accepted only when its single `super(...)` is a
/// top-level expression statement whose arguments do not read `this`, and
/// every statement before it neither reads `this` (arrows included) nor
/// returns.
///
/// A Babel class-call-check guard for this constructor
/// (`_classCallCheck(this, C)` through a `guards` helper, or its inlined
/// `if (!(this instanceof C)) throw new TypeError("Cannot call a class as a
/// function")` form) is the exception: UnClassCallCheck2 recognizes it with
/// the same matcher and strips it once the constructor is class syntax, so it
/// never runs before `super()`.
fn derived_constructor_calls_super_first(
    body: &FunctionBody,
    ctor: &BindingKey,
    guards: &HashSet<BindingKey>,
) -> bool {
    #[derive(Default)]
    struct Scan {
        this_seen: bool,
        return_seen: bool,
        super_calls: usize,
        arrow_depth: usize,
    }
    impl Visit for Scan {
        fn visit_this_expr(&mut self, _: &swc_core::ecma::ast::ThisExpr) {
            self.this_seen = true;
        }
        fn visit_return_stmt(&mut self, ret: &swc_core::ecma::ast::ReturnStmt) {
            if self.arrow_depth == 0 {
                self.return_seen = true;
            }
            ret.visit_children_with(self);
        }
        fn visit_call_expr(&mut self, call: &CallExpr) {
            if matches!(call.callee, Callee::Super(..)) {
                self.super_calls += 1;
            }
            call.visit_children_with(self);
        }
        fn visit_arrow_expr(&mut self, arrow: &ArrowExpr) {
            self.arrow_depth += 1;
            arrow.visit_children_with(self);
            self.arrow_depth -= 1;
        }
        fn visit_function(&mut self, _: &Function) {}
        // A nested class's own `super()`; its heritage and keys stay visible.
        fn visit_constructor(&mut self, _: &Constructor) {}
    }

    let mut whole = Scan::default();
    body.visit_with(&mut whole);
    if whole.super_calls != 1 {
        return false;
    }
    for stmt in &body.stmts {
        if let Stmt::Expr(ExprStmt { expr, .. }) = stmt {
            if let Expr::Call(call) = strip_parens(expr) {
                if matches!(call.callee, Callee::Super(..)) {
                    let mut args = Scan::default();
                    call.args.visit_with(&mut args);
                    return !args.this_seen;
                }
            }
        }
        let guard_target = class_call_check_target(stmt, |id| guards.contains(&binding_key(id)));
        if guard_target.is_some_and(|target| binding_key(target) == *ctor) {
            continue;
        }
        let mut before = Scan::default();
        stmt.visit_with(&mut before);
        if before.this_seen || before.return_seen || before.super_calls != 0 {
            return false;
        }
    }
    false
}

/// A class method has no name binding of its own, so converting a named
/// function expression drops its inner binding. That is only safe when the
/// body never reads the name: `Foo.prototype.m = function q() { ... q ... }`
/// (a hand-written self-reference, e.g. `asPromise(q, this, ...)`) must stay
/// on the prototype or `q` becomes a free identifier.
fn fn_expr_references_own_name(fn_expr: &FnExpr) -> bool {
    let Some(ident) = &fn_expr.ident else {
        return false;
    };
    struct OwnNameFinder<'a> {
        binding: &'a BindingKey,
        found: bool,
    }
    impl Visit for OwnNameFinder<'_> {
        fn visit_ident(&mut self, id: &Ident) {
            if binding_key(id) == *self.binding {
                self.found = true;
            }
        }
    }
    let mut finder = OwnNameFinder {
        binding: &binding_key(ident),
        found: false,
    };
    fn_expr.function.visit_with(&mut finder);
    finder.found
}

fn build_class_method_from_fn(key: PropName, fn_expr: &FnExpr, is_static: bool) -> ClassMethod {
    build_class_method_from_function(key, &fn_expr.function, is_static)
}

fn build_class_method_from_function(
    key: PropName,
    function: &Function,
    is_static: bool,
) -> ClassMethod {
    ClassMethod {
        span: DUMMY_SP,
        key,
        function: Box::new(function.clone()),
        kind: MethodKind::Method,
        is_static,
        accessibility: None,
        is_abstract: false,
        is_optional: false,
        is_override: false,
    }
}

/// Rewrites `ParentName.call(this, args...)` → `super(args...)`.
struct ParentCallRewriter<'a> {
    parent_binding: &'a BindingKey,
}

impl VisitMut for ParentCallRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);

        let Expr::Call(call) = expr else { return };
        let Callee::Expr(callee) = &call.callee else {
            return;
        };
        let Expr::Member(member) = callee.as_ref() else {
            return;
        };

        // Check: Parent.call
        let Expr::Ident(obj_id) = member.obj.as_ref() else {
            return;
        };
        if binding_key(obj_id) != *self.parent_binding {
            return;
        }
        let MemberProp::Ident(prop) = &member.prop else {
            return;
        };

        match prop.sym.as_ref() {
            "call" => {
                if call.args.is_empty() {
                    return;
                }
                if !matches!(call.args[0].expr.as_ref(), Expr::This(..)) {
                    return;
                }
                let super_args: Vec<ExprOrSpread> = call.args[1..].to_vec();
                let original_span = call.span;
                *expr = Expr::Call(CallExpr {
                    span: if original_span.lo.0 != 0 {
                        original_span
                    } else {
                        DUMMY_SP
                    },
                    ctxt: Default::default(),
                    callee: Callee::Super(swc_core::ecma::ast::Super { span: DUMMY_SP }),
                    args: super_args,
                    type_args: None,
                });
            }
            "apply" => {
                if call.args.len() != 2 {
                    return;
                }
                if !matches!(call.args[0].expr.as_ref(), Expr::This(..)) {
                    return;
                }
                if !matches!(call.args[1].expr.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "arguments")
                {
                    return;
                }
                let spread_arg = ExprOrSpread {
                    spread: Some(DUMMY_SP),
                    expr: call.args[1].expr.clone(),
                };
                let original_span = call.span;
                *expr = Expr::Call(CallExpr {
                    span: if original_span.lo.0 != 0 {
                        original_span
                    } else {
                        DUMMY_SP
                    },
                    ctxt: Default::default(),
                    callee: Callee::Super(swc_core::ecma::ast::Super { span: DUMMY_SP }),
                    args: vec![spread_arg],
                    type_args: None,
                });
            }
            _ => {}
        }
    }

    // Don't descend into nested functions/arrows
    fn visit_mut_function(&mut self, _: &mut Function) {}
    fn visit_mut_arrow_expr(&mut self, _: &mut swc_core::ecma::ast::ArrowExpr) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_class_decl_returns_none_for_non_function_statement() {
        let candidate = ClassCandidate {
            fn_decl_idx: 0,
            constructor_kind: ConstructorKind::FunctionDeclaration,
            binding: ("Foo".into(), Default::default()),
            super_class: None,
            super_class_binding: None,
            consumed_indices: HashSet::default(),
            pre_ref_indices: Vec::new(),
            class_name_value: None,
            members: Vec::new(),
        };
        let stmt = Stmt::Empty(swc_core::ecma::ast::EmptyStmt { span: DUMMY_SP });

        assert!(build_class_decl(&candidate, &stmt, &HashSet::default()).is_none());
    }
}
