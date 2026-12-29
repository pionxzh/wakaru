//! Factory output emission: standalone groups, merged scope-module
//! additions, compatibility redirects, and entry.js. Reads settled ownership.

use swc_core::atoms::Atom;
use swc_core::common::sync::Lrc;
use swc_core::common::{SourceMap, Span, Spanned, SyntaxContext, DUMMY_SP};
use swc_core::ecma::ast::{
    ArrayLit, AssignExpr, AssignOp, AssignTarget, BindingIdent, BlockStmt, Bool, CatchClause,
    ComputedPropName, Decl, Expr, ExprOrSpread, ExprStmt, FnDecl, Function, FunctionBody, Ident,
    IdentName, IfStmt, KeyValueProp, Lit, MemberExpr, MemberProp, Module, ModuleDecl, ModuleItem,
    Number, ObjectLit, Pat, Prop, PropName, PropOrSpread, ReturnStmt, SimpleAssignTarget, Stmt,
    ThrowStmt, TryStmt, VarDecl, VarDeclKind, VarDeclarator,
};

use crate::collections::{HashMap, HashSet};
use crate::rules::rename_utils::{rename_bindings, BindingRename};
use crate::unpacker::emit_esm::{make_named_import_stmt, make_named_import_stmt_with_aliases};
use crate::unpacker::{
    emit_esm, has_use_strict_directive, module_item_declared_binding_ids, span_byte_range,
    spans_byte_ranges, BindingId, MappedCode, SourcePositions, UnpackedModule,
};

use super::bindings::{
    atom_to_filename_binding_map, filter_item_excluding_bindings, ident_atoms_in,
    module_item_import_binding_ids, unresolved_candidate_references, ExternalImport,
};
use super::commonjs_groups::CommonJsGroups;
use super::factories::{filter_helper_factory_declarators, CjsFactoryParams};
use super::lazy_import::resolve_lazy_import_placeholders;
use super::ownership::{
    relocated_entry_bindings, FactoryOwnership, MergedModulePlan, PendingFactory, TopLevelIndex,
    TopLevelWriterItem,
};
use super::synthesis::{
    emit_items, entry_link_imported_name, export_items, factory_owned_decl_items,
    factory_owned_export_names, filter_item_to_owned_bindings, make_external_import_stmt,
    namespace_getter_items, relative_import_path, reserve_import_atom,
};

/// Re-synthesizes demoted factories into the entry at their source positions
/// so entry call sites stay after the definition.
pub(super) fn restore_demoted_factories(
    remaining_entry: &mut Vec<ModuleItem>,
    demoted_factories: Vec<PendingFactory>,
) {
    // The synthesized cache/guard joins the entry's top-level scope, so no
    // name that scope can see may take it: a declaration or import (a `var`
    // collision silently skips the body, a lexical one is a duplicate
    // declaration), a free reference anywhere in the entry or in any
    // restored body (it would observe the helper instead of the global), or
    // a body local or parameter (it would shadow the helper inside the
    // callable). Reserve every mentioned name before the first helper is
    // named; over-reserving only costs a suffix.
    let mut reserved_entry_atoms = ident_atoms_in(remaining_entry);
    for factory in &demoted_factories {
        reserved_entry_atoms.insert(factory.var_name.clone());
        reserved_entry_atoms.extend(ident_atoms_in(&factory.body_stmts));
    }
    let mut restored_items: Vec<(u32, ModuleItem)> = Vec::new();
    for factory in demoted_factories {
        restored_items.extend(match &factory.cjs_params {
            Some(cjs_params) => {
                let cache = reserve_import_atom(
                    &format!("__wakaru_{}_cache", factory.var_name).into(),
                    &mut reserved_entry_atoms,
                );
                synthesize_entry_cjs_items(
                    &factory.var_name,
                    &cache,
                    cjs_params,
                    factory.body_stmts,
                    factory.span,
                )
            }
            None => {
                let guard = reserve_import_atom(
                    &format!("__wakaru_{}_initialized", factory.var_name).into(),
                    &mut reserved_entry_atoms,
                );
                let kept_error = factory.keeps_error.then(|| {
                    reserve_import_atom(
                        &format!("__wakaru_{}_error", factory.var_name).into(),
                        &mut reserved_entry_atoms,
                    )
                });
                synthesize_entry_init_items(
                    &factory.var_name,
                    &guard,
                    kept_error.as_ref(),
                    factory.body_stmts,
                    factory.span,
                )
            }
        });
    }
    for (position, item) in restored_items {
        insert_at_source_position(remaining_entry, position, item);
    }
}

fn insert_at_source_position(items: &mut Vec<ModuleItem>, position: u32, item: ModuleItem) {
    let index = items
        .iter()
        .position(|existing| existing.span().lo.0 > position)
        .unwrap_or(items.len());
    items.insert(index, item);
}

