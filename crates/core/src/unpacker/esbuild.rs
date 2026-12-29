use crate::collections::{HashMap, HashSet};

use swc_core::atoms::Atom;
use swc_core::common::{sync::Lrc, Mark, SourceMap, Spanned, SyntaxContext};
use swc_core::ecma::ast::{Module, ModuleItem, Stmt};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{VisitMutWith, VisitWith};

use crate::rules::esbuild_import_helpers;
use crate::unpacker::{
    module_item_declared_binding_ids, BindingId, BundleFormat, SourcePositions, UnpackResult,
    UnpackedModule,
};

mod bindings;
mod commonjs_groups;
mod dynamic_require;
mod eager_commonjs;
mod emit;
mod external_requires;
mod factories;
mod glob_import;
pub(crate) mod imported_helpers;
mod inline_factories;
mod lazy_import;
mod ownership;
mod scope;
mod scope_boundaries;
mod synthesis;

use bindings::{
    atom_binding_map_from_keys, build_item_binding_infos, collect_external_imports,
    collect_top_level_decl_indices, collect_top_level_decl_references,
    collect_top_level_decl_writes, collect_write_bindings, module_item_import_binding_ids,
    TopLevelRefCollector,
};
use commonjs_groups::plan_commonjs_groups;
use dynamic_require::plan_dynamic_require;
use eager_commonjs::{
    drop_unused_to_esm_helpers, plan_eager_commonjs, rewrite_eager_calls,
    rewrite_eager_calls_in_body, EagerCalls, FactoryReach,
};
use emit::{
    emit_commonjs_standalone_group, emit_eager_commonjs_module, emit_entry,
    emit_merged_module_plan, emit_standalone_group, group_standalone_factories,
    redirect_stub_modules, restore_demoted_declarations,
};
use external_requires::has_external_requires;
use factories::{
    collect_commonjs_helper_syms, collect_error_keeping_helper_syms, collect_factories,
    collect_factories_owned, collect_factory_analysis_bindings, collect_factory_body_bindings,
    collect_helper_syms, filter_helper_factory_declarators, has_factory_detection_evidence,
    item_has_helper_factory_declarator, locally_exported_atoms, Factory, FactoryBodyRef,
    PathCommentHints,
};
use imported_helpers::imported_helper_syms;
use inline_factories::{has_inlined_factory_calls, name_inlined_factories};
use lazy_import::{plan_lazy_imports, LazyImportPlan};
use ownership::{
    apply_demotion, claim_standalone_ownership, group_standalone_writers,
    partition_merged_factories, place_top_level_writers, plan_demotion, plan_merged_modules,
    FactoryOwnership, PendingFactory, StateAdoptionFilter, SupportClaimFilter, TopLevelIndex,
    TopLevelWriterItem,
};
use scope::{extract_scope_hoisted_modules, ScopeExtractionRefs, ScopeExtractionResult};
use scope_boundaries::{
    collect_scope_hoisted_boundaries, detect_export_helper, namespace_is_module_exported,
};
use synthesis::dedup_filename;

/// Whether the top level has a helper esbuild or rolldown emits. Cheap: it
/// scans the statements without cloning or resolving the module.
pub(super) fn has_bundle_helpers(module: &Module) -> bool {
    !collect_helper_syms(module).is_empty()
        || !imported_helper_syms(module).all.is_empty()
        || detect_export_helper(&module.body).is_some()
}

