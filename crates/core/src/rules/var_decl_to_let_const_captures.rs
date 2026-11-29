//! Same-scope capture safety without recognizing invocation syntax.
//!
//! A function value reference may execute or escape. Follow references between
//! named declarations and check their captured vars at the earliest exposure.
//! Closures and classes with eager work are exposed at creation. Simple class
//! declarations defer captures until a value reference. Declaration order
//! is proved only within a containing statement-list block, not across branches.
//! Existing block-escape and loop-capture guards still apply. Export entry from
//! another module is deliberately left to the rule's existing level policy.
//!
//! Details:
//!
//! - Any reference to a local function declaration counts as possible
//!   execution or escape, whatever the syntax (`f()`, `f.call(...)`,
//!   `f.apply(...)`, a callback argument, an alias). Resolver binding IDs link
//!   references between declarations of one function/module scope. Captures
//!   include nested closures, parameter defaults, computed keys, and class
//!   members. Aliases through properties and individual APIs are not modeled.
//! - A named class declaration defers its captures until a local value
//!   reference only when creation cannot run them: no superclass, computed
//!   keys, decorators, static fields, or static blocks. Constructors,
//!   ordinary/private methods (static included), and non-computed instance
//!   fields are deferred. A static block or initializer can call
//!   `this.method()` without naming the class, so those shapes stay exposed at
//!   creation. A reference before the class completes cannot run its captures
//!   (the class TDZ prevents it), so the ordered scan queues such references,
//!   transitive ones from hoisted functions or classes included, and expands
//!   the summary when the declaration completes. A declarator that binds a
//!   name declared once to such a class (`var C = class { ... }`) defers the
//!   same way: before it runs, the name holds no class.
//! - A captured `var` becomes lexical only when its declaration completes
//!   before the exposure in a containing statement-list block, nested plain
//!   blocks included. Initialization is not inferred across branches,
//!   `switch` cases, or loop headers. A plain function/arrow initializer may
//!   reference its own binding, since creating it runs nothing; calls and
//!   class initializers get no such exception.
//! - Each declaration summary expands once, at its earliest local exposure;
//!   no transitive capture set is built per function. Analysis is bounded per
//!   scope with one capture traversal for named functions/classes and
//!   anonymous function-like values, but enclosing scopes still inspect
//!   nested bodies, so this is not globally linear in nesting depth.
//! - ESM export specifiers (`export { f }`, aliases and default names
//!   included) link bindings without evaluating them and add no exposure.
//!   `export default f`, where `f` is a parenthesized or bare identifier bound
//!   to a local function declaration or simple class declaration, reads the
//!   value but runs no body, so it adds no capture exposure either; the read
//!   and any class TDZ error stay in the output. Calls, object/array literals,
//!   sequences, aliases, anonymous functions/classes, property stores, and
//!   getter closures still expose captures. Named function declarations keep
//!   the declaration-position guard whether or not they are exported.
//! - No cross-module entry roots are added for exported functions or classes;
//!   `minimal` keeps exported `var`s. Entry through an ESM cycle before module
//!   execution needs a cross-module policy that same-scope analysis cannot
//!   provide.

use super::decl_utils::BindingId;
use super::var_decl_to_let_const::collect_binding_ids_from_pat;
use crate::collections::{HashMap, HashSet};
use crate::utils::paren::strip_parens;
use swc_core::ecma::ast::*;
use swc_core::ecma::visit::{Visit, VisitWith};

#[derive(Default)]
struct Uses {
    vars: HashSet<BindingId>,
    deferred: HashSet<BindingId>,
}

struct References<'a> {
    vars: &'a HashSet<BindingId>,
    deferred: &'a HashMap<BindingId, usize>,
    uses: Uses,
    deferred_depth: usize,
}

impl Visit for References<'_> {
    fn visit_ident(&mut self, id: &Ident) {
        let id = id.to_id();
        if self.deferred.contains_key(&id) {
            self.uses.deferred.insert(id.clone());
        }
        if self.deferred_depth > 0 && self.vars.contains(&id) {
            self.uses.vars.insert(id);
        }
    }

    fn visit_function(&mut self, node: &Function) {
        self.deferred_depth += 1;
        node.visit_children_with(self);
        self.deferred_depth -= 1;
    }

    fn visit_arrow_expr(&mut self, node: &ArrowExpr) {
        self.deferred_depth += 1;
        node.visit_children_with(self);
        self.deferred_depth -= 1;
    }

    fn visit_class(&mut self, node: &Class) {
        // Include eager computed keys/static work as well as deferred members.
        self.deferred_depth += 1;
        node.visit_children_with(self);
        self.deferred_depth -= 1;
    }
}

