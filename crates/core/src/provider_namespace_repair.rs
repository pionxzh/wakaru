//! Repair synthesized default imports whose provider has only an ESM
//! namespace surface.
//!
//! `UnEsm` must lower `var provider = require("./provider")` before
//! cross-module facts exist, so it initially chooses a default import. When
//! the recovered provider is later proven to expose named exports but no
//! default, the closest faithful ESM edge is a namespace import. A provider
//! that only loads other modules has no export at all, and its namespace is
//! the empty `exports` object requiring it returned. The same
//! holds for a provider with a default export that never refers to `module`
//! outside a Cocos registration frame: requiring it returns its `exports`
//! object, where `default` is one property among the others, while a default
//! from `module.exports = v` is the whole required value. A provider the input
//! wrote as ESM is the same: `require` of it returns its namespace. So is a
//! read of only `.default` of a provider marked `__esModule` that may have
//! replaced `module.exports` with its default value (Next's default-object
//! tail): that value holds itself as `default`.
//!
//! Barrier 0 does not move this decision before `UnEsm`: the plan carries
//! which providers a consumer writes to and which helpers they export, not
//! whether a provider ends with a default export, which is known only after
//! the provider's own `UnEsm` and late recovery. So `UnEsm` still makes the
//! default import, and this pass corrects it.
//!
//! This pass is deliberately conservative. It only touches imports `UnEsm`
//! synthesized from a require (the import tags), requires one of those proven providers
//! (or, without facts, the evidence in [`run_relative_namespace_repair`]),
//! and accepts uses whose behavior is supported by an ESM namespace: static
//! member reads, `Object.keys(namespace)`, and a namespace used as an
//! `Object.assign` source. A simple top-level alias may stop referring to the
//! namespace after an unconditional replacement assignment. With provider
//! facts, a binding passed on as a value and a computed member read
//! (`provider[key]`) are accepted too: the default import cannot link against
//! a provider without a default export. A `__esModule` read is accepted when
//! the facts prove the provider never had the marker: both values read
//! `undefined`. Mutation, any other `__esModule` observation, and (without
//! facts) computed reads and binding escape leave the original import
//! unchanged.
//!
//! The opposite repair lives here too ([`run_whole_value_wildcard_repair`]).
//! The wildcard interop rule makes a namespace import before the provider is
//! known. When the provider turns out to export only the default `v` of its
//! `module.exports = v`, that namespace holds only `default`, while the
//! consumer read `v`'s members on it. A default import reads them again.
//! When the provider's `exports` object becomes its named exports instead,
//! the consumer's `.default` meant that object, which the namespace now
//! stands for.

use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;