pub(super) fn detect_from_module_with_source(
    module: &Module,
    source: Option<&str>,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    // Phase 1: cheap structural pre-checks on the unresolved module.
    // Both scans are O(top-level items) with no cloning or resolution.
    let helper_syms = {
        let span = tracing::info_span!("esbuild: collect helper syms");
        let _enter = span.enter();
        collect_helper_syms(module)
    };
    // Helpers this input imports from another input that proved them (see
    // `imported_helpers`); empty unless the driver links inputs.
    let imported = imported_helper_syms(module);
    let mut helper_syms = helper_syms;
    helper_syms.extend(imported.all.iter().cloned());

    let has_export_helper_shape = detect_export_helper(&module.body).is_some();

    if helper_syms.is_empty() && !has_export_helper_shape {
        return None;
    }

    // Cloned only for a bundle that inlines a factory into its call
    // (rolldown). A factory passed in parentheses (`__commonJSMin(((exports,
    // module) => { … }))`, also rolldown) needs nothing here: the parser
    // already removed them (see `unwrap_parenthesized_function_args`).
    let normalized_module = has_inlined_factory_calls(module, &helper_syms).then(|| {
        let mut normalized = module.clone();
        name_inlined_factories(&mut normalized, &helper_syms, &imported.all);
        normalized
    });
    let module = normalized_module.as_ref().unwrap_or(module);

    // Evidence of esbuild structure found — clone + resolve for binding analysis.
    let unresolved_mark = Mark::new();
    let mut analysis_module = {
        let span = tracing::info_span!("esbuild: clone and resolve for analysis");
        let _enter = span.enter();
        let mut am = module.clone();
        am.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
        am
    };
    let dynamic_require_module =
        plan_dynamic_require(&analysis_module, unresolved_mark).map(|plan| {
            let mut rewritten = module.clone();
            plan.apply(&mut rewritten, SyntaxContext::empty());
            plan.apply(
                &mut analysis_module,
                SyntaxContext::empty().apply_mark(unresolved_mark),
            );
            rewritten
        });
    let module = dynamic_require_module.as_ref().unwrap_or(module);

    let mut commonjs_helper_syms = collect_commonjs_helper_syms(module);
    commonjs_helper_syms.extend(imported.commonjs);
    let mut error_keeping_helper_syms = collect_error_keeping_helper_syms(module);
    error_keeping_helper_syms.extend(imported.keeps_error);
    let filename_hints = source.map(|source| {
        let source_file = cm.lookup_source_file(module.span.lo);
        PathCommentHints::new(source, source_file.start_pos.0)
    });

    let lazy_imports = plan_lazy_imports(
        &analysis_module,
        || {
            collect_factories(
                module,
                &analysis_module,
                &helper_syms,
                &commonjs_helper_syms,
                filename_hints.as_ref(),
            )
        },
        &commonjs_helper_syms,
        unresolved_mark,
    );
    let (rewritten_module, lazy_imports) = match lazy_imports {
        Some(mut plan) => {
            let mut rewritten = module.clone();
            plan.apply(&mut rewritten);
            plan.apply(&mut analysis_module);
            (Some(rewritten), Some(plan))
        }
        None => (None, None),
    };
    let module = rewritten_module.as_ref().unwrap_or(module);

    // Phase 2: collect factory declarations — `var X = helper(factory_fn)`.
    let factories = if helper_syms.is_empty() {
        vec![]
    } else {
        let span = tracing::info_span!("esbuild: collect factories");
        let _enter = span.enter();
        collect_factories(
            module,
            &analysis_module,
            &helper_syms,
            &commonjs_helper_syms,
            filename_hints.as_ref(),
        )
    };

    detect_from_prepared_factories(
        module,
        analysis_module,
        commonjs_helper_syms,
        &error_keeping_helper_syms,
        factories,
        lazy_imports,
        unresolved_mark,
        cm,
        positions,
    )
}

