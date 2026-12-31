//! Scope-hoisted module extraction from the entry items.

use swc_core::atoms::Atom;
use swc_core::common::sync::Lrc;
use swc_core::common::{Mark, SourceMap, Span, Spanned};
use swc_core::ecma::ast::{
    ArrowExpr, CallExpr, Callee, ClassDecl, Decl, ExportDecl, ExportSpecifier, Expr, ExprStmt,
    FnDecl, Function, Ident, MemberExpr, MemberProp, ModuleDecl, ModuleExportName, ModuleItem, Pat,
    Stmt, VarDeclarator,
};
use swc_core::ecma::visit::{Visit, VisitWith};

use crate::collections::{HashMap, HashSet};
use crate::rules::rename_utils::{rename_bindings, BindingRename};
use crate::unpacker::emit_esm::{
    make_named_export_stmt, make_named_export_stmt_with_aliases,
    make_named_import_stmt_with_aliases,
};
use crate::unpacker::{
    module_item_declared_binding_ids, module_items_have_top_level_await, spans_byte_ranges,
    BindingId, SourcePositions, UnpackedModule,
};
use crate::utils::paren::strip_parens;

use super::bindings::{
    add_factory_atom_import, atom_to_filename_binding_map, atom_to_module_binding_map,
    build_item_binding_infos, collect_external_imports, exact_write_bindings_for_item,
    filter_item_excluding_bindings, ident_atoms_in, item_binding_info_for,
    module_item_import_binding_ids, scope_write_atoms_for_item, unresolved_candidate_references,
    ExternalImport, ItemBindingInfo,
};
use super::external_requires::{without_externals, ExternalRequires};
use super::factories::binding_filename;
use super::lazy_import::LazyModule;
use super::scope_boundaries::{
    collect_scope_hoisted_boundaries, detect_export_helper, find_last_module_end,
    is_scope_support_declaration_for_binding, removable_export_helper_dependency_indices,
    ScopeHoistedBoundary,
};
use super::synthesis::{
    dedup_filename, emit_items, entry_link_imported_name, filter_item_to_owned_bindings,
    make_external_import_stmt, make_namespace_define_property_items, make_namespace_object_decl,
    relative_import_path, reserve_import_atom, retain_owned_support_source_items,
    scope_owned_support_decl_items, try_promote_scope_export, ScopeExportPromotion,
};

/// Base name of the file that holds the code in front of the first namespace.
/// The bundle has no name for it: it is every module that the bundler gave no
/// namespace object, and the other modules import from it.
const FRONT_MODULE_NAME: &str = "shared";

/// Metadata collected during the first pass over scope-hoisted boundaries.
#[derive(Clone)]
struct ScopeNamespaceExport {
    namespace_binding: BindingId,
    pub(super) export_entries: Vec<(Atom, BindingId)>,
}

#[derive(Clone)]
struct ScopeModuleMeta {
    namespaces: Vec<ScopeNamespaceExport>,
    body_indices: Vec<usize>,
    owned_support_bindings: HashSet<BindingId>,
    /// The module's own copies of the bundle's external `require`s and
    /// their helpers (see `external_requires`), also in
    /// `declared_bindings`.
    external_items: Vec<ModuleItem>,
    pub(super) exported_bindings: HashSet<BindingId>,
    exported_atoms: HashSet<Atom>,
    pub(super) declared_bindings: HashSet<BindingId>,
    local_import_bindings: HashSet<BindingId>,
    pub(super) referenced_bindings: HashSet<BindingId>,
    written_atoms: HashSet<Atom>,
    pub(super) referenced_atoms: HashSet<Atom>,
    pub(super) filename: String,
    pub(super) id: String,
    /// `(public name, local)` exports of a module loaded only through a
    /// lowered `import()` (see `lazy_import`): its namespace is what the
    /// `import()` returns, so it exports the `__export` names instead of
    /// local bindings.
    public_exports: Option<Vec<(Atom, Atom)>>,
}

impl ScopeModuleMeta {
    /// Whether the module's own code uses its namespace object, as esbuild's
    /// `__reExport(entry_exports, __toESM(require_x()))` for `export * from`
    /// a CommonJS module does. Such a module defines the object before its
    /// body runs, and every other user imports that one object: a copy built
    /// elsewhere would miss what the module's code adds to it.
    fn owns_namespace(&self, namespace: &BindingId) -> bool {
        self.public_exports.is_none() && self.referenced_bindings.contains(namespace)
    }
}

pub(super) struct ScopeExtractionRefs<'a> {
    pub(super) factory_referenced: &'a HashSet<BindingId>,
    pub(super) factory_preassigned_bindings: &'a HashMap<BindingId, String>,
    pub(super) factory_importable_bindings: &'a HashMap<BindingId, String>,
    pub(super) drop_unowned_helper_sibling_indices: &'a HashSet<usize>,
    pub(super) lazy_modules: &'a [LazyModule],
    /// The bundle's `__toESM`.
    pub(super) to_esm_helpers: &'a HashSet<BindingId>,
    pub(super) unresolved_mark: Mark,
    pub(super) positions: SourcePositions,
}

fn merge_conflicting_factory_scope_metas(
    metas: &mut Vec<ScopeModuleMeta>,
    factory_preassigned_by_atom: &HashMap<Atom, (BindingId, String)>,
) {
    if metas.len() < 2 {
        return;
    }

    // A lazy init factory can seed mutable bindings that are later assigned by
    // different scope modules. Those modules must stay in one synthetic ESM
    // file with the factory, otherwise one writer would assign to an import.
    let mut writer_modules_by_factory: HashMap<String, Vec<usize>> = HashMap::default();
    for (mi, meta) in metas.iter().enumerate() {
        let mut factories = HashSet::default();
        for atom in &meta.written_atoms {
            let Some((_, factory_filename)) = factory_preassigned_by_atom.get(atom) else {
                continue;
            };
            if *factory_filename != meta.filename {
                factories.insert(factory_filename.clone());
            }
        }
        for factory_filename in factories {
            writer_modules_by_factory
                .entry(factory_filename)
                .or_default()
                .push(mi);
        }
    }

    let mut adjacency: Vec<HashSet<usize>> = vec![HashSet::default(); metas.len()];
    for writers in writer_modules_by_factory.values_mut() {
        writers.sort_unstable();
        writers.dedup();
        if writers.len() < 2 {
            continue;
        }
        let first = writers[0];
        for &writer in &writers[1..] {
            adjacency[first].insert(writer);
            adjacency[writer].insert(first);
        }
    }

    if adjacency.iter().all(HashSet::is_empty) {
        return;
    }

    let mut group_by_first: HashMap<usize, Vec<usize>> = HashMap::default();
    let mut member_to_first: HashMap<usize, usize> = HashMap::default();
    let mut visited = vec![false; metas.len()];
    for start in 0..metas.len() {
        if visited[start] {
            continue;
        }
        let mut stack = vec![start];
        let mut group = Vec::new();
        visited[start] = true;
        while let Some(current) = stack.pop() {
            group.push(current);
            for &next in &adjacency[current] {
                if visited[next] {
                    continue;
                }
                visited[next] = true;
                stack.push(next);
            }
        }
        if group.len() < 2 {
            continue;
        }
        group.sort_unstable();
        let first = group[0];
        for &member in &group {
            member_to_first.insert(member, first);
        }
        group_by_first.insert(first, group);
    }

    if group_by_first.is_empty() {
        return;
    }

    let original = metas.clone();
    let mut merged = Vec::new();
    for index in 0..original.len() {
        if member_to_first
            .get(&index)
            .is_some_and(|first| *first != index)
        {
            continue;
        }
        if let Some(group) = group_by_first.get(&index) {
            merged.push(merge_scope_meta_group(&original, group));
        } else {
            merged.push(original[index].clone());
        }
    }
    *metas = merged;
}

fn lazy_module_for<'a>(
    refs: &ScopeExtractionRefs<'a>,
    namespace: &BindingId,
) -> Option<&'a LazyModule> {
    refs.lazy_modules
        .iter()
        .find(|lazy| lazy.namespace == *namespace)
}

fn is_lazy_namespace(refs: &ScopeExtractionRefs<'_>, namespace: &BindingId) -> bool {
    lazy_module_for(refs, namespace).is_some()
}

fn merge_scope_meta_group(metas: &[ScopeModuleMeta], group: &[usize]) -> ScopeModuleMeta {
    // A lazily loaded module writes only bindings no other module reads, so
    // it never shares state with another scope module.
    debug_assert!(group
        .iter()
        .all(|&index| metas[index].public_exports.is_none()));
    let mut merged = metas[group[0]].clone();
    for &index in &group[1..] {
        let meta = &metas[index];
        merged.namespaces.extend(meta.namespaces.clone());
        merged
            .body_indices
            .extend(meta.body_indices.iter().copied());
        merged
            .owned_support_bindings
            .extend(meta.owned_support_bindings.iter().cloned());
        merged
            .exported_bindings
            .extend(meta.exported_bindings.iter().cloned());
        merged
            .exported_atoms
            .extend(meta.exported_atoms.iter().cloned());
        merged
            .declared_bindings
            .extend(meta.declared_bindings.iter().cloned());
        merged
            .local_import_bindings
            .extend(meta.local_import_bindings.iter().cloned());
        merged
            .referenced_bindings
            .extend(meta.referenced_bindings.iter().cloned());
        merged
            .written_atoms
            .extend(meta.written_atoms.iter().cloned());
        merged
            .referenced_atoms
            .extend(meta.referenced_atoms.iter().cloned());
    }
    merged.body_indices.sort_unstable();
    merged.body_indices.dedup();
    merged
}

/// Extract scope-hoisted modules from entry items.
/// Returns (extracted_modules, remaining_entry_items, binding_to_filename).
///
/// After partitioning items into per-module groups, this function
/// synthesizes ES import/export statements so that cross-module
/// references (which the bundler resolved via direct bindings) are
/// represented as standard module edges.
///
/// `seen_lower` is the shared case-insensitive filename set, already
/// populated by factory modules.  Scope-hoisted filenames are probed
/// against it so they never collide with factories or each other.
///
/// `factory_referenced` contains all bindings referenced by factory modules.
/// These are included in export expansion so scope-hoisted modules export
/// bindings that factories need.  The returned `binding_to_filename` map
/// lets callers synthesize imports in factory modules.
/// Everything `extract_scope_hoisted_modules` returns to the caller.
#[derive(Default)]
pub(super) struct ScopeExtractionResult {
    pub(super) modules: Vec<UnpackedModule>,
    pub(super) remaining_entry: Vec<ModuleItem>,
    pub(super) binding_to_filename: HashMap<BindingId, String>,
    pub(super) module_already_imports: HashMap<String, HashSet<BindingId>>,
    pub(super) module_local_atoms: HashMap<String, HashSet<Atom>>,
    pub(super) module_referenced_atoms: HashMap<String, HashSet<Atom>>,
    /// Every identifier name each emitted module mentions, free references
    /// included: names a helper later synthesized into the module must avoid.
    pub(super) module_mentioned_atoms: HashMap<String, HashSet<Atom>>,
    pub(super) scope_claimed_factory_bindings: HashMap<BindingId, String>,
    /// Entry bindings imported from the entry under another name; see
    /// `synthesis::entry_link_imported_name`.
    pub(super) entry_link_export_names: HashMap<Atom, Atom>,
    /// Namespace objects an initializer's file declares and exports, by
    /// namespace binding (see `initializer_owned_namespaces`).
    pub(super) initializer_namespaces: HashMap<BindingId, InitializerNamespace>,
}

/// A namespace object that a lazily initialized module's initializer file
/// owns: the file declares it, defines its getters, and exports it.
pub(super) struct InitializerNamespace {
    pub(super) filename: String,
    /// `(export name, local binding)` pairs of the bundle's `__export` call.
    pub(super) export_entries: Vec<(Atom, BindingId)>,
}

/// Module-level facts collected before any item is moved out of the entry.
struct ScopeMetadata {
    pub(super) export_helper_index: usize,
    export_helper: BindingId,
    pub(super) item_infos: Vec<ItemBindingInfo>,
    pub(super) top_level_bindings: HashSet<BindingId>,
    pub(super) top_level_atoms: HashSet<Atom>,
    pub(super) external_imports: HashMap<BindingId, ExternalImport>,
    pub(super) boundaries: Vec<ScopeHoistedBoundary>,
    /// The bundle has no top-level `await`, so the entry finishes evaluating
    /// before any module that only `import()` loads runs.
    pub(super) entry_evaluates_synchronously: bool,
    /// The items in front of the first namespace that are a module of their
    /// own (see `front_module_items`).
    front_module: Option<Vec<usize>>,
}

/// Output of the partition pass: per-module metadata plus which entry items
/// each scope-hoisted module consumed.
struct ScopePartition<'b> {
    pub(super) source_slots: Vec<Option<ModuleItem>>,
    /// The first form of every slot changed since the partition began, to
    /// start over with another layout.
    original_slots: HashMap<usize, ModuleItem>,
    metas: Vec<ScopeModuleMeta>,
    consumed: HashSet<usize>,
    consumed_ns: Vec<(usize, usize, &'b ScopeHoistedBoundary)>,
    removable_export_helper_indices: HashSet<usize>,
    reference_candidate_atoms: HashSet<Atom>,
}

impl ScopePartition<'_> {
    /// The items the partition was made from.
    fn into_source_items(mut self) -> Vec<ModuleItem> {
        for (index, item) in self.original_slots {
            self.source_slots[index] = Some(item);
        }
        self.source_slots
            .into_iter()
            .map(|slot| slot.expect("a planned slot is only changed after it is saved"))
            .collect()
    }
}

/// Keeps the first form of slot `index` before a planning step changes it.
fn save_slot(
    original_slots: &mut HashMap<usize, ModuleItem>,
    source_slots: &[Option<ModuleItem>],
    index: usize,
) {
    if let Some(item) = &source_slots[index] {
        original_slots.entry(index).or_insert_with(|| item.clone());
    }
}