/// Declares the state of demoted groups in the entry again. A declaration of
/// its own never left the entry, but one that shares a statement with a
/// factory (`var state, init = __esm(...)`) did when no entry code reads it.
pub(super) fn restore_demoted_declarations(
    remaining_entry: &mut Vec<ModuleItem>,
    source_items: &[ModuleItem],
    entry_dropped_syms: &HashSet<Atom>,
    decl_indices: &HashMap<BindingId, usize>,
    demoted_bindings: &HashSet<BindingId>,
) {
    if demoted_bindings.is_empty() {
        return;
    }
    let declared: HashSet<Atom> = remaining_entry
        .iter()
        .flat_map(module_item_declared_binding_ids)
        .map(|(atom, _)| atom)
        .collect();
    let mut missing: HashMap<usize, HashSet<Atom>> = HashMap::default();
    for binding in demoted_bindings {
        if declared.contains(&binding.0) || entry_dropped_syms.contains(&binding.0) {
            continue;
        }
        if let Some(index) = decl_indices.get(binding) {
            missing.entry(*index).or_default().insert(binding.0.clone());
        }
    }
    let mut missing: Vec<(usize, HashSet<Atom>)> = missing.into_iter().collect();
    missing.sort_unstable_by_key(|(index, _)| *index);
    for (index, atoms) in missing {
        let Some(item) =
            filter_helper_factory_declarators(&source_items[index], entry_dropped_syms)
                .and_then(|item| filter_item_to_owned_bindings(&item, &atoms))
        else {
            continue;
        };
        insert_at_source_position(remaining_entry, item.span().lo.0, item);
    }
}

/// Groups standalone factories by output file, in first-seen order.
pub(super) fn group_standalone_factories(
    standalone_factories: Vec<PendingFactory>,
) -> Vec<(String, Vec<PendingFactory>)> {
    let mut group_order = Vec::new();
    let mut groups: HashMap<String, Vec<PendingFactory>> = HashMap::default();
    for factory in standalone_factories {
        if !groups.contains_key(&factory.filename) {
            group_order.push(factory.filename.clone());
        }
        groups
            .entry(factory.filename.clone())
            .or_default()
            .push(factory);
    }
    group_order
        .into_iter()
        .map(|filename| {
            let factories = groups
                .remove(&filename)
                .expect("standalone factory group should exist");
            (filename, factories)
        })
        .collect()
}

