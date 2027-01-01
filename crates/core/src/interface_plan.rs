//! The plan unpack builds at barrier 0, where every module has reached
//! `UnEsm` but none has run it, from the require edges of all modules.
//!
//! Requiring a CommonJS module returns its `exports` object, and a consumer
//! may write to it. An ES module has no such object: its namespace is not
//! extensible and its properties cannot be assigned from outside. So a
//! provider that a consumer in the input writes to stays CommonJS, and
//! `UnEsm` reads that decision here instead of guessing alone.
//!
//! A provider counts as written when an edge to it has a write in its uses
//! ([`RequireUses::writes`]): a member assignment, update, or `delete`, the
//! target of an `Object` method that writes, or the argument of a function
//! of the consumer's module that writes that parameter. A value passed to a
//! callee in another module or to an unknown one does not count; a provider
//! recovered as a namespace that meets one gets the `commonjs_exports_escape`
//! warning after the fact barrier instead.
//!
//! One written provider may still become ESM: one whose only export is a
//! single top-level `module.exports = v` ([`exports_only_whole_value`]) that
//! `UnEsm` turns into `export default v` (not a `v` rooted at a `require`,
//! not an esbuild namespace `UnEsm` lowers to named exports), when every
//! write lands on `v` itself. Its ES form is `export default v`.
//! A consumer that becomes ESM writes through its default import, which
//! holds `v`; one that stays CommonJS reads `require(p).default` after the
//! fact barrier (`run_kept_require_default_reads`), which is `v` too. A
//! write counts as landing on `v` when the consumer is CommonJS in the
//! input (an ES module or webpack harmony consumer writes through a
//! namespace import), reads the value without an interop helper or an
//! `__esModule` test, and names neither `default` nor `__esModule`
//! ([`RequireUses::interop_key_write`]). The decision reads only what both
//! sides show before `UnEsm`, never the format a consumer ends up in. Such a
//! provider still counts as written: it keeps no proven helpers, and if
//! `UnEsm` leaves it CommonJS for another reason, the late ESM recovery
//! keeps it so (`keep_commonjs` in the rule pipeline options): a module only
//! that recovery converts misses the provider repairs on its own imports.
//!
//! A provider whose required value webpack's `require.t(x, 2)` copies into
//! a namespace object ([`RequireUses::namespace_copy`]) stays CommonJS too,
//! without counting as written: that object holds `default`, the `exports`
//! object, and so does the namespace of a CommonJS module, while one
//! converted to named exports has none.
//!
//! A provider whose required value was never a writable CommonJS `exports`
//! object is left alone: a webpack harmony module (its exports are getters
//! `require.d` defined), and a module the input already wrote as ESM.
//!
//! The plan also lists, for each consumer, the sources that name a module
//! whose required value is the `v` of its one `module.exports = v`, written
//! or not ([`InterfacePlan::whole_value_sources`]). `require(source)`
//! returns `v`, the module's default export when `UnEsm` converts it and its
//! `module.exports` when it does not, so `UnEsm` reads `require(source).name`
//! through the default import instead of importing `name`, which such a
//! module never exports. That fact ([`required_whole_value`]) is wider than
//! the one for writes: the provider may read its own `module.exports`, mark
//! the `exports` object the assignment orphans `__esModule`, and call a
//! direct eval, none of which moves a name of `v` out of the default. A
//! module `UnEsm` keeps CommonJS for a whole-value assignment it cannot
//! convert ([`crate::rules::keeps_whole_value_commonjs`], the same function
//! both read) is listed too, with no names: `require(source)` returns its
//! `module.exports`, which the default import holds, names included.
//!
//! The plan also carries the interop helpers each provider exports
//! ([`ProviderHelpers`]), so that `UnEsm` proves a helper a consumer reaches
//! through `require("./m.js")` as it proves one reached through
//! `require("tslib")`, but per proven export instead of by name. A written
//! provider's helpers are dropped: a consumer may have replaced one.
//!
//! A CommonJS passthrough, a module whose whole body is
//! `module.exports = require("x")` ([`passthrough_source`]), returns from
//! `require` what requiring `x` returns: the same object. So a write through
//! a passthrough is a write on the module at the end of its chain, and
//! counts there as a direct write does; so is a write through a module that
//! may return one of several required values ([`exports_from_requires`]), on
//! each of them. And the plan names, for each
//! consumer, the module at the end of every passthrough chain it requires
//! ([`InterfacePlan::passthrough_sources`]); `UnEsm` reads that module
//! instead: its run rewrites the consumer's `require("./pass")` to `require`
//! of that module first ([`rewrite_passthrough_requires`]). The answers
//! above for a source that names a passthrough are the answers for that
//! module, under the rewritten specifier. The passthrough itself stays
//! CommonJS.

use swc_core::atoms::Atom;
use swc_core::common::Mark;
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, BinaryOp, CallExpr, Callee, Decl, Expr, ExprOrSpread,
    Ident, Lit, MemberExpr, MemberProp, Module, ModuleItem, NewExpr, Pat, SimpleAssignTarget, Stmt,
    Str, UnaryExpr, UnaryOp, UpdateExpr,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::collections::{HashMap, HashSet};
use crate::facts::{canonical_module_key, resolve_module_key};
use crate::facts::{
    collect_marks_es_module, commonjs_value_assignments, required_value_assignments,
    ModuleExportsAssignments,
};
use crate::module_path::relative_import_specifier;
use crate::provider_helpers::ProviderHelpers;
use crate::require_edges::{
    require_call_source, CalleeExport, Interop, RequireEdge, RequireEdges, RequireUses,
};
use crate::rules::expr_utils::is_unresolved_ident;
use crate::rules::transpiler_helper_utils::TranspilerHelperKind;
use crate::rules::un_esmodule_flag::is_esmodule_expr;
use crate::utils::matchers::{global_member_of, MemberForm};
use crate::utils::paren::strip_parens;

/// One module's input to the plan.
pub(crate) struct PlanModule<'a> {
    pub(crate) filename: &'a str,
    pub(crate) edges: &'a RequireEdges,
    /// Requiring the module returned its CommonJS `exports` object: the
    /// module has no import or export declaration and is not a webpack
    /// harmony module.
    pub(crate) exports_object_writable: bool,
    /// The interop helpers the module exports, read before `UnEsm`.
    pub(crate) helpers: Option<&'a ProviderHelpers>,
    /// The module's only export is one top-level `module.exports = v`
    /// ([`exports_only_whole_value`]).
    pub(crate) exports_whole_value: bool,
    /// Requiring the module returns the `v` of its one top-level
    /// `module.exports = v`, its default export, with the names the module
    /// adds to `v` ([`required_whole_value`]). Also `Some` with no names for
    /// a module `UnEsm` keeps CommonJS for a whole-value assignment it
    /// cannot convert ([`crate::rules::keeps_whole_value_commonjs`]):
    /// requiring it returns its `module.exports`, its default import.
    pub(crate) required_whole_value: Option<Vec<Atom>>,
    /// That `v` is `{}`, and the module does nothing else
    /// ([`exports_empty_object`]).
    pub(crate) exports_empty_object: bool,
    /// The module is a CommonJS passthrough of this source
    /// ([`passthrough_source`]).
    pub(crate) passthrough: Option<Atom>,
    /// The sources whose required value may become the module's
    /// `module.exports` ([`exports_from_requires`]).
    pub(crate) exports_from_requires: Vec<Atom>,
    /// `UnEsm` keeps the module CommonJS for a whole-value `module.exports`
    /// assignment it cannot convert ([`crate::rules::keeps_whole_value_commonjs`],
    /// read on the AST `UnEsm` will see). The plan holds every later `UnEsm`
    /// run to that ([`InterfacePlan::keeps_commonjs`]).
    pub(crate) keeps_whole_value_commonjs: bool,
    /// The module never names `__esModule`
    /// ([`crate::facts::collect_never_names_es_module`]), read on the input.
    pub(crate) never_names_es_module: bool,
}

/// The sources `s` of the `require("s")` calls whose value may become the
/// module's `module.exports`, read on the AST `UnEsm` will see: the right
/// side of any `module.exports = …` with `module` free, or a branch of a
/// conditional, a logical operator, or the last element of a sequence
/// there. A passthrough's source is one; so is each source of
/// `module.exports = c ? require("a") : require("b")` or of an
/// `if`/`else` that assigns either.
pub(crate) fn exports_from_requires(module: &Module, unresolved_mark: Mark) -> Vec<Atom> {
    struct Assignments {
        unresolved_mark: Mark,
        sources: Vec<Atom>,
    }
    impl Assignments {
        fn add(&mut self, expr: &Expr) {
            match strip_parens(expr) {
                Expr::Call(call) => {
                    if let Some(source) = require_call_source(call, self.unresolved_mark) {
                        if !self.sources.contains(&source) {
                            self.sources.push(source);
                        }
                    }
                }
                Expr::Cond(cond) => {
                    self.add(&cond.cons);
                    self.add(&cond.alt);
                }
                Expr::Bin(bin)
                    if matches!(
                        bin.op,
                        BinaryOp::LogicalOr | BinaryOp::LogicalAnd | BinaryOp::NullishCoalescing
                    ) =>
                {
                    self.add(&bin.left);
                    self.add(&bin.right);
                }
                Expr::Seq(seq) => {
                    if let Some(last) = seq.exprs.last() {
                        self.add(last);
                    }
                }
                Expr::Assign(assign) if assign.op == AssignOp::Assign => self.add(&assign.right),
                _ => {}
            }
        }
    }
    impl Visit for Assignments {
        fn visit_assign_expr(&mut self, assign: &AssignExpr) {
            if assign.op == AssignOp::Assign
                && matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Member(target))
                    if matches!(strip_parens(&target.obj), Expr::Ident(object)
                        if is_unresolved_ident(object, "module", self.unresolved_mark))
                        && matches!(&target.prop, MemberProp::Ident(prop) if prop.sym == "exports"))
            {
                self.add(&assign.right);
            }
            assign.visit_children_with(self);
        }
    }
    let mut assignments = Assignments {
        unresolved_mark,
        sources: Vec::new(),
    };
    module.visit_with(&mut assignments);
    assignments.sources
}