/// The index of the front module. It is the only module without a namespace.
fn front_module_index(metadata: &ScopeMetadata, metas: &[ScopeModuleMeta]) -> Option<usize> {
    let first = metas.first()?;
    (metadata.front_module.is_some() && first.namespaces.is_empty()).then_some(0)
}

struct ScopeBindingMaps {
    factory_preassigned_by_atom: HashMap<Atom, (BindingId, String)>,
    binding_to_module: HashMap<BindingId, usize>,
    pub(super) decl_index_by_binding: HashMap<BindingId, usize>,
    /// Namespaces of initializer-only modules, mapped to the initializer's
    /// file (see `initializer_owned_namespaces`).
    initializer_namespaces: HashMap<BindingId, String>,
}

struct ScopeImportExportMaps {
    remaining_indices: Vec<usize>,
    entry_referenced: HashSet<BindingId>,
    /// Bindings that stay in the synthetic entry (remaining declarations and
    /// restorable namespace objects) but are referenced by a scope module.
    /// Each needs an `import ... from "./entry.js"` in the consumer and an
    /// `export` from the entry.
    scope_needed_entry_bindings: HashSet<BindingId>,
    /// Entry reads proven safe for each consumer, independently of siblings.
    scope_entry_imports: Vec<HashSet<BindingId>>,
    /// Entry bindings each module uses but cannot import from the entry.
    unlinked_entry_bindings: Vec<HashSet<BindingId>>,
    effective_exports: Vec<HashSet<Atom>>,
    pub(super) binding_to_filename: HashMap<BindingId, String>,
    pub(super) scope_claimed_factory_bindings: HashMap<BindingId, String>,
    factory_binding_filename_by_atom: HashMap<Atom, (BindingId, String)>,
    pub(super) binding_filename_by_atom: HashMap<Atom, (BindingId, String)>,
    filename_to_module: HashMap<String, usize>,
    binding_module_by_atom: HashMap<Atom, (BindingId, usize)>,
    /// Export names the remaining entry items already declare.
    entry_exports: EntryExportNames,
    /// Entry bindings that other modules import from the entry, keyed by
    /// atom, whose own name is already one of the entry's export names for a
    /// different binding, mapped to the name importers use: the binding's
    /// existing export alias, or a fresh name the entry exports it under.
    entry_link_export_names: HashMap<Atom, Atom>,
}

#[derive(Default)]
struct EntryExportNames {
    /// Local atoms exported under their own name (`export { ns_a }`,
    /// `export const x`): importable as `import { ns_a }`. An aliased
    /// export (`export { ns_a as math }`) is not.
    direct: HashSet<Atom>,
    /// Every name the items export, aliased or not.
    all: HashSet<Atom>,
    /// Local atoms the items export only under other names
    /// (`export { t as Gamma }`), with the smallest such name.
    aliased: HashMap<Atom, Atom>,
}

fn entry_export_names<'a>(items: impl Iterator<Item = &'a ModuleItem>) -> EntryExportNames {
    let mut names = EntryExportNames::default();
    let export_name = |name: &ModuleExportName| match name {
        ModuleExportName::Ident(id) => Some(id.sym.clone()),
        ModuleExportName::Str(_) => None,
    };
    for item in items {
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(_)) => {
                for (atom, _) in module_item_declared_binding_ids(item) {
                    names.direct.insert(atom.clone());
                    names.all.insert(atom);
                }
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportNamed(named)) => {
                for specifier in &named.specifiers {
                    match specifier {
                        ExportSpecifier::Named(n) => {
                            let orig = export_name(&n.orig);
                            let exported = match &n.exported {
                                Some(exported) => export_name(exported),
                                None => orig.clone(),
                            };
                            if let Some(exported) = exported {
                                if let (None, Some(orig)) = (&named.src, orig) {
                                    if orig == exported {
                                        names.direct.insert(orig);
                                    } else {
                                        names
                                            .aliased
                                            .entry(orig)
                                            .and_modify(|name| {
                                                if exported < *name {
                                                    *name = exported.clone();
                                                }
                                            })
                                            .or_insert_with(|| exported.clone());
                                    }
                                }
                                names.all.insert(exported);
                            }
                        }
                        ExportSpecifier::Namespace(ns) => {
                            names.all.extend(export_name(&ns.name));
                        }
                        ExportSpecifier::Default(default) => {
                            names.all.insert(default.exported.sym.clone());
                        }
                    }
                }
            }
            ModuleItem::ModuleDecl(
                ModuleDecl::ExportDefaultDecl(_) | ModuleDecl::ExportDefaultExpr(_),
            ) => {
                names.all.insert("default".into());
            }
            _ => {}
        }
    }
    for atom in &names.direct {
        names.aliased.remove(atom);
    }
    names
}

struct ScopeEmittedModules {
    pub(super) modules: Vec<UnpackedModule>,
    pub(super) module_local_atoms: HashMap<String, HashSet<Atom>>,
    pub(super) module_referenced_atoms: HashMap<String, HashSet<Atom>>,
    pub(super) module_mentioned_atoms: HashMap<String, HashSet<Atom>>,
}

pub(super) fn extract_scope_hoisted_modules(
    analysis_items: &[ModuleItem],
    source_items: Vec<ModuleItem>,
    seen_lower: &mut HashSet<String>,
    cm: Lrc<SourceMap>,
    refs: ScopeExtractionRefs<'_>,
) -> ScopeExtractionResult {
    debug_assert_eq!(analysis_items.len(), source_items.len());

    let Some(mut metadata) = collect_scope_metadata(analysis_items, &source_items) else {
        return ScopeExtractionResult {
            remaining_entry: source_items,
            ..Default::default()
        };
    };

    let external_requires = ExternalRequires::collect(
        analysis_items,
        &source_items,
        &metadata.item_infos,
        refs.to_esm_helpers,
        refs.unresolved_mark,
    );
    let mut source_items = source_items;
    let (mut partition, maps, owned_support_source_items, ie) = loop {
        let reserved_names = seen_lower.clone();
        let mut partition =
            partition_scope_modules(analysis_items, source_items, seen_lower, &metadata, &refs);
        let mut maps = build_scope_binding_maps(&mut partition.metas, &metadata, &refs);
        let owned_support_source_items =
            adopt_scope_support_decls(analysis_items, &metadata, &mut partition, &mut maps, &refs);
        // Hoisted support declarations are adopted after the initial partition.
        // Their writes can reveal additional modules that must share ownership of
        // one lazy factory's mutable state, so repeat the conflict merge with the
        // complete write inventory and rebuild the module index.
        merge_conflicting_factory_scope_metas(
            &mut partition.metas,
            &maps.factory_preassigned_by_atom,
        );
        maps.binding_to_module = scope_binding_to_module(&partition.metas);
        maps.initializer_namespaces =
            initializer_owned_namespaces(&metadata.boundaries, &partition.metas, &maps, &refs);
        copy_external_requires(
            analysis_items,
            &metadata,
            &external_requires,
            &mut partition,
            &maps,
            &refs,
        );
        let ie = compute_scope_imports_exports(analysis_items, &metadata, &partition, &maps, &refs);
        let Some(relayout) =
            relayout_for_unlinked_bindings(analysis_items, &metadata, &partition, &ie, &refs)
        else {
            break (partition, maps, owned_support_source_items, ie);
        };
        source_items = partition.into_source_items();
        *seen_lower = reserved_names;
        match relayout {
            ScopeRelayout::FrontModule(items) => metadata.front_module = Some(items),
            ScopeRelayout::KeepInEntry(namespaces) => {
                for boundary in &mut metadata.boundaries {
                    boundary.kept_in_entry |= namespaces.contains(&boundary.ns_binding);
                }
            }
        }
        if metadata
            .boundaries
            .iter()
            .all(|boundary| boundary.kept_in_entry)
        {
            return ScopeExtractionResult {
                remaining_entry: source_items,
                ..Default::default()
            };
        }
    };
    let emitted = emit_scope_modules(
        cm,
        &metadata,
        &mut partition,
        &maps,
        &ie,
        &owned_support_source_items,
        &refs,
    );
    let (module_already_imports, remaining_entry) =
        build_scope_entry(&metadata, &mut partition, &maps, &ie, &refs);
    let initializer_namespaces = metadata
        .boundaries
        .iter()
        .filter_map(|boundary| {
            let filename = maps.initializer_namespaces.get(&boundary.ns_binding)?;
            Some((
                boundary.ns_binding.clone(),
                InitializerNamespace {
                    filename: filename.clone(),
                    export_entries: boundary.export_entries.clone(),
                },
            ))
        })
        .collect();

    ScopeExtractionResult {
        initializer_namespaces,
        modules: emitted.modules,
        remaining_entry,
        binding_to_filename: ie.binding_to_filename,
        module_already_imports,
        module_local_atoms: emitted.module_local_atoms,
        module_referenced_atoms: emitted.module_referenced_atoms,
        module_mentioned_atoms: emitted.module_mentioned_atoms,
        scope_claimed_factory_bindings: ie.scope_claimed_factory_bindings,
        entry_link_export_names: ie.entry_link_export_names,
    }
}

/// What to change when a scope module uses entry bindings it cannot import.
enum ScopeRelayout {
    /// Put these items in front of the first namespace into a module.
    FrontModule(Vec<usize>),
    /// Leave the modules of these namespaces in the entry.
    KeepInEntry(HashSet<BindingId>),
}

/// The next layout to try when a scope module uses entry bindings that no
/// import can give it: the entry imports the module, so the module runs
/// before the entry initializes them.
///
/// The code those modules need normally stands in front of the first
/// namespace: the modules of the bundle that no namespace marks. As a module
/// that the others import, it runs first, as in the bundle. When it cannot be
/// one, or a module still has such a binding, the module stays in the entry,
/// where the bundle has it.
///
/// `None` when every binding is linked, or when no other layout is possible.
/// A module that a factory uses, or that writes a factory's state, does not
/// move back, and neither does one an `import()` names.
fn relayout_for_unlinked_bindings(
    analysis_items: &[ModuleItem],
    metadata: &ScopeMetadata,
    partition: &ScopePartition<'_>,
    ie: &ScopeImportExportMaps,
    refs: &ScopeExtractionRefs<'_>,
) -> Option<ScopeRelayout> {
    let unlinked = &ie.unlinked_entry_bindings;
    if unlinked.iter().all(HashSet::is_empty) {
        return None;
    }
    if metadata.front_module.is_none() {
        if let Some(front) = front_module_items(analysis_items, metadata, refs) {
            let initialized_first: HashSet<&BindingId> = front
                .iter()
                .flat_map(|&index| &metadata.item_infos[index].declared)
                .collect();
            // An entry function that reads only this code can then be called
            // by any module.
            let callable = self_contained_entry_functions(
                &ie.remaining_indices,
                analysis_items,
                &metadata.item_infos,
                |binding| {
                    metadata.external_imports.contains_key(binding)
                        || initialized_first.contains(binding)
                },
            );
            if unlinked
                .iter()
                .flatten()
                .any(|binding| initialized_first.contains(binding) || callable.contains(binding))
            {
                return Some(ScopeRelayout::FrontModule(front));
            }
        }
    }

    let factory_state: HashSet<&Atom> = refs
        .factory_preassigned_bindings
        .keys()
        .map(|(atom, _)| atom)
        .collect();
    let namespaces: HashSet<BindingId> = partition
        .metas
        .iter()
        .zip(unlinked)
        .filter(|(meta, names)| {
            !names.is_empty()
                && meta.public_exports.is_none()
                && meta
                    .declared_bindings
                    .iter()
                    .chain(meta.namespaces.iter().map(|ns| &ns.namespace_binding))
                    .all(|binding| !refs.factory_referenced.contains(binding))
                && meta
                    .written_atoms
                    .iter()
                    .all(|atom| !factory_state.contains(atom))
        })
        .flat_map(|(meta, _)| &meta.namespaces)
        .map(|namespace| namespace.namespace_binding.clone())
        .collect();
    (!namespaces.is_empty()).then_some(ScopeRelayout::KeepInEntry(namespaces))
}

/// The items in front of the first namespace that form a module which runs
/// before every other one, or `None` when they cannot.
///
/// They may use nothing declared behind them: an import of it would make its
/// module run first. A factory they call counts as using what any factory
/// reads. Nothing behind them may write what they declare, since an import is
/// read-only, or write a factory's state together with them, since all
/// writers of it share one module. The bundle's own `exports` belongs to the
/// entry, so only a statement that defines a property of it may be in front;
/// it stays in the entry, like an `import` declaration.
fn front_module_items(
    analysis_items: &[ModuleItem],
    metadata: &ScopeMetadata,
    refs: &ScopeExtractionRefs<'_>,
) -> Option<Vec<usize>> {
    let start = metadata.boundaries[0].ns_decl_index;
    let (front, behind) = metadata.item_infos.split_at(start);
    let mut moved = Vec::new();
    for (index, item) in analysis_items[..start].iter().enumerate() {
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(_)) => {}
            ModuleItem::ModuleDecl(_) => return None,
            ModuleItem::Stmt(stmt) if uses_bundle_exports(stmt, refs.unresolved_mark) => {
                if !defines_exports_property(stmt) {
                    return None;
                }
            }
            ModuleItem::Stmt(_) => moved.push(index),
        }
    }

    let factory_owned = |binding: &BindingId| {
        refs.factory_preassigned_bindings.contains_key(binding)
            || refs.factory_importable_bindings.contains_key(binding)
    };
    let declared_behind: HashSet<&BindingId> = behind
        .iter()
        .flat_map(|info| &info.declared)
        .filter(|binding| !refs.factory_preassigned_bindings.contains_key(*binding))
        .collect();
    let mut uses_factory = false;
    for binding in front.iter().flat_map(|info| &info.references) {
        if declared_behind.contains(binding) {
            return None;
        }
        uses_factory |= factory_owned(binding);
    }
    if uses_factory
        && refs
            .factory_referenced
            .iter()
            .any(|binding| declared_behind.contains(binding))
    {
        return None;
    }

    let writes = |items: &[ModuleItem]| -> HashSet<BindingId> {
        items
            .iter()
            .flat_map(|item| exact_write_bindings_for_item(item, &metadata.top_level_bindings))
            .collect()
    };
    let factory_files = |written: &HashSet<BindingId>| -> HashSet<&String> {
        written
            .iter()
            .filter_map(|binding| refs.factory_preassigned_bindings.get(binding))
            .collect()
    };
    let written_behind = writes(&analysis_items[start..]);
    let written_in_front = writes(&analysis_items[..start]);
    let read_only_across = front
        .iter()
        .flat_map(|info| &info.declared)
        .all(|binding| !written_behind.contains(binding))
        && written_in_front
            .iter()
            .all(|binding| !declared_behind.contains(binding));
    (read_only_across
        && factory_files(&written_in_front).is_disjoint(&factory_files(&written_behind)))
    .then_some(moved)
}