/// Emits one standalone factory group: imports, owned support declarations
/// and relocated writers, exports of owned state, then the init callables.
pub(super) fn emit_standalone_group(
    group_filename: String,
    factories: Vec<PendingFactory>,
    source_items: &[ModuleItem],
    index: &TopLevelIndex,
    ownership: &FactoryOwnership,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> UnpackedModule {
    let binding_to_filename = &ownership.binding_to_filename;
    let factory_owned_bindings = &ownership.factory_owned_bindings;
    let relocated_writer_items: &[TopLevelWriterItem] = ownership
        .relocated_writers
        .get(&group_filename)
        .map_or(&[], Vec::as_slice);
    let group_id = factories[0].var_name.to_string();
    let mut group_source_ranges: Vec<_> = factories
        .iter()
        .filter_map(|factory| span_byte_range(&cm, factory.span))
        .collect();
    let group_write_bindings: HashSet<BindingId> = factories
        .iter()
        .flat_map(|factory| factory.write_bindings.iter().cloned())
        .collect();
    // An owned namespace's getters follow its declaration, at its position.
    let mut owned_prelude_items: Vec<(u32, ModuleItem)> = Vec::new();
    for item in factory_owned_decl_items(
        &group_filename,
        factory_owned_bindings,
        &index.decl_indices,
        source_items,
    ) {
        let position = item.span().lo.0;
        let getters = namespace_getter_items(
            &item,
            factory_owned_bindings.get(&group_filename),
            &ownership.namespace_getters,
        );
        owned_prelude_items.push((position, item));
        owned_prelude_items.extend(getters.into_iter().map(|getter| (position, getter)));
    }
    owned_prelude_items.extend(relocated_writer_items.iter().map(|writer| {
        let item = source_items[writer.source_index].clone();
        (item.span().lo.0, item)
    }));
    owned_prelude_items.sort_by_key(|(position, _)| *position);
    group_source_ranges.extend(spans_byte_ranges(
        &cm,
        owned_prelude_items.iter().map(|(_, item)| item.span()),
    ));
    let declared_owned_atoms: HashSet<Atom> = owned_prelude_items
        .iter()
        .flat_map(|(_, item)| module_item_declared_binding_ids(item))
        .map(|(atom, _)| atom)
        .collect();
    let owned_export_atoms: HashSet<Atom> = factory_owned_bindings
        .get(&group_filename)
        .into_iter()
        .flat_map(|bindings| bindings.iter())
        .map(|(atom, _)| atom.clone())
        .collect();
    let mut extended_referenced_bindings: HashSet<BindingId> = factories
        .iter()
        .flat_map(|factory| factory.referenced_bindings.iter().cloned())
        .collect();
    extended_referenced_bindings.extend(
        relocated_writer_items
            .iter()
            .flat_map(|writer| writer.referenced_bindings.iter().cloned()),
    );
    for owned_binding in factory_owned_bindings
        .get(&group_filename)
        .into_iter()
        .flatten()
    {
        if let Some(references) = index.decl_references.get(owned_binding) {
            extended_referenced_bindings.extend(references.iter().cloned());
        }
    }

    let mut import_items: Vec<ModuleItem> = Vec::new();
    let mut external_import_bindings: HashSet<BindingId> = HashSet::default();
    let mut import_renames: Vec<BindingRename> = Vec::new();

    if !binding_to_filename.is_empty() {
        // Group factory's referenced bindings by source module filename.
        let mut imports_by_source: HashMap<String, Vec<BindingId>> = HashMap::default();
        let owned = factory_owned_bindings
            .get(&group_filename)
            .cloned()
            .unwrap_or_default();
        for ref_binding in &extended_referenced_bindings {
            // Don't import bindings that this factory writes to.
            if group_write_bindings.contains(ref_binding)
                || owned.contains(ref_binding)
                || declared_owned_atoms.contains(&ref_binding.0)
            {
                continue;
            }
            if let Some(source_filename) = binding_to_filename.get(ref_binding) {
                if source_filename == &group_filename {
                    continue;
                }
                imports_by_source
                    .entry(source_filename.clone())
                    .or_default()
                    .push(ref_binding.clone());
            } else if index.external_imports.contains_key(ref_binding) {
                external_import_bindings.insert(ref_binding.clone());
            }
        }
        let mut reserved_import_atoms = declared_owned_atoms.clone();
        reserved_import_atoms.extend(owned_export_atoms.iter().cloned());
        reserved_import_atoms.extend(group_write_bindings.iter().map(|(atom, _)| atom.clone()));
        let mut source_filenames: Vec<String> = imports_by_source.keys().cloned().collect();
        source_filenames.sort();
        for source_filename in source_filenames {
            let bindings = imports_by_source.get_mut(&source_filename).unwrap();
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
                let imported = entry_link_imported_name(
                    &ownership.entry_link_export_names,
                    &source_filename,
                    &binding.0,
                );
                names.push((imported, local));
            }
            let rel_path = relative_import_path(&group_filename, &source_filename);
            import_items.push(make_named_import_stmt_with_aliases(&names, &rel_path));
        }
    }
    let mut external_import_bindings: Vec<BindingId> =
        external_import_bindings.into_iter().collect();
    external_import_bindings.sort_by(|a, b| a.0.cmp(&b.0));
    for binding in external_import_bindings {
        if let Some(import) = index.external_imports.get(&binding) {
            import_items.push(make_external_import_stmt(import));
        }
    }

    let mut body_items: Vec<ModuleItem> = import_items
        .into_iter()
        .chain(owned_prelude_items.into_iter().map(|(_, item)| item))
        .chain(export_items(&factory_owned_export_names(
            &group_filename,
            factory_owned_bindings,
        )))
        .collect();
    rename_bindings(&mut body_items, &import_renames);
    // As in the entry, every name the module body or any factory body
    // mentions is visible in the helpers' scope: declarations, imports, and
    // free references that would observe a helper taking their name.
    let mut reserved_helper_atoms = ident_atoms_in(&body_items);
    reserved_helper_atoms.extend(owned_export_atoms.iter().cloned());
    reserved_helper_atoms.extend(group_write_bindings.iter().map(|(atom, _)| atom.clone()));
    for factory in &factories {
        reserved_helper_atoms.insert(factory.var_name.clone());
        reserved_helper_atoms.extend(ident_atoms_in(&factory.body_stmts));
    }

    let mut write_names: Vec<Atom> = group_write_bindings
        .iter()
        .filter(|binding| {
            binding_to_filename
                .get(*binding)
                .is_some_and(|filename| filename == &group_filename)
                && !declared_owned_atoms.contains(&binding.0)
        })
        .map(|(atom, _)| atom.clone())
        .collect();
    write_names.sort();
    write_names.dedup();

    let mut code = MappedCode::default();
    // Other modules may import and call this synthetic init function while
    // this module is still evaluating through an ESM cycle. Keep the
    // module-local storage it mutates before the exported callable wrapper,
    // otherwise later VarDeclToLetConst can turn trailing `var` storage
    // into TDZ-sensitive `let` declarations.
    if !body_items.is_empty() {
        code.push_mapped(emit_items(
            body_items,
            group_filename.clone(),
            cm.clone(),
            positions,
        ));
    }
    if !write_names.is_empty() {
        let names = write_names
            .iter()
            .map(|name| name.as_ref())
            .collect::<Vec<_>>()
            .join(", ");
        code.push_str(&format!("export var {names};\n"));
    }
    for mut factory in factories {
        rename_bindings(&mut factory.body_stmts, &import_renames);
        let factory_body_stmts = std::mem::take(&mut factory.body_stmts);
        code.push_mapped(emit_factory_function_code(
            &factory.var_name,
            factory.cjs_params.as_ref(),
            factory.keeps_error,
            CallableForm::Export,
            factory_body_stmts,
            &mut reserved_helper_atoms,
            group_filename.clone(),
            cm.clone(),
            positions,
        ));
    }
    UnpackedModule {
        id: group_id,
        is_entry: false,
        code: code.code,
        filename: group_filename,
        source_ranges: group_source_ranges,
        inspection_context_ranges: Vec::new(),
        source_input: String::new(),
        generated_source_map: code.points,
        verbatim_source_offset: None,
        mapped_in_every_mode: false,
        to_esm_namespace_imports: false,
    }
}

/// How a factory's callable leaves its file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallableForm {
    /// `export function name()`.
    Export,
    /// `function name()`, which the file publishes on `exports`
    /// ([`emit_commonjs_standalone_group`]).
    CommonJs,
}