/// The source `x` of a CommonJS passthrough: a module whose body, read on
/// the AST `UnEsm` will see, is directives and one statement
/// `module.exports = require("x")`, with `module` and `require` free. A
/// numeric module id (`require(17)`, a module outside the bundle) is no
/// source. Requiring such a module returns what requiring `x` returns.
///
/// The caller also checks that requiring the module returns its CommonJS
/// value: it is neither ESM nor a webpack harmony module.
pub(crate) fn passthrough_source(module: &Module, unresolved_mark: Mark) -> Option<Atom> {
    let mut statements = module.body.iter().skip_while(|item| {
        matches!(item, ModuleItem::Stmt(Stmt::Expr(statement))
            if matches!(statement.expr.as_ref(), Expr::Lit(Lit::Str(_))))
    });
    let (Some(ModuleItem::Stmt(Stmt::Expr(statement))), None) =
        (statements.next(), statements.next())
    else {
        return None;
    };
    let Expr::Assign(assign) = strip_parens(&statement.expr) else {
        return None;
    };
    let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assign.left else {
        return None;
    };
    if assign.op != AssignOp::Assign
        || !matches!(strip_parens(&target.obj), Expr::Ident(object)
            if is_unresolved_ident(object, "module", unresolved_mark))
        || !matches!(&target.prop, MemberProp::Ident(prop) if prop.sym == "exports")
    {
        return None;
    }
    let Expr::Call(call) = strip_parens(&assign.right) else {
        return None;
    };
    require_call_source(call, unresolved_mark)
}

/// Rewrites, in a consumer, every `require("s")` whose source `sources`
/// maps to another specifier, keeping the call and its span: the edge key
/// of the call stays the same. The rewritten specifier is no key of
/// `sources`, so running this again changes nothing. Returns whether a call
/// changed.
pub(crate) fn rewrite_passthrough_requires(
    module: &mut Module,
    unresolved_mark: Mark,
    sources: &HashMap<String, String>,
) -> bool {
    struct Rewriter<'a> {
        unresolved_mark: Mark,
        sources: &'a HashMap<String, String>,
        changed: bool,
    }
    impl VisitMut for Rewriter<'_> {
        fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
            call.visit_mut_children_with(self);
            let Some(source) = require_call_source(call, self.unresolved_mark) else {
                return;
            };
            let Some(target) = self.sources.get(source.as_ref()) else {
                return;
            };
            if let Expr::Lit(Lit::Str(literal)) = call.args[0].expr.as_mut() {
                *literal = Str {
                    span: literal.span,
                    value: target.as_str().into(),
                    raw: None,
                };
                self.changed = true;
            }
        }
    }
    if sources.is_empty() {
        return false;
    }
    let mut rewriter = Rewriter {
        unresolved_mark,
        sources,
        changed: false,
    };
    module.visit_mut_with(&mut rewriter);
    rewriter.changed
}

/// Where a chain of passthroughs ends.
#[derive(Debug, Clone)]
enum PassthroughEnd {
    /// A module of the input that is no passthrough, by canonical key.
    Module(String),
    /// A source outside the input: a bare package name or a `node:`
    /// builtin, as the last passthrough wrote it.
    External(Atom),
}

/// Follows the passthrough `start` (a canonical key in `passthroughs`) to
/// the first module that is no passthrough. `None` for a chain that meets
/// itself again (a cycle) and for a relative source that names no module of
/// the input.
fn passthrough_end(
    start: &str,
    passthroughs: &HashMap<String, (&str, Atom)>,
    keys: &HashSet<String>,
) -> Option<PassthroughEnd> {
    let mut seen: HashSet<&str> = HashSet::default();
    let mut current = passthroughs.get_key_value(start)?.0.as_str();
    loop {
        if !seen.insert(current) {
            return None;
        }
        let (filename, target) = passthroughs.get(current)?;
        match resolve_module_key(|key| keys.contains(key), Some(filename), target) {
            Some(next) => match passthroughs.get_key_value(&next) {
                Some((next, _)) => current = next.as_str(),
                None => return Some(PassthroughEnd::Module(next)),
            },
            None => {
                return (!target.starts_with('.') && !target.starts_with('/'))
                    .then(|| PassthroughEnd::External(target.clone()));
            }
        }
    }
}

/// Whether the module's only export is the value of one top-level
/// `module.exports = v`, read on the input before any rule: the statement
/// runs on every evaluation of the body and is the module's only
/// `module.exports` assignment ([`commonjs_value_assignments`]), nothing
/// else uses the free `module`, the free `exports` is never referenced (no
/// `exports.x` write, no `exports` passed to a function), and the module
/// does not mark itself `__esModule`. `UnEsm` turns such a module into
/// `export default v` alone.
///
/// A `v` rooted at a `require` call is not such a value: `require(s)`
/// itself, a member chain on it, or a call of an identifier whose first
/// argument is `require(s)` (`interopDefault(require(s))`). `UnEsm` turns
/// the passthrough into a re-export, or keeps it CommonJS, and a wrapped
/// call into an import of the required module. Phase 1a also rejects a
/// module `UnEsm` lowers to the names of an esbuild `__toCommonJS`
/// namespace (`lowers_to_commonjs_namespace`), which this AST read cannot
/// tell from another call.
pub(crate) fn exports_only_whole_value(module: &Module, unresolved_mark: Mark) -> bool {
    struct Surface {
        unresolved_mark: Mark,
        module_exports: usize,
        exports: usize,
        rooted_at_require: bool,
    }
    impl Visit for Surface {
        fn visit_assign_expr(&mut self, assign: &AssignExpr) {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assign.left {
                if matches!(strip_parens(&target.obj), Expr::Ident(object)
                    if is_unresolved_ident(object, "module", self.unresolved_mark))
                    && matches!(&target.prop, MemberProp::Ident(prop) if prop.sym == "exports")
                    && is_rooted_at_require(&assign.right, self.unresolved_mark)
                {
                    self.rooted_at_require = true;
                }
            }
            assign.visit_children_with(self);
        }

        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if matches!(strip_parens(&member.obj), Expr::Ident(object)
                if is_unresolved_ident(object, "module", self.unresolved_mark))
                && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "exports")
            {
                self.module_exports += 1;
            }
            member.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            if is_unresolved_ident(ident, "exports", self.unresolved_mark) {
                self.exports += 1;
            }
        }
    }
    if !commonjs_value_assignments(module, unresolved_mark)
        .is_some_and(ModuleExportsAssignments::once_at_top_level)
        || collect_marks_es_module(module, unresolved_mark)
    {
        return false;
    }
    let mut surface = Surface {
        unresolved_mark,
        module_exports: 0,
        exports: 0,
        rooted_at_require: false,
    };
    module.visit_with(&mut surface);
    surface.module_exports == 1 && surface.exports == 0 && !surface.rooted_at_require
}

/// Whether requiring the module returns the value `v` of its one top-level
/// `module.exports = v`, which `UnEsm` keeps as the module's default export
/// when it converts the module, so a consumer reads `require(p).name`
/// through the default import. Read on the input before any rule, like
/// [`exports_only_whole_value`], which it relaxes for the consumer's side
/// only: a provider that also reads its value is still kept CommonJS when a
/// consumer writes to it. Returns the names the module adds to `v`, which
/// `UnEsm` exports by name as well as on the default.
///
/// The module assigns `module.exports` once, at the top level, and uses the
/// free `module` only as `module.exports` and to read its other fields by
/// name (`module.id`); `v` is not rooted at
/// `module.exports`, and is rooted at a `require` call only through a member
/// chain on the call itself ([`is_member_chain_on_require`]). Every other
/// `module.exports` is read: a member read, a method call, or the bare
/// value, but never the target of an assignment, update, or `delete` and
/// never an argument of a call (`Object.defineProperty` may define a name
/// `UnEsm` exports by name). The writes allowed name a property of `v` in a
/// top-level statement after the assignment: `module.exports.name = e`,
/// `name` not `__esModule`, adds a name `UnEsm` also exports by name, and
/// `module.exports.default = e` as a statement of its own, in a module with
/// no `__esModule` mark, is a plain property that `UnEsm` writes on the
/// default's binding (not an added name: `.default` reads go through the
/// default import too). The free `exports` appears only in `__esModule` marks on
/// it, which mark the object the assignment orphans. A direct eval is
/// trusted not to touch `module` or `exports`. Phase 1a also rejects a
/// module `UnEsm` lowers to the names of an esbuild namespace
/// (`lowers_to_commonjs_namespace`).
pub(crate) fn required_whole_value(module: &Module, unresolved_mark: Mark) -> Option<Vec<Atom>> {
    let assignments = required_value_assignments(module, unresolved_mark)?;
    if !assignments.once_at_top_level() {
        return None;
    }
    // Over the expressions that run on every evaluation, in order: the one
    // holding the assignment, the writes that add a name with the one each
    // sits in, and the references of the free `exports` in an `__esModule`
    // mark on it.
    let mut assignment_at = None;
    let mut added: Vec<(usize, Atom)> = Vec::new();
    let mut default_writes: Vec<usize> = Vec::new();
    let mut allowed_writes: HashSet<*const AssignExpr> = HashSet::default();
    let mut marked_exports = 0;
    // Each with whether it is a statement of its own once sequences are
    // split, rather than a declarator's initializer.
    let top_level_exprs = module.body.iter().flat_map(|item| -> Vec<(&Expr, bool)> {
        match item {
            ModuleItem::Stmt(Stmt::Expr(statement)) => match strip_parens(&statement.expr) {
                Expr::Seq(seq) => seq
                    .exprs
                    .iter()
                    .map(|expr| (strip_parens(expr), true))
                    .collect(),
                expr => vec![(expr, true)],
            },
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => var
                .decls
                .iter()
                .filter_map(|declarator| declarator.init.as_deref())
                .map(|init| (strip_parens(init), false))
                .collect(),
            _ => Vec::new(),
        }
    });
    for (at, (expr, statement)) in top_level_exprs.enumerate() {
        if marks_free_exports(expr, unresolved_mark) {
            let mut count = FreeExportsCount {
                unresolved_mark,
                count: 0,
            };
            expr.visit_with(&mut count);
            marked_exports += count.count;
            continue;
        }
        // An assignment chain: `a = module.exports = v`,
        // `module.exports.x = module.exports.y = e`.
        let mut current = expr;
        while let Expr::Assign(assign) = current {
            if let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assign.left {
                if is_module_exports(&target.obj, unresolved_mark) {
                    if let MemberProp::Ident(name) = &target.prop {
                        if name.sym == "default" {
                            // A property of the value only as a statement
                            // of its own, which is the form `UnEsm` writes
                            // on the default's binding.
                            if assign.op == AssignOp::Assign
                                && statement
                                && std::ptr::eq(current, expr)
                                && !matches!(strip_parens(&assign.right), Expr::Assign(_))
                            {
                                default_writes.push(at);
                                allowed_writes.insert(assign as *const AssignExpr);
                            }
                        } else if assign.op == AssignOp::Assign && name.sym != "__esModule" {
                            added.push((at, name.sym.clone()));
                            allowed_writes.insert(assign as *const AssignExpr);
                        }
                    }
                } else if global_member_of(
                    target,
                    "module",
                    "exports",
                    unresolved_mark,
                    MemberForm::DOT_THROUGH_PARENS,
                ) {
                    assignment_at = Some(at);
                }
            }
            current = strip_parens(&assign.right);
        }
    }
    // A name written before the assignment, or in the same expression, is
    // written to the object the assignment orphans.
    let assignment_at = assignment_at?;
    if added.iter().any(|(at, _)| *at <= assignment_at)
        || default_writes.iter().any(|at| *at <= assignment_at)
    {
        return None;
    }
    let marked = collect_marks_es_module(module, unresolved_mark);
    if marked && (marked_exports == 0 || !default_writes.is_empty()) {
        // A mark through `module.exports`, or one of another form; and
        // with any mark, `UnEsm` makes `module.exports.default = e` the
        // default export rather than a property of the value.
        return None;
    }
    let mut surface = ReadOnlySurface {
        unresolved_mark,
        allowed_writes: &allowed_writes,
        exports: 0,
        rejected: false,
    };
    module.visit_with(&mut surface);
    if surface.rejected || surface.exports != marked_exports {
        return None;
    }
    let mut names: Vec<Atom> = Vec::new();
    for (_, name) in added {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Some(names)
}

/// Whether the module is only `module.exports = {}`, the value webpack
/// gives a module with no code, such as one that held only types.
pub(crate) fn exports_empty_object(module: &Module, unresolved_mark: Mark) -> bool {
    let mut items = module
        .body
        .iter()
        .filter(|item| !matches!(item, ModuleItem::Stmt(Stmt::Expr(statement)) if matches!(&*statement.expr, Expr::Lit(Lit::Str(_)))));
    let (Some(ModuleItem::Stmt(Stmt::Expr(statement))), None) = (items.next(), items.next()) else {
        return false;
    };
    let Expr::Assign(assign) = strip_parens(&statement.expr) else {
        return false;
    };
    assign.op == AssignOp::Assign
        && matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Member(target))
            if global_member_of(target, "module", "exports", unresolved_mark, MemberForm::DOT_THROUGH_PARENS))
        && matches!(strip_parens(&assign.right), Expr::Object(object) if object.props.is_empty())
}