use swc_core::common::{Mark, DUMMY_SP};
use swc_core::ecma::ast::{
    AssignExpr, AssignOp, AssignTarget, CallExpr, Callee, Expr, FnDecl, Ident, IdentName,
    ImportDefaultSpecifier, ImportSpecifier, ImportStarAsSpecifier, Lit, MemberExpr, MemberProp,
    Module, ModuleDecl, ModuleItem, OptChainBase, Pat, SimpleAssignTarget, Stmt, UnaryExpr,
    UnaryOp, UpdateExpr, VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::analysis::{binding_id, ident_matches_binding, BindingId};
use crate::facts::ModuleFactsMap;
use crate::provider_interface::{ProviderInterface, RequiredValue};
use crate::require_edges::{EdgeKey, ImportTags};
use crate::rules::decl_utils::{fresh_binding_ident, fresh_name_from};
use crate::rules::expr_utils::is_unresolved_ident;
use crate::utils::paren::strip_parens;

/// Repair the synthesized default imports whose provider `module_facts` prove
/// to have named exports or none, and no default, or a default export that is a
/// property of the required `exports` object. With `allow_value_escape`, a binding
/// passed on as a value or read through a computed member is repaired too: its
/// default import cannot link, so the namespace is the only value it can still
/// have. A caller with a better fallback than the unlinkable import, such as
/// restoring CommonJS, passes `false`.
pub(crate) fn run_provider_namespace_repair(
    module: &mut Module,
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
    unresolved_mark: Mark,
    allow_value_escape: bool,
    import_tags: &ImportTags,
) {
    let Some(current_filename) = current_filename else {
        return;
    };

    // How this module used each source, read on its input.
    let consumer = module_facts
        .get(current_filename)
        .map(|facts| &facts.require_edges);
    let namespace_policy = |source: &str| {
        let provider = module_facts.get_from(Some(current_filename), source)?;
        let provider = ProviderInterface::of(provider);
        // An interop wrapper the consumer had unwrapped makes the binding
        // mean the default export, except a wildcard interop of a provider
        // marked `__esModule`: it returns the required value as is.
        let whole_value = consumer.is_some_and(|edges| {
            edges.uses_whole_value(source)
                || (provider.marks_es_module() && edges.uses_only_wildcard_interop(source))
        });
        // A marked provider that replaced `module.exports` may have returned
        // its default value instead of its `exports` object: Next's
        // default-object tail does when the default is an object or a
        // function, which then holds itself as `default`, and does not for a
        // primitive. Either way its `default` member is the default export.
        let reads_marked_default = provider.value == RequiredValue::Marked { has_default: true }
            && consumer.is_some_and(|edges| edges.reads_only_default(source));
        (provider.namespace_holds_default_import(whole_value) || reads_marked_default).then(|| {
            UsagePolicy {
                allow_default_read: true,
                allow_value_escape,
                allow_marker_read: provider.lacks_es_module_marker(),
            }
        })
    };
    repair_synthesized_default_imports(module, unresolved_mark, import_tags, |source, _| {
        namespace_policy(source)
    });
}

/// Read webpack's default getter as the `.default` of a provider marked
/// `__esModule`.
///
/// A webpack harmony consumer of a module webpack could not prove ESM reads
/// the default import through `require.n(x)` and each named import as a
/// member of `x` (`new (d())(); (0, x.name)()`). `UnWebpackInterop` replaces
/// each getter read `d()` with `x`, which is right while `.n` returns the
/// whole `exports`. For a provider that marked itself `__esModule`, `.n`
/// returns `exports.default` instead, so `UnEsm`'s one default import would
/// call the default where the input called the getter and read the named
/// exports as members of the default.
///
/// The reads are found by the spans [`RequireEdges::collect`] recorded on
/// the input and `UnWebpackInterop` kept
/// ([`crate::require_edges::RequireEdge::default_getter_reads`]); each becomes
/// `x.default`. The binding then holds the required value itself, and the
/// import that holds that value replaces `UnEsm`'s: the default import of a
/// provider that stays CommonJS, or the namespace import of one whose
/// namespace is its marked `exports`. A namespace import must pass the usage
/// checks of [`run_provider_namespace_repair`]; when it does not, the module
/// is left as it was. A provider that replaced `module.exports` is left
/// alone: `.n` tests the value `require` returned, which need not carry the
/// marker its `exports` had (`exports.default = v; module.exports =
/// exports.default` returns `v` whole).
///
/// [`RequireEdges::collect`]: crate::require_edges::RequireEdges
pub(crate) fn run_default_getter_repair(
    module: &mut Module,
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
    unresolved_mark: Mark,
    import_tags: &ImportTags,
) {
    let Some(current_filename) = current_filename else {
        return;
    };
    let Some(consumer) = module_facts
        .get(current_filename)
        .map(|facts| &facts.require_edges)
    else {
        return;
    };
    // The bindings to repair, each with its getter reads and whether its
    // provider's value is read through a namespace import.
    let mut candidates: Vec<(BindingId, HashSet<EdgeKey>, bool)> = Vec::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.type_only {
            continue;
        }
        let Some(source) = import.src.value.as_str() else {
            continue;
        };
        for specifier in &import.specifiers {
            let ImportSpecifier::Default(default) = specifier else {
                continue;
            };
            let binding = binding_id(&default.local);
            if !import_tags.is_synthesized(&binding) {
                continue;
            }
            let Some(reads) = consumer
                .default_getter_reads(source)
                .filter(|reads| !reads.is_empty())
            else {
                continue;
            };
            let Some(facts) = module_facts.get_from(Some(current_filename), source) else {
                continue;
            };
            // `.n` tests the value `require` returned. A provider that
            // replaced `module.exports` may have returned a value that does
            // not carry the marker its `exports` had, which `.n` returns
            // whole (`exports.default = v; module.exports = exports.default`).
            if facts.replaces_module_exports {
                continue;
            }
            let provider = ProviderInterface::of(facts);
            if !provider.marks_es_module() {
                continue;
            }
            let namespace = match provider.value {
                // The default import holds the kept `module.exports`.
                RequiredValue::CommonJs => false,
                // The namespace is the marked `exports` object.
                RequiredValue::Marked { .. } => true,
                // The other forms replaced `module.exports`.
                _ => continue,
            };
            candidates.push((binding, reads, namespace));
        }
    }

    for (binding, reads, namespace) in candidates {
        let original = namespace.then(|| module.clone());
        if !rewrite_default_getter_reads(module, &binding, &reads) {
            continue;
        }
        let Some(original) = original else {
            continue;
        };
        let policy = UsagePolicy {
            allow_default_read: true,
            allow_value_escape: true,
            allow_marker_read: false,
        };
        repair_synthesized_default_imports(module, unresolved_mark, import_tags, |_, candidate| {
            (*candidate == binding).then_some(policy)
        });
        if !imports_namespace(module, &binding) {
            *module = original;
        }
    }
}

/// Rewrites each use of `binding` at one of the recorded default getter
/// `reads` ([`RequireEdges::default_getter_reads`]) to `binding.default`.
/// Returns whether any was rewritten.
///
/// [`RequireEdges::default_getter_reads`]: crate::require_edges::RequireEdges::default_getter_reads
pub(crate) fn rewrite_default_getter_reads(
    module: &mut Module,
    binding: &BindingId,
    reads: &HashSet<EdgeKey>,
) -> bool {
    let mut rewrite = GetterReadToDefault {
        binding,
        reads,
        rewritten: false,
    };
    module.visit_mut_with(&mut rewrite);
    rewrite.rewritten
}

struct GetterReadToDefault<'a> {
    binding: &'a BindingId,
    reads: &'a HashSet<EdgeKey>,
    rewritten: bool,
}

impl VisitMut for GetterReadToDefault<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Ident(ident) = expr {
            if ident_matches_binding(ident, self.binding)
                && !ident.span.is_dummy()
                && self.reads.contains(&(ident.span.lo, ident.span.hi))
            {
                let span = ident.span;
                *expr = Expr::Member(MemberExpr {
                    span,
                    obj: Box::new(Expr::Ident(ident.clone())),
                    prop: MemberProp::Ident(IdentName::new("default".into(), DUMMY_SP)),
                });
                self.rewritten = true;
                return;
            }
        }
        expr.visit_mut_children_with(self);
    }
}

/// Whether `binding` is the local of a namespace import of `module`.
fn imports_namespace(module: &Module, binding: &BindingId) -> bool {
    module.body.iter().any(|item| {
        matches!(item, ModuleItem::ModuleDecl(ModuleDecl::Import(import))
            if import.specifiers.iter().any(|specifier| matches!(specifier,
                ImportSpecifier::Namespace(namespace) if binding_id(&namespace.local) == *binding)))
    })
}