/// Emits a standalone group [`CommonJsGroups`] admits as a CommonJS file:
/// each callable published on `exports`, the callables of other such files
/// it calls taken from their `require`, then the callables
/// (`commonjs_groups`).
pub(super) fn emit_commonjs_standalone_group(
    group_filename: String,
    factories: Vec<PendingFactory>,
    groups: &CommonJsGroups,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> UnpackedModule {
    let group_id = factories[0].var_name.to_string();
    let source_ranges: Vec<_> = factories
        .iter()
        .filter_map(|factory| span_byte_range(&cm, factory.span))
        .collect();
    let own: HashSet<&BindingId> = factories.iter().map(|factory| &factory.binding).collect();
    let mut required: HashMap<&str, Vec<&BindingId>> = HashMap::default();
    for factory in &factories {
        for binding in &factory.referenced_bindings {
            if own.contains(binding) {
                continue;
            }
            if let Some(owner) = groups.callables.get(binding) {
                if owner != &group_filename {
                    required.entry(owner.as_str()).or_default().push(binding);
                }
            }
        }
    }
    let mut reserved: HashSet<Atom> = factories
        .iter()
        .map(|factory| factory.var_name.clone())
        .collect();
    let mut renames: Vec<BindingRename> = Vec::new();
    let mut code = MappedCode::default();
    if groups.strict {
        code.push_str("\"use strict\";\n");
    }
    for factory in &factories {
        let name = &factory.var_name;
        code.push_str(&format!("exports.{name} = {name};\n"));
    }
    let mut owners: Vec<&str> = required.keys().copied().collect();
    owners.sort_unstable();
    for owner in owners {
        let bindings = required.get_mut(owner).expect("listed owner");
        bindings.sort_by(|a, b| a.0.cmp(&b.0));
        bindings.dedup();
        let names: Vec<String> = bindings
            .iter()
            .map(|binding| {
                let local = reserve_import_atom(&binding.0, &mut reserved);
                if local == binding.0 {
                    local.to_string()
                } else {
                    renames.push(BindingRename {
                        old: (*binding).clone(),
                        new: local.clone(),
                    });
                    format!("{}: {local}", binding.0)
                }
            })
            .collect();
        let specifier = relative_import_path(&group_filename, owner);
        code.push_str(&format!(
            "const {{ {} }} = require({});\n",
            names.join(", "),
            serde_json::to_string(&specifier).expect("a string serializes")
        ));
    }
    for mut factory in factories {
        rename_bindings(&mut factory.body_stmts, &renames);
        code.push_mapped(emit_factory_function_code(
            &factory.var_name,
            factory.cjs_params.as_ref(),
            factory.keeps_error,
            CallableForm::CommonJs,
            factory.body_stmts,
            &mut reserved,
            group_filename.clone(),
            cm.clone(),
            positions,
        ));
    }
    UnpackedModule {
        id: group_id,
        is_entry: false,
        code: code.code,
        filename: group_filename,
        source_ranges,
        inspection_context_ranges: Vec::new(),
        source_input: String::new(),
        generated_source_map: code.points,
        verbatim_source_offset: None,
        mapped_in_every_mode: false,
        to_esm_namespace_imports: false,
    }
}

/// Emits a CommonJS factory as a plain CommonJS module: its body, whose
/// parameters already carry the wrapper's names (see `eager_commonjs`).
pub(super) fn emit_eager_commonjs_module(
    factory: PendingFactory,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> UnpackedModule {
    let source_ranges = span_byte_range(&cm, factory.span).into_iter().collect();
    let code = emit_items(
        factory
            .body_stmts
            .into_iter()
            .map(ModuleItem::Stmt)
            .collect(),
        factory.filename.clone(),
        cm,
        positions,
    );
    UnpackedModule {
        id: factory.var_name.to_string(),
        is_entry: false,
        code: code.code,
        filename: factory.filename,
        source_ranges,
        inspection_context_ranges: Vec::new(),
        source_input: String::new(),
        generated_source_map: code.points,
        verbatim_source_offset: None,
        mapped_in_every_mode: false,
        // Each namespace import of the module is a `__toESM` declaration
        // of one of its calls (`eager_commonjs`).
        to_esm_namespace_imports: true,
    }
}

/// Compatibility files for writer-group members that are not canonical: each
/// re-exports its canonical group file.
pub(super) fn redirect_stub_modules(redirects: &HashMap<String, String>) -> Vec<UnpackedModule> {
    let mut factory_redirects: Vec<(&String, &String)> = redirects.iter().collect();
    factory_redirects.sort();
    factory_redirects
        .into_iter()
        .map(|(filename, canonical)| {
            let specifier = relative_import_path(filename, canonical);
            UnpackedModule {
                id: filename.strip_suffix(".js").unwrap_or(filename).to_string(),
                is_entry: false,
                code: format!("export * from \"{specifier}\";\n"),
                filename: filename.clone(),
                source_ranges: Vec::new(),
                inspection_context_ranges: Vec::new(),
                source_input: String::new(),
                generated_source_map: Vec::new(),
                verbatim_source_offset: None,
                mapped_in_every_mode: false,
                to_esm_namespace_imports: false,
            }
        })
        .collect()
}

/// Emits entry.js: the remaining top-level items plus restored demoted
/// factories, without relocated declarations and writers, with imports
/// repaired against the final owners.
pub(super) fn emit_entry(
    mut remaining_entry: Vec<ModuleItem>,
    demoted_factories: Vec<PendingFactory>,
    standalone_factory_write_bindings: &HashSet<BindingId>,
    index: &TopLevelIndex,
    ownership: &FactoryOwnership,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> UnpackedModule {
    restore_demoted_factories(&mut remaining_entry, demoted_factories);
    let relocated_entry_bindings =
        relocated_entry_bindings(standalone_factory_write_bindings, index, ownership);
    if !relocated_entry_bindings.is_empty() {
        let relocated_entry_atoms: HashSet<Atom> = relocated_entry_bindings
            .iter()
            .map(|(atom, _)| atom.clone())
            .collect();
        // Entry imports that still name any original file of an affected
        // group, canonical or redirected, point at the relocated state.
        let factory_import_specifiers: HashSet<String> = ownership
            .affected_group_files()
            .map(|filename| relative_import_path("entry.js", filename))
            .collect();
        remaining_entry = remaining_entry
            .into_iter()
            .filter_map(|item| {
                if let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &item {
                    if import
                        .src
                        .value
                        .as_str()
                        .is_some_and(|source| factory_import_specifiers.contains(source))
                    {
                        return None;
                    }
                }
                filter_item_excluding_bindings(
                    &item,
                    &relocated_entry_bindings,
                    &relocated_entry_atoms,
                )
            })
            .collect();
    }
    let relocated_factory_writer_spans: HashSet<(u32, u32)> = ownership
        .relocated_writers
        .values()
        .flatten()
        .map(|writer| (writer.span.lo.0, writer.span.hi.0))
        .collect();
    if !relocated_factory_writer_spans.is_empty() {
        remaining_entry.retain(|item| {
            !relocated_factory_writer_spans.contains(&(item.span().lo.0, item.span().hi.0))
        });
    }
    let entry_ranges = spans_byte_ranges(&cm, remaining_entry.iter().map(|item| item.span()));
    let mut remaining_entry = repair_entry_imports(remaining_entry, &ownership.binding_to_filename);
    resolve_lazy_import_placeholders(&mut remaining_entry, "entry.js");
    let entry_module = Module {
        span: Default::default(),
        body: remaining_entry,
        shebang: None,
    };
    let code = emit_esm::emit_module(entry_module, "entry.js".to_string(), cm, positions);
    UnpackedModule {
        id: "entry".to_string(),
        is_entry: true,
        code: code.code,
        filename: "entry.js".to_string(),
        source_ranges: entry_ranges,
        inspection_context_ranges: Vec::new(),
        source_input: String::new(),
        generated_source_map: code.points,
        verbatim_source_offset: None,
        mapped_in_every_mode: false,
        to_esm_namespace_imports: false,
    }
}

/// Appends a planned merge to its scope module: synthesized imports, adopted
/// declarations and their export, then the init callables.
pub(super) fn emit_merged_module_plan(
    module: &mut UnpackedModule,
    plan: MergedModulePlan,
    source_items: &[ModuleItem],
    external_imports: &HashMap<BindingId, ExternalImport>,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) {
    let MergedModulePlan {
        external_imports: external_import_bindings,
        named_imports,
        owned_items,
        export_names,
        init_bodies,
        mut helper_reserved_atoms,
        ..
    } = plan;
    let body_items: Vec<ModuleItem> = external_import_bindings
        .iter()
        .filter_map(|binding| external_imports.get(binding))
        .map(make_external_import_stmt)
        .chain(
            named_imports
                .iter()
                .map(|(specifier, names)| make_named_import_stmt_with_aliases(names, specifier)),
        )
        .chain(owned_items.iter().filter_map(|(index, owned_atoms)| {
            filter_item_to_owned_bindings(&source_items[*index], owned_atoms)
        }))
        .chain(export_items(&export_names))
        .collect();
    // The plan reserves what the module and the init bodies mention; the
    // items appended here join the same scope.
    helper_reserved_atoms.extend(ident_atoms_in(&body_items));
    let extra_code = emit_items(body_items, module.filename.clone(), cm.clone(), positions);
    module.code.push('\n');
    module.append_mapped(extra_code);
    for body in init_bodies {
        module.append_mapped(emit_factory_function_code(
            &body.name,
            body.cjs_params.as_ref(),
            body.keeps_error,
            CallableForm::Export,
            body.stmts,
            &mut helper_reserved_atoms,
            module.filename.clone(),
            cm.clone(),
            positions,
        ));
    }
}

/// Re-synthesize a demoted lazy factory into entry-resident items: a guard
/// flag plus a plain init function, mirroring [`emit_factory_function_code`]
/// without the export. The helper wrapper (`__esm`) was already stripped from
/// the entry, so the source statement cannot simply be restored. The function
/// keeps the factory statement's span so entry provenance still covers the
/// original bytes.
fn synthesize_entry_init_items(
    var_name: &Atom,
    guard_name: &Atom,
    kept_error: Option<&Atom>,
    body_stmts: Vec<Stmt>,
    span: Span,
) -> Vec<(u32, ModuleItem)> {
    let guard = Ident::new(guard_name.clone(), DUMMY_SP, SyntaxContext::empty());
    let guard_decl = ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
        span: DUMMY_SP,
        ctxt: SyntaxContext::empty(),
        kind: VarDeclKind::Var,
        declare: false,
        decls: vec![VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent {
                id: guard.clone(),
                type_ann: None,
            }),
            init: Some(Box::new(Expr::Lit(Lit::Bool(Bool {
                span: DUMMY_SP,
                value: false,
            })))),
            definite: false,
        }],
    }))));

    let mut stmts: Vec<Stmt> = Vec::with_capacity(body_stmts.len() + 2);
    stmts.push(Stmt::If(IfStmt {
        span: DUMMY_SP,
        test: Box::new(Expr::Ident(guard.clone())),
        cons: Box::new(Stmt::Return(ReturnStmt {
            span: DUMMY_SP,
            arg: None,
        })),
        alt: None,
    }));
    stmts.push(Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                id: guard,
                type_ann: None,
            })),
            right: Box::new(Expr::Lit(Lit::Bool(Bool {
                span: DUMMY_SP,
                value: true,
            }))),
        })),
    }));
    let error_decl = match kept_error {
        Some(error) => {
            let (check, guarded) = keep_thrown_error(error, var_name, body_stmts);
            stmts.insert(0, check);
            stmts.push(guarded);
            Some(error_var_decl(error))
        }
        None => {
            stmts.extend(body_stmts);
            None
        }
    };

    let init_fn = ModuleItem::Stmt(Stmt::Decl(Decl::Fn(FnDecl {
        ident: Ident::new(var_name.clone(), DUMMY_SP, SyntaxContext::empty()),
        declare: false,
        function: Box::new(Function {
            params: Vec::new(),
            decorators: Vec::new(),
            span,
            ctxt: SyntaxContext::empty(),
            body: Some(FunctionBody {
                span: DUMMY_SP,
                stmts,
            }),
            is_generator: false,
            is_async: false,
            type_params: None,
            return_type: None,
            this_param: None,
        }),
    })));

    let mut items = vec![(span.lo.0, guard_decl)];
    items.extend(error_decl.map(|decl| (span.lo.0, decl)));
    items.push((span.lo.0, init_fn));
    items
}