/// `module.exports` with the free `module`.
fn is_module_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    matches!(strip_parens(expr), Expr::Member(member)
        if global_member_of(member, "module", "exports", unresolved_mark, MemberForm::DOT_THROUGH_PARENS))
}

/// `module.exports`, or a member chain on it.
fn is_rooted_at_module_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    is_module_exports(expr, unresolved_mark)
        || matches!(strip_parens(expr), Expr::Member(member)
            if is_rooted_at_module_exports(&member.obj, unresolved_mark))
}

/// An `__esModule` mark whose target is the free `exports`.
fn marks_free_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    if !is_esmodule_expr(expr, unresolved_mark) {
        return false;
    }
    let target = match expr {
        Expr::Call(call) => call.args.first().map(|arg| arg.expr.as_ref()),
        Expr::Assign(assign) => match &assign.left {
            AssignTarget::Simple(SimpleAssignTarget::Member(target)) => Some(target.obj.as_ref()),
            _ => None,
        },
        _ => None,
    };
    target.is_some_and(|target| {
        matches!(strip_parens(target), Expr::Ident(ident)
            if is_unresolved_ident(ident, "exports", unresolved_mark))
    })
}

struct FreeExportsCount {
    unresolved_mark: Mark,
    count: usize,
}

impl Visit for FreeExportsCount {
    fn visit_ident(&mut self, ident: &Ident) {
        if is_unresolved_ident(ident, "exports", self.unresolved_mark) {
            self.count += 1;
        }
    }
}

/// Rejects every use of `module.exports` [`required_whole_value`] does not
/// read as a read or a write that adds a name, and counts the free
/// `exports`.
struct ReadOnlySurface<'a> {
    unresolved_mark: Mark,
    /// The writes that add a name.
    allowed_writes: &'a HashSet<*const AssignExpr>,
    exports: usize,
    rejected: bool,
}

impl ReadOnlySurface<'_> {
    fn reject_passed_value(&mut self, args: &[ExprOrSpread]) {
        if args
            .iter()
            .any(|arg| is_module_exports(&arg.expr, self.unresolved_mark))
        {
            self.rejected = true;
        }
    }
}

impl Visit for ReadOnlySurface<'_> {
    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assign.left {
            let whole = global_member_of(
                target,
                "module",
                "exports",
                self.unresolved_mark,
                MemberForm::DOT_THROUGH_PARENS,
            );
            if whole
                && ((is_rooted_at_require(&assign.right, self.unresolved_mark)
                    && !is_member_chain_on_require(&assign.right, self.unresolved_mark))
                    || is_rooted_at_module_exports(&assign.right, self.unresolved_mark))
            {
                self.rejected = true;
            }
            if !whole
                && is_rooted_at_module_exports(&target.obj, self.unresolved_mark)
                && !self.allowed_writes.contains(&(assign as *const AssignExpr))
            {
                self.rejected = true;
            }
        }
        assign.visit_children_with(self);
    }

    fn visit_pat(&mut self, pattern: &Pat) {
        if let Pat::Expr(expr) = pattern {
            if is_rooted_at_module_exports(expr, self.unresolved_mark) {
                self.rejected = true;
            }
        }
        pattern.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        if is_rooted_at_module_exports(&update.arg, self.unresolved_mark) {
            self.rejected = true;
        }
        update.visit_children_with(self);
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::Delete
            && is_rooted_at_module_exports(&unary.arg, self.unresolved_mark)
        {
            self.rejected = true;
        }
        unary.visit_children_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        self.reject_passed_value(&call.args);
        call.visit_children_with(self);
    }

    fn visit_new_expr(&mut self, new: &NewExpr) {
        if let Some(args) = &new.args {
            self.reject_passed_value(args);
        }
        new.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if is_unresolved_ident(ident, "exports", self.unresolved_mark) {
            self.exports += 1;
        }
    }
}

/// `require(s)`, a member chain on it, or a call of an identifier whose
/// first argument is `require(s)`.
pub(crate) fn is_rooted_at_require(expr: &Expr, unresolved_mark: Mark) -> bool {
    match strip_parens(expr) {
        Expr::Member(member) => is_rooted_at_require(&member.obj, unresolved_mark),
        Expr::Call(call) if require_call_source(call, unresolved_mark).is_some() => true,
        Expr::Call(call) => {
            matches!(&call.callee, Callee::Expr(callee) if matches!(strip_parens(callee), Expr::Ident(_)))
                && call.args.first().is_some_and(|arg| {
                    arg.spread.is_none()
                        && matches!(strip_parens(&arg.expr), Expr::Call(inner)
                            if require_call_source(inner, unresolved_mark).is_some())
                })
        }
        _ => false,
    }
}

/// `require(s).x`, a member chain whose root is the `require` call itself.
/// Requiring a module whose `module.exports` is such a value returns that
/// value, and its default import holds it whatever form the module ends in:
/// `UnEsm` keeps the assignment CommonJS, or reads the member through an
/// import of `s` and exports the result as the default. A passthrough
/// `require(s)` and a member of a call around it
/// (`interopDefault(require(s)).default`) are not such chains.
fn is_member_chain_on_require(expr: &Expr, unresolved_mark: Mark) -> bool {
    let Expr::Member(member) = strip_parens(expr) else {
        return false;
    };
    match strip_parens(&member.obj) {
        Expr::Call(call) => require_call_source(call, unresolved_mark).is_some(),
        object => is_member_chain_on_require(object, unresolved_mark),
    }
}

/// Whether `edge`'s writes land on the value `require` returned: the
/// consumer is CommonJS in the input, reads the value without an interop
/// helper or an `__esModule` test, and names neither `default` nor
/// `__esModule` in a write.
fn writes_the_value_itself(
    edge: &RequireEdge,
    consumer_writable: bool,
    uses: &RequireUses,
) -> bool {
    consumer_writable
        && edge.interop == Interop::None
        && !edge.esmodule_tested
        && !uses.interop_key_write
}

/// The decisions barrier 0 makes for every module of an unpack.
#[derive(Debug, Default)]
pub(crate) struct InterfacePlan {
    /// Providers a consumer writes to, by canonical key, with the first
    /// consumer that writes to each.
    written: HashMap<String, String>,
    /// The written providers that stay CommonJS: all but a whole-value
    /// provider whose every write lands on that value. Also every module
    /// [`PlanModule::keeps_whole_value_commonjs`] marks, and every provider
    /// a consumer copies into webpack's namespace object.
    kept: HashSet<String>,
    /// Modules whose required value was not a writable `exports` object.
    closed: HashSet<String>,
    /// The interop helpers of each provider no consumer writes to, by
    /// canonical key.
    helpers: HashMap<String, ProviderHelpers>,
    /// For each consumer, by canonical key: the sources it requires that
    /// resolve to a provider in `helpers`, with that provider's key.
    helper_sources: HashMap<String, Vec<(Atom, String)>>,
    /// For each consumer, by canonical key: the sources it requires that
    /// resolve to another module whose required value is the `v` of its one
    /// `module.exports = v` ([`PlanModule::required_whole_value`]), each with
    /// the names that module adds to `v`.
    whole_value_sources: HashMap<String, Vec<(Atom, Vec<Atom>)>>,
    /// For each consumer, by canonical key: the sources among those whose
    /// value is an empty object ([`PlanModule::exports_empty_object`]).
    empty_value_sources: HashMap<String, Vec<Atom>>,
    /// For each consumer, by canonical key: the sources it requires that
    /// name a passthrough, with the specifier of the module the chain ends
    /// at.
    passthrough_sources: HashMap<String, Vec<(Atom, Atom)>>,
}