/// Whether `stmt` mentions the bundle's own `exports` or `module`.
fn uses_bundle_exports(stmt: &Stmt, unresolved_mark: Mark) -> bool {
    struct Finder {
        unresolved_mark: Mark,
        found: bool,
    }
    impl Visit for Finder {
        fn visit_ident(&mut self, ident: &Ident) {
            self.found |= matches!(&*ident.sym, "exports" | "module")
                && ident.ctxt.outer() == self.unresolved_mark;
        }
    }
    let mut finder = Finder {
        unresolved_mark,
        found: false,
    };
    stmt.visit_with(&mut finder);
    finder.found
}

/// `Object.defineProperty(exports, …)` as a statement.
fn defines_exports_property(stmt: &Stmt) -> bool {
    let Stmt::Expr(ExprStmt { expr, .. }) = stmt else {
        return false;
    };
    let Expr::Call(CallExpr {
        callee: Callee::Expr(callee),
        args,
        ..
    }) = &**expr
    else {
        return false;
    };
    matches!(&**callee, Expr::Member(MemberExpr { obj, prop: MemberProp::Ident(prop), .. })
        if matches!(&**obj, Expr::Ident(object) if object.sym == "Object")
            && prop.sym == "defineProperty")
        && args.first().is_some_and(
            |target| matches!(&*target.expr, Expr::Ident(ident) if ident.sym == "exports"),
        )
}

fn collect_scope_metadata(
    analysis_items: &[ModuleItem],
    source_items: &[ModuleItem],
) -> Option<ScopeMetadata> {
    let span = tracing::info_span!("esbuild: scope collect metadata");
    let _enter = span.enter();

    // Step 1: find the __export helper binding.
    let (export_helper_index, export_helper) = detect_export_helper(analysis_items)?;
    let item_infos = build_item_binding_infos(analysis_items);
    let top_level_bindings: HashSet<BindingId> = item_infos
        .iter()
        .flat_map(|info| info.declared.iter().cloned())
        .chain(
            analysis_items
                .iter()
                .flat_map(|item| module_item_import_binding_ids(item).into_iter()),
        )
        .collect();
    let top_level_atoms: HashSet<Atom> = top_level_bindings
        .iter()
        .map(|(atom, _)| atom.clone())
        .collect();
    let external_imports = collect_external_imports(analysis_items, source_items);

    // Step 2: find all (namespace_decl_index, export_call_index, ns_atom) triples.
    let boundaries = collect_scope_hoisted_boundaries(analysis_items, &export_helper);
    if boundaries.is_empty() {
        return None;
    }

    Some(ScopeMetadata {
        export_helper_index,
        export_helper,
        item_infos,
        top_level_bindings,
        top_level_atoms,
        external_imports,
        boundaries,
        entry_evaluates_synchronously: !module_items_have_top_level_await(analysis_items),
        front_module: None,
    })
}

fn partition_scope_modules<'b>(
    analysis_items: &[ModuleItem],
    source_items: Vec<ModuleItem>,
    seen_lower: &mut HashSet<String>,
    metadata: &'b ScopeMetadata,
    refs: &ScopeExtractionRefs<'_>,
) -> ScopePartition<'b> {
    let export_helper_index = metadata.export_helper_index;
    let item_infos = &metadata.item_infos;
    let top_level_bindings = &metadata.top_level_bindings;
    let top_level_atoms = &metadata.top_level_atoms;
    let boundaries = &metadata.boundaries;
    let factory_referenced = refs.factory_referenced;
    let factory_preassigned_bindings = refs.factory_preassigned_bindings;
    let factory_importable_bindings = refs.factory_importable_bindings;

    // Convert to Option<ModuleItem> so items can be moved out by index.
    let mut source_slots: Vec<Option<ModuleItem>> = source_items.into_iter().map(Some).collect();
    let mut original_slots: HashMap<usize, ModuleItem> = HashMap::default();

    // Step 3 (pass 1): partition items and collect per-module metadata.
    let span = tracing::info_span!("esbuild: scope partition modules", count = boundaries.len());
    let _enter = span.enter();
    let mut metas: Vec<ScopeModuleMeta> = Vec::new();
    let mut consumed: HashSet<usize> = HashSet::default();
    let scope_candidate_atoms: HashSet<Atom> = item_infos
        .iter()
        .flat_map(|info| info.declared.iter().map(|(atom, _)| atom.clone()))
        .collect();
    let factory_preassigned_set: HashSet<BindingId> =
        factory_preassigned_bindings.keys().cloned().collect();
    let factory_preassigned_atoms: HashSet<Atom> = factory_preassigned_bindings
        .keys()
        .map(|(atom, _)| atom.clone())
        .collect();
    let factory_preassigned_by_atom = atom_to_filename_binding_map(factory_preassigned_bindings);
    let mut reference_candidate_atoms = scope_candidate_atoms.clone();
    reference_candidate_atoms.extend(factory_preassigned_atoms.iter().cloned());
    reference_candidate_atoms.extend(
        factory_importable_bindings
            .keys()
            .map(|(atom, _)| atom.clone()),
    );

    // Track consumed namespace bindings so we can restore them for the entry.
    let mut consumed_ns: Vec<(usize, usize, &ScopeHoistedBoundary)> = Vec::new();

    let removable_export_helper_indices = removable_export_helper_dependency_indices(
        export_helper_index,
        analysis_items,
        item_infos,
        boundaries,
    );
    consumed.extend(removable_export_helper_indices.iter().copied());

    // Collect all factory-referenced atoms (not BindingIds) so we can use
    // them when finding the last module's end boundary.  This ensures private
    // helpers only referenced by factories are absorbed into the scope-hoisted
    // module rather than leaking into entry.js.
    let factory_referenced_atoms: HashSet<Atom> = factory_referenced
        .iter()
        .map(|(atom, _)| atom.clone())
        .collect();

    // The front module has no namespace; it comes first, as in the bundle.
    // Imports stay in the entry, and each module that reads one repeats it.
    let front = metadata.front_module.as_ref().map(|items| {
        let unconsumed = items
            .iter()
            .copied()
            .filter(|index| !consumed.contains(index));
        (None, unconsumed.collect())
    });
    let mut parts: Vec<(Option<&ScopeHoistedBoundary>, Vec<usize>)> = front.into_iter().collect();
    for (bi, boundary) in boundaries.iter().enumerate() {
        if boundary.kept_in_entry {
            continue;
        }
        let lazy_module = lazy_module_for(refs, &boundary.ns_binding);
        let start = boundary.ns_decl_index;
        let end = if bi + 1 < boundaries.len() {
            boundaries[bi + 1].ns_decl_index
        } else {
            find_last_module_end(
                analysis_items,
                item_infos,
                boundary.export_call_index + 1,
                &boundary.exported_bindings,
                &factory_referenced_atoms,
            )
        };
        // A lazily loaded module ends exactly at its inlined initializer
        // body, which belongs to it even where it references none of its
        // bindings (`init_dep()`); what follows is entry code.
        let end = match lazy_module.and_then(|lazy| lazy.last_item_span) {
            Some(last_span) => (start..analysis_items.len())
                .find(|&index| {
                    let span = analysis_items[index].span();
                    (span.lo.0, span.hi.0) == last_span
                })
                .map_or(end, |last| last + 1),
            None => end,
        };
        parts.push((Some(boundary), (start..end).collect()));
    }

    for (boundary, indices) in parts {
        let mut body_indices: Vec<usize> = Vec::new();
        let mut declared_bindings: HashSet<BindingId> = HashSet::default();
        let mut local_import_bindings: HashSet<BindingId> = HashSet::default();
        let mut referenced_bindings: HashSet<BindingId> = HashSet::default();
        let mut written_atoms: HashSet<Atom> = HashSet::default();
        let mut referenced_atoms: HashSet<Atom> = HashSet::default();

        for i in indices {
            consumed.insert(i);
            if boundary.is_some_and(|boundary| {
                i == boundary.ns_decl_index || i == boundary.export_call_index
            }) {
                continue;
            }
            let item_needs_filtering = item_infos[i].declared.iter().any(|id| {
                factory_preassigned_set.contains(id) || factory_preassigned_atoms.contains(&id.0)
            });
            let mut filtered_analysis_item = None;
            let mut filtered_info = None;
            if item_needs_filtering {
                let Some(item) = filter_item_excluding_bindings(
                    &analysis_items[i],
                    &factory_preassigned_set,
                    &factory_preassigned_atoms,
                ) else {
                    continue;
                };
                let filtered_source_item = source_slots[i]
                    .as_ref()
                    .and_then(|source_item| {
                        filter_item_excluding_bindings(
                            source_item,
                            &factory_preassigned_set,
                            &factory_preassigned_atoms,
                        )
                    })
                    .expect("source item should filter with analysis item");
                save_slot(&mut original_slots, &source_slots, i);
                source_slots[i] = Some(filtered_source_item);
                filtered_info = Some(item_binding_info_for(&item, top_level_bindings));
                filtered_analysis_item = Some(item);
            }
            let analysis_item_for_visits = filtered_analysis_item
                .as_ref()
                .unwrap_or(&analysis_items[i]);
            let info = filtered_info.as_ref().unwrap_or(&item_infos[i]);

            let item_referenced_atoms = unresolved_candidate_references(
                std::slice::from_ref(analysis_item_for_visits),
                &reference_candidate_atoms,
            );
            body_indices.push(i);
            declared_bindings.extend(info.declared.iter().cloned());
            local_import_bindings.extend(module_item_import_binding_ids(analysis_item_for_visits));
            referenced_bindings.extend(info.references.iter().cloned());
            // A factory's declaration has left the items, so the item's own
            // references miss it. The name is free in the item, so it is the
            // bundle's top-level binding.
            referenced_bindings.extend(
                item_referenced_atoms
                    .iter()
                    .filter_map(|atom| factory_preassigned_by_atom.get(atom))
                    .map(|(binding, _)| binding.clone()),
            );
            written_atoms.extend(scope_write_atoms_for_item(
                analysis_item_for_visits,
                top_level_bindings,
                top_level_atoms,
            ));
            referenced_atoms.extend(item_referenced_atoms);
        }

        if let Some(boundary) = boundary {
            consumed_ns.push((boundary.ns_decl_index, boundary.export_call_index, boundary));
        }

        if body_indices.is_empty() {
            continue;
        }

        let exported_bindings = boundary.map_or_else(HashSet::default, |boundary| {
            boundary.exported_bindings.clone()
        });
        let exported_atoms: HashSet<Atom> = exported_bindings
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect();

        let base_name = boundary.map_or(FRONT_MODULE_NAME.to_string(), |boundary| {
            boundary.ns_atom.to_string()
        });
        let lazy_module = boundary.and_then(|boundary| lazy_module_for(refs, &boundary.ns_binding));
        // A lazy module's filename was reserved when its loaders were
        // rewritten to name it.
        let filename = match lazy_module {
            Some(lazy) => lazy.filename.clone(),
            None => dedup_filename(&binding_filename(&base_name), seen_lower),
        };
        let id = filename
            .strip_suffix(".js")
            .unwrap_or(&filename)
            .to_string();

        metas.push(ScopeModuleMeta {
            namespaces: boundary
                .map(|boundary| ScopeNamespaceExport {
                    namespace_binding: boundary.ns_binding.clone(),
                    export_entries: boundary.export_entries.clone(),
                })
                .into_iter()
                .collect(),
            body_indices,
            owned_support_bindings: HashSet::default(),
            external_items: Vec::new(),
            exported_bindings,
            exported_atoms,
            declared_bindings,
            local_import_bindings,
            referenced_bindings,
            written_atoms,
            referenced_atoms,
            filename,
            id,
            public_exports: lazy_module.map(|lazy| {
                lazy.exports
                    .iter()
                    .map(|(public, (local, _))| (public.clone(), local.clone()))
                    .collect()
            }),
        });
    }

    ScopePartition {
        source_slots,
        original_slots,
        metas,
        consumed,
        consumed_ns,
        removable_export_helper_indices,
        reference_candidate_atoms,
    }
}

fn build_scope_binding_maps(
    metas: &mut Vec<ScopeModuleMeta>,
    metadata: &ScopeMetadata,
    refs: &ScopeExtractionRefs<'_>,
) -> ScopeBindingMaps {
    let span = tracing::info_span!("esbuild: scope build binding maps", count = metas.len());
    let _enter = span.enter();
    let item_infos = &metadata.item_infos;
    let factory_preassigned_bindings = refs.factory_preassigned_bindings;

    let factory_preassigned_by_atom = atom_to_filename_binding_map(factory_preassigned_bindings);
    merge_conflicting_factory_scope_metas(metas, &factory_preassigned_by_atom);

    // Build binding → module index map for all scope-hoisted modules.
    let binding_to_module = scope_binding_to_module(metas);

    let decl_index_by_binding: HashMap<BindingId, usize> = item_infos
        .iter()
        .enumerate()
        .flat_map(|(index, info)| {
            info.declared
                .iter()
                .cloned()
                .map(move |binding| (binding, index))
        })
        .collect();

    ScopeBindingMaps {
        factory_preassigned_by_atom,
        binding_to_module,
        decl_index_by_binding,
        initializer_namespaces: HashMap::default(),
    }
}