/// Without provider facts, repair the synthesized default imports of
/// `bindings`, relative requires that the caller has shown to be named
/// imports of a module compiled from ESM (`rules/relative_namespace_import.rs`).
/// A `.default` read keeps the default import.
pub(crate) fn run_relative_namespace_repair(
    module: &mut Module,
    unresolved_mark: Mark,
    bindings: &HashSet<BindingId>,
    import_tags: &ImportTags,
) {
    let policy = UsagePolicy {
        allow_default_read: false,
        allow_value_escape: false,
        allow_marker_read: false,
    };
    repair_synthesized_default_imports(module, unresolved_mark, import_tags, |_, binding| {
        bindings.contains(binding).then_some(policy)
    });
}

/// Turn the namespace imports the wildcard interop rule made of a provider
/// whose one export is the default `v` of its `module.exports = v` into
/// default imports, and read `.default` of one whose `exports` object
/// became its named exports as the namespace.
///
/// `_interopRequireWildcard(require("./p"))` of such a provider returned a
/// copy of `v`'s own properties with `default` set to `v`. The rule made it
/// `import * as ns from "./p"` before the provider was known, and the
/// provider became `export default v`, so its namespace holds only
/// `default`. The default import holds `v`: `ns.name` keeps reading `name`
/// of `v`, and `ns.default` becomes the binding itself.
///
/// The provider must never name `__esModule`: a value that carries the
/// marker was returned as is, and its `.default` is its own member. Only a
/// consumer that required the source through top-level wildcard interops
/// alone, and reads the binding only through static members other
/// than `__esModule`, is rewritten. Writes, a computed or optional member,
/// and any other use keep the namespace import: they observe the copy
/// itself, whose keys and identity differ from `v`.
///
/// For an unmarked provider that never replaced `module.exports`, the
/// helper's copy had `default` set to the `exports` object, and the
/// provider's named exports are that object's properties. Its namespace has
/// no `default` unless the provider wrote `exports.default`, which is a
/// property of the object, not the object. So `ns.default` becomes `ns`,
/// the namespace standing for the `exports` object as it does where a
/// whole `require` of the same provider became a namespace import
/// (`run_provider_namespace_repair`), and `ns.name` stays. The namespace
/// has no `default` to read, so the rewrite needs no gate on reads: `ns`
/// may be used whole too, which observes the namespace in place of the
/// copy as any other namespace import does. A write through `ns` or
/// `ns.default` keeps the import as it is (the barrier-0 plan already holds
/// a provider written that way CommonJS).
///
/// A provider that stays CommonJS needs the default import too, when every
/// wildcard interop of it was esbuild's `__toESM` (or the namespace import
/// the unpacker wrote in its place). `__toESM` copies each property of
/// `module.exports` as a getter, so `ns.count` read the provider's current
/// value. A namespace import of a CommonJS module holds the names Node's
/// cjs-module-lexer finds, with the values they had when the provider
/// finished loading, so a later `exports.count = …` would not show. The
/// default import is `module.exports` itself: `ns.name` stays a member
/// read of it. Its `.default` follows the helper: for a provider that
/// never names `__esModule` the copy's `default` was `module.exports`,
/// so `ns.default` becomes the binding; for one marked `__esModule` the
/// copy's `default` was the provider's own `default` member, which
/// `ns.default` keeps reading. Any other provider is rewritten only when
/// the consumer reads no `.default`. The uses are the static member reads
/// the whole-value case accepts.
pub(crate) fn run_whole_value_wildcard_repair(
    module: &mut Module,
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
) {
    let Some(current_filename) = current_filename else {
        return;
    };
    let Some(consumer) = module_facts
        .get(current_filename)
        .map(|facts| &facts.require_edges)
    else {
        return;
    };
    if crate::rules::eval_utils::has_dynamic_scope_construct(module) {
        return;
    }
    let mut candidates = HashSet::default();
    let mut exports_objects = HashSet::default();
    // Default imports whose `.default` reads stay member reads.
    let mut member_defaults = HashSet::default();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        let [ImportSpecifier::Namespace(namespace)] = import.specifiers.as_slice() else {
            continue;
        };
        if import.type_only {
            continue;
        }
        let Some(source) = import.src.value.as_str() else {
            continue;
        };
        if !consumer.uses_only_wildcard_interop(source) {
            continue;
        }
        let Some(provider) = module_facts.get_from(Some(current_filename), source) else {
            continue;
        };
        let binding = binding_id(&namespace.local);
        let interface = ProviderInterface::of(provider);
        if interface.value == RequiredValue::CommonJs {
            if !consumer.uses_only_live_wildcard_interop(source) {
                continue;
            }
            let mut usage = MemberReadsOnly {
                binding: &binding,
                compatible: true,
            };
            module.visit_with(&mut usage);
            if !usage.compatible {
                continue;
            }
            if provider.never_names_es_module {
                candidates.insert(binding);
            } else if provider.marks_es_module || !reads_default_member(module, &binding) {
                member_defaults.insert(binding);
            }
            continue;
        }
        if !provider.never_names_es_module {
            continue;
        }
        match interface.value {
            RequiredValue::Default { marked: false } => {}
            RequiredValue::ExportsObject => {
                let mut usage = NeverWrittenThrough {
                    binding: &binding,
                    compatible: true,
                };
                module.visit_with(&mut usage);
                if usage.compatible {
                    exports_objects.insert(binding);
                }
                continue;
            }
            _ => continue,
        }
        let mut usage = MemberReadsOnly {
            binding: &binding,
            compatible: true,
        };
        module.visit_with(&mut usage);
        if usage.compatible {
            candidates.insert(binding);
        }
    }
    if candidates.is_empty() && exports_objects.is_empty() && member_defaults.is_empty() {
        return;
    }

    module.visit_mut_with(&mut DefaultReadToBinding {
        candidates: &candidates,
    });
    module.visit_mut_with(&mut DefaultReadToBinding {
        candidates: &exports_objects,
    });
    if candidates.is_empty() && member_defaults.is_empty() {
        return;
    }
    for item in &mut module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        let [ImportSpecifier::Namespace(namespace)] = import.specifiers.as_slice() else {
            continue;
        };
        let binding = binding_id(&namespace.local);
        if !candidates.contains(&binding) && !member_defaults.contains(&binding) {
            continue;
        }
        let local = namespace.local.clone();
        import.specifiers = vec![ImportSpecifier::Default(ImportDefaultSpecifier {
            span: DUMMY_SP,
            local,
        })];
    }
}