impl InterfacePlan {
    pub(crate) fn build<'a>(modules: impl IntoIterator<Item = PlanModule<'a>>) -> Self {
        let modules: Vec<PlanModule<'a>> = modules.into_iter().collect();
        let keys: HashSet<String> = modules
            .iter()
            .map(|module| canonical_module_key(module.filename))
            .collect();
        let closed: HashSet<String> = modules
            .iter()
            .filter(|module| !module.exports_object_writable)
            .map(|module| canonical_module_key(module.filename))
            .collect();
        let whole_value: HashSet<String> = modules
            .iter()
            .filter(|module| module.exports_whole_value)
            .map(|module| canonical_module_key(module.filename))
            .collect();
        let unmarked: HashSet<String> = modules
            .iter()
            .filter(|module| module.never_names_es_module)
            .map(|module| canonical_module_key(module.filename))
            .collect();
        let required_whole_value: HashMap<String, &[Atom]> = modules
            .iter()
            .filter_map(|module| {
                Some((
                    canonical_module_key(module.filename),
                    module.required_whole_value.as_deref()?,
                ))
            })
            .collect();
        let passthroughs: HashMap<String, (&str, Atom)> = modules
            .iter()
            .filter_map(|module| {
                let target = module.passthrough.clone()?;
                Some((
                    canonical_module_key(module.filename),
                    (module.filename, target),
                ))
            })
            .collect();
        let exports_from_requires: HashMap<String, (&str, &[Atom])> = modules
            .iter()
            .filter(|module| !module.exports_from_requires.is_empty())
            .map(|module| {
                (
                    canonical_module_key(module.filename),
                    (module.filename, module.exports_from_requires.as_slice()),
                )
            })
            .collect();
        // Where each passthrough chain ends.
        let passthrough_ends: HashMap<&str, PassthroughEnd> = passthroughs
            .keys()
            .filter_map(|key| Some((key.as_str(), passthrough_end(key, &passthroughs, &keys)?)))
            .collect();
        // Each consumer's requires of a passthrough, with the specifier of
        // the module the chain ends at. A passthrough's own require is left
        // alone, and so is a chain that ends at the consumer itself.
        let mut passthrough_sources: HashMap<String, Vec<(Atom, Atom)>> = HashMap::default();
        if !passthrough_ends.is_empty() {
            for module in &modules {
                let consumer = canonical_module_key(module.filename);
                if passthroughs.contains_key(&consumer) {
                    continue;
                }
                let mut sources: Vec<(Atom, Atom)> = Vec::new();
                for edge in module.edges.iter().chain(module.edges.unkeyed()) {
                    if sources.iter().any(|(source, _)| source == &edge.source) {
                        continue;
                    }
                    let Some(end) = resolve_module_key(
                        |key| keys.contains(key),
                        Some(module.filename),
                        &edge.source,
                    )
                    .and_then(|provider| passthrough_ends.get(provider.as_str())) else {
                        continue;
                    };
                    let specifier = match end {
                        PassthroughEnd::Module(target) if *target == consumer => continue,
                        PassthroughEnd::Module(target) => {
                            Atom::from(relative_import_specifier(module.filename, target))
                        }
                        PassthroughEnd::External(target) => target.clone(),
                    };
                    sources.push((edge.source.clone(), specifier));
                }
                if !sources.is_empty() {
                    passthrough_sources.insert(consumer, sources);
                }
            }
        }
        // The source `UnEsm` will read for an edge, and the module of the
        // input it names: through a passthrough, the module its chain ends
        // at, under the rewritten specifier.
        let provider_of = |module: &PlanModule<'_>, source: &Atom| -> (Atom, Option<String>) {
            let aliased = passthrough_sources
                .get(&canonical_module_key(module.filename))
                .and_then(|sources| sources.iter().find(|(original, _)| original == source));
            let source = aliased.map_or(source, |(_, specifier)| specifier).clone();
            let provider =
                resolve_module_key(|key| keys.contains(key), Some(module.filename), &source);
            (source, provider)
        };
        let mut written: HashMap<String, String> = HashMap::default();
        let mut kept: HashSet<String> = modules
            .iter()
            .filter(|module| module.keeps_whole_value_commonjs)
            .map(|module| canonical_module_key(module.filename))
            .collect();
        for module in &modules {
            for edge in module.edges.iter() {
                let Some(uses) = edge.uses.as_ref().filter(|uses| {
                    uses.writes() || uses.default_member_write || uses.namespace_copy
                }) else {
                    continue;
                };
                let Some(provider) = resolve_module_key(
                    |key| keys.contains(key),
                    Some(module.filename),
                    &edge.source,
                ) else {
                    continue;
                };
                // A write through a module whose `module.exports` may be
                // another module's required value (a passthrough, or a
                // conditional one) may land on that value: it counts on every
                // module such a chain reaches.
                let mut reached: Vec<String> = vec![provider];
                let mut index = 0;
                while let Some(provider) = reached.get(index).cloned() {
                    index += 1;
                    if let Some((filename, sources)) = exports_from_requires.get(&provider) {
                        for source in sources.iter() {
                            if let Some(next) =
                                resolve_module_key(|key| keys.contains(key), Some(filename), source)
                            {
                                if !reached.contains(&next) {
                                    reached.push(next);
                                }
                            }
                        }
                    }
                    if closed.contains(&provider) {
                        continue;
                    }
                    // webpack's namespace object used whole holds `default`,
                    // the required value: the namespace of the provider kept
                    // CommonJS holds it too, one converted to ESM may not.
                    if uses.namespace_copy {
                        kept.insert(provider.clone());
                    }
                    // A write to a member of an interop helper's `default`
                    // lands on the value only when the provider is unmarked.
                    let default_write = uses.default_member_write && unmarked.contains(&provider);
                    if !uses.writes() && !default_write {
                        continue;
                    }
                    // On a whole-value provider such a write lands on `v`,
                    // its default export.
                    if !whole_value.contains(&provider)
                        || (uses.writes()
                            && !writes_the_value_itself(edge, module.exports_object_writable, uses))
                    {
                        kept.insert(provider.clone());
                    }
                    written
                        .entry(provider)
                        .or_insert_with(|| module.filename.to_string());
                }
            }
        }
        let helpers: HashMap<String, ProviderHelpers> = modules
            .iter()
            .filter_map(|module| {
                let key = canonical_module_key(module.filename);
                (!written.contains_key(&key))
                    .then(|| module.helpers.map(|helpers| (key, helpers.clone())))
                    .flatten()
            })
            .collect();
        let mut helper_sources: HashMap<String, Vec<(Atom, String)>> = HashMap::default();
        if !helpers.is_empty() {
            for module in &modules {
                let mut sources: Vec<(Atom, String)> = Vec::new();
                for edge in module.edges.iter().chain(module.edges.unkeyed()) {
                    let (source, Some(provider)) = provider_of(module, &edge.source) else {
                        continue;
                    };
                    if sources.iter().any(|(listed, _)| *listed == source) {
                        continue;
                    }
                    if helpers.contains_key(&provider) {
                        sources.push((source, provider));
                    }
                }
                if !sources.is_empty() {
                    helper_sources.insert(canonical_module_key(module.filename), sources);
                }
            }
        }
        let empty_objects: HashSet<String> = modules
            .iter()
            .filter(|module| module.exports_empty_object)
            .map(|module| canonical_module_key(module.filename))
            .collect();
        let mut whole_value_sources: HashMap<String, Vec<(Atom, Vec<Atom>)>> = HashMap::default();
        let mut empty_value_sources: HashMap<String, Vec<Atom>> = HashMap::default();
        if !required_whole_value.is_empty() {
            for module in &modules {
                let consumer = canonical_module_key(module.filename);
                let mut sources: Vec<(Atom, Vec<Atom>)> = Vec::new();
                for edge in module.edges.iter().chain(module.edges.unkeyed()) {
                    let (source, Some(provider)) = provider_of(module, &edge.source) else {
                        continue;
                    };
                    if provider == consumer || sources.iter().any(|(listed, _)| *listed == source) {
                        continue;
                    }
                    if let Some(added) = required_whole_value.get(&provider) {
                        if empty_objects.contains(&provider) {
                            empty_value_sources
                                .entry(consumer.clone())
                                .or_default()
                                .push(source.clone());
                        }
                        sources.push((source, added.to_vec()));
                    }
                }
                if !sources.is_empty() {
                    whole_value_sources.insert(consumer, sources);
                }
            }
        }
        Self {
            written,
            kept,
            closed,
            helpers,
            helper_sources,
            whole_value_sources,
            empty_value_sources,
            passthrough_sources,
        }
    }

    /// The sources `filename` requires that name a CommonJS passthrough,
    /// each with the specifier of the module its chain ends at: the
    /// relative path of a module of the input, or the source outside the
    /// input (`"fs"`, `"node:crypto"`) as the last passthrough wrote it.
    /// Requiring the passthrough returns what requiring that module
    /// returns. A chain that meets itself again or ends at `filename`, a
    /// relative source no module of the input matches, and a passthrough's
    /// own require are left out.
    pub(crate) fn passthrough_sources(&self, filename: &str) -> HashMap<String, String> {
        self.passthrough_sources
            .get(&canonical_module_key(filename))
            .into_iter()
            .flatten()
            .map(|(source, specifier)| (source.to_string(), specifier.to_string()))
            .collect()
    }

    /// Whether `UnEsm` keeps the module CommonJS because a consumer in the
    /// input writes to its `exports` object or copies it into webpack's
    /// namespace object, or because barrier 0 found a
    /// whole-value `module.exports` assignment `UnEsm` cannot convert
    /// ([`PlanModule::keeps_whole_value_commonjs`]). Every `UnEsm` run that
    /// reads the plan, the late recoveries included, keeps it so, whatever
    /// a pass after barrier 0 does to the assignment's function.
    pub(crate) fn keeps_commonjs(&self, filename: &str) -> bool {
        self.kept.contains(&canonical_module_key(filename))
    }

    /// Whether a consumer in the input writes to the module's required
    /// value, whether or not that keeps it CommonJS.
    pub(crate) fn is_written(&self, filename: &str) -> bool {
        self.written.contains_key(&canonical_module_key(filename))
    }

    /// The first consumer that writes to the module, when one does.
    pub(crate) fn written_by(&self, filename: &str) -> Option<&str> {
        self.written
            .get(&canonical_module_key(filename))
            .map(String::as_str)
    }

    /// The interop helpers of the providers `filename` requires, by the
    /// source it names each with.
    pub(crate) fn helper_sources(&self, filename: &str) -> HashMap<String, ProviderHelpers> {
        self.helper_sources
            .get(&canonical_module_key(filename))
            .into_iter()
            .flatten()
            .filter_map(|(source, provider)| {
                Some((source.to_string(), self.helpers.get(provider)?.clone()))
            })
            .collect()
    }

    /// The sources `filename` requires that name another module whose
    /// required value is the `v` of its one `module.exports = v`
    /// ([`required_whole_value`]): `require(source)` returns `v`, which
    /// `UnEsm` makes that module's default export when it converts it, and
    /// which stays its `module.exports` when it does not. Each comes with
    /// the names that module adds to `v` with `module.exports.name = e`,
    /// which `UnEsm` exports by name as well as on the default.
    pub(crate) fn whole_value_sources(&self, filename: &str) -> HashMap<String, Vec<Atom>> {
        self.whole_value_sources
            .get(&canonical_module_key(filename))
            .into_iter()
            .flatten()
            .map(|(source, added)| (source.to_string(), added.clone()))
            .collect()
    }

    /// The sources among [`Self::whole_value_sources`] whose value is an
    /// empty object ([`exports_empty_object`]).
    pub(crate) fn empty_value_sources(&self, filename: &str) -> HashSet<String> {
        self.empty_value_sources
            .get(&canonical_module_key(filename))
            .into_iter()
            .flatten()
            .map(|source| source.to_string())
            .collect()
    }

    /// The interop helpers the module exports, when it is not written.
    pub(crate) fn helper_exports(&self, filename: &str) -> Option<&ProviderHelpers> {
        self.helpers.get(&canonical_module_key(filename))
    }

    /// The interop helper `filename` reaches as `export` of what it
    /// requires from `source`.
    pub(crate) fn helper_kind(
        &self,
        filename: &str,
        source: &str,
        export: &CalleeExport,
    ) -> Option<TranspilerHelperKind> {
        let (_, provider) = self
            .helper_sources
            .get(&canonical_module_key(filename))?
            .iter()
            .find(|(required, _)| required.as_ref() == source)?;
        self.helpers.get(provider)?.kind_of(export)
    }

    /// Whether requiring the module returned a writable CommonJS `exports`
    /// object.
    pub(crate) fn exports_object_writable(&self, filename: &str) -> bool {
        !self.closed.contains(&canonical_module_key(filename))
    }
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, FileName, Mark, SourceMap, GLOBALS};
    use swc_core::ecma::parser::{parse_file_as_module, EsSyntax, Syntax};
    use swc_core::ecma::transforms::base::resolver;
    use swc_core::ecma::visit::VisitMutWith;

    use super::*;
    use crate::rules::lowers_to_commonjs_namespace;
    use crate::rules::transpiler_helper_utils::LocalHelperContext;

    /// Parses and resolves `source`, then reads it with `read`.
    fn with_module<T>(source: &str, read: impl FnOnce(&Module, Mark) -> T) -> T {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let file = cm.new_source_file(FileName::Anon.into(), source.to_string());
            let mut module = parse_file_as_module(
                &file,
                Syntax::Es(EsSyntax::default()),
                Default::default(),
                None,
                &mut Vec::new(),
            )
            .expect("test source parses");
            let mark = Mark::new();
            module.visit_mut_with(&mut resolver(mark, Mark::new(), false));
            read(&module, mark)
        })
    }

    fn edges(source: &str) -> RequireEdges {
        with_module(source, |module, mark| {
            let mut edges = RequireEdges::collect(module, mark);
            edges.add_uses(
                module,
                mark,
                &LocalHelperContext::collect_with_mark(module, mark),
            );
            edges
        })
    }

    fn whole_value(source: &str) -> bool {
        with_module(source, exports_only_whole_value)
    }

    fn required_whole(source: &str) -> bool {
        added_names(source).is_some()
    }

    fn added_names(source: &str) -> Option<Vec<Atom>> {
        with_module(source, required_whole_value)
    }

    /// Whether `UnEsm` lowers `source` to the names of an esbuild namespace,
    /// read as Phase 1a reads it: after the rules before `UnEsm`.
    fn lowers_to_namespace(source: &str) -> bool {
        use crate::rules::{apply_rules, PipelineMode, RulePipelineOptions};
        with_module(source, |module, mark| {
            let mut module = module.clone();
            apply_rules(
                &mut module,
                mark,
                RulePipelineOptions::before("UnEsm").with_mode(PipelineMode::UnpackPhase1),
            );
            lowers_to_commonjs_namespace(&module, mark)
        })
    }

    /// The plan for one consumer `src/consumer.js` beside the providers
    /// `src/<name>.js`; `closed` names the providers whose required value
    /// was not a writable `exports` object.
    fn plan(consumer: &str, providers: &[&str], closed: &[&str]) -> InterfacePlan {
        plan_with(consumer, true, providers, closed, &[])
    }

    /// [`plan`] with the consumer's own `exports` writable or not, and
    /// `whole` naming the providers whose only export is one
    /// `module.exports = v`.
    fn plan_with(
        consumer: &str,
        consumer_writable: bool,
        providers: &[&str],
        closed: &[&str],
        whole: &[&str],
    ) -> InterfacePlan {
        let consumer_edges = edges(consumer);
        let empty = RequireEdges::default();
        let names: Vec<String> = providers
            .iter()
            .map(|name| format!("src/{name}.js"))
            .collect();
        let mut modules = vec![PlanModule {
            filename: "src/consumer.js",
            edges: &consumer_edges,
            exports_object_writable: consumer_writable,
            helpers: None,
            exports_whole_value: false,
            required_whole_value: None,
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        }];
        for (name, filename) in providers.iter().zip(&names) {
            modules.push(PlanModule {
                filename,
                edges: &empty,
                exports_object_writable: !closed.contains(name),
                helpers: None,
                exports_whole_value: whole.contains(name),
                required_whole_value: whole.contains(name).then(Vec::new),
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            });
        }
        InterfacePlan::build(modules)
    }

    #[test]
    fn a_write_through_an_interop_default_keeps_an_unmarked_provider() {
        // An unmarked provider's interop `default` is its `exports` object;
        // a marked one's is its own `default` export, and a whole-value
        // one's is the `v` its `export default v` keeps.
        let consumer = edges(
            r#"function d(e) { return e && e.__esModule ? e : { default: e }; }
var p = d(require("./plain.js")); p.default.extra = 1;
var m = d(require("./marked.js")); m.default.extra = 1;
var w = d(require("./whole.js")); w.default.extra = 1;"#,
        );
        let empty = RequireEdges::default();
        let provider = |filename, never_names_es_module, whole: bool| PlanModule {
            filename,
            edges: &empty,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: whole,
            required_whole_value: whole.then(Vec::new),
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module,
            exports_from_requires: Vec::new(),
        };
        let plan = InterfacePlan::build([
            PlanModule {
                filename: "src/consumer.js",
                edges: &consumer,
                exports_object_writable: true,
                helpers: None,
                exports_whole_value: false,
                required_whole_value: None,
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: true,
                exports_from_requires: Vec::new(),
            },
            provider("src/plain.js", true, false),
            provider("src/marked.js", false, false),
            provider("src/whole.js", true, true),
        ]);
        assert!(plan.keeps_commonjs("src/plain.js"));
        assert!(!plan.keeps_commonjs("src/marked.js"));
        assert!(!plan.is_written("src/marked.js"));
        assert!(!plan.keeps_commonjs("src/whole.js"));
    }

    #[test]
    fn a_webpack_namespace_object_keeps_its_provider_commonjs() {
        // `require.t(x, 2)` used whole holds `default`, the `exports`
        // object; the namespace of a provider converted to named exports has
        // none. Other modes, a harmony provider, and member reads keep the
        // usual decision.
        let plan = plan(
            r#"var shapes = require("./shapes.js");
var other = require("./other.js");
var esm = require("./esm.js");
var read = require("./read.js");
register(cache || (cache = require.t(shapes, 2)));
register(require.t(other, 6));
register(require.t(esm, 2));
use(read.size);"#,
            &["shapes", "other", "esm", "read"],
            &["esm"],
        );
        assert!(plan.keeps_commonjs("src/shapes.js"));
        assert!(!plan.is_written("src/shapes.js"));
        assert!(!plan.keeps_commonjs("src/other.js"));
        assert!(!plan.keeps_commonjs("src/esm.js"));
        assert!(!plan.keeps_commonjs("src/read.js"));
    }

    #[test]
    fn a_whole_value_commonjs_provider_is_kept_without_a_write() {
        // No consumer writes to it: barrier 0's own finding holds every
        // later `UnEsm` run to CommonJS.
        let empty = RequireEdges::default();
        let module = |filename, keeps_whole_value_commonjs: bool| PlanModule {
            filename,
            edges: &empty,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: false,
            required_whole_value: keeps_whole_value_commonjs.then(Vec::new),
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        };
        let plan =
            InterfacePlan::build([module("src/kept.js", true), module("src/free.js", false)]);
        assert!(plan.keeps_commonjs("src/kept.js"));
        assert!(!plan.is_written("src/kept.js"));
        assert!(!plan.keeps_commonjs("src/free.js"));
    }

    #[test]
    fn each_write_form_keeps_its_provider_commonjs() {
        let plan = plan(
            r#"var a = require("./assigned.js");
a.f = 1;
require("./inlined").g = 2;
var u = require("./updated.js");
if (x) { u.count++; }
delete require("./deleted.js").gone;
Object.assign(require("./assign-target.js"), extra);
Object.defineProperty(require("./defined.js"), "k", { get: k });
function install(m) { m.f = 1; }
install(require("./installed.js"));
var r = require("./read.js");
use(r.f);"#,
            &[
                "assigned",
                "inlined",
                "updated",
                "deleted",
                "assign-target",
                "defined",
                "installed",
                "read",
            ],
            &[],
        );
        for name in [
            "assigned",
            "inlined",
            "updated",
            "deleted",
            "assign-target",
            "defined",
            "installed",
        ] {
            let filename = format!("src/{name}.js");
            assert!(plan.keeps_commonjs(&filename), "{name}");
            assert_eq!(plan.written_by(&filename), Some("src/consumer.js"));
        }
        assert!(!plan.keeps_commonjs("src/read.js"));
    }

    #[test]
    fn escapes_that_prove_no_write_leave_the_provider_free() {
        let plan = plan(
            r#"function describe(m) { return Object.keys(m); }
describe(require("./local-reader.js"));
Object.keys(require("./builtin-reader.js"));
var installer = require("./installer.js");
installer.install(require("./cross-module.js"));
register(require("./unknown.js"));
__exportStar(require("./reexported.js"), exports);"#,
            &[
                "local-reader",
                "builtin-reader",
                "installer",
                "cross-module",
                "unknown",
                "reexported",
            ],
            &[],
        );
        for name in [
            "local-reader",
            "builtin-reader",
            "installer",
            "cross-module",
            "unknown",
            "reexported",
        ] {
            assert!(!plan.keeps_commonjs(&format!("src/{name}.js")), "{name}");
        }
    }

    #[test]
    fn a_provider_whose_exports_were_never_writable_is_left_alone() {
        let plan = plan(
            r#"require("./harmony.js").f = 1;
require("./plain.js").f = 1;"#,
            &["harmony", "plain"],
            &["harmony"],
        );
        assert!(!plan.keeps_commonjs("src/harmony.js"));
        assert!(!plan.exports_object_writable("src/harmony.js"));
        assert!(plan.keeps_commonjs("src/plain.js"));
        assert!(plan.exports_object_writable("src/plain.js"));
    }

    fn provider_helpers(source: &str) -> ProviderHelpers {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let file = cm.new_source_file(FileName::Anon.into(), source.to_string());
            let mut module = parse_file_as_module(
                &file,
                Syntax::Es(EsSyntax::default()),
                Default::default(),
                None,
                &mut Vec::new(),
            )
            .expect("test source parses");
            let mark = Mark::new();
            module.visit_mut_with(&mut resolver(mark, Mark::new(), false));
            ProviderHelpers::collect(&module, mark).expect("the provider exports a helper")
        })
    }

    #[test]
    fn a_written_provider_carries_no_helpers() {
        let helpers = provider_helpers(
            "module.exports = function (e) { return e && e.__esModule ? e : { default: e }; };",
        );
        let consumer = edges(
            r#"var h = require("./helper.js");
var w = require("./written.js");
w.f = 1;
h(require("./other.js"));"#,
        );
        let empty = RequireEdges::default();
        let plan = InterfacePlan::build([
            PlanModule {
                filename: "src/consumer.js",
                edges: &consumer,
                exports_object_writable: true,
                helpers: None,
                exports_whole_value: false,
                required_whole_value: None,
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            },
            PlanModule {
                filename: "src/helper.js",
                edges: &empty,
                exports_object_writable: true,
                helpers: Some(&helpers),
                exports_whole_value: false,
                required_whole_value: None,
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            },
            PlanModule {
                filename: "src/written.js",
                edges: &empty,
                exports_object_writable: true,
                helpers: Some(&helpers),
                exports_whole_value: false,
                required_whole_value: None,
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            },
        ]);
        assert!(plan.helper_exports("src/helper.js").is_some());
        assert!(plan.helper_exports("src/written.js").is_none());
        let sources = plan.helper_sources("src/consumer.js");
        assert_eq!(
            sources.keys().map(String::as_str).collect::<Vec<_>>(),
            ["./helper.js"]
        );
        assert!(plan.helper_sources("src/helper.js").is_empty());
        assert_eq!(
            plan.helper_kind("src/consumer.js", "./helper.js", &CalleeExport::Value),
            Some(TranspilerHelperKind::InteropRequireDefault)
        );
        assert_eq!(
            plan.helper_kind(
                "src/consumer.js",
                "./helper.js",
                &CalleeExport::Named("default".into())
            ),
            None
        );
        assert_eq!(
            plan.helper_kind("src/consumer.js", "./written.js", &CalleeExport::Value),
            None
        );
    }

    #[test]
    fn only_a_single_top_level_module_exports_value_is_a_whole_value_export() {
        // An empty registry object; core-js 2's `_global.js` (wild-observed,
        // webpack-bundled); core-js 3's `internals/shared-store.js` as a
        // minifier joins it (wild-observed, core-js@3.46.0); and an object
        // filled through its alias.
        for source in [
            "module.exports = {};",
            r#"var global = module.exports = typeof window != "undefined" && window.Math == Math ? window : typeof self != "undefined" && self.Math == Math ? self : Function("return this")();
if (typeof __g == "number") __g = global;"#,
            r#""use strict";
var n = require("./module-111.js"), o = require("./module-222.js"), i = require("./module-333.js"), c = "__core-js_shared__", a = module.exports = o[c] || i(c, {});
(a.versions || (a.versions = [])).push({ version: "3.46.0", mode: n ? "pure" : "global" });"#,
            "var o = module.exports = {}; o.f = function () {};",
        ] {
            assert!(whole_value(source), "{source}");
        }
        for source in [
            "exports.f = 1;",
            "module.exports = v; module.exports.x = 1;",
            "module.exports = v; Object.defineProperty(module.exports, \"__esModule\", { value: true });",
            "Object.defineProperty(exports, \"__esModule\", { value: true }); module.exports = v;",
            "module.exports = v; install(exports);",
            "if (c) module.exports = v;",
            "module.exports = v; module.exports = w;",
            "module.exports = v; module.exports.default = module.exports;",
        ] {
            assert!(!whole_value(source), "{source}");
        }
    }

    #[test]
    fn a_value_rooted_at_a_require_is_not_a_whole_value_export() {
        // `UnEsm` turns a passthrough into a re-export or keeps it
        // CommonJS, and a wrapped require into an import of that module.
        for source in [
            r#"module.exports = require("./a");"#,
            r#"module.exports = (require("./a"));"#,
            r#"module.exports = require("./a").f;"#,
            r#"module.exports = require("./a").f.g;"#,
            r#"var o = module.exports = require("./a");"#,
            r#"function i(e) { return e && e.__esModule ? e : { default: e }; }
module.exports = i(require("./a"));"#,
        ] {
            assert!(!whole_value(source), "{source}");
        }
        // A member callee, or a require that is not the first argument, is
        // a value of its own.
        for source in [
            r#"module.exports = Object.assign({}, require("./a"));"#,
            r#"module.exports = f(1, require("./a"));"#,
            r#"module.exports = require("./a")();"#,
            "module.exports = class {};",
            "module.exports = mk();",
        ] {
            assert!(whole_value(source), "{source}");
        }
    }

    #[test]
    fn a_member_of_a_require_is_a_required_whole_value() {
        // Requiring the module returns the member, which its default import
        // holds whether `UnEsm` keeps it CommonJS or exports it as the
        // default.
        for source in [
            r#"module.exports = require("./a").f;"#,
            r#"module.exports = (require("./a")).f.g;"#,
            r#"module.exports = require("./a")[key];"#,
        ] {
            assert!(required_whole(source), "{source}");
        }
        // A passthrough, and a member of a call around the require.
        for source in [
            r#"module.exports = require("./a");"#,
            r#"function i(e) { return e && e.__esModule ? e : { default: e }; }
module.exports = i(require("./a")).default;"#,
        ] {
            assert!(!required_whole(source), "{source}");
        }
    }

    #[test]
    fn a_read_of_another_field_of_module_keeps_a_required_whole_value() {
        // css-loader records the module's id beside the value it exports.
        for source in [
            "inject([[module.id, css]]); module.exports = css.locals || {};",
            r#"inject([[module["id"], css]]); module.exports = css.locals || {};"#,
            "if (module.hot) { note(module.hot.data); } module.exports = {};",
            "note(typeof module.id, module?.id); module.exports = mk();",
        ] {
            assert!(required_whole(source), "{source}");
            assert!(!whole_value(source), "{source}");
        }
        for source in [
            // `module` itself, or an unknown field of it, which may be
            // `exports`.
            "note(module); module.exports = mk();",
            "note(module[key]); module.exports = mk();",
            // A call passes `module` as `this`.
            "module.reset(); module.exports = mk();",
            "module.reset?.(); module.exports = mk();",
            "module?.reset(); module.exports = mk();",
            "module.reset``; module.exports = mk();",
            // Writes.
            "module.id = 1; module.exports = mk();",
            "(module.id) = 1; module.exports = mk();",
            "module.id++; module.exports = mk();",
            "delete module.id; module.exports = mk();",
            "[module.id] = list; module.exports = mk();",
            "for (module.id in map) note(1); module.exports = mk();",
        ] {
            assert!(!required_whole(source), "{source}");
        }
    }

    /// esbuild's CommonJS output of an ES module (producer esbuild
    /// `--format=cjs`), with `entries` in its `__export` call.
    fn esbuild_namespace(entries: &str, tail: &str) -> String {
        format!(
            r#"var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __export = (target, all) => {{
  for (var name in all)
    __defProp(target, name, {{ get: all[name], enumerable: true }});
}};
var __copyProps = (to, from, except, desc) => {{
  if (from && typeof from === "object" || typeof from === "function") {{
    for (let key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(to, key) && key !== except)
        __defProp(to, key, {{ get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable }});
  }}
  return to;
}};
var __toCommonJS = (mod) => __copyProps(__defProp({{}}, "__esModule", {{ value: true }}), mod);
var mod_exports = {{}};
__export(mod_exports, {{ {entries} }});
module.exports = __toCommonJS(mod_exports);
function foo() {{ return 1; }}
{tail}"#
        )
    }

    #[test]
    fn an_esbuild_namespace_is_not_a_whole_value_export_at_the_barrier() {
        // The AST read on the input sees one `module.exports = call()`;
        // Phase 1a also asks whether `UnEsm` lowers it to the namespace's
        // names, the default getter's value included.
        for source in [
            esbuild_namespace("foo: () => foo", ""),
            esbuild_namespace(
                "foo: () => foo, default: () => mod_default",
                "var mod_default = { other: 1 };",
            ),
        ] {
            assert!(whole_value(&source), "{source}");
            assert!(lowers_to_namespace(&source), "{source}");
        }
        for source in [
            "module.exports = {};",
            "module.exports = class K {};",
            "module.exports = mk();",
            r#"module.exports = typeof window != "undefined" ? window : Function("return this")();"#,
        ] {
            assert!(!lowers_to_namespace(source), "{source}");
        }
    }

    #[test]
    fn a_whole_value_provider_written_on_its_value_is_not_kept() {
        let plan = plan_with(
            r#"var r = require("./registry.js");
r[key] = true;
r.flag = 1;
r.count++;
delete r.gone;
Object.assign(r, extra);
function install(m) { m.extra = 1; }
install(require("./registry.js"));
require("./registry.js").inline = 2;
var n = require("./named.js");
n.f = 1;"#,
            true,
            &["registry", "named"],
            &[],
            &["registry"],
        );
        assert!(!plan.keeps_commonjs("src/registry.js"));
        assert!(plan.is_written("src/registry.js"));
        assert_eq!(plan.written_by("src/registry.js"), Some("src/consumer.js"));
        // A provider that also has named exports keeps its `exports`
        // object, the only one a write can land on.
        assert!(plan.keeps_commonjs("src/named.js"));
    }

    #[test]
    fn a_write_that_may_miss_the_whole_value_keeps_its_provider() {
        let plan = plan_with(
            r#"var d = require("./default-key.js");
d.default = replacement;
Object.defineProperty(require("./marker.js"), "__esModule", { value: true });
function mark(m) { m.__esModule = true; }
mark(require("./marked-by-callee.js"));
function w(e) {
    if (e && e.__esModule) return e;
    var n = {};
    if (e != null) for (var k in e) if (Object.prototype.hasOwnProperty.call(e, k)) n[k] = e[k];
    n.default = e;
    return n;
}
var copy = w(require("./wildcard.js"));
copy.flag = 1;
var t = require("./tested.js");
if (!t.__esModule) t.flag = 1;"#,
            true,
            &[
                "default-key",
                "marker",
                "marked-by-callee",
                "wildcard",
                "tested",
            ],
            &[],
            &[
                "default-key",
                "marker",
                "marked-by-callee",
                "wildcard",
                "tested",
            ],
        );
        for name in [
            "default-key",
            "marker",
            "marked-by-callee",
            "wildcard",
            "tested",
        ] {
            assert!(plan.keeps_commonjs(&format!("src/{name}.js")), "{name}");
        }
    }

    #[test]
    fn a_write_from_an_es_module_consumer_keeps_a_whole_value_provider() {
        // A harmony consumer's require stands for a namespace import.
        let plan = plan_with(
            r#"var r = require("./registry.js");
r.flag = 1;"#,
            false,
            &["registry"],
            &[],
            &["registry"],
        );
        assert!(plan.keeps_commonjs("src/registry.js"));
    }

    #[test]
    fn a_written_whole_value_provider_carries_no_helpers() {
        let helpers = provider_helpers(
            "module.exports = function (e) { return e && e.__esModule ? e : { default: e }; };",
        );
        let consumer = edges(
            r#"var h = require("./helper.js");
h.patched = true;"#,
        );
        let empty = RequireEdges::default();
        let plan = InterfacePlan::build([
            PlanModule {
                filename: "src/consumer.js",
                edges: &consumer,
                exports_object_writable: true,
                helpers: None,
                exports_whole_value: false,
                required_whole_value: None,
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            },
            PlanModule {
                filename: "src/helper.js",
                edges: &empty,
                exports_object_writable: true,
                helpers: Some(&helpers),
                exports_whole_value: true,
                required_whole_value: Some(Vec::new()),
                exports_empty_object: false,
                passthrough: None,
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: Vec::new(),
            },
        ]);
        assert!(!plan.keeps_commonjs("src/helper.js"));
        assert!(plan.helper_exports("src/helper.js").is_none());
        assert!(plan.helper_sources("src/consumer.js").is_empty());
    }

    #[test]
    fn a_provider_that_reads_its_own_value_still_returns_it_from_require() {
        // None of these moves a name of `v` out of the default export, but
        // each fails the fact a consumer's write needs.
        for source in [
            // A method reads a member of the value.
            "module.exports = { alpha() { return module.exports.beta(); }, beta() { return 1; } };",
            // The bare value, read after the assignment.
            "module.exports = make(); window.api = module.exports;",
            // A direct eval of known code, and of unknown code: trusted.
            r#"module.exports = make(); eval("var probe = 1");"#,
            "module.exports = make(); eval(code);",
            // A mark on the `exports` object the assignment orphans.
            r#"Object.defineProperty(exports, "__esModule", { value: true }); module.exports = make();"#,
            "exports.__esModule = true, module.exports = make();",
        ] {
            assert!(required_whole(source), "{source}");
            assert!(!whole_value(source), "{source}");
        }
        // The strict fact's values pass too.
        for source in [
            "module.exports = {};",
            "var o = module.exports = {}; o.f = function () {};",
        ] {
            assert!(required_whole(source), "{source}");
        }
    }

    #[test]
    fn a_provider_that_may_move_a_name_out_of_its_value_is_not_required_whole() {
        for source in [
            // A callee may define a property, which `UnEsm` may export by
            // name.
            "module.exports = v; register(module.exports);",
            r#"module.exports = v; Object.defineProperty(module.exports, "x", { get: g });"#,
            "module.exports = v; new Registry(module.exports);",
            // Writes through `module.exports`, deferred or not a plain
            // assignment.
            "module.exports = { alpha() { module.exports.beta = 1; } };",
            "module.exports = v; module.exports.count++;",
            "module.exports = v; delete module.exports.gone;",
            "module.exports = v; [module.exports.first] = pair;",
            // The free `exports` outside a mark.
            "module.exports = v; exports.x = 1;",
            "exports.x = 1; module.exports = v;",
            "module.exports = v; install(exports);",
            // A mark through `module.exports`.
            r#"module.exports = v; Object.defineProperty(module.exports, "__esModule", { value: true });"#,
            // Not one top-level assignment, or a value of another module.
            "if (c) module.exports = v;",
            "module.exports = v; module.exports = w;",
            r#"module.exports = require("./a");"#,
            "module.exports = module.exports.default;",
            // `module` used beside `module.exports`.
            "module.exports = v; register(module);",
        ] {
            assert!(!required_whole(source), "{source}");
        }
    }

    #[test]
    fn a_top_level_write_after_the_assignment_adds_a_name() {
        for (source, names) in [
            (
                "module.exports = {}; module.exports.beta = 2;",
                &["beta"][..],
            ),
            (
                "module.exports = make(), module.exports.beta = 2, module.exports.beta = 3;",
                &["beta"],
            ),
            (
                "module.exports = make(); var b = module.exports.beta = module.exports.gamma = 2;",
                &["beta", "gamma"],
            ),
            ("module.exports = make(); window.api = module.exports;", &[]),
        ] {
            let names: Vec<Atom> = names.iter().map(|name| Atom::from(*name)).collect();
            assert_eq!(added_names(source), Some(names), "{source}");
        }
        for source in [
            // The object the assignment orphans: before it, or in the same
            // expression, whose target is read before the assignment runs.
            "module.exports.beta = 2; module.exports = make();",
            "module.exports.beta = module.exports = make();",
            // Not an added name: the marker, a compound or computed write,
            // or one that may not run.
            "module.exports = make(); module.exports.__esModule = true;",
            "module.exports = make(); module.exports.beta += 2;",
            "module.exports = make(); module.exports[key] = 2;",
            "module.exports = make(); if (c) module.exports.beta = 2;",
            "module.exports = make(); f(module.exports.beta = 2);",
        ] {
            assert_eq!(added_names(source), None, "{source}");
        }
    }

    #[test]
    fn a_default_write_after_the_assignment_is_a_property_of_the_value() {
        // A plain property: not an added name, read through the default
        // import like every other member.
        for source in [
            "module.exports = { alpha: 1 }; module.exports.default = { alpha: 2 };",
            "module.exports = first; module.exports.default = first;",
            "module.exports = v; module.exports.default = module.exports;",
            "module.exports = make(), module.exports.default = 2;",
        ] {
            assert_eq!(added_names(source), Some(Vec::new()), "{source}");
        }
        for source in [
            // A mark, on the value or on the orphaned `exports`: `UnEsm`
            // makes the write the default export.
            "module.exports = v; module.exports.default = w; module.exports.__esModule = true;",
            r#"Object.defineProperty(exports, "__esModule", { value: true }); module.exports = v; module.exports.default = w;"#,
            // Not a statement of its own, before the assignment, or one
            // that may not run.
            "module.exports = v; var d = module.exports.default = w;",
            "module.exports = v; module.exports.default = module.exports.beta = w;",
            "module.exports.default = w; module.exports = v;",
            "module.exports = v; if (c) module.exports.default = w;",
            "module.exports = v; function f() { module.exports.default = w; }",
        ] {
            assert_eq!(added_names(source), None, "{source}");
        }
    }

    #[test]
    fn whole_value_sources_carry_the_names_a_provider_adds() {
        let consumer = edges(r#"var a = require("./adds.js").alpha;"#);
        let empty = RequireEdges::default();
        let module = |filename, edges, required_whole_value| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: false,
            required_whole_value,
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, None),
            module("src/adds.js", &empty, Some(vec![Atom::from("beta")])),
        ]);
        assert_eq!(
            plan.whole_value_sources("src/consumer.js"),
            HashMap::from_iter([("./adds.js".to_string(), vec![Atom::from("beta")])])
        );
    }

    #[test]
    fn a_provider_required_whole_but_not_only_whole_is_still_kept_when_written() {
        let consumer = edges(
            r#"var name = require("./reader.js").name;
var r = require("./reader.js");
r.flag = 1;"#,
        );
        let empty = RequireEdges::default();
        let module = |filename, edges, required_whole_value| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: false,
            required_whole_value,
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, None),
            module("src/reader.js", &empty, Some(Vec::new())),
        ]);
        assert_eq!(
            plan.whole_value_sources("src/consumer.js"),
            HashMap::from_iter([("./reader.js".to_string(), Vec::new())])
        );
        assert!(plan.keeps_commonjs("src/reader.js"));
    }

    #[test]
    fn only_a_module_with_nothing_but_an_empty_value_exports_an_empty_object() {
        for (source, empty) in [
            ("module.exports = {};", true),
            (r#""use strict"; module.exports = {};"#, true),
            ("module.exports = { a: 1 };", false),
            ("module.exports = []", false),
            ("module.exports = {}; module.exports.a = 1;", false),
            ("var module = {}; module.exports = {};", false),
            ("", false),
        ] {
            assert_eq!(with_module(source, exports_empty_object), empty, "{source}");
        }
    }

    #[test]
    fn empty_value_sources_name_the_empty_providers_among_the_whole_ones() {
        let consumer = edges(
            r#"var a = require("./empty.js").a;
var b = require("./whole.js").b;"#,
        );
        let none = RequireEdges::default();
        let module = |filename, edges, whole: bool, exports_empty_object| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: whole,
            required_whole_value: whole.then(Vec::new),
            exports_empty_object,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, false, false),
            module("src/empty.js", &none, true, true),
            module("src/whole.js", &none, true, false),
        ]);
        assert_eq!(
            plan.empty_value_sources("src/consumer.js"),
            HashSet::from_iter(["./empty.js".to_string()])
        );
        assert!(plan.empty_value_sources("src/whole.js").is_empty());
    }

    #[test]
    fn whole_value_sources_name_the_whole_value_providers_a_module_requires() {
        // The consumer's own only export is a whole value too: a
        // self-require is not a provider of it.
        let consumer = edges(
            r#"var a = require("./whole.js").a;
var again = require("./whole.js").again;
var b = require("./named.js").b;
var self = require("./consumer.js").self;
var d = require("lodash").d;
module.exports = make();"#,
        );
        let empty = RequireEdges::default();
        let module = |filename, edges, exports_whole_value| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value,
            required_whole_value: exports_whole_value.then(Vec::new),
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, true),
            module("src/whole.js", &empty, true),
            module("src/named.js", &empty, false),
        ]);
        assert_eq!(
            plan.whole_value_sources("src/consumer.js"),
            HashMap::from_iter([("./whole.js".to_string(), Vec::new())])
        );
        assert!(plan.whole_value_sources("src/whole.js").is_empty());
    }

    fn passthrough(source: &str) -> Option<Atom> {
        with_module(source, passthrough_source)
    }

    #[test]
    fn only_a_lone_module_exports_of_a_require_is_a_passthrough() {
        // The react-is and use-sync-external-store entry shape
        // (wild-observed), as the extractor leaves it.
        assert_eq!(
            passthrough(r#"module.exports = require("./module-100.js");"#).as_deref(),
            Some("./module-100.js")
        );
        assert_eq!(
            passthrough(r#""use strict"; "client"; module.exports = (require("node:crypto"));"#)
                .as_deref(),
            Some("node:crypto")
        );
        for source in [
            r#"module.exports = require("./a"); exports.x = 1;"#,
            r#"exports.x = 1; module.exports = require("./a");"#,
            r#"module.exports = require("./a").f;"#,
            r#"module.exports = require("./a")();"#,
            r#"if (c) module.exports = require("./a");"#,
            r#"module.exports = c ? require("./a") : require("./b");"#,
            r#"exports.a = require("./a");"#,
            r#"module.exports = require(17);"#,
            // A local `require` needs a declaration, an extra statement.
            r#"var require = load; module.exports = require("./a");"#,
            r#"module.exports += require("./a");"#,
            r#"var t = module.exports = require("./a");"#,
            // A webpack harmony module, and a module the input wrote as ESM.
            r#"require.r(exports); module.exports = require("./a");"#,
            r#"export default require("./a");"#,
        ] {
            assert_eq!(passthrough(source), None, "{source}");
        }
    }

    /// The plan for `src/consumer.js` beside the modules `src/<name>.js`,
    /// each with its passthrough source, if any, and whether its only
    /// export is one `module.exports = v`.
    fn plan_with_passthroughs(
        consumer: &str,
        modules: &[(&str, Option<&str>, bool)],
    ) -> InterfacePlan {
        let consumer_edges = edges(consumer);
        let module_edges: Vec<(String, RequireEdges)> = modules
            .iter()
            .map(|(name, passthrough, _)| {
                (
                    format!("src/{name}.js"),
                    passthrough
                        .map(|source| edges(&format!(r#"module.exports = require("{source}");"#)))
                        .unwrap_or_default(),
                )
            })
            .collect();
        let mut plan_modules = vec![PlanModule {
            filename: "src/consumer.js",
            edges: &consumer_edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: false,
            required_whole_value: None,
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: Vec::new(),
        }];
        for ((_, passthrough, whole), (filename, edges)) in modules.iter().zip(&module_edges) {
            plan_modules.push(PlanModule {
                filename,
                edges,
                exports_object_writable: true,
                helpers: None,
                exports_whole_value: *whole,
                required_whole_value: whole.then(Vec::new),
                exports_empty_object: false,
                passthrough: passthrough.map(Atom::from),
                keeps_whole_value_commonjs: false,
                never_names_es_module: false,
                exports_from_requires: passthrough
                    .iter()
                    .map(|source| Atom::from(*source))
                    .collect(),
            });
        }
        InterfacePlan::build(plan_modules)
    }

    #[test]
    fn a_write_through_a_passthrough_counts_on_the_module_its_chain_ends_at() {
        let plan = plan_with_passthroughs(
            r#"var p = require("./pass.js");
p.f = 1;
require("./outer.js").g = 2;
require("./whole-pass.js").k = 3;
require("./cycle-a.js").h = 4;
require("./external.js").i = 5;"#,
            &[
                ("named", None, false),
                ("pass", Some("./named.js"), false),
                ("chained", None, false),
                ("inner", Some("./chained.js"), false),
                ("outer", Some("./inner.js"), false),
                ("whole", None, true),
                ("whole-pass", Some("./whole.js"), false),
                ("cycle-a", Some("./cycle-b.js"), false),
                ("cycle-b", Some("./cycle-a.js"), false),
                ("external", Some("lodash"), false),
            ],
        );
        for name in ["named", "chained"] {
            let filename = format!("src/{name}.js");
            assert!(plan.keeps_commonjs(&filename), "{name}");
            assert_eq!(plan.written_by(&filename), Some("src/consumer.js"));
        }
        // The passthrough itself is written too; it stays CommonJS anyway.
        assert!(plan.is_written("src/pass.js"));
        // A write through a passthrough lands on a whole value as a direct
        // write does.
        assert!(plan.is_written("src/whole.js"));
        assert!(!plan.keeps_commonjs("src/whole.js"));
        // Every module a chain reaches is written, a cycle's members and an
        // intermediate passthrough included; each stays CommonJS anyway.
        for name in ["cycle-a", "cycle-b", "inner"] {
            assert!(plan.is_written(&format!("src/{name}.js")), "{name}");
        }
    }

    #[test]
    fn a_module_exports_assigned_a_required_value_lists_its_source() {
        let sources = |source: &str| {
            with_module(source, exports_from_requires)
                .iter()
                .map(Atom::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(sources(r#"module.exports = require("./a");"#), ["./a"]);
        assert_eq!(
            sources(
                r#"if (globalThis.PROD) module.exports = require("./a"); else module.exports = require("./b");"#
            ),
            ["./a", "./b"]
        );
        assert_eq!(
            sources(
                r#"module.exports = c ? require("./a") : (x, require("./b")) || require("./c");"#
            ),
            ["./a", "./b", "./c"]
        );
        assert_eq!(
            sources(r#"var t = module.exports = require("./a"); t.more = 1;"#),
            ["./a"]
        );
        for source in [
            r#"module.exports = require("./a").f;"#,
            r#"module.exports = wrap(require("./a"));"#,
            r#"exports.a = require("./a");"#,
            r#"module.exports = require(17);"#,
        ] {
            assert!(sources(source).is_empty(), "{source}");
        }
    }

    #[test]
    fn a_write_through_a_module_that_may_return_a_required_value_counts_on_each() {
        // `if (c) module.exports = require("./a"); else module.exports =
        // require("./b");`: a write through the module may land on either.
        let consumer = edges(
            r#"var p = require("./cond.js");
p.f = 1;"#,
        );
        let empty = RequireEdges::default();
        let module = |filename, edges, exports_from_requires: &[&str]| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers: None,
            exports_whole_value: false,
            required_whole_value: None,
            exports_empty_object: false,
            passthrough: None,
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: exports_from_requires
                .iter()
                .map(|s| Atom::from(*s))
                .collect(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, &[]),
            module("src/cond.js", &empty, &["./a.js", "./b.js"]),
            module("src/a.js", &empty, &[]),
            module("src/b.js", &empty, &[]),
            module("src/c.js", &empty, &[]),
        ]);
        for name in ["cond", "a", "b"] {
            assert!(plan.keeps_commonjs(&format!("src/{name}.js")), "{name}");
        }
        assert!(!plan.is_written("src/c.js"));
        // No alias: the module is no passthrough.
        assert!(plan.passthrough_sources("src/consumer.js").is_empty());
    }

    #[test]
    fn a_require_of_a_passthrough_names_the_module_its_chain_ends_at() {
        let plan = plan_with_passthroughs(
            r#"var a = require("./pass.js");
var b = require("./outer");
var c = require("./cycle-a.js");
var d = require("./to-consumer.js");
var e = require("./fs-pass.js");
var f = require("./builtin-pass.js");
var g = require("./missing-pass.js");
var h = require("./named.js");
function later() { return require("./pass.js"); }"#,
            &[
                ("named", None, false),
                ("pass", Some("./named.js"), false),
                ("deep/chained", None, false),
                ("deep/inner", Some("./chained.js"), false),
                ("outer", Some("./deep/inner.js"), false),
                ("cycle-a", Some("./cycle-b.js"), false),
                ("cycle-b", Some("./cycle-a.js"), false),
                ("to-consumer", Some("./consumer.js"), false),
                ("fs-pass", Some("fs"), false),
                ("builtin-pass", Some("node:crypto"), false),
                ("missing-pass", Some("./missing.js"), false),
            ],
        );
        let sources = plan.passthrough_sources("src/consumer.js");
        let mut listed: Vec<(&str, &str)> = sources
            .iter()
            .map(|(source, target)| (source.as_str(), target.as_str()))
            .collect();
        listed.sort_unstable();
        assert_eq!(
            listed,
            [
                ("./builtin-pass.js", "node:crypto"),
                ("./fs-pass.js", "fs"),
                ("./outer", "./deep/chained.js"),
                ("./pass.js", "./named.js"),
            ]
        );
        // A passthrough's own require is not retargeted.
        assert!(plan.passthrough_sources("src/outer.js").is_empty());
        assert!(plan.passthrough_sources("src/deep/inner.js").is_empty());
    }

    #[test]
    fn whole_value_and_helper_sources_name_the_rewritten_specifier() {
        let helpers = provider_helpers(
            "module.exports = function (e) { return e && e.__esModule ? e : { default: e }; };",
        );
        let consumer = edges(
            r#"var h = require("./helper-pass.js");
var w = require("./whole-pass.js").size;"#,
        );
        let pass = |source: &str| edges(&format!(r#"module.exports = require("{source}");"#));
        let (helper_pass, whole_pass) = (pass("./helper.js"), pass("./whole.js"));
        let empty = RequireEdges::default();
        let module = |filename, edges, helpers, whole, passthrough: Option<&str>| PlanModule {
            filename,
            edges,
            exports_object_writable: true,
            helpers,
            exports_whole_value: whole,
            required_whole_value: whole.then(Vec::new),
            exports_empty_object: false,
            passthrough: passthrough.map(Atom::from),
            keeps_whole_value_commonjs: false,
            never_names_es_module: false,
            exports_from_requires: passthrough
                .iter()
                .map(|source| Atom::from(*source))
                .collect(),
        };
        let plan = InterfacePlan::build([
            module("src/consumer.js", &consumer, None, false, None),
            module("src/helper.js", &empty, Some(&helpers), false, None),
            module(
                "src/helper-pass.js",
                &helper_pass,
                None,
                false,
                Some("./helper.js"),
            ),
            module("src/whole.js", &empty, None, true, None),
            module(
                "src/whole-pass.js",
                &whole_pass,
                None,
                false,
                Some("./whole.js"),
            ),
        ]);
        assert_eq!(
            plan.helper_sources("src/consumer.js")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["./helper.js"]
        );
        assert_eq!(
            plan.helper_kind("src/consumer.js", "./helper.js", &CalleeExport::Value),
            Some(TranspilerHelperKind::InteropRequireDefault)
        );
        assert_eq!(
            plan.whole_value_sources("src/consumer.js"),
            HashMap::from_iter([("./whole.js".to_string(), Vec::new())])
        );
    }

    #[test]
    fn rewriting_a_passthrough_require_keeps_the_call_and_runs_once() {
        let sources = HashMap::from_iter([("./pass.js".to_string(), "./named.js".to_string())]);
        let printed = GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let file = cm.new_source_file(
                FileName::Anon.into(),
                r#"var a = require("./pass.js");
function later() { return require("./pass.js").f; }
require.e(1).then(() => require("./pass.js"));
var b = other("./pass.js");"#
                    .to_string(),
            );
            let mut module = parse_file_as_module(
                &file,
                Syntax::Es(EsSyntax::default()),
                Default::default(),
                None,
                &mut Vec::new(),
            )
            .expect("test source parses");
            let mark = Mark::new();
            module.visit_mut_with(&mut resolver(mark, Mark::new(), false));
            let spans = |module: &Module| {
                RequireEdges::collect(module, mark)
                    .iter()
                    .map(|edge| edge.call)
                    .collect::<Vec<_>>()
            };
            let before = spans(&module);
            assert!(rewrite_passthrough_requires(&mut module, mark, &sources));
            assert_eq!(spans(&module), before);
            assert!(!rewrite_passthrough_requires(&mut module, mark, &sources));
            crate::unpacker::emit_esm::emit_module_raw(&module, cm).expect("prints")
        });
        assert_eq!(
            printed.matches(r#"require("./named.js")"#).count(),
            3,
            "{printed}"
        );
        assert!(printed.contains(r#"other("./pass.js")"#), "{printed}");
    }

    #[test]
    fn a_source_outside_the_input_is_not_planned() {
        let plan = plan(r#"require("lodash").f = 1;"#, &[], &[]);
        assert!(plan.written.is_empty());
    }
}