// Only declarations whose creation cannot invoke their bodies qualify. Keep
// expressions, inheritance, computed keys, decorators and static initialization
// on the conservative path; `this.method()` in a static block need not mention
// the class binding at all.
fn is_deferred_class(class: &Class) -> bool {
    let undecorated = |function: &Function| {
        function.decorators.is_empty()
            && function
                .params
                .iter()
                .all(|param| param.decorators.is_empty())
    };
    class.super_class.is_none()
        && class.decorators.is_empty()
        && class.body.iter().all(|member| match member {
            ClassMember::Constructor(ctor) => {
                !matches!(ctor.key, PropName::Computed(_))
                    && ctor.params.iter().all(|param| {
                        matches!(param, ParamOrTsParamProp::Param(param) if param.decorators.is_empty())
                    })
            }
            ClassMember::Method(method) => {
                !matches!(method.key, PropName::Computed(_)) && undecorated(&method.function)
            }
            ClassMember::PrivateMethod(method) => undecorated(&method.function),
            ClassMember::ClassProp(prop) => {
                !prop.is_static
                    && !matches!(prop.key, PropName::Computed(_))
                    && prop.decorators.is_empty()
            }
            ClassMember::PrivateProp(prop) => !prop.is_static && prop.decorators.is_empty(),
            ClassMember::Empty(_) => true,
            _ => false,
        })
}

/// The class expression a declarator binds to a plain identifier, when its
/// creation cannot run its members.
fn deferred_class_initializer(decl: &VarDeclarator) -> Option<(&Ident, &Class)> {
    let Pat::Ident(name) = &decl.name else {
        return None;
    };
    let Expr::Class(class) = strip_parens(decl.init.as_deref()?) else {
        return None;
    };
    is_deferred_class(&class.class).then_some((&name.id, &*class.class))
}

#[derive(Default)]
struct DeferredDeclarations {
    map: HashMap<BindingId, usize>,
    /// How many declarations (functions, classes, declarators) bind each name.
    declared: HashMap<BindingId, usize>,
    class_initializers: Vec<Ident>,
}

impl DeferredDeclarations {
    fn insert(&mut self, id: &Ident) {
        let index = self.map.len();
        self.map.entry(id.to_id()).or_insert(index);
    }

    fn count(&mut self, id: BindingId) {
        *self.declared.entry(id).or_default() += 1;
    }

    /// A declarator `x = class { ... }` defers like a class declaration: the
    /// value does not exist before the declarator runs, so no reference can
    /// run its members earlier. Only a name declared once qualifies, so its
    /// summary is this class alone.
    fn finish(mut self) -> HashMap<BindingId, usize> {
        for id in std::mem::take(&mut self.class_initializers) {
            if self.declared.get(&id.to_id()) == Some(&1) {
                self.insert(&id);
            }
        }
        self.map
    }
}

impl Visit for DeferredDeclarations {
    fn visit_fn_decl(&mut self, node: &FnDecl) {
        self.count(node.ident.to_id());
        self.insert(&node.ident);
    }

    fn visit_class_decl(&mut self, node: &ClassDecl) {
        self.count(node.ident.to_id());
        if is_deferred_class(&node.class) {
            self.insert(&node.ident);
        }
    }

    fn visit_var_declarator(&mut self, node: &VarDeclarator) {
        let mut ids = HashSet::default();
        collect_binding_ids_from_pat(&node.name, &mut ids);
        for id in ids {
            self.count(id);
        }
        if let Some((id, _)) = deferred_class_initializer(node) {
            self.class_initializers.push(id.clone());
        }
        node.visit_children_with(self);
    }

    fn visit_export_default_decl(&mut self, node: &ExportDefaultDecl) {
        match &node.decl {
            DefaultDecl::Fn(function) => {
                if let Some(id) = &function.ident {
                    self.count(id.to_id());
                    self.insert(id);
                }
            }
            DefaultDecl::Class(class) => {
                if let Some(id) = &class.ident {
                    self.count(id.to_id());
                    if is_deferred_class(&class.class) {
                        self.insert(id);
                    }
                }
            }
            _ => {}
        }
    }

    fn visit_function(&mut self, _: &Function) {}
    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
    fn visit_class(&mut self, _: &Class) {}
}