/// Whether `module` reads `.default` of `binding`.
fn reads_default_member(module: &Module, binding: &BindingId) -> bool {
    struct DefaultRead<'a> {
        binding: &'a BindingId,
        found: bool,
    }
    impl Visit for DefaultRead<'_> {
        fn visit_member_expr(&mut self, member: &MemberExpr) {
            if matches!(member.obj.as_ref(), Expr::Ident(object) if ident_matches_binding(object, self.binding))
                && matches!(&member.prop, MemberProp::Ident(property) if property.sym == "default")
            {
                self.found = true;
            }
            member.visit_children_with(self);
        }
    }
    let mut visitor = DefaultRead {
        binding,
        found: false,
    };
    module.visit_with(&mut visitor);
    visitor.found
}

/// Whether a binding is used only as the object of static member reads.
struct MemberReadsOnly<'a> {
    binding: &'a BindingId,
    compatible: bool,
}

impl MemberReadsOnly<'_> {
    fn is_binding(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::Ident(ident) if ident_matches_binding(ident, self.binding))
    }

    fn is_binding_member(&self, member: &MemberExpr) -> bool {
        self.is_binding(&member.obj)
    }
}

impl Visit for MemberReadsOnly<'_> {
    fn visit_import_decl(&mut self, _: &swc_core::ecma::ast::ImportDecl) {
        // The declaration is not a runtime use.
    }

    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if self.is_binding_member(member) {
            if !matches!(&member.prop, MemberProp::Ident(property) if property.sym != "__esModule")
            {
                self.compatible = false;
            }
            return;
        }
        member.visit_children_with(self);
    }

    fn visit_opt_chain_base(&mut self, base: &OptChainBase) {
        if matches!(base, OptChainBase::Member(member) if self.is_binding_member(member)) {
            self.compatible = false;
            return;
        }
        base.visit_children_with(self);
    }

    fn visit_assign_target(&mut self, target: &AssignTarget) {
        let written = match target {
            AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => {
                ident_matches_binding(&binding.id, self.binding)
            }
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => {
                self.is_binding_member(member)
            }
            _ => false,
        };
        if written {
            self.compatible = false;
            return;
        }
        target.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        let written = match update.arg.as_ref() {
            Expr::Member(member) => self.is_binding_member(member),
            expr => self.is_binding(expr),
        };
        if written {
            self.compatible = false;
            return;
        }
        update.visit_children_with(self);
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::Delete
            && matches!(unary.arg.as_ref(), Expr::Member(member) if self.is_binding_member(member))
        {
            self.compatible = false;
            return;
        }
        unary.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if ident_matches_binding(ident, self.binding) {
            self.compatible = false;
        }
    }
}

/// Whether a binding is never written through: not `ns.name = …`,
/// `ns.default = …`, `ns.default.name = …`, an update or a `delete` of one,
/// nor an assignment to `ns` itself.
struct NeverWrittenThrough<'a> {
    binding: &'a BindingId,
    compatible: bool,
}

impl NeverWrittenThrough<'_> {
    fn is_binding(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::Ident(ident) if ident_matches_binding(ident, self.binding))
    }

    /// `ns` or `ns.default`.
    fn is_value(&self, expr: &Expr) -> bool {
        self.is_binding(expr)
            || matches!(expr, Expr::Member(member) if self.is_binding(&member.obj)
                && matches!(&member.prop, MemberProp::Ident(property) if property.sym == "default"))
    }

    /// A member of `ns` or `ns.default`, or one of them.
    fn is_written(&self, expr: &Expr) -> bool {
        self.is_value(expr) || matches!(expr, Expr::Member(member) if self.is_value(&member.obj))
    }
}

impl Visit for NeverWrittenThrough<'_> {
    fn visit_assign_target(&mut self, target: &AssignTarget) {
        let written = match target {
            AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => {
                ident_matches_binding(&binding.id, self.binding)
            }
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => {
                self.is_written(&Expr::Member(member.clone()))
            }
            _ => false,
        };
        if written {
            self.compatible = false;
            return;
        }
        target.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        if self.is_written(&update.arg) {
            self.compatible = false;
            return;
        }
        update.visit_children_with(self);
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::Delete && self.is_written(&unary.arg) {
            self.compatible = false;
            return;
        }
        unary.visit_children_with(self);
    }
}

/// Rewrites `ns.default` of each candidate binding to the binding.
struct DefaultReadToBinding<'a> {
    candidates: &'a HashSet<BindingId>,
}

impl VisitMut for DefaultReadToBinding<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Member(member) = expr {
            if let (Expr::Ident(object), MemberProp::Ident(property)) =
                (member.obj.as_ref(), &member.prop)
            {
                if property.sym == "default" && self.candidates.contains(&binding_id(object)) {
                    *expr = Expr::Ident(object.clone());
                    return;
                }
            }
        }
        expr.visit_mut_children_with(self);
    }
}