/// `var error;`, the slot a rolldown `__esmMin` initializer keeps its
/// thrown error in.
fn error_var_decl(error: &Atom) -> ModuleItem {
    ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
        span: DUMMY_SP,
        ctxt: SyntaxContext::empty(),
        kind: VarDeclKind::Var,
        declare: false,
        decls: vec![VarDeclarator {
            span: DUMMY_SP,
            name: Pat::Ident(BindingIdent {
                id: Ident::new(error.clone(), DUMMY_SP, SyntaxContext::empty()),
                type_ann: None,
            }),
            init: None,
            definite: false,
        }],
    }))))
}

/// `if (error) throw error[0];` and `try { body } catch (thrown) { error =
/// [thrown]; throw thrown; }`: rolldown's `__esmMin` throws an error the
/// factory threw again on every later call. The catch parameter takes a name
/// the body does not mention (see [`ident_atoms_in`]).
fn keep_thrown_error(error: &Atom, var_name: &Atom, body_stmts: Vec<Stmt>) -> (Stmt, Stmt) {
    let ident = |sym: &Atom| Ident::new(sym.clone(), DUMMY_SP, SyntaxContext::empty());
    let mut mentioned = ident_atoms_in(&body_stmts);
    mentioned.insert(error.clone());
    let thrown = reserve_import_atom(
        &format!("__wakaru_{var_name}_thrown").into(),
        &mut mentioned,
    );
    let check = Stmt::If(IfStmt {
        span: DUMMY_SP,
        test: Box::new(Expr::Ident(ident(error))),
        cons: Box::new(Stmt::Throw(ThrowStmt {
            span: DUMMY_SP,
            arg: Box::new(Expr::Member(MemberExpr {
                span: DUMMY_SP,
                obj: Box::new(Expr::Ident(ident(error))),
                prop: MemberProp::Computed(ComputedPropName {
                    span: DUMMY_SP,
                    expr: Box::new(Expr::Lit(Lit::Num(Number {
                        span: DUMMY_SP,
                        value: 0.0,
                        raw: None,
                    }))),
                }),
            })),
        })),
        alt: None,
    });
    let remember = Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                id: ident(error),
                type_ann: None,
            })),
            right: Box::new(Expr::Array(ArrayLit {
                span: DUMMY_SP,
                elems: vec![Some(ExprOrSpread {
                    spread: None,
                    expr: Box::new(Expr::Ident(ident(&thrown))),
                })],
            })),
        })),
    });
    let guarded = Stmt::Try(Box::new(TryStmt {
        span: DUMMY_SP,
        block: BlockStmt {
            span: DUMMY_SP,
            ctxt: SyntaxContext::empty(),
            stmts: body_stmts,
        },
        handler: Some(CatchClause {
            span: DUMMY_SP,
            param: Some(Pat::Ident(BindingIdent {
                id: ident(&thrown),
                type_ann: None,
            })),
            body: BlockStmt {
                span: DUMMY_SP,
                ctxt: SyntaxContext::empty(),
                stmts: vec![
                    remember,
                    Stmt::Throw(ThrowStmt {
                        span: DUMMY_SP,
                        arg: Box::new(Expr::Ident(ident(&thrown))),
                    }),
                ],
            },
        }),
        finalizer: None,
    }));
    (check, guarded)
}