pub(super) fn detect_from_owned_factory_module_with_source(
    mut module: Module,
    source: Option<&str>,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> Result<UnpackResult, Module> {
    let imported = imported_helper_syms(&module);
    let mut helper_syms = collect_helper_syms(&module);
    helper_syms.extend(imported.all);
    let mut commonjs_helper_syms = collect_commonjs_helper_syms(&module);
    commonjs_helper_syms.extend(imported.commonjs);
    let mut error_keeping_helper_syms = collect_error_keeping_helper_syms(&module);
    error_keeping_helper_syms.extend(imported.keeps_error);
    // Naming an inlined factory may not lead to a split; the borrowed
    // detector does it on a copy, so the candidate goes back unchanged.
    if has_inlined_factory_calls(&module, &helper_syms) {
        return Err(module);
    }
    if helper_syms.is_empty()
        || !has_factory_detection_evidence(&module, &helper_syms, &commonjs_helper_syms)
    {
        return Err(module);
    }

    let unresolved_mark = Mark::new();
    let mut analysis_module = {
        let span = tracing::info_span!("esbuild: clone and resolve owned candidate for analysis");
        let _enter = span.enter();
        let mut analysis = module.clone();
        analysis.visit_mut_with(&mut resolver(unresolved_mark, Mark::new(), false));
        analysis
    };
    if let Some(plan) = plan_dynamic_require(&analysis_module, unresolved_mark) {
        plan.apply(&mut module, SyntaxContext::empty());
        plan.apply(
            &mut analysis_module,
            SyntaxContext::empty().apply_mark(unresolved_mark),
        );
    }
    let filename_hints = source.map(|source| {
        let source_file = cm.lookup_source_file(module.span.lo);
        PathCommentHints::new(source, source_file.start_pos.0)
    });
    let lazy_imports = plan_lazy_imports(
        &analysis_module,
        || {
            collect_factories(
                &module,
                &analysis_module,
                &helper_syms,
                &commonjs_helper_syms,
                filename_hints.as_ref(),
            )
        },
        &commonjs_helper_syms,
        unresolved_mark,
    )
    .map(|mut plan| {
        plan.apply(&mut module);
        plan.apply(&mut analysis_module);
        plan
    });
    let factories = collect_factories_owned(
        &mut module,
        &analysis_module,
        &helper_syms,
        &commonjs_helper_syms,
        filename_hints.as_ref(),
    );

    Ok(detect_from_prepared_factories(
        &module,
        analysis_module,
        commonjs_helper_syms,
        &error_keeping_helper_syms,
        factories,
        lazy_imports,
        unresolved_mark,
        cm,
        positions,
    )
    .expect("owned factory evidence must produce an esbuild/Bun bundle"))
}

#[allow(clippy::too_many_arguments)]
fn detect_from_prepared_factories(
    module: &Module,
    analysis_module: Module,
    commonjs_helper_syms: HashSet<Atom>,
    error_keeping_helper_syms: &HashSet<Atom>,
    factories: Vec<Factory>,
    lazy_imports: Option<LazyImportPlan>,
    unresolved_mark: Mark,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    // Factories inlined as lazily loaded modules still count as evidence, and
    // their helper still leaves the entry.
    let mut helper_syms: HashSet<Atom> = factories
        .iter()
        .map(|factory| factory.helper_sym.clone())
        .collect();
    let inlined_factories = lazy_imports.as_ref().map_or(0, |plan| {
        helper_syms.extend(plan.inlined_helper_syms.iter().cloned());
        plan.removed_factory_count()
    });

    let has_cjs_factories = !commonjs_helper_syms.is_empty()
        && factories
            .iter()
            .any(|f| commonjs_helper_syms.contains(&f.helper_sym));
    let has_factories = has_cjs_factories || factories.len() + inlined_factories >= 5;

    // Try scope-hoisted detection on the full module body (needed for
    // scope-only bundles that have no factories at all).
    let has_scope_hoisted = {
        let span = tracing::info_span!("esbuild: detect scope-hoisted");
        let _enter = span.enter();
        detect_export_helper(&analysis_module.body)
            .map(|(_, helper)| {
                let boundaries = collect_scope_hoisted_boundaries(&analysis_module.body, &helper);
                match boundaries.len() {
                    0 => false,
                    1 => {
                        let refs = build_item_binding_infos(&analysis_module.body);
                        namespace_is_module_exported(
                            &analysis_module.body,
                            &refs,
                            &boundaries[0].ns_binding,
                        )
                    }
                    _ => true,
                }
            })
            .unwrap_or(false)
    };

    // A lazily loaded module is matched through its initializer, its
    // namespace object, and a loader pairing the two: esbuild evidence on
    // its own.
    if !has_factories && !has_scope_hoisted && inlined_factories == 0 {
        return None;
    }

    let factory_syms: HashSet<Atom> = factories.iter().map(|f| f.var_name.clone()).collect();

    // Phase 3: assign filenames to factories (dedup), collect their referenced
    // bindings from the resolved AST.  Emission is deferred to Phase 6 so that
    // scope-hoisted extraction can inform import/export synthesis.
    let mut modules: Vec<UnpackedModule> = Vec::new();
    let (lazy_modules, mut global_seen, planned_factory_filenames) = match lazy_imports {
        Some(plan) => (plan.modules, plan.seen_filenames, plan.factory_filenames),
        None => (
            Vec::new(),
            HashSet::from_iter(["entry.js".to_string()]),
            HashMap::default(),
        ),
    };

    // Build top_level_bindings from the FULL analysis module so we can track
    // which identifiers referenced by factory bodies are top-level declarations
    // (potentially belonging to scope-hoisted modules).
    let all_top_level_bindings: HashSet<BindingId> = analysis_module
        .body
        .iter()
        .flat_map(|item| {
            module_item_declared_binding_ids(item)
                .into_iter()
                .chain(module_item_import_binding_ids(item))
        })
        .collect();
    // Keep only item indices here. One top-level declaration can own many
    // bindings, so retaining a cloned source + analysis item per binding
    // multiplies large Bun/esbuild ASTs. Clone the selected item only when a
    // recovered module actually needs to own it.
    let decl_indices = collect_top_level_decl_indices(&analysis_module.body);
    let helper_factory_syms: HashSet<Atom> = helper_syms
        .iter()
        .chain(factory_syms.iter())
        .cloned()
        .collect();
    let mut index = TopLevelIndex {
        decl_binding_by_atom: atom_binding_map_from_keys(&decl_indices),
        decl_references: collect_top_level_decl_references(
            &analysis_module.body,
            &decl_indices,
            &all_top_level_bindings,
            &helper_factory_syms,
        ),
        decl_writes: collect_top_level_decl_writes(
            &analysis_module.body,
            &decl_indices,
            &all_top_level_bindings,
        ),
        decl_indices,
        external_imports: collect_external_imports(&analysis_module.body, &module.body),
    };

    // A code-splitting chunk can export its runtime helpers to other chunks
    // (`export { __commonJS as a }`); those declarations stay in the entry so
    // the export keeps a binding.
    let exported_helper_syms = locally_exported_atoms(&module.body);
    let entry_dropped_syms: HashSet<Atom> = helper_factory_syms
        .iter()
        .filter(|sym| factory_syms.contains(*sym) || !exported_helper_syms.contains(*sym))
        .cloned()
        .collect();

    // Inventory every top-level statement that writes a top-level binding, at
    // any depth. A later ownership pass may move a written binding's
    // declaration into a standalone lazy factory; every such writer must
    // follow the same mutable binding — or the split must be cancelled.
    // A factory in a mixed declaration (`var state, init = __esm(...)`) is
    // not part of the statement the entry keeps: its writes are the factory's.
    let top_level_writer_items: Vec<TopLevelWriterItem> = analysis_module
        .body
        .iter()
        .enumerate()
        .filter_map(|(source_index, item)| {
            let filtered = item_has_helper_factory_declarator(item, &entry_dropped_syms)
                .then(|| filter_helper_factory_declarators(item, &entry_dropped_syms));
            let item = match &filtered {
                Some(filtered) => filtered.as_ref()?,
                None => item,
            };
            let ModuleItem::Stmt(stmt) = item else {
                return None;
            };
            let mut write_targets = HashSet::default();
            collect_write_bindings(stmt, &all_top_level_bindings, &mut write_targets);
            if write_targets.is_empty() {
                return None;
            }
            let mut collector = TopLevelRefCollector {
                top_level_bindings: &all_top_level_bindings,
                references: HashSet::default(),
            };
            item.visit_with(&mut collector);
            Some(TopLevelWriterItem {
                source_index,
                write_targets,
                referenced_bindings: collector.references,
                declared_bindings: module_item_declared_binding_ids(item).into_iter().collect(),
                relocatable_shape: !matches!(stmt, Stmt::Decl(_)),
                span: item.span(),
            })
        })
        .collect();

    // Read each resolved body from the analysis module by location instead
    // of retaining a second cloned body for every factory.
    let factory_bindings: Vec<(HashSet<BindingId>, HashSet<BindingId>)> = factories
        .iter()
        .map(|factory| {
            collect_factory_analysis_bindings(
                &analysis_module,
                factory.analysis_location,
                &all_top_level_bindings,
            )
            .unwrap_or_else(|| {
                collect_factory_body_bindings(
                    FactoryBodyRef::Stmts(&factory.body_stmts),
                    &all_top_level_bindings,
                )
            })
        })
        .collect();
    // A factory emitted as a CommonJS module stands alone: its body reads
    // no top-level binding but other factories emitted so, and writes none.
    let eager_commonjs = plan_eager_commonjs(
        &analysis_module,
        &factories,
        &commonjs_helper_syms,
        &factories
            .iter()
            .zip(&factory_bindings)
            .map(|(factory, (references, writes))| {
                (
                    factory.binding.clone(),
                    FactoryReach {
                        references,
                        writes: !writes.is_empty(),
                    },
                )
            })
            .collect(),
        unresolved_mark,
    );
    let mut eager_calls = EagerCalls::default();
    let mut eager_modules: Vec<PendingFactory> = Vec::new();
    let mut pending_factories: Vec<PendingFactory> = Vec::new();
    for (factory, (referenced_bindings, write_bindings)) in
        factories.into_iter().zip(factory_bindings)
    {
        let filename = planned_factory_filenames
            .get(&factory.binding)
            .cloned()
            .unwrap_or_else(|| dedup_filename(&factory.filename, &mut global_seen));

        if let Some(calls) = eager_commonjs.calls(&factory.binding) {
            for (call, kind) in calls {
                eager_calls.insert(*call, (filename.clone(), *kind));
            }
            eager_modules.push(PendingFactory {
                body_stmts: eager_commonjs.module_body(&factory.binding, factory.body_stmts),
                binding: factory.binding,
                var_name: factory.var_name,
                filename,
                cjs_params: factory.cjs_params,
                keeps_error: false,
                referenced_bindings,
                write_bindings,
                span: factory.span,
            });
            continue;
        }
        pending_factories.push(PendingFactory {
            binding: factory.binding,
            var_name: factory.var_name,
            filename,
            cjs_params: factory.cjs_params,
            keeps_error: error_keeping_helper_syms.contains(&factory.helper_sym),
            body_stmts: factory.body_stmts,
            referenced_bindings,
            write_bindings,
            span: factory.span,
        });
    }

    // Aggregate all factory-referenced bindings for scope-hoisted export expansion.
    let all_factory_referenced: HashSet<BindingId> = pending_factories
        .iter()
        .flat_map(|f| f.referenced_bindings.iter().cloned())
        .collect();
    // Every factory preassigns its own binding and the top-level state its
    // body writes. A CommonJS factory follows the same path as a lazy ESM
    // initializer: a scope module that writes that state claims the factory,
    // and the merged emission keeps the factory's cached callable. Excluding
    // CommonJS factories here left their callers without an import edge.
    let mut factory_preassigned_bindings: HashMap<BindingId, String> = HashMap::default();
    for factory in &pending_factories {
        factory_preassigned_bindings.insert(factory.binding.clone(), factory.filename.clone());
        for write_binding in &factory.write_bindings {
            factory_preassigned_bindings.insert(write_binding.clone(), factory.filename.clone());
        }
    }
    let support_claim_filter = SupportClaimFilter {
        helper_syms: &helper_syms,
        factory_syms: &factory_syms,
        top_level_decl_indices: &index.decl_indices,
    };
    let mut factory_importable_bindings = factory_preassigned_bindings.clone();
    for factory in &pending_factories {
        for ref_binding in &factory.referenced_bindings {
            if factory.write_bindings.contains(ref_binding)
                || factory_importable_bindings.contains_key(ref_binding)
                || !support_claim_filter.admits(ref_binding)
            {
                continue;
            }
            factory_importable_bindings.insert(ref_binding.clone(), factory.filename.clone());
        }
    }

    // Phase 4: everything that is not a helper decl or factory decl becomes the entry.
    // Mixed declarations can contain useful sibling helpers, for example
    // `var wrap = ..., __esm = ...`; filter at declarator granularity.
    let mut drop_unowned_helper_sibling_indices = HashSet::default();
    let mut entry_items = Vec::new();
    let mut analysis_entry_items = Vec::new();
    for (source_item, analysis_item) in module.body.iter().zip(&analysis_module.body) {
        let source_filtered = filter_helper_factory_declarators(source_item, &entry_dropped_syms);
        let analysis_filtered =
            filter_helper_factory_declarators(analysis_item, &entry_dropped_syms);
        if source_filtered.is_some() != analysis_filtered.is_some() {
            continue;
        }
        let Some(source_filtered) = source_filtered else {
            continue;
        };
        let Some(analysis_filtered) = analysis_filtered else {
            continue;
        };
        if item_has_helper_factory_declarator(analysis_item, &entry_dropped_syms) {
            drop_unowned_helper_sibling_indices.insert(entry_items.len());
        }
        entry_items.push(source_filtered);
        analysis_entry_items.push(analysis_filtered);
    }
    // Read before the analysis AST goes: as for an eager CommonJS module, a
    // standalone group written as CommonJS ran in the bundle's strict mode.
    let bundle_strict = crate::unpacker::module_runs_strict(&analysis_module.body);
    let to_esm_helpers =
        if has_scope_hoisted && has_external_requires(&analysis_module.body, unresolved_mark) {
            esbuild_import_helpers(&analysis_module, unresolved_mark).to_esm
        } else {
            HashSet::default()
        };
    drop(analysis_module);
    if !eager_calls.is_empty() {
        rewrite_eager_calls(&mut entry_items, &eager_calls, None);
        rewrite_eager_calls(
            &mut analysis_entry_items,
            &eager_calls,
            Some(unresolved_mark),
        );
        // The declarations that became namespace imports no longer call
        // `__toESM`.
        let factory_references: HashSet<BindingId> = pending_factories
            .iter()
            .chain(&eager_modules)
            .flat_map(|factory| factory.referenced_bindings.iter().cloned())
            .collect();
        let removed = drop_unused_to_esm_helpers(
            &eager_commonjs,
            &mut entry_items,
            &mut analysis_entry_items,
            &factory_references,
        );
        if !removed.is_empty() {
            drop_unowned_helper_sibling_indices = drop_unowned_helper_sibling_indices
                .into_iter()
                .filter(|index| removed.binary_search(index).is_err())
                .map(|index| index - removed.partition_point(|removed| *removed < index))
                .collect();
        }
    }

    // Phase 5: split scope-hoisted modules out of the entry items.
    // Pass factory-referenced bindings so the extraction can expand exports
    // and return binding→module mapping for factory import synthesis.
    let ScopeExtractionResult {
        modules: scope_hoisted_modules,
        mut remaining_entry,
        binding_to_filename,
        module_already_imports,
        module_local_atoms,
        module_referenced_atoms,
        module_mentioned_atoms,
        scope_claimed_factory_bindings,
        entry_link_export_names,
        initializer_namespaces,
    } = {
        let span = tracing::info_span!("esbuild: extract scope-hoisted modules");
        let _enter = span.enter();
        extract_scope_hoisted_modules(
            &analysis_entry_items,
            entry_items,
            &mut global_seen,
            cm.clone(),
            ScopeExtractionRefs {
                factory_referenced: &all_factory_referenced,
                factory_preassigned_bindings: &factory_preassigned_bindings,
                factory_importable_bindings: &factory_importable_bindings,
                drop_unowned_helper_sibling_indices: &drop_unowned_helper_sibling_indices,
                lazy_modules: &lazy_modules,
                to_esm_helpers: &to_esm_helpers,
                unresolved_mark,
                positions,
            },
        )
    };
    modules.extend(scope_hoisted_modules);

    // Phase 6: decide where every factory, support declaration, and state
    // writer goes, then emit. Emission never changes ownership.
    let mut ownership = FactoryOwnership::new(binding_to_filename);
    ownership.entry_link_export_names = entry_link_export_names;
    // An initializer's file owns its module's namespace declaration like any
    // support declaration; the declaration's references include the
    // getters' bindings, so the file imports what they read.
    for (namespace, owned) in initializer_namespaces {
        ownership.own(namespace.clone(), &owned.filename);
        index
            .decl_references
            .entry(namespace.clone())
            .or_default()
            .extend(
                owned
                    .export_entries
                    .iter()
                    .map(|(_, binding)| binding.clone()),
            );
        ownership
            .namespace_getters
            .insert(namespace, owned.export_entries);
    }
    let remaining_entry_spans: HashSet<(u32, u32)> = remaining_entry
        .iter()
        .map(|item| (item.span().lo.0, item.span().hi.0))
        .collect();
    let entry_written_state: HashSet<BindingId> = top_level_writer_items
        .iter()
        .filter(|writer| remaining_entry_spans.contains(&(writer.span.lo.0, writer.span.hi.0)))
        .flat_map(|writer| {
            writer
                .write_targets
                .iter()
                .filter(|target| !writer.declared_bindings.contains(*target))
                .cloned()
        })
        .collect();
    let (merged_factories, mut standalone_factories) = partition_merged_factories(
        pending_factories,
        &scope_claimed_factory_bindings,
        &factory_importable_bindings,
        &StateAdoptionFilter {
            support: &support_claim_filter,
            entry_written: &entry_written_state,
        },
        &index,
        &mut ownership,
    );
    claim_standalone_ownership(
        &standalone_factories,
        &index.decl_references,
        &support_claim_filter,
        &mut ownership.binding_to_filename,
        &mut ownership.factory_owned_bindings,
    );
    group_standalone_writers(&mut standalone_factories, &index, &mut ownership);
    ownership.debug_assert_consistent("grouping");

    let requested_demotions = place_top_level_writers(
        top_level_writer_items,
        &module.body,
        &remaining_entry_spans,
        &standalone_factories,
        &index,
        &mut ownership,
    );
    let mut demoted_factories = Vec::new();
    if !requested_demotions.is_empty() {
        if let Some(demoted) = plan_demotion(
            requested_demotions,
            &standalone_factories,
            &merged_factories,
            &module_referenced_atoms,
            &remaining_entry_spans,
            &index,
            &ownership,
        ) {
            demoted_factories = apply_demotion(&demoted, &mut standalone_factories, &mut ownership);
        }
    }
    // A group named `.cjs`/`.cts` cannot export its callables as an ES
    // module: one that cannot be written as CommonJS is demoted into the
    // entry, where its factory keeps its cached callable (`commonjs_groups`).
    let (_, unqualified_commonjs_groups) =
        plan_commonjs_groups(&standalone_factories, &index, &ownership, bundle_strict);
    if !unqualified_commonjs_groups.is_empty() {
        if let Some(demoted) = plan_demotion(
            unqualified_commonjs_groups,
            &standalone_factories,
            &merged_factories,
            &module_referenced_atoms,
            &remaining_entry_spans,
            &index,
            &ownership,
        ) {
            demoted_factories.extend(apply_demotion(
                &demoted,
                &mut standalone_factories,
                &mut ownership,
            ));
        }
    }
    let (commonjs_groups, _) =
        plan_commonjs_groups(&standalone_factories, &index, &ownership, bundle_strict);
    let merged_module_plans = plan_merged_modules(
        &modules,
        merged_factories,
        &index,
        &module_already_imports,
        &module_local_atoms,
        &module_referenced_atoms,
        &module_mentioned_atoms,
        &mut ownership,
    );
    ownership.debug_assert_consistent("planning");

    for plan in merged_module_plans {
        emit_merged_module_plan(
            &mut modules[plan.module_index],
            plan,
            &module.body,
            &index.external_imports,
            cm.clone(),
            positions,
        );
    }
    let standalone_factory_write_bindings: HashSet<BindingId> = standalone_factories
        .iter()
        .flat_map(|factory| factory.write_bindings.iter().cloned())
        .collect();
    for (group_filename, factories) in group_standalone_factories(standalone_factories) {
        if commonjs_groups.contains(&group_filename) {
            modules.push(emit_commonjs_standalone_group(
                group_filename,
                factories,
                &commonjs_groups,
                cm.clone(),
                positions,
            ));
            continue;
        }
        modules.push(emit_standalone_group(
            group_filename,
            factories,
            &module.body,
            &index,
            &ownership,
            cm.clone(),
            positions,
        ));
    }
    for mut factory in eager_modules {
        // A planned body requires the planned factories it called.
        rewrite_eager_calls_in_body(&mut factory.body_stmts, &eager_calls);
        modules.push(emit_eager_commonjs_module(factory, cm.clone(), positions));
    }
    modules.extend(redirect_stub_modules(&ownership.redirects));
    restore_demoted_declarations(
        &mut remaining_entry,
        &module.body,
        &entry_dropped_syms,
        &index.decl_indices,
        &ownership.demoted_bindings,
    );
    if !remaining_entry.is_empty() || !demoted_factories.is_empty() {
        modules.push(emit_entry(
            remaining_entry,
            demoted_factories,
            &standalone_factory_write_bindings,
            &index,
            &ownership,
            cm,
            positions,
        ));
    }

    Some(UnpackResult::without_cycle_warnings(
        modules,
        BundleFormat::Esbuild,
    ))
}

#[cfg(test)]
mod tests;