/// Which uses beyond static member reads keep a binding a namespace candidate.
#[derive(Clone, Copy)]
struct UsagePolicy {
    allow_default_read: bool,
    allow_value_escape: bool,
    /// A `__esModule` read gives the same `undefined` on the namespace.
    allow_marker_read: bool,
}

/// Repair each synthesized default import for which `namespace_policy` gives
/// the uses a namespace import supports; `None` keeps the import.
fn repair_synthesized_default_imports(
    module: &mut Module,
    unresolved_mark: Mark,
    import_tags: &ImportTags,
    namespace_policy: impl Fn(&str, &BindingId) -> Option<UsagePolicy>,
) {
    let mut candidates = HashSet::default();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.type_only {
            continue;
        }
        let Some(source) = import.src.value.as_str() else {
            continue;
        };

        for specifier in &import.specifiers {
            let ImportSpecifier::Default(default) = specifier else {
                continue;
            };
            let binding = binding_id(&default.local);
            // Only an import `UnEsm` synthesized from a require (or merged
            // into one): an import the input wrote meant what it says.
            if !import_tags.is_synthesized(&binding) {
                continue;
            }
            let Some(policy) = namespace_policy(source, &binding) else {
                continue;
            };
            let transparent_aliases = collect_transparent_aliases(module, &binding);
            let mut usage = NamespaceCompatibleUsage::new(
                transparent_aliases,
                binding.clone(),
                unresolved_mark,
                policy,
            );
            module.visit_with(&mut usage);
            if usage.compatible && usage.has_meaningful_use {
                candidates.insert(binding);
            }
        }
    }

    if candidates.is_empty() {
        return;
    }

    let mut rewritten = Vec::with_capacity(module.body.len() + candidates.len());
    for item in std::mem::take(&mut module.body) {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(mut import)) = item else {
            rewritten.push(item);
            continue;
        };

        let Some(default_index) = import.specifiers.iter().position(|specifier| {
            matches!(specifier, ImportSpecifier::Default(default)
                if candidates.contains(&binding_id(&default.local)))
        }) else {
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
            continue;
        };
        let ImportSpecifier::Default(default) = import.specifiers.remove(default_index) else {
            unreachable!("the selected import specifier must remain a default import")
        };
        let namespace = ImportSpecifier::Namespace(ImportStarAsSpecifier {
            span: DUMMY_SP,
            local: default.local,
        });

        if import.specifiers.is_empty() {
            import.specifiers.push(namespace);
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
        } else {
            // `import * as ns, { value }` is invalid syntax. Keep any sibling
            // named specifiers in their original declaration and add a second
            // declaration for the repaired namespace edge.
            let mut namespace_import = import.clone();
            namespace_import.span = DUMMY_SP;
            namespace_import.specifiers = vec![namespace];
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(namespace_import)));
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
        }
    }
    module.body = rewritten;
}

/// Follow simple local aliases of a synthesized import. A namespace
/// object and `let alias = namespace` have the same identity and live-binding
/// behavior; treating the initializer as an arbitrary bare escape would keep a
/// known-invalid default import. A later unconditional replacement of the
/// alias ends this lifetime without mutating the imported namespace.
fn collect_transparent_aliases(module: &Module, root: &BindingId) -> HashSet<BindingId> {
    let mut aliases = HashSet::from_iter([root.clone()]);
    loop {
        let mut changed = false;
        for item in &module.body {
            let ModuleItem::Stmt(swc_core::ecma::ast::Stmt::Decl(swc_core::ecma::ast::Decl::Var(
                var,
            ))) = item
            else {
                continue;
            };
            for declarator in &var.decls {
                let Pat::Ident(alias) = &declarator.name else {
                    continue;
                };
                let Some(Expr::Ident(source)) = declarator.init.as_deref() else {
                    continue;
                };
                let alias = binding_id(&alias.id);
                if aliases.contains(&alias)
                    || !aliases
                        .iter()
                        .any(|target| ident_matches_binding(source, target))
                {
                    continue;
                }
                changed |= aliases.insert(alias);
            }
        }
        if !changed {
            return aliases;
        }
    }
}

struct NamespaceCompatibleUsage {
    targets: HashSet<BindingId>,
    all_targets: HashSet<BindingId>,
    resettable_aliases: HashSet<BindingId>,
    unresolved_mark: Mark,
    policy: UsagePolicy,
    compatible: bool,
    has_meaningful_use: bool,
    #[cfg(test)]
    call_visits: usize,
}

impl NamespaceCompatibleUsage {
    fn new(
        targets: HashSet<BindingId>,
        root: BindingId,
        unresolved_mark: Mark,
        policy: UsagePolicy,
    ) -> Self {
        let all_targets = targets.clone();
        let resettable_aliases = targets
            .iter()
            .filter(|target| **target != root)
            .cloned()
            .collect();
        Self {
            targets,
            all_targets,
            resettable_aliases,
            unresolved_mark,
            policy,
            compatible: true,
            has_meaningful_use: false,
            #[cfg(test)]
            call_visits: 0,
        }
    }

    fn is_target(&self, ident: &Ident) -> bool {
        self.targets
            .iter()
            .any(|target| ident_matches_binding(ident, target))
    }

    fn target_member(&self, member: &MemberExpr) -> bool {
        matches!(member.obj.as_ref(), Expr::Ident(ident) if self.is_target(ident))
    }

    fn direct_target_arg(&self, arg: &swc_core::ecma::ast::ExprOrSpread) -> bool {
        arg.spread.is_none()
            && matches!(arg.expr.as_ref(), Expr::Ident(ident) if self.is_target(ident))
    }