/// Namespace objects that belong to a lazily initialized module made only of
/// its `__esm` initializer, mapped to that initializer's file.
///
/// esbuild declares such a module's namespace (`var ns = {}; __export(ns,
/// {...})`) and its exported state (`var x;`) at the top level, and the rest
/// of the module inside the initializer, so no scope module forms around
/// the namespace and it would be restored into the entry. When the
/// initializer's own body uses the object, as
/// `__reExport(ns, __toESM(require_x()))` for `export * from` a CommonJS
/// module does, the object is that module's state: the initializer's file
/// declares and exports it, and every user imports it from there.
///
/// The initializer is the factory that writes every exported binding
/// declared between this namespace and the next one, and it must be the
/// first factory whose body reads the namespace. A namespace whose
/// initializer a scope module claims keeps the entry restore.
fn initializer_owned_namespaces(
    boundaries: &[ScopeHoistedBoundary],
    metas: &[ScopeModuleMeta],
    maps: &ScopeBindingMaps,
    refs: &ScopeExtractionRefs<'_>,
) -> HashMap<BindingId, String> {
    let claimed_factory_files: HashSet<&String> = metas
        .iter()
        .flat_map(|meta| meta.written_atoms.iter())
        .filter_map(|atom| maps.factory_preassigned_by_atom.get(atom))
        .map(|(_, filename)| filename)
        .collect();
    let mut namespaces = HashMap::default();
    for (bi, boundary) in boundaries.iter().enumerate() {
        let namespace = &boundary.ns_binding;
        if boundary.kept_in_entry
            || is_lazy_namespace(refs, namespace)
            || maps.binding_to_module.contains_key(namespace)
        {
            continue;
        }
        let Some(initializer) = refs.factory_importable_bindings.get(namespace) else {
            continue;
        };
        if claimed_factory_files.contains(initializer) {
            continue;
        }
        let next_start = boundaries
            .get(bi + 1)
            .map_or(usize::MAX, |next| next.ns_decl_index);
        let local_exports: Vec<&BindingId> = boundary
            .exported_bindings
            .iter()
            .filter(|binding| {
                maps.decl_index_by_binding
                    .get(*binding)
                    .is_some_and(|&index| index > boundary.ns_decl_index && index < next_start)
            })
            .collect();
        if !local_exports.is_empty()
            && local_exports
                .iter()
                .all(|binding| refs.factory_preassigned_bindings.get(*binding) == Some(initializer))
        {
            namespaces.insert(namespace.clone(), initializer.clone());
        }
    }
    namespaces
}

fn scope_binding_to_module(metas: &[ScopeModuleMeta]) -> HashMap<BindingId, usize> {
    let mut binding_to_module = HashMap::default();
    for (mi, meta) in metas.iter().enumerate() {
        for namespace in &meta.namespaces {
            binding_to_module.insert(namespace.namespace_binding.clone(), mi);
        }
        for binding in &meta.declared_bindings {
            binding_to_module.insert(binding.clone(), mi);
        }
    }
    binding_to_module
}

/// What a lazily loaded module may not take from the entry: support
/// declarations that something outside the module reads.
struct OutsideReaders<'a> {
    item_infos: &'a [ItemBindingInfo],
    /// The items that reference each binding.
    referencing_items: HashMap<&'a BindingId, Vec<usize>>,
    /// Items that declare something but are not emitted unless something
    /// emitted reads it: the `__export` helper and its dependencies, a
    /// namespace object, and declarations beside a dropped factory helper.
    droppable: Vec<usize>,
    /// Items that are never emitted as they stand: the droppable ones and a
    /// namespace's `__export` call.
    not_emitted: HashSet<usize>,
    /// Bindings that factories read.
    factory_referenced: &'a HashSet<BindingId>,
}

impl OutsideReaders<'_> {
    /// Keeps the declarations in `adopted` that only module `module` reads.
    /// A reader outside it is another scope module, a factory, or an item
    /// that is not the module's body, does not move into it with `adopted`,
    /// and stays emitted. What the module loses stays where it is and is a
    /// reader in turn, so this repeats until nothing changes; the module
    /// imports what it lost.
    fn retain_module_internal(
        &self,
        adopted: &mut Vec<(BindingId, usize)>,
        module: usize,
        metas: &[ScopeModuleMeta],
    ) {
        let body: HashSet<usize> = metas[module].body_indices.iter().copied().collect();
        while !adopted.is_empty() {
            let kept: HashSet<&BindingId> = adopted.iter().map(|(binding, _)| binding).collect();
            let moves_with_module = |index: usize| {
                body.contains(&index)
                    || (!self.item_infos[index].declared.is_empty()
                        && self.item_infos[index]
                            .declared
                            .iter()
                            .all(|declared| kept.contains(declared)))
            };
            let read_outside = |binding: &BindingId, emitted_droppable: &HashSet<usize>| {
                self.factory_referenced.contains(binding)
                    || metas.iter().enumerate().any(|(other, meta)| {
                        other != module
                            && (meta.referenced_bindings.contains(binding)
                                || meta.exported_bindings.contains(binding))
                    })
                    || self
                        .referencing_items
                        .get(binding)
                        .into_iter()
                        .flatten()
                        .any(|&index| {
                            !moves_with_module(index)
                                && (!self.not_emitted.contains(&index)
                                    || emitted_droppable.contains(&index))
                        })
            };
            let mut emitted_droppable: HashSet<usize> = HashSet::default();
            loop {
                let newly_emitted: Vec<usize> = self
                    .droppable
                    .iter()
                    .copied()
                    .filter(|&index| {
                        !emitted_droppable.contains(&index)
                            && !moves_with_module(index)
                            && self.item_infos[index]
                                .declared
                                .iter()
                                .any(|declared| read_outside(declared, &emitted_droppable))
                    })
                    .collect();
                if newly_emitted.is_empty() {
                    break;
                }
                emitted_droppable.extend(newly_emitted);
            }
            let lost: HashSet<BindingId> = adopted
                .iter()
                .filter(|(binding, _)| read_outside(binding, &emitted_droppable))
                .map(|(binding, _)| binding.clone())
                .collect();
            if lost.is_empty() {
                return;
            }
            adopted.retain(|(binding, _)| !lost.contains(binding));
        }
    }
}

fn adopt_scope_support_decls(
    analysis_items: &[ModuleItem],
    metadata: &ScopeMetadata,
    partition: &mut ScopePartition<'_>,
    maps: &mut ScopeBindingMaps,
    refs: &ScopeExtractionRefs<'_>,
) -> HashMap<usize, ModuleItem> {
    // Scope-hoisted modules often call small top-level helpers that sit before
    // the namespace block. Move safe helper-like declarations into the first
    // extracted module that needs them so generated modules don't reference
    // invisible bindings left behind in entry.js.
    let span = tracing::info_span!("esbuild: scope adopt support decls");
    let _enter = span.enter();
    let ScopePartition {
        source_slots,
        original_slots,
        metas,
        consumed,
        consumed_ns,
        removable_export_helper_indices,
        reference_candidate_atoms,
    } = partition;
    let item_infos = &metadata.item_infos;
    let external_imports = &metadata.external_imports;
    let binding_to_module = &mut maps.binding_to_module;
    let decl_index_by_binding = &maps.decl_index_by_binding;
    let factory_preassigned_bindings = refs.factory_preassigned_bindings;
    let factory_importable_bindings = refs.factory_importable_bindings;
    let drop_unowned_helper_sibling_indices = refs.drop_unowned_helper_sibling_indices;

    // A hoisted entry function can write extracted state without being called
    // by that state's module. Adopt it by its writes, not only by references
    // from the owner. Moving a function declaration has no eager initializer;
    // require all state writes to have one owner. Entry-only callers can keep
    // read-only entry dependencies through deferred imports; functions reached
    // from extracted modules must already have every dependency in their owner.
    // Exporting a function that is itself reassigned would merely move the
    // import-write error from its state binding to its own callable binding.
    let reassigned_bindings: HashSet<BindingId> = analysis_items
        .iter()
        .flat_map(|item| exact_write_bindings_for_item(item, &metadata.top_level_bindings))
        .collect();
    let scope_referenced: HashSet<&BindingId> = metas
        .iter()
        .flat_map(|meta| {
            meta.referenced_bindings
                .iter()
                .chain(&meta.exported_bindings)
        })
        .collect();
    // Every module runs after the front module, so a writer may read it.
    let front_module = front_module_index(metadata, metas);
    let mut entry_writers: HashMap<usize, HashSet<BindingId>> = HashMap::default();
    for (index, item) in analysis_items.iter().enumerate() {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) = item else {
            continue;
        };
        let binding = function.ident.to_id();
        if consumed.contains(&index)
            || reassigned_bindings.contains(&binding)
            || binding_to_module.contains_key(&binding)
            || factory_preassigned_bindings.contains_key(&binding)
            || factory_importable_bindings.contains_key(&binding)
        {
            continue;
        }
        let writes = exact_write_bindings_for_item(item, &metadata.top_level_bindings);
        let Some(owner) = writes
            .iter()
            .next()
            .and_then(|id| binding_to_module.get(id))
            .copied()
        else {
            continue;
        };
        let entry_only =
            !scope_referenced.contains(&binding) && !refs.factory_referenced.contains(&binding);
        if !writes
            .iter()
            .all(|id| binding_to_module.get(id) == Some(&owner))
            || !item_infos[index].references.iter().all(|id| {
                id == &binding
                    || binding_to_module.get(id) == Some(&owner)
                    || external_imports.contains_key(id)
                    || metas[owner].local_import_bindings.contains(id)
                    || (front_module.is_some()
                        && binding_to_module.get(id) == front_module.as_ref())
                    || (entry_only
                        && decl_index_by_binding.contains_key(id)
                        && !binding_to_module.contains_key(id)
                        && !factory_preassigned_bindings.contains_key(id)
                        && !factory_importable_bindings.contains_key(id))
            })
        {
            continue;
        }
        entry_writers.entry(owner).or_default().insert(binding);
    }

    // A lazily loaded module exports only its `__export` names, the namespace
    // its `import()` returns, so it can hold a support declaration only when
    // nothing outside the module reads it. Plan the other modules first: a
    // declaration they share with a lazy module goes to one that can export
    // it, and the lazy module imports it from there or from the entry (see
    // `compute_scope_imports_exports`). A bundle with a top-level `await`
    // cannot link a lazy module to the entry, so there the lazy module still
    // takes the declaration, and the import of it it cannot export is
    // reported.
    let mut referencing_items: HashMap<&BindingId, Vec<usize>> = HashMap::default();
    for (index, info) in item_infos.iter().enumerate() {
        for binding in &info.references {
            referencing_items.entry(binding).or_default().push(index);
        }
    }
    let not_emitted: HashSet<usize> = removable_export_helper_indices
        .iter()
        .chain(drop_unowned_helper_sibling_indices)
        .copied()
        .chain(
            consumed_ns
                .iter()
                .flat_map(|&(ns_index, call_index, _)| [ns_index, call_index]),
        )
        .collect();
    let mut droppable: Vec<usize> = not_emitted
        .iter()
        .copied()
        .filter(|&index| !item_infos[index].declared.is_empty())
        .collect();
    droppable.sort_unstable();
    let outside_readers = OutsideReaders {
        item_infos,
        referencing_items,
        droppable,
        not_emitted,
        factory_referenced: refs.factory_referenced,
    };
    let mut module_order: Vec<usize> = (0..metas.len()).collect();
    module_order.sort_by_key(|&mi| metas[mi].public_exports.is_some());

    let mut owned_support_by_index: HashMap<usize, HashSet<BindingId>> = HashMap::default();
    for mi in module_order {
        let meta = &metas[mi];
        let module_start = meta
            .body_indices
            .iter()
            .min()
            .copied()
            .unwrap_or(usize::MAX);
        let module_entry_writers = entry_writers.get(&mi);
        let mut queue: Vec<BindingId> = meta
            .referenced_bindings
            .iter()
            .chain(meta.exported_bindings.iter())
            .chain(module_entry_writers.into_iter().flatten())
            .cloned()
            .collect();
        let mut seen: HashSet<BindingId> = meta.referenced_bindings.clone();
        let mut adopted: Vec<(BindingId, usize)> = Vec::new();
        let mut adopted_bindings: HashSet<BindingId> = HashSet::default();
        while let Some(binding) = queue.pop() {
            if adopted_bindings.contains(&binding)
                || meta.declared_bindings.contains(&binding)
                || binding_to_module.contains_key(&binding)
                || factory_preassigned_bindings.contains_key(&binding)
                || factory_importable_bindings.contains_key(&binding)
                || external_imports.contains_key(&binding)
                || meta.local_import_bindings.contains(&binding)
            {
                continue;
            }

            let Some(&decl_index) = decl_index_by_binding.get(&binding) else {
                continue;
            };
            let is_entry_writer =
                module_entry_writers.is_some_and(|writers| writers.contains(&binding));
            if consumed.contains(&decl_index)
                || (decl_index >= module_start && !is_entry_writer)
                || !is_scope_support_declaration_for_binding(&analysis_items[decl_index], &binding)
            {
                continue;
            }

            adopted_bindings.insert(binding.clone());
            adopted.push((binding, decl_index));

            // An entry writer's read dependencies keep their existing owners.
            // Recursively adopting them could move a mutable entry function and
            // leave its reassignment targeting a new import in entry.js.
            for ref_binding in &item_infos[decl_index].references {
                if seen.insert(ref_binding.clone()) && !is_entry_writer {
                    queue.push(ref_binding.clone());
                }
            }
        }

        if meta.public_exports.is_some() && metadata.entry_evaluates_synchronously {
            outside_readers.retain_module_internal(&mut adopted, mi, metas);
        }

        let meta = &mut metas[mi];
        for (binding, decl_index) in adopted {
            binding_to_module.insert(binding.clone(), mi);
            meta.declared_bindings.insert(binding.clone());
            meta.owned_support_bindings.insert(binding.clone());
            owned_support_by_index
                .entry(decl_index)
                .or_default()
                .insert(binding);
            meta.referenced_bindings
                .extend(item_infos[decl_index].references.iter().cloned());

            let item_referenced_atoms = unresolved_candidate_references(
                std::slice::from_ref(&analysis_items[decl_index]),
                reference_candidate_atoms,
            );
            meta.referenced_bindings.extend(
                item_referenced_atoms
                    .iter()
                    .filter_map(|atom| maps.factory_preassigned_by_atom.get(atom))
                    .map(|(binding, _)| binding.clone()),
            );
            meta.referenced_atoms.extend(item_referenced_atoms);
        }
    }

    // Partition-time write analysis only sees statements after each namespace
    // boundary. esbuild commonly hoists writer functions before that boundary,
    // and the loop above adopts those functions as support declarations. Add
    // all their writes now: factory-state ownership and entry-import safety
    // both need the complete emitted body, including writes to entry-owned
    // bindings. Filter mixed declarations to this module's adopted
    // bindings before scanning, matching the source-item filtering below.
    for meta in metas.iter_mut() {
        if meta.owned_support_bindings.is_empty() {
            continue;
        }
        let owned_atoms: HashSet<Atom> = meta
            .owned_support_bindings
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect();
        let mut indices: Vec<usize> = meta
            .owned_support_bindings
            .iter()
            .filter_map(|binding| decl_index_by_binding.get(binding).copied())
            .collect();
        indices.sort_unstable();
        indices.dedup();
        for index in indices {
            let Some(item) = filter_item_to_owned_bindings(&analysis_items[index], &owned_atoms)
            else {
                continue;
            };
            meta.written_atoms.extend(
                exact_write_bindings_for_item(&item, &metadata.top_level_bindings)
                    .into_iter()
                    .map(|binding| binding.0),
            );
        }
    }

    for &index in owned_support_by_index.keys() {
        save_slot(original_slots, source_slots, index);
    }
    let owned_support_source_items =
        retain_owned_support_source_items(source_slots, &owned_support_by_index);
    for index in owned_support_by_index.keys() {
        if source_slots[*index].is_none() {
            consumed.insert(*index);
        }
    }
    // Mixed helper declarations are filtered before scope partitioning.
    // Only discard a surviving sibling when it remains entry-owned; a scope
    // boundary may have claimed the filtered statement as module body,
    // namespace setup, or export setup. A sibling that entry code still reads
    // stays: in a minified `--format=cjs` build, the entry's own namespace
    // calls `__export`, declared beside `__commonJS`.
    let mut dropped: HashSet<usize> = drop_unowned_helper_sibling_indices
        .iter()
        .copied()
        .filter(|index| {
            !consumed.contains(index) && source_slots.get(*index).and_then(Option::as_ref).is_some()
        })
        .collect();
    loop {
        let read: Vec<usize> = dropped
            .iter()
            .copied()
            .filter(|&index| {
                item_infos[index].declared.iter().any(|binding| {
                    item_infos.iter().enumerate().any(|(reader, info)| {
                        !dropped.contains(&reader)
                            && !consumed.contains(&reader)
                            && source_slots.get(reader).and_then(Option::as_ref).is_some()
                            && info.references.contains(binding)
                    })
                })
            })
            .collect();
        if read.is_empty() {
            break;
        }
        for index in read {
            dropped.remove(&index);
        }
    }
    for index in dropped {
        save_slot(original_slots, source_slots, index);
        source_slots[index] = None;
        consumed.insert(index);
    }

    owned_support_source_items
}