/// Re-synthesize a demoted CommonJS factory into the entry as a cached
/// callable, mirroring the standalone emission shape:
/// `var cache; function name() { if (cache) return ...; var exports = {};
/// [var module = { exports };] cache = ...; <body> return ...; }`.
fn synthesize_entry_cjs_items(
    var_name: &Atom,
    cache_name: &Atom,
    cjs_params: &CjsFactoryParams,
    body_stmts: Vec<Stmt>,
    span: Span,
) -> Vec<(u32, ModuleItem)> {
    let ident = |sym: &Atom| Ident::new(sym.clone(), DUMMY_SP, SyntaxContext::empty());
    let var_stmt = |name: Ident, init: Option<Expr>| {
        Stmt::Decl(Decl::Var(Box::new(VarDecl {
            span: DUMMY_SP,
            ctxt: SyntaxContext::empty(),
            kind: VarDeclKind::Var,
            declare: false,
            decls: vec![VarDeclarator {
                span: DUMMY_SP,
                name: Pat::Ident(BindingIdent {
                    id: name,
                    type_ann: None,
                }),
                init: init.map(Box::new),
                definite: false,
            }],
        })))
    };
    let exports_member = |obj: Ident| {
        Expr::Member(MemberExpr {
            span: DUMMY_SP,
            obj: Box::new(Expr::Ident(obj)),
            prop: MemberProp::Ident(IdentName::new("exports".into(), DUMMY_SP)),
        })
    };

    let cache = ident(cache_name);
    let exports = ident(&cjs_params.exports);
    let module = cjs_params.module.as_ref().map(ident);
    let cache_decl = ModuleItem::Stmt(var_stmt(cache.clone(), None));

    let cached_return = match &module {
        Some(_) => exports_member(cache.clone()),
        None => Expr::Ident(cache.clone()),
    };
    let mut stmts: Vec<Stmt> = Vec::with_capacity(body_stmts.len() + 5);
    stmts.push(Stmt::If(IfStmt {
        span: DUMMY_SP,
        test: Box::new(Expr::Ident(cache.clone())),
        cons: Box::new(Stmt::Return(ReturnStmt {
            span: DUMMY_SP,
            arg: Some(Box::new(cached_return)),
        })),
        alt: None,
    }));
    stmts.push(var_stmt(
        exports.clone(),
        Some(Expr::Object(ObjectLit {
            span: DUMMY_SP,
            props: Vec::new(),
        })),
    ));
    if let Some(module) = &module {
        stmts.push(var_stmt(
            module.clone(),
            Some(Expr::Object(ObjectLit {
                span: DUMMY_SP,
                props: vec![PropOrSpread::Prop(Box::new(Prop::KeyValue(KeyValueProp {
                    key: PropName::Ident(IdentName::new("exports".into(), DUMMY_SP)),
                    value: Box::new(Expr::Ident(exports.clone())),
                })))],
            })),
        ));
    }
    let cache_value = match &module {
        Some(module) => Expr::Ident(module.clone()),
        None => Expr::Ident(exports.clone()),
    };
    stmts.push(Stmt::Expr(ExprStmt {
        span: DUMMY_SP,
        expr: Box::new(Expr::Assign(AssignExpr {
            span: DUMMY_SP,
            op: AssignOp::Assign,
            left: AssignTarget::Simple(SimpleAssignTarget::Ident(BindingIdent {
                id: cache,
                type_ann: None,
            })),
            right: Box::new(cache_value),
        })),
    }));
    stmts.extend(body_stmts);
    let return_value = match &module {
        Some(module) => exports_member(module.clone()),
        None => Expr::Ident(exports),
    };
    stmts.push(Stmt::Return(ReturnStmt {
        span: DUMMY_SP,
        arg: Some(Box::new(return_value)),
    }));

    let factory_fn = ModuleItem::Stmt(Stmt::Decl(Decl::Fn(FnDecl {
        ident: Ident::new(var_name.clone(), DUMMY_SP, SyntaxContext::empty()),
        declare: false,
        function: Box::new(Function {
            params: Vec::new(),
            decorators: Vec::new(),
            span,
            ctxt: SyntaxContext::empty(),
            body: Some(FunctionBody {
                span: DUMMY_SP,
                stmts,
            }),
            is_generator: false,
            is_async: false,
            type_params: None,
            return_type: None,
            this_param: None,
        }),
    })));

    vec![(span.lo.0, cache_decl), (span.lo.0, factory_fn)]
}