pub(super) fn module(items: &[ModuleItem], vars: &HashSet<BindingId>) -> HashSet<BindingId> {
    let mut deferred = DeferredDeclarations::default();
    items.visit_with(&mut deferred);
    let deferred = deferred.finish();
    let mut analysis = Analysis::new(vars, &deferred);
    for item in items {
        analysis.direct_stmt = true;
        item.visit_with(&mut analysis);
    }
    analysis.finish()
}

pub(super) fn stmts(stmts: &[Stmt], vars: &HashSet<BindingId>) -> HashSet<BindingId> {
    let mut deferred = DeferredDeclarations::default();
    stmts.visit_with(&mut deferred);
    let deferred = deferred.finish();
    let mut analysis = Analysis::new(vars, &deferred);
    analysis.statements(stmts);
    analysis.finish()
}

enum Root {
    Exposure(Uses),
    ClassInitialized(usize),
}

struct Analysis<'a> {
    vars: &'a HashSet<BindingId>,
    deferred: &'a HashMap<BindingId, usize>,
    summaries: Vec<Uses>,
    roots: Vec<(usize, Root)>,
    class_initialization: Vec<usize>,
    // A declaration completes at a point inside one statement-list block.
    declarations: HashMap<BindingId, (usize, usize)>,
    block_ends: Vec<usize>,
    block: usize,
    point: usize,
    direct_stmt: bool,
}

impl<'a> Analysis<'a> {
    fn new(vars: &'a HashSet<BindingId>, deferred: &'a HashMap<BindingId, usize>) -> Self {
        Self {
            vars,
            deferred,
            summaries: (0..deferred.len()).map(|_| Uses::default()).collect(),
            roots: Vec::new(),
            class_initialization: vec![0; deferred.len()],
            declarations: HashMap::default(),
            block_ends: vec![usize::MAX],
            block: 0,
            point: 0,
            direct_stmt: false,
        }
    }

    fn references<N: VisitWith<References<'a>>>(&self, node: &N) -> Uses {
        let mut collector = References {
            vars: self.vars,
            deferred: self.deferred,
            uses: Uses::default(),
            deferred_depth: 0,
        };
        node.visit_with(&mut collector);
        collector.uses
    }

    fn expose(&mut self, uses: Uses) {
        self.point += 1;
        if !uses.vars.is_empty() || !uses.deferred.is_empty() {
            self.roots.push((self.point, Root::Exposure(uses)));
        }
    }

    fn function(&mut self, id: &Ident, function: &Function) {
        let uses = self.references(function);
        // Retain the existing policy for captures in an earlier declaration,
        // including an exported declaration; do not invent module-entry roots.
        self.expose(Uses {
            vars: uses.vars.clone(),
            deferred: HashSet::default(),
        });
        let summary = &mut self.summaries[self.deferred[&id.to_id()]];
        // Duplicate declarations share an identity. Keep every possible body.
        summary.vars.extend(uses.vars);
        summary.deferred.extend(uses.deferred);
    }

    fn class_declaration(&mut self, id: &Ident, class: &Class) {
        if let Some(&index) = self.deferred.get(&id.to_id()) {
            self.summaries[index] = self.references(class);
            self.point += 1;
            self.class_initialization[index] = self.point;
            self.roots.push((self.point, Root::ClassInitialized(index)));
        } else {
            self.expose(self.references(class));
        }
    }

    fn statements(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.direct_stmt = true;
            stmt.visit_with(self);
        }
    }

    fn declaration(&mut self, node: &VarDecl, direct: bool) {
        for decl in &node.decls {
            let class_initializer = deferred_class_initializer(decl)
                .filter(|(id, _)| self.deferred.contains_key(&id.to_id()));
            if let Some((id, class)) = class_initializer {
                // The binding itself is not a reference: visiting the name
                // would expose the class's members at its own declaration.
                self.class_declaration(id, class);
            } else if let Some(init) = &decl.init {
                let mut uses = self.references(&**init);
                // A plain callable cannot execute before its own binding is
                // initialized. This exception does not apply to calls/classes.
                if matches!(strip_parens(init), Expr::Fn(_) | Expr::Arrow(_)) {
                    if let Pat::Ident(id) = &decl.name {
                        uses.vars.remove(&id.id.to_id());
                    }
                }
                self.expose(uses);
            }
            if class_initializer.is_none() {
                decl.name.visit_with(self);
            }
            self.point += 1;
            if direct && node.kind == VarDeclKind::Var {
                let mut ids = HashSet::default();
                collect_binding_ids_from_pat(&decl.name, &mut ids);
                for id in ids {
                    self.declarations.insert(id, (self.point, self.block));
                }
            }
        }
    }

    fn finish(self) -> HashSet<BindingId> {
        let mut must_stay = HashSet::default();
        let mut visited = vec![false; self.summaries.len()];
        let mut referenced = vec![false; self.summaries.len()];
        let mut pending = Vec::new();
        let mut mark =
            |vars: &HashSet<BindingId>, point| {
                for id in vars {
                    if self.declarations.get(id).is_none_or(|&(decl, block)| {
                        point <= decl || point >= self.block_ends[block]
                    }) {
                        must_stay.insert(id.clone());
                    }
                }
            };
        // Roots are emitted in traversal order. A simple class's own TDZ prevents
        // its captures from running before initialization. Queue early references
        // for its initialization event, then expand each summary/edge just once.
        // No priority queue or per-declaration transitive capture set is needed.
        for (point, root) in self.roots {
            match root {
                Root::Exposure(uses) => {
                    mark(&uses.vars, point);
                    pending.extend(uses.deferred.iter().map(|id| self.deferred[id]));
                }
                Root::ClassInitialized(index) if referenced[index] => pending.push(index),
                Root::ClassInitialized(_) => {}
            }
            while let Some(index) = pending.pop() {
                referenced[index] = true;
                if point < self.class_initialization[index] {
                    continue;
                }
                if std::mem::replace(&mut visited[index], true) {
                    continue;
                }
                let summary = &self.summaries[index];
                mark(&summary.vars, point);
                pending.extend(summary.deferred.iter().map(|id| self.deferred[id]));
            }
        }
        must_stay
    }
}