    fn is_object_method(&self, call: &CallExpr, method: &str) -> bool {
        let Callee::Expr(callee) = &call.callee else {
            return false;
        };
        let Expr::Member(member) = callee.as_ref() else {
            return false;
        };
        matches!(member.obj.as_ref(), Expr::Ident(object)
            if is_unresolved_ident(object, "Object", self.unresolved_mark))
            && matches!(&member.prop, MemberProp::Ident(property) if property.sym == method)
    }

    fn assignment_targets_binding(&self, target: &AssignTarget) -> bool {
        match target {
            AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) => self.is_target(&binding.id),
            AssignTarget::Simple(SimpleAssignTarget::Member(member)) => self.target_member(member),
            _ => false,
        }
    }

    fn replaces_alias(&self, assign: &AssignExpr) -> bool {
        assign.op == AssignOp::Assign
            && matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Ident(alias))
                if self.is_target(&alias.id)
                    && self.resettable_aliases.contains(&binding_id(&alias.id)))
    }

    fn top_level_alias_reset<'a>(&self, item: &'a ModuleItem) -> Option<(BindingId, &'a Expr)> {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            return None;
        };
        let Expr::Assign(assign) = strip_parens(&statement.expr) else {
            return None;
        };
        if assign.op != AssignOp::Assign {
            return None;
        }
        let AssignTarget::Simple(SimpleAssignTarget::Ident(binding)) = &assign.left else {
            return None;
        };
        let binding = binding_id(&binding.id);
        (self.targets.contains(&binding) && self.resettable_aliases.contains(&binding))
            .then_some((binding, assign.right.as_ref()))
    }
}

impl Visit for NamespaceCompatibleUsage {
    fn visit_module(&mut self, module: &Module) {
        for item in &module.body {
            if let Some((binding, right)) = self.top_level_alias_reset(item) {
                // The right-hand side still observes the namespace value. The
                // simple top-level assignment ends the transparent alias
                // lifetime only after that evaluation completes.
                right.visit_with(self);
                self.targets.remove(&binding);
            } else {
                item.visit_with(self);
            }
        }
    }

    fn visit_import_decl(&mut self, _: &swc_core::ecma::ast::ImportDecl) {
        // The declaration is not a runtime use.
    }

    fn visit_fn_decl(&mut self, declaration: &FnDecl) {
        // Function declarations are hoisted and may run before an alias reset
        // even when their textual position is after it. Check every declared
        // function against the original namespace lifetime; using more targets
        // here can only make the repair fail closed.
        let active_targets = std::mem::replace(&mut self.targets, self.all_targets.clone());
        declaration.visit_children_with(self);
        self.targets = active_targets;
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        #[cfg(test)]
        {
            self.call_visits += 1;
        }
        if self.is_object_method(call, "keys")
            && call.args.len() == 1
            && self.direct_target_arg(&call.args[0])
        {
            self.has_meaningful_use = true;
            return;
        }

        if self.is_object_method(call, "assign") && call.args.len() >= 2 {
            let mut accepted_source = false;
            for (index, arg) in call.args.iter().enumerate() {
                if index > 0 && self.direct_target_arg(arg) {
                    accepted_source = true;
                    self.has_meaningful_use = true;
                } else {
                    arg.visit_with(self);
                }
            }
            call.type_args.visit_with(self);
            // The arguments are visited; visiting the children again would
            // repeat them once per nesting level, and a left-deep
            // `Object.assign(Object.assign(...), ...)` chain would cost 2^depth.
            if !accepted_source {
                call.callee.visit_with(self);
            }
            return;
        }

        call.visit_children_with(self);
    }

    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        let transparent_alias = matches!(
            (&declarator.name, declarator.init.as_deref()),
            (Pat::Ident(alias), Some(Expr::Ident(source)))
                if self.is_target(&alias.id) && self.is_target(source)
        );
        if !transparent_alias {
            declarator.visit_children_with(self);
        }
    }

    fn visit_assign_expr(&mut self, assign: &AssignExpr) {
        if self.replaces_alias(assign) {
            // The alias variable gets another value; the namespace does not
            // change. The alias may still hold the namespace afterwards, so
            // its other uses are checked as before.
            assign.right.visit_with(self);
            return;
        }
        if self.assignment_targets_binding(&assign.left) {
            self.compatible = false;
            assign.right.visit_with(self);
            return;
        }
        assign.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        let targets_binding = match update.arg.as_ref() {
            Expr::Ident(ident) => self.is_target(ident),
            Expr::Member(member) => self.target_member(member),
            _ => false,
        };
        if targets_binding {
            self.compatible = false;
            return;
        }
        update.visit_children_with(self);
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::Delete
            && matches!(unary.arg.as_ref(), Expr::Member(member) if self.target_member(member))
        {
            self.compatible = false;
            return;
        }
        unary.visit_children_with(self);
    }

    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if self.target_member(member) {
            match &member.prop {
                MemberProp::Ident(property)
                    if (self.policy.allow_marker_read || property.sym != "__esModule")
                        && (self.policy.allow_default_read || property.sym != "default") =>
                {
                    self.has_meaningful_use = true;
                }
                // The key may name any export, so this observes no more than
                // passing the namespace on whole does.
                MemberProp::Computed(computed)
                    if self.policy.allow_value_escape
                        && (self.policy.allow_marker_read
                            || !matches!(strip_parens(&computed.expr), Expr::Lit(Lit::Str(key))
                                if key.value.as_str() == Some("__esModule"))) =>
                {
                    self.has_meaningful_use = true;
                    computed.expr.visit_with(self);
                }
                _ => self.compatible = false,
            }
            return;
        }
        member.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if self.is_target(ident) {
            if self.policy.allow_value_escape {
                // The escape may observe or mutate identity or extensibility,
                // which an ESM namespace fixes. The default import it
                // replaces fails before any code runs, or binds a value that
                // is not the required `exports` object.
                self.has_meaningful_use = true;
            } else {
                // Any bare use not handled by the exact Object helpers above can
                // observe or mutate object identity/prototype/extensibility.
                self.compatible = false;
            }
        }
    }
}