/// Emit a factory as an exported callable: a CommonJS factory becomes a
/// cached `require`-style function, a lazy ESM initializer a guarded init
/// function. The cache or guard takes a name not already reserved in the
/// target module and adds it to `reserved`.
#[allow(clippy::too_many_arguments)]
fn emit_factory_function_code(
    name: &Atom,
    cjs_params: Option<&CjsFactoryParams>,
    keeps_error: bool,
    form: CallableForm,
    stmts: Vec<Stmt>,
    reserved: &mut HashSet<Atom>,
    filename: String,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> MappedCode {
    // The helper is read inside the callable, so a body local, parameter, or
    // free reference with the same name would shadow it. Reserve every
    // identifier the body mentions; over-reserving only costs a suffix.
    reserved.extend(ident_atoms_in(&stmts));
    let function_directive = form == CallableForm::CommonJs && has_use_strict_directive(&stmts);
    let keyword = match form {
        CallableForm::Export => "export function",
        CallableForm::CommonJs => "function",
    };
    let body = emit_items(
        stmts.into_iter().map(ModuleItem::Stmt).collect(),
        filename,
        cm,
        positions,
    );
    let mut code = MappedCode::default();
    let Some(cjs_params) = cjs_params else {
        let guard = reserve_import_atom(&format!("__wakaru_{name}_initialized").into(), reserved);
        if !keeps_error {
            code.push_str(&format!(
                "var {guard} = false;\nexport function {name}() {{\nif ({guard}) return;\n{guard} = true;\n"
            ));
            code.push_mapped(body);
            code.push_str("\n}\n");
            return code;
        }
        // rolldown's `__esmMin` keeps a thrown error and throws it again on
        // every later call.
        let error = reserve_import_atom(&format!("__wakaru_{name}_error").into(), reserved);
        let thrown = reserve_import_atom(&format!("__wakaru_{name}_thrown").into(), reserved);
        code.push_str(&format!(
            "var {guard} = false;\nvar {error};\nexport function {name}() {{\nif ({error}) throw {error}[0];\nif ({guard}) return;\n{guard} = true;\ntry {{\n"
        ));
        code.push_mapped(body);
        code.push_str(&format!(
            "\n}} catch ({thrown}) {{\n{error} = [{thrown}];\nthrow {thrown};\n}}\n}}\n"
        ));
        return code;
    };
    let cache = reserve_import_atom(&format!("__wakaru_{name}_cache").into(), reserved);
    let exports = &cjs_params.exports;
    code.push_str(&format!("var {cache};\n{keyword} {name}() {{\n"));
    if function_directive {
        code.push_str("\"use strict\";\n");
    }
    match &cjs_params.module {
        Some(module) => {
            code.push_str(&format!("if ({cache}) return {cache}.exports;\n"));
            code.push_str(&format!("var {exports} = {{}};\n"));
            code.push_str(&format!("var {module} = {{ exports: {exports} }};\n"));
            code.push_str(&format!("{cache} = {module};\n"));
            code.push_mapped(body);
            code.push_str(&format!("\nreturn {module}.exports;\n}}\n"));
        }
        None => {
            code.push_str(&format!("if ({cache}) return {cache};\n"));
            code.push_str(&format!("var {exports} = {{}};\n"));
            code.push_str(&format!("{cache} = {exports};\n"));
            code.push_mapped(body);
            code.push_str(&format!("\nreturn {exports};\n}}\n"));
        }
    }
    code
}

pub(super) fn repair_entry_imports(
    entry_items: Vec<ModuleItem>,
    binding_to_filename: &HashMap<BindingId, String>,
) -> Vec<ModuleItem> {
    repair_module_imports(entry_items, "entry.js", binding_to_filename)
}

pub(super) fn repair_module_imports(
    mut entry_items: Vec<ModuleItem>,
    current_filename: &str,
    binding_to_filename: &HashMap<BindingId, String>,
) -> Vec<ModuleItem> {
    let candidate_atoms: HashSet<Atom> = binding_to_filename
        .iter()
        .filter(|(_, filename)| filename.as_str() != current_filename)
        .map(|((atom, _), _)| atom.clone())
        .collect();
    if candidate_atoms.is_empty() {
        return entry_items;
    }

    let references = unresolved_candidate_references(&entry_items, &candidate_atoms);

    let mut already_imported: HashSet<Atom> = entry_items
        .iter()
        .flat_map(|item| {
            module_item_import_binding_ids(item)
                .into_iter()
                .chain(module_item_declared_binding_ids(item))
        })
        .map(|(atom, _)| atom)
        .collect();
    let binding_filename_by_atom = atom_to_filename_binding_map(binding_to_filename);
    let mut imports_by_source: HashMap<String, Vec<Atom>> = HashMap::default();
    for atom in references {
        if already_imported.contains(&atom) {
            continue;
        }
        let Some((_, source_filename)) = binding_filename_by_atom.get(&atom) else {
            continue;
        };
        if source_filename == current_filename {
            continue;
        }
        let specifier = relative_import_path(current_filename, source_filename);
        imports_by_source
            .entry(specifier)
            .or_default()
            .push(atom.clone());
        already_imported.insert(atom);
    }

    if imports_by_source.is_empty() {
        return entry_items;
    }

    let mut import_items = Vec::new();
    let mut sources: Vec<String> = imports_by_source.keys().cloned().collect();
    sources.sort();
    for source in sources {
        let names = imports_by_source.get_mut(&source).unwrap();
        names.sort();
        names.dedup();
        import_items.push(make_named_import_stmt(names, &source));
    }
    import_items.append(&mut entry_items);
    import_items
}