/// Gives each module its own copy of the external `require`s it reads, and
/// drops from the entry those that nothing reads there any more, with their
/// helpers.
fn copy_external_requires(
    analysis_items: &[ModuleItem],
    metadata: &ScopeMetadata,
    externals: &ExternalRequires,
    partition: &mut ScopePartition<'_>,
    maps: &ScopeBindingMaps,
    refs: &ScopeExtractionRefs<'_>,
) {
    if externals.is_empty() {
        return;
    }
    let ScopePartition {
        source_slots,
        original_slots,
        metas,
        consumed,
        consumed_ns,
        ..
    } = partition;
    // What entry code reads through the namespaces it may restore counts as
    // read by the entry.
    let entry_items: Vec<usize> = (0..analysis_items.len())
        .filter(|index| !consumed.contains(index))
        .chain(consumed_ns.iter().map(|&(_, call_index, _)| call_index))
        .collect();
    let imported_modules: HashSet<usize> = entry_items
        .iter()
        .filter(|index| !consumed.contains(index))
        .flat_map(|&index| &metadata.item_infos[index].references)
        .filter_map(|binding| maps.binding_to_module.get(binding).copied())
        .collect();

    // A dropped `require` still has to load its package, so only a copy in a
    // module that the entry imports replaces it.
    let mut dropped: HashSet<BindingId> = HashSet::default();
    for (mi, meta) in metas.iter_mut().enumerate() {
        let module_start = meta
            .body_indices
            .iter()
            .min()
            .copied()
            .unwrap_or(usize::MAX);
        let copies = externals.copies_for(
            meta.referenced_bindings
                .iter()
                .chain(&meta.exported_bindings)
                .filter(|binding| {
                    !maps.binding_to_module.contains_key(*binding)
                        && !refs.factory_preassigned_bindings.contains_key(*binding)
                        && !refs.factory_importable_bindings.contains_key(*binding)
                }),
            module_start,
            &meta.declared_bindings,
        );
        meta.external_items = copies.items;
        meta.declared_bindings.extend(copies.declared);
        if imported_modules.contains(&mi) && meta.public_exports.is_none() {
            dropped.extend(copies.externals);
        }
    }
    if dropped.is_empty() {
        return;
    }
    dropped.extend(externals.helpers_of(&dropped));
    // A module without a copy imports the binding from the entry.
    let imported: HashSet<BindingId> = metas
        .iter()
        .flat_map(|meta| {
            meta.referenced_bindings
                .iter()
                .chain(&meta.exported_bindings)
                .filter(|binding| !meta.declared_bindings.contains(*binding))
        })
        .cloned()
        .collect();
    dropped.retain(|binding| {
        !refs.factory_referenced.contains(binding) && !imported.contains(binding)
    });

    loop {
        if dropped.is_empty() {
            return;
        }
        let mut read: HashSet<BindingId> = HashSet::default();
        let own_items: HashSet<usize> = dropped
            .iter()
            .flat_map(|binding| externals.own_items(binding))
            .collect();
        for &index in &entry_items {
            if own_items.contains(&index) {
                if let Some(rest) = without_externals(&analysis_items[index], &dropped) {
                    read.extend(
                        item_binding_info_for(&rest, &metadata.top_level_bindings).references,
                    );
                }
            } else {
                read.extend(metadata.item_infos[index].references.iter().cloned());
            }
        }
        let before = dropped.len();
        dropped.retain(|binding| !read.contains(binding));
        if dropped.len() == before {
            for index in own_items {
                save_slot(original_slots, source_slots, index);
                let Some(item) = source_slots[index].take() else {
                    continue;
                };
                source_slots[index] = without_externals(&item, &dropped);
                if source_slots[index].is_none() {
                    consumed.insert(index);
                }
            }
            return;
        }
    }
}

/// Collect bindings read while a module body evaluates: everything outside
/// function, arrow, method, accessor, and class-instance-member bodies.
/// Computed member keys, static class members, `extends` clauses, and the
/// bodies of immediately invoked function/arrow expressions (direct call,
/// `new`, `.call`/`.apply`) evaluate with the enclosing statement and
/// therefore count as eager. A deferred body that some other module invokes
/// synchronously before the entry evaluates is not tracked.
struct EagerRefCollector {
    pub(super) references: HashSet<BindingId>,
}

impl EagerRefCollector {
    /// Visit the body of a function/arrow expression that runs immediately.
    fn visit_invoked_callee(&mut self, callee: &Expr) -> bool {
        match strip_parens(callee) {
            Expr::Arrow(arrow) => {
                arrow.params.visit_with(self);
                arrow.body.visit_with(self);
                true
            }
            Expr::Fn(fn_expr) => {
                fn_expr.function.params.visit_with(self);
                fn_expr.function.body.visit_with(self);
                true
            }
            Expr::Member(member) => {
                let is_call_or_apply = matches!(
                    &member.prop,
                    MemberProp::Ident(name) if matches!(name.sym.as_ref(), "call" | "apply")
                );
                is_call_or_apply && self.visit_invoked_callee(&member.obj)
            }
            _ => false,
        }
    }
}

impl Visit for EagerRefCollector {
    fn visit_ident(&mut self, ident: &Ident) {
        self.references.insert((ident.sym.clone(), ident.ctxt));
    }

    // Declaring a name does not read it. Counting the name as read would make every
    // function that calls itself look called while the module evaluates.
    fn visit_fn_decl(&mut self, _: &FnDecl) {}

    fn visit_class_decl(&mut self, class: &ClassDecl) {
        class.class.visit_with(self);
    }

    fn visit_var_declarator(&mut self, declarator: &VarDeclarator) {
        if !matches!(declarator.name, Pat::Ident(_)) {
            declarator.name.visit_with(self);
        }
        declarator.init.visit_with(self);
    }

    fn visit_function(&mut self, _: &Function) {}

    fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

    // `export { f }` names a binding without evaluating it.
    fn visit_export_specifier(&mut self, _: &ExportSpecifier) {}

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee) = &call.callee {
            if !self.visit_invoked_callee(callee) {
                callee.visit_with(self);
            }
        }
        call.args.visit_with(self);
    }

    fn visit_new_expr(&mut self, new_expr: &swc_core::ecma::ast::NewExpr) {
        if !self.visit_invoked_callee(&new_expr.callee) {
            new_expr.callee.visit_with(self);
        }
        new_expr.args.visit_with(self);
    }

    fn visit_getter_prop(&mut self, prop: &swc_core::ecma::ast::GetterProp) {
        prop.key.visit_with(self);
    }

    fn visit_setter_prop(&mut self, prop: &swc_core::ecma::ast::SetterProp) {
        prop.key.visit_with(self);
    }

    fn visit_class_member(&mut self, member: &swc_core::ecma::ast::ClassMember) {
        use swc_core::ecma::ast::ClassMember;
        match member {
            ClassMember::StaticBlock(_) => member.visit_children_with(self),
            ClassMember::ClassProp(prop) if prop.is_static => member.visit_children_with(self),
            ClassMember::PrivateProp(prop) if prop.is_static => member.visit_children_with(self),
            // Instance members defer their bodies and initializers, but a
            // computed key is evaluated while the class is defined.
            ClassMember::Method(method) => method.key.visit_with(self),
            ClassMember::ClassProp(prop) => prop.key.visit_with(self),
            ClassMember::AutoAccessor(accessor) => accessor.key.visit_with(self),
            _ => {}
        }
    }
}

/// How a scope module's body reaches each top-level binding it references.
///
/// `eager`: read while the module evaluates (see [`EagerRefCollector`]).
/// `guards`: every other reference sits inside a function or class that is
/// the whole initializer of a top-level binding (`function f`, `class C`,
/// `const f = () => ...`); the guard is that binding. Such a body can only
/// run through its guard. Deferral requires that guard to be unreachable from
/// eager or unknown-timing references, including transitive guard references.
/// `unprovable`: a deferred reference with no such guard (a function
/// expression flowing into an eager expression, an object-literal method or
/// getter at top level, a multi-declarator statement, ...). Its timing is not
/// known, so it is treated as unsafe.
struct ScopeEvaluationProfile {
    eager: HashSet<BindingId>,
    guards: HashMap<BindingId, HashSet<BindingId>>,
    unprovable: HashSet<BindingId>,
}

fn scope_evaluation_profile(
    meta: &ScopeModuleMeta,
    analysis_items: &[ModuleItem],
    item_infos: &[ItemBindingInfo],
    decl_index_by_binding: &HashMap<BindingId, usize>,
) -> ScopeEvaluationProfile {
    let mut profile = ScopeEvaluationProfile {
        eager: HashSet::default(),
        guards: HashMap::default(),
        unprovable: HashSet::default(),
    };
    // Adopted hoisted functions have the same deferred-body guard as ordinary
    // body declarations. Other adopted support shapes remain unclassified.
    let adopted_functions = meta.owned_support_bindings.iter().filter_map(|binding| {
        let i = *decl_index_by_binding.get(binding)?;
        matches!(
            &analysis_items[i],
            ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_)))
        )
        .then_some(i)
    });
    for i in meta.body_indices.iter().copied().chain(adopted_functions) {
        let item = &analysis_items[i];
        let mut eager = EagerRefCollector {
            references: HashSet::default(),
        };
        item.visit_with(&mut eager);
        let guard = item_guard_binding(item);
        for reference in &item_infos[i].references {
            if eager.references.contains(reference) {
                profile.eager.insert(reference.clone());
            } else if let Some(guard) = &guard {
                profile
                    .guards
                    .entry(reference.clone())
                    .or_default()
                    .insert(guard.clone());
            } else {
                profile.unprovable.insert(reference.clone());
            }
        }
    }
    profile
}