impl Visit for Analysis<'_> {
    fn visit_stmt(&mut self, node: &Stmt) {
        let direct = std::mem::take(&mut self.direct_stmt);
        if let Stmt::Decl(Decl::Var(var)) = node {
            self.declaration(var, direct);
        } else {
            node.visit_children_with(self);
        }
    }

    fn visit_block_stmt(&mut self, node: &BlockStmt) {
        let parent = self.block;
        self.block = self.block_ends.len();
        self.block_ends.push(usize::MAX);
        self.statements(&node.stmts);
        self.point += 1;
        self.block_ends[self.block] = self.point;
        self.block = parent;
    }

    fn visit_var_decl(&mut self, node: &VarDecl) {
        // For-head declarations have no statement-list completion proof.
        self.declaration(node, false);
    }

    fn visit_export_decl(&mut self, node: &ExportDecl) {
        if let Decl::Var(var) = &node.decl {
            self.declaration(var, true);
        } else {
            node.visit_children_with(self);
        }
    }

    fn visit_fn_decl(&mut self, node: &FnDecl) {
        self.function(&node.ident, &node.function);
    }

    fn visit_named_export(&mut self, _: &NamedExport) {
        // Linking a name does not evaluate its value. Cross-module entry is
        // governed by the existing export policy, not this local exposure graph.
    }

    fn visit_export_default_expr(&mut self, node: &ExportDefaultExpr) {
        // A bare local declaration value is read and exported, not invoked.
        // Keep the emitted value read (including a class's own TDZ); only skip
        // capture exposure. Cross-module entry follows the existing policy.
        if let Expr::Ident(id) = strip_parens(&node.expr) {
            if self.deferred.contains_key(&id.to_id()) {
                return;
            }
        }
        node.visit_children_with(self);
    }

    fn visit_class_decl(&mut self, node: &ClassDecl) {
        self.class_declaration(&node.ident, &node.class);
    }

    fn visit_export_default_decl(&mut self, node: &ExportDefaultDecl) {
        match &node.decl {
            DefaultDecl::Fn(function) => {
                if let Some(id) = &function.ident {
                    self.function(id, &function.function);
                    return;
                }
            }
            DefaultDecl::Class(class) => {
                if let Some(id) = &class.ident {
                    self.class_declaration(id, &class.class);
                    return;
                }
            }
            _ => {}
        }
        node.visit_children_with(self);
    }

    fn visit_expr(&mut self, node: &Expr) {
        self.expose(self.references(node));
    }

    fn visit_function(&mut self, node: &Function) {
        self.expose(self.references(node));
    }

    fn visit_class(&mut self, node: &Class) {
        self.expose(self.references(node));
    }

    fn visit_ident(&mut self, id: &Ident) {
        if self.deferred.contains_key(&id.to_id()) {
            let mut uses = Uses::default();
            uses.deferred.insert(id.to_id());
            self.expose(uses);
        }
    }
}