/// Give webpack's namespace object of a provider that stays CommonJS a
/// namespace import, so `UnWebpackInterop` can lower it.
///
/// webpack compiles `import * as ns from "./p"` of a CommonJS provider to
/// `require.t(p, 2)` (or its cached form `c || (c = require.t(p, 2))`): an
/// object with a getter for each own key of `p`'s `exports` object, and
/// `default` set to that object. `UnWebpackInterop` lowers that to the
/// namespace import it was made from, but `UnEsm` gives a provider that
/// stays CommonJS a default import, `module.exports`. Node's namespace of
/// a CommonJS module is the object the source asked for: the names
/// cjs-module-lexer finds and `default` set to `module.exports`.
///
/// Only an import `UnEsm` synthesized from a require, of a provider the
/// facts prove stays CommonJS, is rewritten. When the binding is read only
/// as the first argument of `require.t(_, 2)`, its default specifier becomes
/// a namespace specifier. Otherwise a namespace specifier joins it under a
/// fresh name (`import p, * as p_namespace from "./p"`), and those arguments
/// read that name. Every other use keeps the default import.
pub(crate) fn run_commonjs_namespace_object_repair(
    module: &mut Module,
    module_facts: &ModuleFactsMap,
    current_filename: Option<&str>,
    unresolved_mark: Mark,
    import_tags: &ImportTags,
) {
    let Some(current_filename) = current_filename else {
        return;
    };
    if crate::rules::eval_utils::has_dynamic_scope_construct(module) {
        return;
    }
    let mut counts = NamespaceObjectArgs {
        unresolved_mark,
        counts: HashMap::default(),
    };
    module.visit_with(&mut counts);
    // Default imports with at least one `require.t(x, 2)`: whether every
    // reference is such an argument.
    let mut candidates: HashMap<BindingId, bool> = HashMap::default();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.type_only {
            continue;
        }
        let Some(source) = import.src.value.as_str() else {
            continue;
        };
        let stays_commonjs = module_facts
            .get_from(Some(current_filename), source)
            .is_some_and(|provider| {
                ProviderInterface::of(provider).value == RequiredValue::CommonJs
            });
        if !stays_commonjs {
            continue;
        }
        for specifier in &import.specifiers {
            let ImportSpecifier::Default(default) = specifier else {
                continue;
            };
            let binding = binding_id(&default.local);
            if !import_tags.is_synthesized(&binding) {
                continue;
            }
            let Some(&(refs, args)) = counts.counts.get(&binding) else {
                continue;
            };
            if args > 0 {
                candidates.insert(binding, refs == args);
            }
        }
    }
    if candidates.is_empty() {
        return;
    }

    let mut used_names = HashSet::default();
    module.visit_with(&mut AllNames {
        names: &mut used_names,
    });
    let mut renamed: HashMap<BindingId, Ident> = HashMap::default();
    let mut rewritten = Vec::with_capacity(module.body.len() + candidates.len());
    for item in std::mem::take(&mut module.body) {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(mut import)) = item else {
            rewritten.push(item);
            continue;
        };
        let Some((index, only_namespace)) =
            import
                .specifiers
                .iter()
                .enumerate()
                .find_map(|(index, specifier)| match specifier {
                    ImportSpecifier::Default(default) => candidates
                        .get(&binding_id(&default.local))
                        .map(|only| (index, *only)),
                    _ => None,
                })
        else {
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
            continue;
        };
        if !only_namespace {
            // `import p, * as ns from "./p"` is valid only with no named
            // specifiers; a separate declaration holds the namespace.
            let ImportSpecifier::Default(default) = &import.specifiers[index] else {
                unreachable!("the selected import specifier is a default import")
            };
            let name =
                fresh_name_from(&format!("{}_namespace", default.local.sym), &mut used_names);
            let local = fresh_binding_ident(name, DUMMY_SP);
            renamed.insert(binding_id(&default.local), local.clone());
            let mut namespace_import = import.clone();
            namespace_import.span = DUMMY_SP;
            namespace_import.specifiers = vec![ImportSpecifier::Namespace(ImportStarAsSpecifier {
                span: DUMMY_SP,
                local,
            })];
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(namespace_import)));
            continue;
        }
        let ImportSpecifier::Default(default) = import.specifiers.remove(index) else {
            unreachable!("the selected import specifier is a default import")
        };
        let namespace = ImportSpecifier::Namespace(ImportStarAsSpecifier {
            span: DUMMY_SP,
            local: default.local,
        });
        if import.specifiers.is_empty() {
            import.specifiers.push(namespace);
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
        } else {
            let mut namespace_import = import.clone();
            namespace_import.span = DUMMY_SP;
            namespace_import.specifiers = vec![namespace];
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(namespace_import)));
            rewritten.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
        }
    }
    module.body = rewritten;
    if !renamed.is_empty() {
        module.visit_mut_with(&mut NamespaceObjectArgRewriter {
            unresolved_mark,
            renamed: &renamed,
        });
    }
}

/// `require.t(_, 2)` with the free `require`: webpack's namespace object of
/// a CommonJS module.
fn is_namespace_object_call(call: &CallExpr, unresolved_mark: Mark) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    matches!(strip_parens(callee), Expr::Member(member)
        if matches!(member.obj.as_ref(), Expr::Ident(id)
            if is_unresolved_ident(id, "require", unresolved_mark))
            && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym == "t"))
        && matches!(call.args.as_slice(), [first, mode]
            if first.spread.is_none()
                && mode.spread.is_none()
                && matches!(strip_parens(&mode.expr), Expr::Lit(Lit::Num(mode)) if mode.value == 2.0))
}