/// The top-level binding whose function or class body owns every deferred
/// reference in `item`, when the item is exactly one such declaration.
fn item_guard_binding(item: &ModuleItem) -> Option<BindingId> {
    let decl = match item {
        ModuleItem::Stmt(Stmt::Decl(decl)) => decl,
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => &export.decl,
        _ => return None,
    };
    match decl {
        Decl::Fn(function) => Some((function.ident.sym.clone(), function.ident.ctxt)),
        Decl::Class(class) => Some((class.ident.sym.clone(), class.ident.ctxt)),
        Decl::Var(var) => {
            let [declarator] = var.decls.as_slice() else {
                return None;
            };
            let Pat::Ident(binding) = &declarator.name else {
                return None;
            };
            let init = strip_parens(declarator.init.as_deref()?);
            matches!(init, Expr::Fn(_) | Expr::Arrow(_) | Expr::Class(_))
                .then(|| (binding.id.sym.clone(), binding.id.ctxt))
        }
        _ => None,
    }
}

/// Conservative reachability, not a call graph: touching a guard exposes all
/// references in its body, whether it is called, aliased, or passed elsewhere.
/// Unknown timing is also a root. Namespace exposure makes its exports reachable.
/// A worklist reaches a fixed point even for mutually recursive guards; a cycle
/// with no early/unknown root remains deferred.
fn early_scope_references(
    metas: &[ScopeModuleMeta],
    profiles: &[ScopeEvaluationProfile],
) -> HashSet<BindingId> {
    let mut dependents: HashMap<BindingId, HashSet<BindingId>> = HashMap::default();
    let mut pending = Vec::new();
    for (meta, profile) in metas.iter().zip(profiles) {
        pending.extend(profile.eager.iter().cloned());
        pending.extend(profile.unprovable.iter().cloned());
        // Adopted support declarations may not have a body-index profile.
        // Missing classification cannot certify one of their callees as deferred.
        pending.extend(
            meta.referenced_bindings
                .iter()
                .filter(|reference| {
                    !profile.eager.contains(*reference)
                        && !profile.guards.contains_key(*reference)
                        && !profile.unprovable.contains(*reference)
                })
                .cloned(),
        );
        for (reference, guards) in &profile.guards {
            for guard in guards {
                dependents
                    .entry(guard.clone())
                    .or_default()
                    .insert(reference.clone());
            }
        }
        for namespace in &meta.namespaces {
            dependents
                .entry(namespace.namespace_binding.clone())
                .or_default()
                .extend(meta.exported_bindings.iter().cloned());
        }
    }
    let mut reachable = HashSet::default();
    while let Some(binding) = pending.pop() {
        if reachable.insert(binding.clone()) {
            if let Some(references) = dependents.get(&binding) {
                pending.extend(references.iter().cloned());
            }
        }
    }
    reachable
}

/// Entry-owned hoisted function declarations that a scope module may call
/// while evaluating: the transitive top-level references of the function
/// stay within other such functions and what is initialized before every scope
/// module: the entry's own external imports and the front module.
/// Anything else (entry state, factory state, scope-module bindings) could be
/// read before it is initialized, so the function is not callable early.
fn self_contained_entry_functions(
    remaining_indices: &[usize],
    analysis_items: &[ModuleItem],
    item_infos: &[ItemBindingInfo],
    initialized_first: impl Fn(&BindingId) -> bool,
) -> HashSet<BindingId> {
    let function_items: HashMap<&BindingId, usize> = remaining_indices
        .iter()
        .filter(|&&i| {
            matches!(
                &analysis_items[i],
                ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_)))
                    | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                        decl: Decl::Fn(_),
                        ..
                    }))
            )
        })
        .flat_map(|&i| {
            item_infos[i]
                .declared
                .iter()
                .map(move |binding| (binding, i))
        })
        .collect();

    // Start from every hoisted function and drop any whose references
    // escape the set until nothing changes.
    let mut safe: HashSet<BindingId> = function_items.keys().map(|b| (*b).clone()).collect();
    loop {
        let escaping: Vec<BindingId> = safe
            .iter()
            .filter(|binding| {
                let item = function_items[*binding];
                !item_infos[item].references.iter().all(|reference| {
                    reference == *binding
                        || safe.contains(reference)
                        || initialized_first(reference)
                })
            })
            .cloned()
            .collect();
        if escaping.is_empty() {
            break;
        }
        for binding in escaping {
            safe.remove(&binding);
        }
    }
    safe
}

fn compute_scope_imports_exports(
    analysis_items: &[ModuleItem],
    metadata: &ScopeMetadata,
    partition: &ScopePartition<'_>,
    maps: &ScopeBindingMaps,
    refs: &ScopeExtractionRefs<'_>,
) -> ScopeImportExportMaps {
    let span = tracing::info_span!("esbuild: scope compute imports exports");
    let _enter = span.enter();
    let ScopePartition {
        source_slots,
        metas,
        consumed,
        consumed_ns,
        ..
    } = partition;
    let item_infos = &metadata.item_infos;
    let boundaries = &metadata.boundaries;
    let binding_to_module = &maps.binding_to_module;
    let factory_preassigned_by_atom = &maps.factory_preassigned_by_atom;
    let factory_referenced = refs.factory_referenced;
    let factory_preassigned_bindings = refs.factory_preassigned_bindings;
    let factory_importable_bindings = refs.factory_importable_bindings;

    let binding_module_by_atom = atom_to_module_binding_map(binding_to_module);

    // Collect remaining entry references early so they feed into the
    // effective-export expansion below.
    let remaining_indices: Vec<usize> = (0..source_slots.len())
        .filter(|i| !consumed.contains(i))
        .collect();

    let mut entry_referenced: HashSet<BindingId> = HashSet::default();
    for &i in &remaining_indices {
        entry_referenced.extend(item_infos[i].references.iter().cloned());
    }
    // A lazily loaded module's namespace is never restored: `import()`
    // returns the module's own namespace instead. Nor is one its module
    // owns, or its initializer's file owns: users import that object.
    let mut initializer_namespace_references: HashSet<BindingId> = HashSet::default();
    for &(ns_idx, call_idx, boundary) in consumed_ns.iter() {
        if maps
            .initializer_namespaces
            .contains_key(&boundary.ns_binding)
        {
            initializer_namespace_references
                .extend(item_infos[call_idx].references.iter().cloned());
            continue;
        }
        if is_lazy_namespace(refs, &boundary.ns_binding)
            || binding_to_module
                .get(&boundary.ns_binding)
                .is_some_and(|&mi| metas[mi].owns_namespace(&boundary.ns_binding))
        {
            continue;
        }
        // A restored namespace defines its getters without the helper.
        entry_referenced.extend(
            item_infos[ns_idx]
                .references
                .iter()
                .chain(&item_infos[call_idx].references)
                .filter(|binding| **binding != metadata.export_helper)
                .cloned(),
        );
    }

    // Expand export sets: the T8-registered exports are the module's public
    // API, but the bundler's scope hoisting lets other modules directly
    // reference private helpers too.  Any declared binding referenced from
    // outside (by another module OR by the entry) must be exported.
    let mut effective_exports: Vec<HashSet<Atom>> =
        metas.iter().map(|m| m.exported_atoms.clone()).collect();
    for (mi, meta) in metas.iter().enumerate() {
        for ref_binding in &meta.referenced_bindings {
            if meta.declared_bindings.contains(ref_binding) {
                continue;
            }
            if let Some(&source_mi) = binding_to_module.get(ref_binding) {
                if source_mi != mi {
                    effective_exports[source_mi].insert(ref_binding.0.clone());
                }
            }
        }
        for export_binding in &meta.exported_bindings {
            if meta.declared_bindings.contains(export_binding) {
                continue;
            }
            if let Some(&source_mi) = binding_to_module.get(export_binding) {
                if source_mi != mi {
                    effective_exports[source_mi].insert(export_binding.0.clone());
                }
            }
        }
    }
    for ref_binding in &entry_referenced {
        if let Some(&source_mi) = binding_to_module.get(ref_binding) {
            effective_exports[source_mi].insert(ref_binding.0.clone());
        }
    }
    // Also expand for references from factory modules, and from the getters
    // of a namespace an initializer's file defines.
    for ref_binding in factory_referenced
        .iter()
        .chain(&initializer_namespace_references)
    {
        if let Some(&source_mi) = binding_to_module.get(ref_binding) {
            effective_exports[source_mi].insert(ref_binding.0.clone());
        }
    }

    let mut claimed_factory_filenames: HashMap<String, String> = HashMap::default();
    let mut conflicted_factory_filenames: HashSet<String> = HashSet::default();
    for meta in metas.iter() {
        for atom in &meta.written_atoms {
            let Some((_, factory_filename)) = factory_preassigned_by_atom.get(atom) else {
                continue;
            };
            if *factory_filename == meta.filename {
                continue;
            }
            match claimed_factory_filenames.get(factory_filename) {
                Some(existing) if existing != &meta.filename => {
                    conflicted_factory_filenames.insert(factory_filename.clone());
                }
                Some(_) => {}
                None => {
                    claimed_factory_filenames
                        .insert(factory_filename.clone(), meta.filename.clone());
                }
            }
        }
    }
    for filename in &conflicted_factory_filenames {
        claimed_factory_filenames.remove(filename);
    }
    // Build binding→filename map so callers can synthesize imports in factory modules.
    let mut binding_to_filename: HashMap<BindingId, String> = binding_to_module
        .iter()
        .map(|(binding, &mi)| (binding.clone(), metas[mi].filename.clone()))
        .collect();
    let mut scope_claimed_factory_bindings: HashMap<BindingId, String> = HashMap::default();
    for (binding, filename) in factory_preassigned_bindings {
        let owner_filename = claimed_factory_filenames
            .get(filename)
            .unwrap_or(filename)
            .clone();
        if &owner_filename != filename {
            scope_claimed_factory_bindings.insert(binding.clone(), owner_filename.clone());
        }
        binding_to_filename.insert(binding.clone(), owner_filename);
    }
    // Claiming an init factory removes its standalone output file, so every
    // importable support binding owned by that factory must follow the same
    // relocation as its written state. Otherwise sibling scope modules can
    // retain imports from a filename that no longer exists.
    let relocated_factory_importable_bindings: HashMap<BindingId, String> =
        factory_importable_bindings
            .iter()
            .map(|(binding, filename)| {
                let owner_filename = binding_to_module
                    .get(binding)
                    .and_then(|module_index| metas.get(*module_index))
                    .map(|meta| meta.filename.clone())
                    .unwrap_or_else(|| {
                        claimed_factory_filenames
                            .get(filename)
                            .unwrap_or(filename)
                            .clone()
                    });
                (binding.clone(), owner_filename)
            })
            .collect();
    let factory_binding_filename_by_atom =
        atom_to_filename_binding_map(&relocated_factory_importable_bindings);
    let binding_filename_by_atom = atom_to_filename_binding_map(&binding_to_filename);
    let filename_to_module: HashMap<String, usize> = metas
        .iter()
        .enumerate()
        .map(|(mi, meta)| (meta.filename.clone(), mi))
        .collect();

    // Map namespace bindings to "entry.js".  The namespace object
    // (`var ns_a = {}; __export(ns_a, {...})`) is restored into the entry
    // when the entry's own export declaration references it.  Factories
    // that use `ns_a.greet()` need to import the namespace from there.
    // A namespace an initializer's file owns is imported from that file.
    for (namespace, filename) in &maps.initializer_namespaces {
        binding_to_filename.insert(namespace.clone(), filename.clone());
    }
    for boundary in boundaries.iter() {
        if !boundary.kept_in_entry && factory_referenced.contains(&boundary.ns_binding) {
            binding_to_filename
                .entry(boundary.ns_binding.clone())
                .or_insert_with(|| "entry.js".to_string());
        }
    }

    // Scope modules can reference bindings that never leave the entry: a
    // declaration the last-module boundary search left in the remainder, or
    // the restored namespace object of a lazy module (the `import()`
    // lowering `then(() => (init_x(), ns_x))`). Neither is in
    // `binding_to_module`, so without this edge the consumer keeps a free
    // identifier. Record them so the consumer imports from the entry and the
    // entry exports them.
    //
    // The edge creates an entry <-> module import cycle in which the module
    // evaluates first, so it is only added where evaluation order provably
    // cannot observe the entry's initializers (see `ScopeEvaluationProfile`):
    // every scope-module use sits in a function or class bound to a top-level
    // name unreachable through early or unknown-timing guard references, or
    // the owner is a hoisted function whose transitive references stay within
    // such functions and external imports. Not being found by the eager collector is not a
    // proof of deferral; a reference whose timing cannot be proven, an eager
    // read of entry state, or a write is recorded as unlinked, and
    // `relayout_for_unlinked_bindings` picks another layout for it. What no
    // layout links stays a free name that the output validator reports.
    //
    // A lazily loaded module is the exception: only `import()` loads it, and
    // the module it loads runs in a later job, after the entry finished
    // evaluating, so every read of the entry sees it initialized. That holds
    // while the entry's evaluation is synchronous. With a top-level `await`
    // the entry may wait for the `import()` while the lazy module waits for
    // the entry, so a bundle with one links nothing this way.
    let entry_declared: HashSet<&BindingId> = remaining_indices
        .iter()
        .flat_map(|&i| item_infos[i].declared.iter())
        .collect();
    let front_module = front_module_index(metadata, metas);
    let early_callable_functions =
        self_contained_entry_functions(&remaining_indices, analysis_items, item_infos, |binding| {
            metadata.external_imports.contains_key(binding)
                || (front_module.is_some()
                    && binding_to_module.get(binding) == front_module.as_ref())
        });
    let consumed_namespace_bindings: HashSet<&BindingId> = consumed_ns
        .iter()
        .map(|(_, _, boundary)| &boundary.ns_binding)
        .collect();
    let profiles: Vec<ScopeEvaluationProfile> = metas
        .iter()
        .map(|meta| {
            scope_evaluation_profile(
                meta,
                analysis_items,
                item_infos,
                &maps.decl_index_by_binding,
            )
        })
        .collect();
    let early_references = early_scope_references(metas, &profiles);
    let mut scope_needed_entry_bindings: HashSet<BindingId> = HashSet::default();
    let mut scope_entry_imports = vec![HashSet::default(); metas.len()];
    let mut unlinked_entry_bindings = vec![HashSet::default(); metas.len()];
    for (mi, (meta, profile)) in metas.iter().zip(&profiles).enumerate() {
        let namespace_read_early = meta
            .namespaces
            .iter()
            .any(|namespace| early_references.contains(&namespace.namespace_binding));
        // A destructuring target (`[state] = …`) is written without being a
        // reference.
        let written: HashSet<BindingId> = if meta.written_atoms.is_empty() {
            HashSet::default()
        } else {
            meta.body_indices
                .iter()
                .chain(
                    meta.owned_support_bindings
                        .iter()
                        .filter_map(|binding| maps.decl_index_by_binding.get(binding)),
                )
                .flat_map(|&index| {
                    exact_write_bindings_for_item(
                        &analysis_items[index],
                        &metadata.top_level_bindings,
                    )
                })
                .collect()
        };
        for binding in meta
            .referenced_bindings
            .iter()
            .chain(meta.exported_bindings.iter())
            .chain(&written)
        {
            // Factory-owned state and support declarations are relocated
            // out of the entry later; they already have an owner filename.
            if meta.declared_bindings.contains(binding)
                || binding_to_module.contains_key(binding)
                || factory_preassigned_bindings.contains_key(binding)
                || factory_importable_bindings.contains_key(binding)
            {
                continue;
            }
            if !(entry_declared.contains(binding) || consumed_namespace_bindings.contains(binding))
            {
                continue;
            }
            let safe = if meta.written_atoms.contains(&binding.0) {
                false
            } else if meta.public_exports.is_some() {
                metadata.entry_evaluates_synchronously && entry_declared.contains(binding)
            } else if profile.eager.contains(binding) {
                early_callable_functions.contains(binding)
            } else if profile.unprovable.contains(binding) || namespace_read_early {
                false
            } else {
                profile.guards.get(binding).is_some_and(|guards| {
                    guards.iter().all(|guard| !early_references.contains(guard))
                })
            };
            if safe {
                scope_needed_entry_bindings.insert(binding.clone());
                scope_entry_imports[mi].insert(binding.clone());
            } else {
                unlinked_entry_bindings[mi].insert(binding.clone());
            }
        }
    }
    for binding in &scope_needed_entry_bindings {
        binding_to_filename
            .entry(binding.clone())
            .or_insert_with(|| "entry.js".to_string());
    }

    // The entry exports each linked binding under its own atom, but the
    // entry's own export list can already use that atom as the name of a
    // different binding: a minified chunk exports `l as r` while the class
    // `r` stays in the entry for an extracted module to import. Import a
    // binding the entry already exports under another name by that name;
    // otherwise export it under a fresh name and import it by that one.
    let entry_exports = entry_export_names(
        remaining_indices
            .iter()
            .filter_map(|&i| source_slots[i].as_ref()),
    );
    let linked_atoms: HashSet<Atom> = scope_needed_entry_bindings
        .iter()
        .chain(
            boundaries
                .iter()
                .map(|boundary| &boundary.ns_binding)
                .filter(|binding| {
                    factory_referenced.contains(*binding)
                        && !maps.initializer_namespaces.contains_key(*binding)
                }),
        )
        .map(|(atom, _)| atom.clone())
        .collect();
    let mut taken_export_names: HashSet<Atom> = entry_exports.all.clone();
    taken_export_names.extend(linked_atoms.iter().cloned());
    let mut colliding: Vec<&Atom> = linked_atoms
        .iter()
        .filter(|atom| entry_exports.all.contains(*atom) && !entry_exports.direct.contains(*atom))
        .collect();
    colliding.sort();
    let entry_link_export_names: HashMap<Atom, Atom> = colliding
        .into_iter()
        .map(|atom| {
            let exported = match entry_exports.aliased.get(atom) {
                Some(existing) => existing.clone(),
                None => reserve_import_atom(atom, &mut taken_export_names),
            };
            (atom.clone(), exported)
        })
        .collect();

    ScopeImportExportMaps {
        entry_exports,
        entry_link_export_names,
        remaining_indices,
        entry_referenced,
        scope_needed_entry_bindings,
        scope_entry_imports,
        unlinked_entry_bindings,
        effective_exports,
        binding_to_filename,
        scope_claimed_factory_bindings,
        factory_binding_filename_by_atom,
        binding_filename_by_atom,
        filename_to_module,
        binding_module_by_atom,
    }
}

fn emit_scope_modules(
    cm: Lrc<SourceMap>,
    metadata: &ScopeMetadata,
    partition: &mut ScopePartition<'_>,
    maps: &ScopeBindingMaps,
    ie: &ScopeImportExportMaps,
    owned_support_source_items: &HashMap<usize, ModuleItem>,
    refs: &ScopeExtractionRefs<'_>,
) -> ScopeEmittedModules {
    // Step 4 (pass 2): emit each module with synthesized imports/exports.
    let span = tracing::info_span!("esbuild: scope emit modules", count = partition.metas.len());
    let _enter = span.enter();
    let ScopePartition {
        source_slots,
        metas,
        ..
    } = partition;
    let external_imports = &metadata.external_imports;
    let binding_to_module = &maps.binding_to_module;
    let decl_index_by_binding = &maps.decl_index_by_binding;
    let ScopeImportExportMaps {
        effective_exports,
        binding_to_filename,
        factory_binding_filename_by_atom,
        binding_filename_by_atom,
        filename_to_module,
        binding_module_by_atom,
        scope_entry_imports,
        ..
    } = ie;
    let factory_preassigned_bindings = refs.factory_preassigned_bindings;

    let mut module_local_atoms: HashMap<String, HashSet<Atom>> = HashMap::default();
    let mut modules = Vec::new();
    let mut module_referenced_atoms: HashMap<String, HashSet<Atom>> = HashMap::default();
    let mut module_mentioned_atoms: HashMap<String, HashSet<Atom>> = HashMap::default();

    for (mi, meta) in metas.iter().enumerate() {
        let mut module_items: Vec<ModuleItem> = Vec::new();

        // Synthesize imports from other scope-hoisted modules.
        let declared_atoms: HashSet<Atom> = meta
            .declared_bindings
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect();
        let mut imports_by_source: HashMap<usize, Vec<BindingId>> = HashMap::default();
        let mut imports_by_filename: HashMap<String, Vec<BindingId>> = HashMap::default();
        let mut external_import_bindings: HashSet<BindingId> = HashSet::default();
        for ref_binding in &meta.referenced_bindings {
            if meta.declared_bindings.contains(ref_binding) {
                continue;
            }
            if declared_atoms.contains(&ref_binding.0) {
                continue;
            }
            if let Some(&source_mi) = binding_to_module.get(ref_binding) {
                if source_mi != mi {
                    imports_by_source
                        .entry(source_mi)
                        .or_default()
                        .push(ref_binding.clone());
                }
            } else if let Some((source_binding, source_mi)) =
                binding_module_by_atom.get(&ref_binding.0)
            {
                if *source_mi != mi {
                    imports_by_source
                        .entry(*source_mi)
                        .or_default()
                        .push(source_binding.clone());
                }
            } else if factory_preassigned_bindings.contains_key(ref_binding) {
                let source_filename = binding_to_filename
                    .get(ref_binding)
                    .expect("factory preassigned binding should have an owner filename");
                if *source_filename == meta.filename {
                    continue;
                }
                if let Some(&source_mi) = filename_to_module.get(source_filename) {
                    imports_by_source
                        .entry(source_mi)
                        .or_default()
                        .push(ref_binding.clone());
                } else {
                    imports_by_filename
                        .entry(source_filename.clone())
                        .or_default()
                        .push(ref_binding.clone());
                }
            } else if scope_entry_imports[mi].contains(ref_binding) {
                imports_by_filename
                    .entry("entry.js".to_string())
                    .or_default()
                    .push(ref_binding.clone());
            } else if external_imports.contains_key(ref_binding)
                && !meta.local_import_bindings.contains(ref_binding)
            {
                external_import_bindings.insert(ref_binding.clone());
            }
        }
        for atom in &meta.referenced_atoms {
            if declared_atoms.contains(atom) {
                continue;
            }
            if imports_by_source
                .values()
                .any(|bindings| bindings.iter().any(|binding| &binding.0 == atom))
            {
                continue;
            }
            // Atom fallback repairs missing specifiers on a module edge that
            // exact binding analysis already found.  Creating new edges by
            // atom alone is too broad for large bundles with reused minified
            // names and can manufacture import cycles.
            let mut added_existing_edge_import = false;
            if let Some((source_binding, source_mi)) = binding_module_by_atom.get(atom) {
                if *source_mi != mi && imports_by_source.contains_key(source_mi) {
                    imports_by_source
                        .entry(*source_mi)
                        .or_default()
                        .push(source_binding.clone());
                    added_existing_edge_import = true;
                }
            }
            if !added_existing_edge_import {
                if let Some((source_binding, source_filename)) = binding_filename_by_atom.get(atom)
                {
                    if let Some(source_mi) = filename_to_module.get(source_filename) {
                        if *source_mi != mi && imports_by_source.contains_key(source_mi) {
                            imports_by_source
                                .entry(*source_mi)
                                .or_default()
                                .push(source_binding.clone());
                            added_existing_edge_import = true;
                        }
                    }
                }
            }
            let atom_owned_by_scope_module = binding_filename_by_atom
                .get(atom)
                .is_some_and(|(_, filename)| filename_to_module.contains_key(filename));
            if !added_existing_edge_import && !atom_owned_by_scope_module {
                if let Some((source_binding, source_filename)) =
                    factory_binding_filename_by_atom.get(atom)
                {
                    add_factory_atom_import(
                        &mut imports_by_filename,
                        &meta.filename,
                        source_binding,
                        source_filename,
                    );
                }
            }
        }
        // Export getter bodies (`__export(ns, { name: () => binding })`) are
        // module surface, not body code. If a getter re-exports a binding from
        // another extracted module, import it here so the later export
        // statement does not reference an undeclared local.
        for export_binding in &meta.exported_bindings {
            if meta.declared_bindings.contains(export_binding) {
                continue;
            }
            if declared_atoms.contains(&export_binding.0) {
                continue;
            }
            if let Some(&source_mi) = binding_to_module.get(export_binding) {
                if source_mi != mi {
                    imports_by_source
                        .entry(source_mi)
                        .or_default()
                        .push(export_binding.clone());
                }
            } else if let Some((source_binding, source_mi)) =
                binding_module_by_atom.get(&export_binding.0)
            {
                if *source_mi != mi {
                    imports_by_source
                        .entry(*source_mi)
                        .or_default()
                        .push(source_binding.clone());
                }
            } else if factory_preassigned_bindings.contains_key(export_binding) {
                let source_filename = binding_to_filename
                    .get(export_binding)
                    .expect("factory preassigned binding should have an owner filename");
                if *source_filename != meta.filename {
                    imports_by_filename
                        .entry(source_filename.clone())
                        .or_default()
                        .push(export_binding.clone());
                }
            } else if scope_entry_imports[mi].contains(export_binding) {
                imports_by_filename
                    .entry("entry.js".to_string())
                    .or_default()
                    .push(export_binding.clone());
            } else if external_imports.contains_key(export_binding)
                && !meta.local_import_bindings.contains(export_binding)
            {
                external_import_bindings.insert(export_binding.clone());
            }
        }
        let mut external_import_bindings: Vec<BindingId> =
            external_import_bindings.into_iter().collect();
        external_import_bindings.sort_by(|a, b| a.0.cmp(&b.0));
        let mut external_imported_atoms = HashSet::default();
        for binding in external_import_bindings {
            if declared_atoms.contains(&binding.0) {
                continue;
            }
            if let Some(import) = external_imports.get(&binding) {
                external_imported_atoms.insert(binding.0.clone());
                module_items.push(make_external_import_stmt(import));
            }
        }
        let mut import_renames: Vec<BindingRename> = Vec::new();
        let mut reserved_import_atoms = declared_atoms.clone();
        reserved_import_atoms.extend(
            binding_to_filename
                .iter()
                .filter(|(_, filename)| *filename == &meta.filename)
                .map(|((atom, _), _)| atom.clone()),
        );
        reserved_import_atoms.extend(
            meta.local_import_bindings
                .iter()
                .map(|(atom, _)| atom.clone()),
        );
        let mut import_sources: Vec<usize> = imports_by_source.keys().copied().collect();
        import_sources.sort();
        let mut imported_atoms = HashSet::default();
        for source_mi in import_sources {
            let bindings = imports_by_source.get_mut(&source_mi).unwrap();
            bindings.sort_by(|a, b| a.0.cmp(&b.0));
            bindings.dedup();
            let mut names = Vec::new();
            for binding in bindings {
                let imported = binding.0.clone();
                let local = reserve_import_atom(&imported, &mut reserved_import_atoms);
                if local != imported {
                    import_renames.push(BindingRename {
                        old: binding.clone(),
                        new: local.clone(),
                    });
                }
                imported_atoms.insert(local.clone());
                names.push((imported, local));
            }
            module_items.push(make_named_import_stmt_with_aliases(
                &names,
                &relative_import_path(&meta.filename, &metas[source_mi].filename),
            ));
        }
        reserved_import_atoms.extend(imported_atoms.iter().cloned());
        let mut import_filenames: Vec<String> = imports_by_filename.keys().cloned().collect();
        import_filenames.sort();
        for source_filename in import_filenames {
            let bindings = imports_by_filename.get_mut(&source_filename).unwrap();
            bindings.sort_by(|a, b| a.0.cmp(&b.0));
            bindings.dedup();
            let mut names = Vec::new();
            for binding in bindings {
                let local = reserve_import_atom(&binding.0, &mut reserved_import_atoms);
                if local != binding.0 {
                    import_renames.push(BindingRename {
                        old: binding.clone(),
                        new: local.clone(),
                    });
                }
                imported_atoms.insert(local.clone());
                let imported = entry_link_imported_name(
                    &ie.entry_link_export_names,
                    &source_filename,
                    &binding.0,
                );
                names.push((imported, local));
            }
            let rel_path = relative_import_path(&meta.filename, &source_filename);
            module_items.push(make_named_import_stmt_with_aliases(&names, &rel_path));
        }
        imported_atoms.extend(external_imported_atoms);
        let mut local_atoms = declared_atoms.clone();
        local_atoms.extend(
            binding_to_filename
                .iter()
                .filter(|(_, filename)| *filename == &meta.filename)
                .map(|((atom, _), _)| atom.clone()),
        );
        local_atoms.extend(imported_atoms.iter().cloned());
        local_atoms.extend(
            meta.local_import_bindings
                .iter()
                .map(|(atom, _)| atom.clone()),
        );
        module_local_atoms.insert(meta.filename.clone(), local_atoms);
        module_referenced_atoms.insert(meta.filename.clone(), meta.referenced_atoms.clone());
        let namespace_atoms: HashSet<Atom> = meta
            .namespaces
            .iter()
            .map(|namespace| namespace.namespace_binding.0.clone())
            .collect();
        let exports: HashSet<Atom> = if meta.public_exports.is_some() {
            HashSet::default()
        } else {
            effective_exports[mi]
                .iter()
                .filter(|atom| !namespace_atoms.contains(*atom))
                .filter(|atom| declared_atoms.contains(*atom) || imported_atoms.contains(*atom))
                .cloned()
                .collect()
        };

        // Body items with export promotion for exported bindings.
        let body_start = module_items.len();
        let mut remaining_exports = exports;
        module_items.extend(meta.external_items.iter().cloned());
        for item in scope_owned_support_decl_items(
            &meta.owned_support_bindings,
            decl_index_by_binding,
            owned_support_source_items,
        ) {
            if remaining_exports.is_empty() {
                module_items.push(item);
                continue;
            }
            match try_promote_scope_export(item, &remaining_exports) {
                ScopeExportPromotion::Promoted(new_item, promoted) => {
                    module_items.push(new_item);
                    for name in &promoted {
                        remaining_exports.remove(name);
                    }
                }
                ScopeExportPromotion::Unchanged(item) => {
                    module_items.push(item);
                }
            }
        }
        let mut body_spans: Vec<Span> = Vec::with_capacity(meta.body_indices.len());
        for &i in &meta.body_indices {
            let item = source_slots[i].take().expect("body item already consumed");
            body_spans.push(item.span());
            if remaining_exports.is_empty() {
                module_items.push(item);
                continue;
            }
            match try_promote_scope_export(item, &remaining_exports) {
                ScopeExportPromotion::Promoted(new_item, promoted) => {
                    module_items.push(new_item);
                    for name in &promoted {
                        remaining_exports.remove(name);
                    }
                }
                ScopeExportPromotion::Unchanged(item) => {
                    module_items.push(item);
                }
            }
        }
        if !remaining_exports.is_empty() {
            let mut names: Vec<Atom> = remaining_exports.into_iter().collect();
            names.sort();
            module_items.push(make_named_export_stmt(&names));
        }
        if let Some(public_exports) = &meta.public_exports {
            let aliases: Vec<(Atom, Atom)> = public_exports
                .iter()
                .map(|(public, local)| (local.clone(), public.clone()))
                .collect();
            module_items.push(make_named_export_stmt_with_aliases(&aliases));
        }

        rename_bindings(&mut module_items, &import_renames);
        // A namespace the module's own code uses is defined before the body,
        // where esbuild defines it, so the body never sees it undefined.
        let owned_namespace_items: Vec<ModuleItem> =
            meta.namespaces
                .iter()
                .filter(|namespace| meta.owns_namespace(&namespace.namespace_binding))
                .flat_map(|namespace| {
                    std::iter::once(make_namespace_object_decl(&namespace.namespace_binding.0))
                        .chain(make_namespace_define_property_items(
                            &namespace.namespace_binding.0,
                            &namespace.export_entries,
                        ))
                })
                .collect();
        module_items.splice(body_start..body_start, owned_namespace_items);
        module_mentioned_atoms.insert(meta.filename.clone(), ident_atoms_in(&module_items));
        let mut code = emit_items(
            module_items,
            meta.filename.clone(),
            cm.clone(),
            refs.positions,
        );
        for namespace in &meta.namespaces {
            if meta.public_exports.is_some()
                || meta.owns_namespace(&namespace.namespace_binding)
                || !effective_exports[mi].contains(&namespace.namespace_binding.0)
            {
                continue;
            }
            let mut namespace_items =
                vec![make_namespace_object_decl(&namespace.namespace_binding.0)];
            namespace_items.extend(make_namespace_define_property_items(
                &namespace.namespace_binding.0,
                &namespace.export_entries,
            ));
            code.push_str("\n");
            code.push_mapped(emit_items(
                namespace_items,
                meta.filename.clone(),
                cm.clone(),
                refs.positions,
            ));
        }
        modules.push(UnpackedModule {
            id: meta.id.clone(),
            is_entry: false,
            code: code.code,
            filename: meta.filename.clone(),
            source_ranges: spans_byte_ranges(&cm, body_spans.into_iter()),
            inspection_context_ranges: Vec::new(),
            source_input: String::new(),
            generated_source_map: code.points,
            verbatim_source_offset: None,
            mapped_in_every_mode: false,
            to_esm_namespace_imports: false,
        });
    }

    ScopeEmittedModules {
        modules,
        module_local_atoms,
        module_referenced_atoms,
        module_mentioned_atoms,
    }
}