/// For each binding: its references, and how many of them are the first
/// argument of a `require.t(_, 2)` call.
struct NamespaceObjectArgs {
    unresolved_mark: Mark,
    counts: HashMap<BindingId, (usize, usize)>,
}

impl Visit for NamespaceObjectArgs {
    fn visit_import_decl(&mut self, _: &swc_core::ecma::ast::ImportDecl) {}

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if is_namespace_object_call(call, self.unresolved_mark) {
            if let Expr::Ident(base) = strip_parens(&call.args[0].expr) {
                self.counts.entry(binding_id(base)).or_default().1 += 1;
            }
        }
        call.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        self.counts.entry(binding_id(ident)).or_default().0 += 1;
    }

    fn visit_member_prop(&mut self, prop: &MemberProp) {
        if let MemberProp::Computed(computed) = prop {
            computed.visit_with(self);
        }
    }

    fn visit_prop_name(&mut self, prop: &swc_core::ecma::ast::PropName) {
        if let swc_core::ecma::ast::PropName::Computed(computed) = prop {
            computed.visit_with(self);
        }
    }
}

/// Every identifier name in the module, declared or referenced.
struct AllNames<'a> {
    names: &'a mut HashSet<Atom>,
}

impl Visit for AllNames<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        self.names.insert(ident.sym.clone());
    }
}

/// Points the first argument of each `require.t(x, 2)` at the namespace
/// import made for `x`.
struct NamespaceObjectArgRewriter<'a> {
    unresolved_mark: Mark,
    renamed: &'a HashMap<BindingId, Ident>,
}

impl VisitMut for NamespaceObjectArgRewriter<'_> {
    fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
        call.visit_mut_children_with(self);
        if !is_namespace_object_call(call, self.unresolved_mark) {
            return;
        }
        let Expr::Ident(base) = strip_parens(&call.args[0].expr) else {
            return;
        };
        if let Some(local) = self.renamed.get(&binding_id(base)) {
            *call.args[0].expr = Expr::Ident(local.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, FileName, Globals, SourceMap, GLOBALS};
    use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax};
    use swc_core::ecma::transforms::base::resolver;
    use swc_core::ecma::visit::VisitMutWith;

    use super::*;
    use crate::facts::{ExportFact, ExportKind, ModuleFacts};

    fn parse_consumer(cm: &Lrc<SourceMap>, source: &str) -> (Module, Mark) {
        let file = cm.new_source_file(
            FileName::Custom("consumer.js".into()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax::default()),
            Default::default(),
            StringInput::from(&*file),
            None,
        );
        let mut module = Parser::new_from(lexer)
            .parse_module()
            .expect("consumer should parse");
        let unresolved_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
        (module, unresolved_mark)
    }

    #[test]
    fn nested_object_assign_is_visited_once_per_call() {
        GLOBALS.set(&Globals::new(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let depth = 20;
            let mut chain = "{}".to_string();
            for level in 0..depth {
                chain = format!("Object.assign({chain}, {{ k{level}: 1 }})");
            }
            let source = format!(
                "import imported from \"./provider.js\";\nconsume(imported.alpha, {chain});\n"
            );
            let (module, unresolved_mark) = parse_consumer(&cm, &source);
            let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &module.body[0] else {
                panic!("expected leading import")
            };
            let ImportSpecifier::Default(default) = &import.specifiers[0] else {
                panic!("expected default import")
            };
            let binding = binding_id(&default.local);
            let mut usage = NamespaceCompatibleUsage::new(
                HashSet::from_iter([binding.clone()]),
                binding,
                unresolved_mark,
                UsagePolicy {
                    allow_default_read: true,
                    allow_value_escape: true,
                    allow_marker_read: false,
                },
            );

            module.visit_with(&mut usage);

            assert!(usage.compatible && usage.has_meaningful_use);
            assert_eq!(
                usage.call_visits,
                depth + 1,
                "each call is visited once: the chain plus `consume`"
            );
        });
    }

    #[test]
    fn hoisted_function_after_alias_reset_is_checked_against_the_original_lifetime() {
        GLOBALS.set(&Globals::new(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let source = r#"
import imported from "./provider.js";
let provider = imported;
const before = provider.alpha;
mutateProvider();
provider = { alpha: 2 };
function mutateProvider() {
    provider.alpha = 3;
}
consume(before, provider.alpha);
"#;
            let (mut module, unresolved_mark) = parse_consumer(&cm, source);
            let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &module.body[0] else {
                panic!("expected leading import")
            };
            let ImportSpecifier::Default(default) = &import.specifiers[0] else {
                panic!("expected default import")
            };
            // As if `UnEsm` had made the import from a require.
            let mut tags = ImportTags::default();
            tags.insert(binding_id(&default.local), DUMMY_SP);

            let mut facts = ModuleFactsMap::new();
            facts.insert(
                "provider.js",
                ModuleFacts {
                    exports: vec![ExportFact {
                        exported: "alpha".into(),
                        local: Some("alpha".into()),
                        kind: ExportKind::Named,
                    }],
                    ..Default::default()
                },
            );

            run_provider_namespace_repair(
                &mut module,
                &facts,
                Some("consumer.js"),
                unresolved_mark,
                true,
                &tags,
            );

            let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &module.body[0] else {
                panic!("expected leading import")
            };
            assert!(
                matches!(import.specifiers.first(), Some(ImportSpecifier::Default(_))),
                "the hoisted mutation can run before the alias reset, so repair must fail closed"
            );
        });
    }
}