fn build_scope_entry(
    metadata: &ScopeMetadata,
    partition: &mut ScopePartition<'_>,
    maps: &ScopeBindingMaps,
    ie: &ScopeImportExportMaps,
    refs: &ScopeExtractionRefs<'_>,
) -> (HashMap<String, HashSet<BindingId>>, Vec<ModuleItem>) {
    let span = tracing::info_span!("esbuild: scope build entry");
    let _enter = span.enter();
    let ScopePartition {
        source_slots,
        metas,
        consumed_ns,
        removable_export_helper_indices,
        ..
    } = partition;
    let external_imports = &metadata.external_imports;
    let binding_to_module = &maps.binding_to_module;
    let ScopeImportExportMaps {
        remaining_indices,
        entry_referenced,
        scope_needed_entry_bindings,
        binding_module_by_atom,
        entry_exports,
        entry_link_export_names,
        ..
    } = ie;
    let factory_referenced = refs.factory_referenced;

    // Track which external bindings each scope-hoisted module already imports
    // (used later to avoid duplicate imports when merging init factories).
    let mut module_already_imports: HashMap<String, HashSet<BindingId>> = HashMap::default();
    for meta in metas.iter() {
        let imported: HashSet<BindingId> = meta
            .referenced_bindings
            .iter()
            .filter(|b| !meta.declared_bindings.contains(b))
            .filter(|b| {
                binding_to_module.contains_key(b)
                    || external_imports.contains_key(b)
                    || meta.local_import_bindings.contains(b)
            })
            .cloned()
            .collect();
        module_already_imports.insert(meta.filename.clone(), imported);
    }

    // Importers can already reach a binding the entry exports under its own
    // name, or under the existing alias `entry_link_export_names` names.
    let entry_already_exports = |atom: &Atom| {
        entry_exports.direct.contains(atom)
            || entry_link_export_names
                .get(atom)
                .is_some_and(|name| entry_exports.all.contains(name))
    };

    // Restore consumed namespace decls + __export calls whose namespace
    // binding is still referenced by the remaining entry or by factory
    // modules.  Re-inserting them keeps the namespace object alive;
    // importing the individual bindings ensures the __export getters
    // resolve correctly.
    let mut restored_items: Vec<ModuleItem> = Vec::new();
    let mut synthesized_entry_exports: Vec<Atom> = Vec::new();
    let mut restored_namespace_bindings: HashSet<BindingId> = HashSet::default();
    for &(ns_idx, call_idx, boundary) in consumed_ns.iter() {
        if is_lazy_namespace(refs, &boundary.ns_binding)
            || maps
                .initializer_namespaces
                .contains_key(&boundary.ns_binding)
        {
            continue;
        }
        let entry_needs = entry_referenced.contains(&boundary.ns_binding);
        let factory_needs = factory_referenced.contains(&boundary.ns_binding);
        let scope_module_needs = scope_needed_entry_bindings.contains(&boundary.ns_binding);
        if !entry_needs && !factory_needs && !scope_module_needs {
            continue;
        }
        // Users of a namespace its module owns import the module's object.
        if binding_to_module
            .get(&boundary.ns_binding)
            .is_some_and(|&mi| metas[mi].owns_namespace(&boundary.ns_binding))
        {
            continue;
        }
        restored_namespace_bindings.insert(boundary.ns_binding.clone());
        restored_items.push(
            source_slots[ns_idx]
                .take()
                .expect("ns_decl already consumed"),
        );
        let _ = source_slots[call_idx]
            .take()
            .expect("export_call already consumed");
        // Restored namespaces are entry-level compatibility objects. Emitting
        // direct getters here avoids pulling the bundler's `__export` helper
        // and its late runtime aliases into the synthetic entry module.
        //
        // Extracted scope modules already use the same direct namespace setup
        // (`make_namespace_object_decl` + these defineProperty items).
        restored_items.extend(make_namespace_define_property_items(
            &boundary.ns_binding.0,
            &boundary.export_entries,
        ));
        // If a factory or scope module references this namespace but the
        // entry doesn't already export it via an ESM export declaration,
        // synthesize one so `import { ns_a } from "./entry.js"` resolves.
        if (factory_needs || scope_module_needs) && !entry_already_exports(&boundary.ns_binding.0) {
            synthesized_entry_exports.push(boundary.ns_binding.0.clone());
        }
    }
    // Remaining entry declarations that scope modules import from the entry.
    for (atom, _) in scope_needed_entry_bindings
        .iter()
        .filter(|binding| !restored_namespace_bindings.contains(*binding))
    {
        if !entry_already_exports(atom) {
            synthesized_entry_exports.push(atom.clone());
        }
    }
    for index in removable_export_helper_indices.iter() {
        let _ = source_slots[*index].take();
    }
    if !synthesized_entry_exports.is_empty() {
        synthesized_entry_exports.sort();
        synthesized_entry_exports.dedup();
        let names: Vec<(Atom, Atom)> = synthesized_entry_exports
            .into_iter()
            .map(|atom| {
                let exported = entry_link_export_names
                    .get(&atom)
                    .cloned()
                    .unwrap_or_else(|| atom.clone());
                (atom, exported)
            })
            .collect();
        restored_items.push(make_named_export_stmt_with_aliases(&names));
    }
    let mut entry_imports: HashMap<usize, Vec<BindingId>> = HashMap::default();
    for ref_binding in entry_referenced.iter() {
        if restored_namespace_bindings.contains(ref_binding) {
            continue;
        }
        if let Some(&source_mi) = binding_to_module.get(ref_binding) {
            entry_imports
                .entry(source_mi)
                .or_default()
                .push(ref_binding.clone());
        } else if let Some((source_binding, source_mi)) = binding_module_by_atom.get(&ref_binding.0)
        {
            entry_imports
                .entry(*source_mi)
                .or_default()
                .push(source_binding.clone());
        }
    }

    // The front module runs before every other one, even when the entry reads
    // none of its bindings.
    if let Some(front) = front_module_index(metadata, metas) {
        entry_imports.entry(front).or_default();
    }

    let mut remaining: Vec<ModuleItem> = Vec::new();
    let mut entry_tail = restored_items;
    entry_tail.extend(remaining_indices.iter().map(|&i| {
        source_slots[i]
            .take()
            .expect("remaining item already consumed")
    }));
    let mut entry_import_renames: Vec<BindingRename> = Vec::new();
    let mut entry_reserved_atoms: HashSet<Atom> = entry_tail
        .iter()
        .flat_map(|item| {
            module_item_declared_binding_ids(item)
                .into_iter()
                .chain(module_item_import_binding_ids(item))
        })
        .map(|(atom, _)| atom)
        .collect();
    if !entry_imports.is_empty() {
        let mut import_sources: Vec<usize> = entry_imports.keys().copied().collect();
        import_sources.sort();
        for source_mi in import_sources {
            let bindings = entry_imports.get_mut(&source_mi).unwrap();
            bindings.sort_by(|a, b| a.0.cmp(&b.0));
            bindings.dedup();
            let mut names = Vec::new();
            for binding in bindings {
                let imported = binding.0.clone();
                let local = reserve_import_atom(&imported, &mut entry_reserved_atoms);
                if local != imported {
                    entry_import_renames.push(BindingRename {
                        old: binding.clone(),
                        new: local.clone(),
                    });
                }
                names.push((imported, local));
            }
            remaining.push(make_named_import_stmt_with_aliases(
                &names,
                &metas[source_mi].filename,
            ));
        }
    }
    // Factory ownership is provisional until phase 6 finishes merging and
    // demotion. Its final repair_entry_imports pass adds the entry edges using
    // surviving owners, after relocated declarations have been removed. Doing
    // this here leaves stale imports (and needless aliases) when a factory
    // returns to entry. Scope-module imports above already have final owners.
    rename_bindings(&mut entry_tail, &entry_import_renames);
    remaining.extend(entry_tail);

    (module_already_imports, remaining)
}
