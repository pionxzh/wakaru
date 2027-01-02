use crate::collections::{HashMap, HashSet};
use std::borrow::Cow;
#[cfg(test)]
use std::cell::Cell;
use std::cmp::Reverse;

use swc_core::atoms::Atom;
use swc_core::common::{sync::Lrc, Mark, SourceMap, Span, Spanned, DUMMY_SP, GLOBALS};
use swc_core::ecma::ast::*;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::rules::has_nested_strict_only_syntax;
use crate::rules::rename_utils::collect_module_names;
use crate::utils::paren::strip_parens;

use super::emit_esm::{
    dedup_filename, emit_items, make_named_export_stmt, make_named_export_stmt_with_aliases,
    make_named_import_stmt_with_aliases, try_promote_fn_class_export, FilenameDedupStyle,
};
use super::{
    module_item_declared_names, spans_byte_ranges, BundleFormat, SourcePositions, UnpackResult,
    UnpackedModule,
};

const MIN_DECLARATIONS: usize = 10;
/// Groups with fewer declarations do not make a module of their own.
const MIN_CLUSTER_DECLARATIONS: usize = 2;
const INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS: usize = 8;

#[cfg(test)]
thread_local! {
    static EMIT_RELATION_SYMBOL_PROBES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn reset_emit_relation_symbol_probe_count() {
    EMIT_RELATION_SYMBOL_PROBES.with(|probes| probes.set(0));
}

#[cfg(test)]
fn emit_relation_symbol_probe_count() -> usize {
    EMIT_RELATION_SYMBOL_PROBES.with(Cell::get)
}

#[cfg(test)]
fn record_emit_relation_symbol_probe() {
    EMIT_RELATION_SYMBOL_PROBES.with(|probes| probes.set(probes.get() + 1));
}

/// Selects how a completed scope-hoist plan is rendered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ScopeHoistRenderMode {
    /// Cut the source into consecutive segments that only import earlier ones,
    /// so the modules evaluate in source order.
    #[default]
    Executable,
    /// Retain the finer planned clusters for static inspection.
    Inspect,
}

/// Where the scope-hoisted source being split came from. Direct assets are
/// whole Rollup/Vite-style chunks, where true modules are almost always one
/// contiguous run of top-level items (measured 99.88% over source-map-
/// verified corpora), so Inspect can rely on the adjacency invariant.
/// Nested modules are bodies extracted from a structural bundle (webpack
/// module concatenation, esbuild closures), which measured only ~91%
/// contiguous — there Inspect keeps the component-cap policy instead.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeHoistSource {
    DirectAsset,
    NestedModule,
}

/// Stable, source-oriented description of one top-level item used by the
/// scope-hoist research trace. This is an internal-core debugging surface, not
/// part of the supported `wakaru` facade API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeHoistTraceItem {
    pub index: usize,
    pub source_range: Option<(u32, u32)>,
    pub declared_names: Vec<String>,
    pub referenced_items: Vec<usize>,
    pub written_items: Vec<usize>,
    /// Canonical cluster id after Signals 1–5 (the lowest member index).
    pub signal_cluster: usize,
    /// Canonical cluster id after the current Inspect cross-write policy.
    pub post_write_cluster: usize,
}

/// One cross-cluster writer/owner edge after Signals 1–5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeHoistCrossWriteTraceEdge {
    pub writer_item: usize,
    pub owner_item: usize,
    pub writer_cluster: usize,
    pub owner_cluster: usize,
    /// Distinct owner clusters written by the writer's Signal 1–5 cluster.
    pub writer_target_cluster_degree: usize,
    /// Signal 1–5 clusters in the undirected write-connected component.
    pub component_cluster_count: usize,
    /// Clusters in the residual component formed only by degree-one writers.
    pub leaf_component_cluster_count: usize,
    pub kept_by_inspect_policy: bool,
}

/// Opt-in analysis data for corpus research on heuristic scope splitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeHoistTrace {
    pub source_bytes: usize,
    pub minimum_declarations: usize,
    pub declaration_count: usize,
    pub eligible: bool,
    pub would_split: bool,
    pub signal_cluster_count: usize,
    pub post_write_cluster_count: usize,
    /// Modules the component-cap policy would expose after singleton folding.
    pub component_cap_output_cluster_count: usize,
    /// Modules bounded leaf restoration would expose before its backoff.
    pub leaf_candidate_output_cluster_count: usize,
    /// Whether bounded leaf restoration survived the output-count backoff.
    pub bounded_leaf_restoration_accepted: bool,
    pub items: Vec<ScopeHoistTraceItem>,
    pub cross_write_edges: Vec<ScopeHoistCrossWriteTraceEdge>,
}

pub fn split_scope_hoisted(source: &str) -> Option<UnpackResult> {
    split_scope_hoisted_with_mode(
        source,
        ScopeHoistRenderMode::Executable,
        ScopeHoistSource::DirectAsset,
        SourcePositions::Discard,
    )
}

pub(crate) fn split_scope_hoisted_with_mode(
    source: &str,
    render_mode: ScopeHoistRenderMode,
    origin: ScopeHoistSource,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let (module, recoverable_parse_errors) =
            super::parse_es_module_with_recovery(source, "bundle.js", cm.clone()).ok()?;
        if !recoverable_parse_errors.is_empty() {
            return None;
        }
        split_from_module(&module, cm, render_mode, origin, positions)
    })
}

pub(crate) fn split_scope_hoisted_module_with_mode(
    module: &Module,
    cm: Lrc<SourceMap>,
    render_mode: ScopeHoistRenderMode,
    origin: ScopeHoistSource,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    split_from_module(module, cm, render_mode, origin, positions)
}

/// Analyze the same direct top-level source consumed by the heuristic
/// splitter, retaining byte ranges and cross-write topology for an external
/// source-map oracle. Parse failures are reported as `None`.
pub fn trace_scope_hoisted(source: &str) -> Option<ScopeHoistTrace> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let (module, recoverable_parse_errors) =
            super::parse_es_module_with_recovery(source, "bundle.js", cm.clone()).ok()?;
        if !recoverable_parse_errors.is_empty() {
            return None;
        }
        if has_nested_strict_only_syntax(&module) {
            return None;
        }
        let body = split_scope_body(&module)?;
        Some(trace_scope_hoist_body(source.len(), &body, &cm))
    })
}

fn trace_scope_hoist_body(
    source_bytes: usize,
    body: &[ModuleItem],
    cm: &SourceMap,
) -> ScopeHoistTrace {
    let items = collect_top_level_items(body);
    let declaration_count = items
        .iter()
        .filter(|item| !item.declared_names.is_empty())
        .count();
    let eligible = declaration_count >= MIN_DECLARATIONS;
    let graph = build_reference_graph(&items);
    let mut signal_uf = UnionFind::new(items.len());
    if eligible {
        apply_merge_signals(&items, &graph, &mut signal_uf);
    }
    let topology = analyze_cross_item_writes(&graph, &signal_uf);
    let signal_clusters = canonical_cluster_ids(&signal_uf, items.len());

    let mut post_write_uf = signal_uf.clone();
    let inspect_decision = eligible.then(|| {
        merge_bounded_cross_item_writes(
            &items,
            &graph,
            &mut post_write_uf,
            INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS,
        )
    });
    let post_write_clusters = canonical_cluster_ids(&post_write_uf, items.len());
    let would_split = if eligible {
        let mut final_uf = post_write_uf.clone();
        let roots = extract_root_clusters(&items, &mut final_uf);
        extract_inspection_clusters(&items, &roots).len() >= 2
    } else {
        false
    };

    let mut cross_write_edges = Vec::new();
    if eligible {
        for (writer_item, targets) in graph.writes.iter().enumerate() {
            for &owner_item in targets {
                let writer_root = topology.signal_root_by_item[writer_item];
                let owner_root = topology.signal_root_by_item[owner_item];
                if writer_root == owner_root {
                    continue;
                }
                let component_cluster_count = topology.component_cluster_count_by_root[writer_root];
                let leaf_component_cluster_count =
                    topology.leaf_component_cluster_count_by_root[writer_root];
                cross_write_edges.push(ScopeHoistCrossWriteTraceEdge {
                    writer_item,
                    owner_item,
                    writer_cluster: signal_clusters[writer_item],
                    owner_cluster: signal_clusters[owner_item],
                    writer_target_cluster_degree: topology.writer_target_degrees[writer_root],
                    component_cluster_count,
                    leaf_component_cluster_count,
                    kept_by_inspect_policy: retain_inspect_cross_write_edge(
                        &topology,
                        writer_root,
                        INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS,
                        inspect_decision.as_ref().is_some_and(|decision| {
                            decision
                                .restored_components
                                .contains(&topology.write_component_by_root[writer_root])
                        }),
                    ),
                });
            }
        }
        cross_write_edges.sort_by_key(|edge| (edge.writer_item, edge.owner_item));
    }

    let traced_items = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let mut declared_names = item
                .declared_names
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            declared_names.sort();
            let mut referenced_items = graph.references[index].iter().copied().collect::<Vec<_>>();
            referenced_items.sort_unstable();
            let mut written_items = graph.writes[index].iter().copied().collect::<Vec<_>>();
            written_items.sort_unstable();
            ScopeHoistTraceItem {
                index,
                source_range: super::span_byte_range(cm, body[index].span()),
                declared_names,
                referenced_items,
                written_items,
                signal_cluster: signal_clusters[index],
                post_write_cluster: post_write_clusters[index],
            }
        })
        .collect();

    ScopeHoistTrace {
        source_bytes,
        minimum_declarations: MIN_DECLARATIONS,
        declaration_count,
        eligible,
        would_split,
        signal_cluster_count: signal_clusters
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .len(),
        post_write_cluster_count: post_write_clusters
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .len(),
        component_cap_output_cluster_count: inspect_decision
            .as_ref()
            .map_or(0, |decision| decision.component_cap_output_clusters),
        leaf_candidate_output_cluster_count: inspect_decision
            .as_ref()
            .map_or(0, |decision| decision.leaf_candidate_output_clusters),
        bounded_leaf_restoration_accepted: inspect_decision
            .is_some_and(|decision| decision.bounded_leaf_restoration_accepted),
        items: traced_items,
        cross_write_edges,
    }
}

fn split_from_module(
    module: &Module,
    cm: Lrc<SourceMap>,
    render_mode: ScopeHoistRenderMode,
    origin: ScopeHoistSource,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    // The split emits ES modules, which are strict and parse under the
    // module goal: a construct only a sloppy script allows would make one
    // fail to load, so the input stays whole. A top-level name the script
    // declares more than once is the split's own to settle.
    if has_nested_strict_only_syntax(module) {
        return None;
    }

    let body = split_scope_body(module)?;
    let modules = match render_mode {
        ScopeHoistRenderMode::Executable => {
            let body = prepare_executable_body(body)?;
            let (items, segments) = plan_executable_segments(&body, origin)?;
            emit_clusters(
                &body,
                &items,
                segments,
                EmitMode::SourceOrder,
                cm,
                positions,
            )?
        }
        ScopeHoistRenderMode::Inspect => {
            let plan = plan_inspection_clusters(&body, origin)?;
            emit_clusters(
                &body,
                &plan.items,
                plan.clusters,
                EmitMode::Inspect {
                    context_by_item: &plan.context_by_item,
                },
                cm,
                positions,
            )?
        }
    };
    Some(UnpackResult::without_cycle_warnings(
        modules,
        BundleFormat::ScopeHoisted,
    ))
}

/// The statements the splitter partitions: the body of a leading IIFE
/// wrapper when one can be lifted (`(()=>{ ... })()`, `(function(){ ... })()`,
/// or the minified `!function(){ ... }()` form), otherwise the module body,
/// with repeated function declarations reduced to their last copy. `None`
/// when that scope cannot become module scope.
fn split_scope_body(module: &Module) -> Option<Cow<'_, [ModuleItem]>> {
    let body = match unwrap_iife(module) {
        Some(items) => Cow::Owned(items),
        None => Cow::Borrowed(module.body.as_slice()),
    };
    match drop_shadowed_function_declarations(&body) {
        RepeatedFunctionDeclarations::None => Some(body),
        RepeatedFunctionDeclarations::Resolved(items) => Some(Cow::Owned(items)),
        RepeatedFunctionDeclarations::Unsupported => None,
    }
}

enum RepeatedFunctionDeclarations {
    /// No function name is declared twice.
    None,
    /// The scope with every earlier declaration of a repeated name removed.
    Resolved(Vec<ModuleItem>),
    /// A repeated function name that another declaration kind also binds.
    Unsupported,
}

/// A Script and a function body may declare one function name several
/// times: the declarations share one binding, and only the last one is ever
/// instantiated (GlobalDeclarationInstantiation and
/// FunctionDeclarationInstantiation keep the last declaration of each name,
/// and evaluating a function declaration statement does nothing). A call
/// placed before the last copy therefore already runs the last body, and the
/// earlier copies are never created. Concatenated classic scripts, each with
/// its own inline transpiler helpers, have this shape. Module scope forbids
/// it, so every emitted module would fail to parse; dropping the earlier
/// copies keeps the program's behavior and leaves one declaration to
/// partition.
///
/// Only direct statements of the split scope count. A repeated name that a
/// `var`, lexical, class, import, or export declaration of the same scope
/// also binds is `Unsupported`: in a Script such a `var` initializer
/// overwrites the function at run time, and in module scope the pair is an
/// early error, so the split is refused instead.
fn drop_shadowed_function_declarations(body: &[ModuleItem]) -> RepeatedFunctionDeclarations {
    let mut last_declaration = HashMap::<Atom, usize>::default();
    let mut repeated = HashSet::<Atom>::default();
    for (index, item) in body.iter().enumerate() {
        if let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) = item {
            if last_declaration
                .insert(function.ident.sym.clone(), index)
                .is_some()
            {
                repeated.insert(function.ident.sym.clone());
            }
        }
    }
    if repeated.is_empty() {
        return RepeatedFunctionDeclarations::None;
    }

    let other_binding = body.iter().any(|item| {
        if matches!(item, ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_)))) {
            return false;
        }
        let mut names = module_item_declared_names(item);
        names.extend(module_scope_var_names(item));
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => {
                names.extend(import.specifiers.iter().map(|specifier| match specifier {
                    ImportSpecifier::Named(named) => named.local.sym.clone(),
                    ImportSpecifier::Default(default) => default.local.sym.clone(),
                    ImportSpecifier::Namespace(namespace) => namespace.local.sym.clone(),
                }));
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(default)) => match &default.decl {
                DefaultDecl::Fn(function) => {
                    names.extend(function.ident.as_ref().map(|ident| ident.sym.clone()));
                }
                DefaultDecl::Class(class) => {
                    names.extend(class.ident.as_ref().map(|ident| ident.sym.clone()));
                }
                DefaultDecl::TsInterfaceDecl(_) => {}
            },
            _ => {}
        }
        names.iter().any(|name| repeated.contains(name))
    });
    if other_binding {
        return RepeatedFunctionDeclarations::Unsupported;
    }

    RepeatedFunctionDeclarations::Resolved(
        body.iter()
            .enumerate()
            .filter(|(index, item)| match item {
                ModuleItem::Stmt(Stmt::Decl(Decl::Fn(function))) => {
                    last_declaration.get(&function.ident.sym) == Some(index)
                }
                _ => true,
            })
            .map(|(_, item)| item.clone())
            .collect(),
    )
}

struct InspectionPlan {
    items: Vec<TopLevelItem>,
    clusters: Vec<Cluster>,
    context_by_item: Vec<usize>,
}

fn has_enough_declarations(body: &[ModuleItem]) -> bool {
    body.iter()
        .filter(|item| {
            !module_item_declared_names(item).is_empty() || !module_scope_var_names(item).is_empty()
        })
        .take(MIN_DECLARATIONS)
        .count()
        >= MIN_DECLARATIONS
}

fn plan_inspection_clusters(
    body: &[ModuleItem],
    origin: ScopeHoistSource,
) -> Option<InspectionPlan> {
    if !has_enough_declarations(body) {
        return None;
    }
    let items = collect_top_level_items(body);
    let graph = build_reference_graph(&items);
    let mut uf = UnionFind::new(items.len());
    apply_merge_signals(&items, &graph, &mut uf);
    let topology = analyze_cross_item_writes(&graph, &uf);
    let context_by_item = topology
        .signal_root_by_item
        .iter()
        .map(|&root| topology.write_component_by_root[root])
        .collect();
    match origin {
        ScopeHoistSource::DirectAsset => {
            merge_adjacent_cross_item_writes(&graph, &mut uf);
        }
        ScopeHoistSource::NestedModule => {
            merge_bounded_cross_item_writes(
                &items,
                &graph,
                &mut uf,
                INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS,
            );
        }
    }

    let roots = extract_root_clusters(&items, &mut uf);
    let clusters = extract_inspection_clusters(&items, &roots);
    (clusters.len() >= 2).then_some(InspectionPlan {
        items,
        clusters,
        context_by_item,
    })
}

/// The split scope in the form the Executable partition works on. `None` when
/// the scope cannot be divided without changing what it does.
fn prepare_executable_body(body: Cow<'_, [ModuleItem]>) -> Option<Cow<'_, [ModuleItem]>> {
    if !has_enough_declarations(&body) {
        return None;
    }
    // `using` disposes its resource when the module that declares it has run,
    // not when the last segment has.
    if body
        .iter()
        .any(|item| matches!(item, ModuleItem::Stmt(Stmt::Decl(Decl::Using(_)))))
    {
        return None;
    }
    Some(Cow::Owned(split_merged_statements(name_default_exports(
        body,
    ))))
}

/// A minifier joins neighbouring declarations into one `var a = 1, b = 2`
/// and neighbouring expression statements into one comma sequence. It runs
/// after concatenation, so such a statement can hold code of several modules.
/// Give each declarator and each sequence element its own statement; both run
/// in the same order as before.
///
/// Only whole top-level statements are divided. A declaration in a loop head
/// or below other control flow, and an exported one, stay as they are, and a
/// destructuring declarator stays one declarator.
fn split_merged_statements(body: Cow<'_, [ModuleItem]>) -> Vec<ModuleItem> {
    let mut module = Module {
        span: DUMMY_SP,
        body: split_declarators(&body),
        shebang: None,
    };
    super::sequence_split::split_top_level_sequences(&mut module);
    module.body
}

/// `export default function f() {}` becomes `function f() {}` and
/// `export { f as default }`, which bind and export the same thing: as a plain
/// declaration `f` can live in any segment, and other segments can import it.
fn name_default_exports(body: Cow<'_, [ModuleItem]>) -> Cow<'_, [ModuleItem]> {
    let named = |item: &ModuleItem| -> Option<(Decl, Atom)> {
        let ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) = item else {
            return None;
        };
        match &export.decl {
            DefaultDecl::Fn(function) => {
                let ident = function.ident.clone()?;
                let name = ident.sym.clone();
                let decl = Decl::Fn(FnDecl {
                    ident,
                    declare: false,
                    function: function.function.clone(),
                });
                Some((decl, name))
            }
            DefaultDecl::Class(class) => {
                let ident = class.ident.clone()?;
                let name = ident.sym.clone();
                let decl = Decl::Class(ClassDecl {
                    ident,
                    declare: false,
                    class: class.class.clone(),
                });
                Some((decl, name))
            }
            DefaultDecl::TsInterfaceDecl(_) => None,
        }
    };
    if !body.iter().any(|item| named(item).is_some()) {
        return body;
    }
    let mut out = Vec::with_capacity(body.len() + 1);
    for item in body.iter() {
        match named(item) {
            Some((decl, name)) => {
                out.push(ModuleItem::Stmt(Stmt::Decl(decl)));
                out.push(make_named_export_stmt_with_aliases(&[(
                    name,
                    "default".into(),
                )]));
            }
            None => out.push(item.clone()),
        }
    }
    Cow::Owned(out)
}

/// Partition the body for Executable output: consecutive segments, in source
/// order, where a segment refers only to itself and earlier ones, and the
/// entry last. Nothing refers to the entry, no import cycle exists, and an
/// entry that imports the segments in order evaluates the whole program in
/// source order.
///
/// The entry holds the input's module requests and export lists, and code only
/// from the first item that [`runs_only_in_entry`], or that uses the module's
/// own CommonJS exports ([`commonjs_items`]), on. `None` when the program
/// makes fewer than two groups; such a tail is one only when it declares as
/// much as any other group.
fn plan_executable_segments(
    body: &[ModuleItem],
    origin: ScopeHoistSource,
) -> Option<(Vec<TopLevelItem>, Vec<Cluster>)> {
    let items = collect_top_level_items(body);
    let graph = build_reference_graph(&items);
    let mut uf = UnionFind::new(items.len());
    apply_merge_signals(&items, &graph, &mut uf);
    merge_adjacent_cross_item_writes(&graph, &mut uf);
    let labels = source_order_labels(&items, &extract_root_clusters(&items, &mut uf))?;
    let commonjs = commonjs_items(body, &items, origin);
    let segments = executable_segments(body, &items, &graph, &labels, &commonjs);
    let (entry, chunks) = segments.split_last()?;
    let entry_declarations = entry
        .item_indices
        .iter()
        .filter(|&&item| !items[item].declared_names.is_empty())
        .count();
    let groups = chunks.len() + usize::from(entry_declarations >= MIN_CLUSTER_DECLARATIONS);
    (groups >= 2).then_some((items, segments))
}

/// The group each item belongs to before segments are cut. An item that
/// declares nothing, or whose group is too small for a module, joins the item
/// before it: true modules are runs of consecutive items. Items before the
/// first large group join that group. `None` without a large group.
fn source_order_labels(items: &[TopLevelItem], roots: &[Cluster]) -> Option<Vec<usize>> {
    let mut labels: Vec<Option<usize>> = vec![None; items.len()];
    for (group, root) in roots.iter().enumerate() {
        let declaring = || {
            root.item_indices
                .iter()
                .copied()
                .filter(|&item| !items[item].declared_names.is_empty())
        };
        if declaring().count() >= MIN_CLUSTER_DECLARATIONS {
            for item in declaring() {
                labels[item] = Some(group);
            }
        }
    }
    let mut current = labels.iter().flatten().next().copied()?;
    Some(
        labels
            .into_iter()
            .map(|label| {
                current = label.unwrap_or(current);
                current
            })
            .collect(),
    )
}

/// Cut the items at every label change, then join segments until each one
/// refers only to itself and earlier ones, and no segment writes a binding of
/// another. A function declaration that an earlier item refers to moves to
/// that item's segment (see [`hoisted_positions`]), so the reference alone
/// joins nothing. The entry comes last; it can be empty.
fn executable_segments(
    body: &[ModuleItem],
    items: &[TopLevelItem],
    graph: &ReferenceGraph,
    labels: &[usize],
    commonjs: &[bool],
) -> Vec<Cluster> {
    let Some(last_item) = items.len().checked_sub(1) else {
        return Vec::new();
    };
    // For each item, the last item that has to share its segment. Two items
    // that belong together take everything between them along.
    let mut reach: Vec<usize> = (0..items.len()).collect();
    let mut join = |a: usize, b: usize| {
        let (first, last) = (a.min(b), a.max(b));
        reach[first] = reach[first].max(last);
    };

    let entry_start = body
        .iter()
        .zip(commonjs)
        .position(|(item, &commonjs)| commonjs || runs_only_in_entry(item));
    for (item, pair) in labels.windows(2).enumerate() {
        if pair[0] == pair[1] && entry_start != Some(item + 1) {
            join(item, item + 1);
        }
    }
    let mut first_declaration: HashMap<&Atom, usize> = HashMap::default();
    for (index, item) in items.iter().enumerate() {
        for name in &item.declared_names {
            join(*first_declaration.entry(name).or_insert(index), index);
        }
    }
    let positions = hoisted_positions(body, items, graph, commonjs);
    for index in (0..items.len()).filter(|&index| !is_entry_module_request_or_export(&body[index]))
    {
        for &target in &graph.writes[index] {
            join(positions[index], positions[target]);
        }
        // A reference from a function body counts too. It may only run later,
        // but the import it needs would load the later segment first.
        for &target in &graph.references[index] {
            if positions[target] > positions[index] {
                join(positions[index], positions[target]);
            }
        }
    }
    if let Some(index) = entry_start {
        join(index, last_item);
    }

    let mut segments: Vec<Cluster> = Vec::new();
    let mut segment_at: Vec<usize> = Vec::with_capacity(items.len());
    let mut end = None;
    for (index, &last) in reach.iter().enumerate() {
        if end.is_none_or(|end| index > end) {
            segments.push(Cluster {
                item_indices: Vec::new(),
                is_entry: false,
            });
        }
        end = end.max(Some(last));
        segment_at.push(segments.len() - 1);
        segments[segment_at[positions[index]]]
            .item_indices
            .push(index);
    }

    // The entry stands for the input, so it holds the input's own module
    // requests and export lists, which run nothing, and the items that cannot
    // run anywhere else.
    let mut entry_items = Vec::new();
    if entry_start.is_some() {
        entry_items.extend(
            segments
                .pop()
                .into_iter()
                .flat_map(|tail| tail.item_indices),
        );
    }
    for segment in &mut segments {
        segment.item_indices.retain(|&index| {
            let moves = is_entry_module_request_or_export(&body[index]);
            if moves {
                entry_items.push(index);
            }
            !moves
        });
    }
    segments.retain(|segment| !segment.item_indices.is_empty());
    // Statements whose functions all moved away have no declaration of their
    // own to stay with, so they stay with the segment before them.
    segments.dedup_by(|segment, previous| {
        let declares_nothing = segment
            .item_indices
            .iter()
            .all(|&item| items[item].declared_names.is_empty());
        if declares_nothing {
            previous.item_indices.append(&mut segment.item_indices);
            previous.item_indices.sort_unstable();
        }
        declares_nothing
    });
    entry_items.sort_unstable();
    segments.push(Cluster {
        item_indices: entry_items,
        is_entry: true,
    });
    debug_assert!(
        segments_refer_backwards(&segments, graph),
        "an Executable segment refers to a later one"
    );
    debug_assert!(
        segments_keep_source_order(&segments, body),
        "Executable segments reorder statements that run"
    );
    segments
}

/// The source position whose segment holds each item: its own index, or for a
/// function declaration the position of the earliest item that needs it. An
/// item needs the functions it refers to, and the functions those refer to.
///
/// The engine creates a declared function before any statement runs, and
/// evaluating the declaration does nothing, so any module that loads early
/// enough can hold it. Classes, and functions that a variable holds, are
/// created where they stand and keep their index. So does a function that
/// another item assigns to, which has to share that item's module, one whose
/// name another item declares as well, and one that uses the input's CommonJS
/// exports (`commonjs`), which only the entry can.
fn hoisted_positions(
    body: &[ModuleItem],
    items: &[TopLevelItem],
    graph: &ReferenceGraph,
    commonjs: &[bool],
) -> Vec<usize> {
    let mut movable: Vec<bool> = body
        .iter()
        .zip(commonjs)
        .map(|(item, &commonjs)| !commonjs && is_function_declaration(item))
        .collect();
    for &written in graph.writes.iter().flatten() {
        movable[written] = false;
    }
    let mut declared_by: HashMap<&Atom, usize> = HashMap::default();
    for (index, item) in items.iter().enumerate() {
        for name in &item.declared_names {
            if let Some(other) = declared_by.insert(name, index) {
                movable[other] = false;
                movable[index] = false;
            }
        }
    }

    // Going through the items in source order, the first one that reaches a
    // function is the earliest one that needs it.
    let mut positions: Vec<Option<usize>> = vec![None; body.len()];
    for index in 0..body.len() {
        if positions[index].is_some() {
            continue;
        }
        positions[index] = Some(index);
        if is_entry_module_request_or_export(&body[index]) {
            continue;
        }
        let mut pending = vec![index];
        while let Some(item) = pending.pop() {
            for &target in &graph.references[item] {
                if movable[target] && positions[target].is_none() {
                    positions[target] = Some(index);
                    pending.push(target);
                }
            }
        }
    }
    positions.into_iter().flatten().collect()
}

fn is_function_declaration(item: &ModuleItem) -> bool {
    matches!(
        item,
        ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_)))
            | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                decl: Decl::Fn(_),
                ..
            }))
    )
}

/// Whether the statements that run stand in source order across the segments.
fn segments_keep_source_order(segments: &[Cluster], body: &[ModuleItem]) -> bool {
    segments
        .iter()
        .flat_map(|segment| &segment.item_indices)
        .filter(|&&item| {
            !is_function_declaration(&body[item]) && !is_entry_module_request_or_export(&body[item])
        })
        .is_sorted()
}

fn segments_refer_backwards(segments: &[Cluster], graph: &ReferenceGraph) -> bool {
    let mut segment_by_item = vec![0; graph.references.len()];
    for (index, segment) in segments.iter().enumerate() {
        for &item in &segment.item_indices {
            segment_by_item[item] = index;
        }
    }
    (0..segment_by_item.len()).all(|item| {
        graph.references[item]
            .iter()
            .all(|&target| segment_by_item[target] <= segment_by_item[item])
            && graph.writes[item]
                .iter()
                .all(|&target| segment_by_item[target] == segment_by_item[item])
    })
}

/// An `import`, `export … from`, or `export { … }`: evaluating it runs no
/// code of this module.
fn is_entry_module_request_or_export(item: &ModuleItem) -> bool {
    matches!(
        item,
        ModuleItem::ModuleDecl(
            ModuleDecl::Import(_) | ModuleDecl::ExportNamed(_) | ModuleDecl::ExportAll(_)
        )
    )
}

/// The imports that evaluate, in order, every module the items request. An
/// `export … from` evaluates its module too, but later steps write imports
/// above it, so it gets a bare import here and keeps its own statement.
///
/// An import keeps the bindings that `keeps` accepts.
fn module_request_imports<'a>(
    items: impl Iterator<Item = &'a ModuleItem>,
    keeps: impl Fn(&Atom) -> bool,
) -> Vec<ModuleItem> {
    let mut imports = Vec::new();
    for item in items {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        let (src, with) = match decl {
            ModuleDecl::Import(import) => {
                let mut import = import.clone();
                // `import defer` and `import source` need their binding.
                if import.phase == ImportPhase::Evaluation {
                    import
                        .specifiers
                        .retain(|specifier| import_specifier_local(specifier).is_none_or(&keeps));
                }
                imports.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
                continue;
            }
            ModuleDecl::ExportAll(export) => (export.src.clone(), export.with.clone()),
            ModuleDecl::ExportNamed(NamedExport {
                src: Some(src),
                with,
                ..
            }) => (src.clone(), with.clone()),
            _ => continue,
        };
        imports.push(ModuleItem::ModuleDecl(ModuleDecl::Import(ImportDecl {
            span: DUMMY_SP,
            specifiers: Vec::new(),
            src,
            type_only: false,
            with,
            phase: Default::default(),
        })));
    }
    imports
}

/// Whether the item and everything after it have to run in the entry.
///
/// - A top-level `await`: an asynchronous module does not hold back a sibling
///   that does not import it, so a later segment would run during the wait.
/// - A `return` of a lifted function body ends the rest of that body.
/// - `export default` of an unnamed value has no binding to re-export.
///
/// [`commonjs_items`] lists the items that have to for another reason.
fn runs_only_in_entry(item: &ModuleItem) -> bool {
    match item {
        ModuleItem::Stmt(statement) => {
            super::stmts_have_function_level_return(std::slice::from_ref(statement))
                || super::module_items_have_top_level_await(std::slice::from_ref(item))
        }
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(_)) => {
            super::module_items_have_top_level_await(std::slice::from_ref(item))
        }
        ModuleItem::ModuleDecl(_) => !is_entry_module_request_or_export(item),
    }
}

/// Which items read or write the input's own CommonJS exports: the free
/// `module` or `exports`. They belong to the file that stands for the input,
/// so a segment that wrote `module.exports.a` would export `a` in the input's
/// place, and the entry would export nothing.
///
/// A nested module had a CommonJS wrapper around it. A direct asset is CommonJS
/// only when a top-level statement writes the exports whatever happens;
/// otherwise a free `module` is at most a probe of a library bundled into it.
fn commonjs_items(
    body: &[ModuleItem],
    items: &[TopLevelItem],
    origin: ScopeHoistSource,
) -> Vec<bool> {
    let names_wrapper = |item: &TopLevelItem| {
        item.referenced_names
            .iter()
            .any(|name| matches!(name.as_ref(), "module" | "exports"))
    };
    if !items.iter().any(names_wrapper) {
        return vec![false; body.len()];
    }
    let mut module = Module {
        span: DUMMY_SP,
        body: body.to_vec(),
        shebang: None,
    };
    let unresolved_mark = super::resolve_prepared_module(&mut module);
    if matches!(origin, ScopeHoistSource::DirectAsset)
        && !module
            .body
            .iter()
            .any(|item| always_writes_commonjs_exports(item, unresolved_mark))
    {
        return vec![false; body.len()];
    }
    module
        .body
        .iter()
        .map(|item| references_commonjs_wrapper(item, unresolved_mark))
        .collect()
}

/// Whether the item, a statement or a variable declaration, writes the
/// exports wherever control goes: it assigns to `module.exports`,
/// `exports.name` or a property below them, or calls
/// `Object.defineProperty` on one of those.
fn always_writes_commonjs_exports(item: &ModuleItem, unresolved_mark: Mark) -> bool {
    match item {
        ModuleItem::Stmt(Stmt::Expr(statement)) => {
            expr_writes_commonjs_exports(&statement.expr, unresolved_mark)
        }
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => var
            .decls
            .iter()
            .filter_map(|declarator| declarator.init.as_deref())
            .any(|init| expr_writes_commonjs_exports(init, unresolved_mark)),
        _ => false,
    }
}

/// The writes of [`always_writes_commonjs_exports`] that `expr` always
/// evaluates: itself, an element of a sequence, or the value of an assignment.
fn expr_writes_commonjs_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    let is_exports_object = |expr: &Expr| {
        let mut object = strip_parens(expr);
        while let Expr::Member(member) = object {
            object = strip_parens(&member.obj);
        }
        matches!(object, Expr::Ident(_)) && references_commonjs_wrapper(object, unresolved_mark)
    };
    match strip_parens(expr) {
        Expr::Seq(sequence) => sequence
            .exprs
            .iter()
            .any(|expr| expr_writes_commonjs_exports(expr, unresolved_mark)),
        Expr::Assign(assign) => {
            matches!(
                &assign.left,
                AssignTarget::Simple(SimpleAssignTarget::Member(target))
                    if is_exports_object(&target.obj)
            ) || (assign.op == AssignOp::Assign
                && expr_writes_commonjs_exports(&assign.right, unresolved_mark))
        }
        Expr::Call(call) => {
            let Callee::Expr(callee) = &call.callee else {
                return false;
            };
            let Expr::Member(callee) = strip_parens(callee) else {
                return false;
            };
            matches!(strip_parens(&callee.obj), Expr::Ident(object) if object.sym == "Object" && object.ctxt.outer() == unresolved_mark)
                && callee.prop.is_ident_with("defineProperty")
                && call.args.first().is_some_and(|target| {
                    target.spread.is_none() && is_exports_object(&target.expr)
                })
        }
        _ => false,
    }
}

/// A free `module` or `exports` reference other than a `typeof` operand. A
/// `typeof module` probe (UMD detection) is valid in an ES module.
pub(crate) fn references_commonjs_wrapper<N: VisitWith<CommonJsWrapperFinder>>(
    node: &N,
    unresolved_mark: Mark,
) -> bool {
    let mut finder = CommonJsWrapperFinder {
        unresolved_mark,
        found: false,
    };
    node.visit_with(&mut finder);
    finder.found
}

pub(crate) struct CommonJsWrapperFinder {
    unresolved_mark: Mark,
    found: bool,
}

impl Visit for CommonJsWrapperFinder {
    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::TypeOf && matches!(strip_parens(&unary.arg), Expr::Ident(_)) {
            return;
        }
        unary.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        if ident.ctxt.outer() == self.unresolved_mark
            && matches!(ident.sym.as_ref(), "module" | "exports")
        {
            self.found = true;
        }
    }
}

/// Detect and unwrap an IIFE wrapper: `(()=>{ ... })()`, `(function(){ ... })()`,
/// or `!function(){ ... }()`.
/// Returns the inner body statements (plus any trailing top-level items)
/// converted to ModuleItems. Only matches when the first item is an IIFE call
/// and removing its function scope cannot collide with trailing bindings.
fn unwrap_iife(module: &Module) -> Option<Vec<ModuleItem>> {
    let first = module.body.first()?;
    let ModuleItem::Stmt(Stmt::Expr(ExprStmt { expr, .. })) = first else {
        return None;
    };
    let call_expr = match &**expr {
        Expr::Unary(UnaryExpr {
            op: UnaryOp::Bang,
            arg,
            ..
        }) => &**arg,
        other => other,
    };
    let Expr::Call(call) = call_expr else {
        return None;
    };
    if !call.args.is_empty() {
        return None;
    }
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let inner = match &**callee {
        Expr::Paren(paren) => &*paren.expr,
        other => other,
    };
    let stmts = match inner {
        Expr::Arrow(arrow) if !arrow.is_async && arrow.params.is_empty() => {
            if let ArrowFunctionBody::FunctionBody(block) = &*arrow.body {
                Some(&block.stmts)
            } else {
                None
            }
        }
        Expr::Fn(fn_expr) => {
            // A named function expression owns a self-binding that is visible
            // throughout its body. Lifting the body cannot preserve that
            // function value: a same-named outer binding would capture the
            // references, while no outer binding would leave them unresolved.
            // Keep the wrapper even when the name currently appears unused;
            // fail closed rather than trying to prove every reflective use of
            // the function identity.
            if fn_expr.ident.is_none()
                && !fn_expr.function.is_async
                && !fn_expr.function.is_generator
                && fn_expr.function.params.is_empty()
            {
                fn_expr.function.body.as_ref().map(|b| &b.stmts)
            } else {
                None
            }
        }
        _ => None,
    }?;
    let lifted = Module {
        span: module.span,
        body: stmts.iter().cloned().map(ModuleItem::Stmt).collect(),
        shebang: None,
    };

    // The wrapper makes these two sets distinct bindings even when their
    // emitted names match. Removing it would either merge their captures or
    // create an invalid duplicate module declaration, so compare names rather
    // than SyntaxContexts deliberately. `collect_module_names(module)` keeps
    // the function boundary and therefore sees only the trailing module-scope
    // bindings; the synthetic module models the scope created by unwrapping.
    let trailing_names = collect_module_names(module);
    if !trailing_names.is_empty() {
        let lifted_names = collect_module_names(&lifted);
        if !lifted_names.is_disjoint(&trailing_names) {
            return None;
        }
    }

    let mut items = lifted.body;
    items.extend(module.body[1..].iter().cloned());
    Some(items)
}

#[cfg(test)]
fn debug_clusters(source: &str) -> Vec<(Vec<String>, bool)> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let module = super::parse_es_module(source, "bundle.js", cm)
            .ok()
            .unwrap();
        let body = prepare_executable_body(Cow::Borrowed(&module.body)).unwrap();
        let (items, clusters) =
            plan_executable_segments(&body, ScopeHoistSource::DirectAsset).unwrap();
        clusters
            .iter()
            .map(|c| {
                let names: Vec<String> = c
                    .item_indices
                    .iter()
                    .flat_map(|&i| {
                        if items[i].declared_names.is_empty() {
                            vec!["<expr>".to_string()]
                        } else {
                            items[i]
                                .declared_names
                                .iter()
                                .map(|n| n.to_string())
                                .collect()
                        }
                    })
                    .collect();
                (names, c.is_entry)
            })
            .collect()
    })
}

// ---------------------------------------------------------------------------
// Phase 1: Collect top-level items
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct TopLevelItem {
    declared_names: Vec<Atom>,
    top_level_var_names: Vec<Atom>,
    referenced_names: HashSet<Atom>,
    written_names: HashSet<Atom>,
    is_module_decl: bool,
}

fn collect_top_level_items(body: &[ModuleItem]) -> Vec<TopLevelItem> {
    body.iter()
        .map(|item| {
            let mut declared_names = module_item_declared_names(item);
            let top_level_var_names = module_scope_var_names(item);
            let mut seen_names = declared_names.iter().cloned().collect::<HashSet<_>>();
            declared_names.extend(
                top_level_var_names
                    .iter()
                    .filter(|name| seen_names.insert((*name).clone()))
                    .cloned(),
            );
            let (referenced_names, written_names) = item_referenced_and_written_names(item);
            let is_module_decl = matches!(item, ModuleItem::ModuleDecl(_));
            TopLevelItem {
                declared_names,
                top_level_var_names,
                referenced_names,
                written_names,
                is_module_decl,
            }
        })
        .collect()
}

/// `var` declarations nested under module-level control flow still belong to
/// the module scope. Collect them for declaration ownership and duplicate-var
/// unioning, while stopping at boundaries that own a different var scope.
fn module_scope_var_names(item: &ModuleItem) -> Vec<Atom> {
    #[derive(Default)]
    struct ModuleScopeVarCollector {
        names: HashSet<Atom>,
    }

    impl Visit for ModuleScopeVarCollector {
        fn visit_var_decl(&mut self, declaration: &VarDecl) {
            if declaration.kind == VarDeclKind::Var {
                for declarator in &declaration.decls {
                    collect_pat_bindings(&declarator.name, &mut self.names);
                }
            }
            declaration.visit_children_with(self);
        }

        fn visit_function(&mut self, _: &Function) {}

        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

        fn visit_class(&mut self, _: &Class) {}
    }

    let mut collector = ModuleScopeVarCollector::default();
    item.visit_with(&mut collector);
    let mut names = collector.names.into_iter().collect::<Vec<_>>();
    names.sort();
    names
}

/// The names `item` refers to and the names it writes that it does not bind
/// itself: another top-level item's binding, or a global.
///
/// The names alone do not tell, because minified code reuses a top-level name
/// for function locals. So a copy of the item is resolved as a module of its
/// own, and only what that leaves unresolved counts. The copy drops the
/// contexts the item came with: lifting a wrapper's body or rewriting a helper
/// makes them stale.
///
/// Where the resolver misses a binding, the name is reported although it is
/// local: a `switch` case that uses a declaration of a later case, a parameter
/// default that closes over a later rest parameter, and, in a sloppy script, a
/// function declared in a block and used after it. That joins items that could
/// be apart; the reverse, a missing name, would break the output.
fn item_referenced_and_written_names(item: &ModuleItem) -> (HashSet<Atom>, HashSet<Atom>) {
    let mut module = Module {
        span: DUMMY_SP,
        body: vec![item.clone()],
        shebang: None,
    };
    let unresolved_mark = super::resolve_prepared_module(&mut module);
    let mut collector = RefCollector {
        refs: HashSet::default(),
        writes: HashSet::default(),
        unresolved_mark,
    };
    module.visit_with(&mut collector);
    (collector.refs, collector.writes)
}

struct RefCollector {
    refs: HashSet<Atom>,
    writes: HashSet<Atom>,
    unresolved_mark: Mark,
}

impl RefCollector {
    fn record_write(&mut self, ident: &Ident) {
        if ident.ctxt.outer() == self.unresolved_mark {
            self.writes.insert(ident.sym.clone());
        }
    }

    fn record_written_expr(&mut self, expr: &Expr) {
        if let Expr::Ident(ident) = strip_parens(expr) {
            self.record_write(ident);
        }
    }
}

impl Visit for RefCollector {
    fn visit_ident(&mut self, ident: &Ident) {
        if ident.ctxt.outer() == self.unresolved_mark {
            self.refs.insert(ident.sym.clone());
        }
    }

    // A declaration binds its identifiers, so an unresolved one is the target
    // of an assignment or of a `for` head.
    fn visit_binding_ident(&mut self, binding: &BindingIdent) {
        self.record_write(&binding.id);
        binding.visit_children_with(self);
    }

    fn visit_pat(&mut self, pat: &Pat) {
        if let Pat::Expr(expr) = pat {
            self.record_written_expr(expr);
        }
        pat.visit_children_with(self);
    }

    fn visit_simple_assign_target(&mut self, target: &SimpleAssignTarget) {
        if let SimpleAssignTarget::Paren(paren) = target {
            self.record_written_expr(&paren.expr);
        }
        target.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &UpdateExpr) {
        self.record_written_expr(&update.arg);
        update.visit_children_with(self);
    }

    // A lowercase JSX tag is an element name, which the resolver also leaves
    // unresolved.
    fn visit_jsx_element_name(&mut self, name: &JSXElementName) {
        if let JSXElementName::Ident(ident) = name {
            if ident.sym.starts_with(|c: char| c.is_ascii_lowercase()) {
                return;
            }
        }
        name.visit_children_with(self);
    }

    // Only a local `orig` is a reference. An exported name, and every name in
    // `export { ... } from "..."`, is not a binding of this module.
    fn visit_named_export(&mut self, export: &NamedExport) {
        if export.src.is_some() {
            return;
        }
        for specifier in &export.specifiers {
            if let ExportSpecifier::Named(named) = specifier {
                named.orig.visit_with(self);
            }
        }
    }
}

fn collect_pat_bindings(pat: &Pat, bindings: &mut HashSet<Atom>) {
    match pat {
        Pat::Ident(bi) => {
            bindings.insert(bi.id.sym.clone());
        }
        Pat::Array(arr) => {
            for elem in arr.elems.iter().flatten() {
                collect_pat_bindings(elem, bindings);
            }
        }
        Pat::Object(obj) => {
            for prop in &obj.props {
                match prop {
                    ObjectPatProp::Assign(a) => {
                        bindings.insert(a.key.sym.clone());
                    }
                    ObjectPatProp::KeyValue(kv) => {
                        collect_pat_bindings(&kv.value, bindings);
                    }
                    ObjectPatProp::Rest(r) => {
                        collect_pat_bindings(&r.arg, bindings);
                    }
                }
            }
        }
        Pat::Rest(r) => {
            collect_pat_bindings(&r.arg, bindings);
        }
        Pat::Assign(a) => {
            collect_pat_bindings(&a.left, bindings);
        }
        Pat::Expr(_) | Pat::Invalid(_) => {}
    }
}

fn collect_dynamic_require_helpers(body: &[ModuleItem]) -> HashSet<Atom> {
    let mut helpers = HashSet::default();
    for item in body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            let Pat::Ident(binding) = &decl.name else {
                continue;
            };
            let Some(init) = &decl.init else { continue };
            if is_esbuild_dynamic_require_helper(init) {
                helpers.insert(binding.id.sym.clone());
            }
        }
    }
    helpers
}

fn collect_esbuild_to_esm_helpers(body: &[ModuleItem]) -> HashSet<Atom> {
    let mut helpers = HashSet::default();
    for item in body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
            continue;
        };
        for decl in &var.decls {
            let Pat::Ident(binding) = &decl.name else {
                continue;
            };
            let Some(init) = &decl.init else { continue };
            if is_esbuild_to_esm_helper(init) {
                helpers.insert(binding.id.sym.clone());
            }
        }
    }
    helpers
}

pub(crate) fn is_esbuild_dynamic_require_helper(expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    if call.args.len() != 1 {
        return false;
    }

    let mut detector = DynamicRequireHelperDetector::default();
    call.visit_with(&mut detector);
    detector.has_typeof_require
        && detector.has_require_apply_arguments
        && detector.has_dynamic_require_message
}

fn is_esbuild_to_esm_helper(expr: &Expr) -> bool {
    let mut detector = EsbuildToEsmHelperDetector::default();
    expr.visit_with(&mut detector);
    detector.has_es_module_check && detector.has_default_define
}

#[derive(Default)]
struct DynamicRequireHelperDetector {
    has_typeof_require: bool,
    has_require_apply_arguments: bool,
    has_dynamic_require_message: bool,
}

impl Visit for DynamicRequireHelperDetector {
    fn visit_unary_expr(&mut self, expr: &UnaryExpr) {
        if expr.op == UnaryOp::TypeOf {
            if let Expr::Ident(ident) = expr.arg.as_ref() {
                if ident.sym.as_ref() == "require" {
                    self.has_typeof_require = true;
                }
            }
        }
        expr.visit_children_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(callee) = &call.callee {
            if let Expr::Member(member) = callee.as_ref() {
                if matches!(member.obj.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "require")
                    && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == "apply")
                    && call.args.len() == 2
                    && matches!(call.args[0].expr.as_ref(), Expr::This(_))
                    && matches!(call.args[1].expr.as_ref(), Expr::Ident(id) if id.sym.as_ref() == "arguments")
                {
                    self.has_require_apply_arguments = true;
                }
            }
        }
        call.visit_children_with(self);
    }

    fn visit_str(&mut self, str: &Str) {
        if str
            .value
            .as_str()
            .unwrap_or("")
            .contains("Dynamic require of")
        {
            self.has_dynamic_require_message = true;
        }
    }
}

#[derive(Default)]
struct EsbuildToEsmHelperDetector {
    has_es_module_check: bool,
    has_default_define: bool,
}

impl Visit for EsbuildToEsmHelperDetector {
    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if matches!(&member.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == "__esModule") {
            self.has_es_module_check = true;
        }
        member.visit_children_with(self);
    }

    fn visit_str(&mut self, str: &Str) {
        if str.value.as_str().unwrap_or("") == "default" {
            self.has_default_define = true;
        }
    }
}

struct DynamicRequireHelperRewriter<'a> {
    helpers: &'a HashSet<Atom>,
    shadowed_scopes: Vec<HashSet<Atom>>,
}

impl<'a> DynamicRequireHelperRewriter<'a> {
    fn new(helpers: &'a HashSet<Atom>) -> Self {
        Self {
            helpers,
            shadowed_scopes: Vec::new(),
        }
    }

    fn is_shadowed(&self, sym: &Atom) -> bool {
        self.shadowed_scopes
            .iter()
            .rev()
            .any(|scope| scope.contains(sym))
    }

    fn push_shadowed(&mut self, names: HashSet<Atom>) {
        self.shadowed_scopes.push(names);
    }

    fn pop_shadowed(&mut self) {
        self.shadowed_scopes.pop();
    }
}

impl VisitMut for DynamicRequireHelperRewriter<'_> {
    fn visit_mut_function(&mut self, function: &mut Function) {
        let mut names = collect_local_bindings_from_function(function);
        for param in &function.params {
            collect_pat_bindings(&param.pat, &mut names);
        }
        self.push_shadowed(names);
        function.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        let mut names = HashSet::default();
        for param in &arrow.params {
            collect_pat_bindings(param, &mut names);
        }
        if let ArrowFunctionBody::FunctionBody(block) = arrow.body.as_ref() {
            collect_local_bindings_from_stmts(&block.stmts, &mut names);
        }
        self.push_shadowed(names);
        arrow.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_block_stmt(&mut self, block: &mut BlockStmt) {
        let mut names = HashSet::default();
        collect_local_bindings_from_stmts(&block.stmts, &mut names);
        self.push_shadowed(names);
        block.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Ident(ident) = expr {
            if self.helpers.contains(&ident.sym) && !self.is_shadowed(&ident.sym) {
                *ident = Ident::new("require".into(), ident.span, Default::default());
                return;
            }
        }
        expr.visit_mut_children_with(self);
    }
}

fn collect_local_bindings_from_function(function: &Function) -> HashSet<Atom> {
    let mut names = HashSet::default();
    if let Some(body) = &function.body {
        collect_local_bindings_from_stmts(&body.stmts, &mut names);
    }
    names
}

fn collect_local_bindings_from_stmts(stmts: &[Stmt], names: &mut HashSet<Atom>) {
    struct Collector<'a> {
        names: &'a mut HashSet<Atom>,
    }

    impl Visit for Collector<'_> {
        fn visit_binding_ident(&mut self, binding: &BindingIdent) {
            self.names.insert(binding.id.sym.clone());
        }

        fn visit_function(&mut self, _: &Function) {}

        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}

        fn visit_class(&mut self, _: &Class) {}
    }

    let mut collector = Collector { names };
    for stmt in stmts {
        stmt.visit_with(&mut collector);
    }
}

fn unwrap_esbuild_to_esm_helper_item(
    item: &mut ModuleItem,
    helpers: &HashSet<Atom>,
    default_bindings: &mut HashSet<Atom>,
) {
    let ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) = item else {
        return;
    };

    for decl in &mut var.decls {
        let Pat::Ident(binding) = &decl.name else {
            continue;
        };
        let Some(init) = &mut decl.init else {
            continue;
        };
        let Some(require_call) = take_wrapped_require_call(init, helpers) else {
            continue;
        };
        *init = require_call;
        default_bindings.insert(binding.id.sym.clone());
    }
}

/// Apply the runtime-helper rewrites used by scope-hoist emission. Symbol-link
/// analysis calls this on a clone first so it can distinguish helper
/// references that disappear from occurrences that survive (for example, an
/// explicit export specifier).
fn rewrite_emitted_runtime_helpers(
    item: &mut ModuleItem,
    declared_names: &[Atom],
    dynamic_require_helpers: &HashSet<Atom>,
    esbuild_to_esm_helpers: &HashSet<Atom>,
    default_interop_bindings: &mut HashSet<Atom>,
) {
    // Restore `r("react")` helper calls to direct requires everywhere except
    // the item declaring the helper itself. The helper can land in any cluster
    // after singleton attachment; only its own declaration must stay intact.
    let declares_dynamic_require_helper = declared_names
        .iter()
        .any(|name| dynamic_require_helpers.contains(name));
    if !dynamic_require_helpers.is_empty() && !declares_dynamic_require_helper {
        item.visit_mut_with(&mut DynamicRequireHelperRewriter::new(
            dynamic_require_helpers,
        ));
    }
    if !esbuild_to_esm_helpers.is_empty() {
        unwrap_esbuild_to_esm_helper_item(item, esbuild_to_esm_helpers, default_interop_bindings);
    }
}

fn take_wrapped_require_call(expr: &Expr, helpers: &HashSet<Atom>) -> Option<Box<Expr>> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Ident(helper) = callee.as_ref() else {
        return None;
    };
    if !helpers.contains(&helper.sym) {
        return None;
    }

    let first_arg = call.args.first()?;
    if is_require_call(first_arg.expr.as_ref()) {
        Some(first_arg.expr.clone())
    } else {
        None
    }
}

fn is_require_call(expr: &Expr) -> bool {
    let Expr::Call(call) = expr else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    matches!(callee.as_ref(), Expr::Ident(ident) if ident.sym.as_ref() == "require")
}

struct DefaultInteropMemberRewriter<'a> {
    bindings: &'a HashSet<Atom>,
    shadowed_scopes: Vec<HashSet<Atom>>,
}

impl<'a> DefaultInteropMemberRewriter<'a> {
    fn new(bindings: &'a HashSet<Atom>) -> Self {
        Self {
            bindings,
            shadowed_scopes: Vec::new(),
        }
    }

    fn is_shadowed(&self, sym: &Atom) -> bool {
        self.shadowed_scopes
            .iter()
            .rev()
            .any(|scope| scope.contains(sym))
    }

    fn push_shadowed(&mut self, names: HashSet<Atom>) {
        self.shadowed_scopes.push(names);
    }

    fn pop_shadowed(&mut self) {
        self.shadowed_scopes.pop();
    }
}

impl VisitMut for DefaultInteropMemberRewriter<'_> {
    fn visit_mut_function(&mut self, function: &mut Function) {
        let mut names = collect_local_bindings_from_function(function);
        for param in &function.params {
            collect_pat_bindings(&param.pat, &mut names);
        }
        self.push_shadowed(names);
        function.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_arrow_expr(&mut self, arrow: &mut ArrowExpr) {
        let mut names = HashSet::default();
        for param in &arrow.params {
            collect_pat_bindings(param, &mut names);
        }
        if let ArrowFunctionBody::FunctionBody(block) = arrow.body.as_ref() {
            collect_local_bindings_from_stmts(&block.stmts, &mut names);
        }
        self.push_shadowed(names);
        arrow.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_block_stmt(&mut self, block: &mut BlockStmt) {
        let mut names = HashSet::default();
        collect_local_bindings_from_stmts(&block.stmts, &mut names);
        self.push_shadowed(names);
        block.visit_mut_children_with(self);
        self.pop_shadowed();
    }

    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Member(member) = expr {
            if let Expr::Ident(obj) = member.obj.as_ref() {
                if self.bindings.contains(&obj.sym)
                    && !self.is_shadowed(&obj.sym)
                    && matches!(&member.prop, MemberProp::Ident(prop) if prop.sym.as_ref() == "default")
                {
                    *expr = Expr::Ident(obj.clone());
                    return;
                }
            }
        }
        expr.visit_mut_children_with(self);
    }
}

// ---------------------------------------------------------------------------
// Phase 2: Reference graph
// ---------------------------------------------------------------------------

struct ReferenceGraph {
    references: Vec<HashSet<usize>>,
    referenced_by: Vec<HashSet<usize>>,
    writes: Vec<HashSet<usize>>,
}

fn build_reference_graph(items: &[TopLevelItem]) -> ReferenceGraph {
    let mut name_to_item: HashMap<Atom, usize> = HashMap::default();
    for (idx, item) in items.iter().enumerate() {
        for name in &item.declared_names {
            name_to_item.insert(name.clone(), idx);
        }
    }

    let n = items.len();
    let mut references = vec![HashSet::default(); n];
    let mut referenced_by = vec![HashSet::default(); n];
    let mut writes = vec![HashSet::default(); n];

    for (idx, item) in items.iter().enumerate() {
        for ref_name in &item.referenced_names {
            if let Some(&target_idx) = name_to_item.get(ref_name) {
                if target_idx != idx {
                    references[idx].insert(target_idx);
                    referenced_by[target_idx].insert(idx);
                }
            }
        }
        for written_name in &item.written_names {
            if let Some(&target_idx) = name_to_item.get(written_name) {
                if target_idx != idx {
                    writes[idx].insert(target_idx);
                }
            }
        }
    }

    ReferenceGraph {
        references,
        referenced_by,
        writes,
    }
}

// ---------------------------------------------------------------------------
// Phase 3: Clustering
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            self.parent[ra] = rb;
        } else if self.rank[ra] > self.rank[rb] {
            self.parent[rb] = ra;
        } else {
            self.parent[rb] = ra;
            self.rank[ra] += 1;
        }
    }
}

/// Direct-asset Inspect policy: the contiguity invariant. Scope-hoisting
/// bundlers emit each original module as one contiguous run of top-level
/// items, so a writer/owner merge is same-module evidence only when the two
/// clusters are neighbors in item order. A merge is accepted when the
/// clusters' item-index hulls overlap or touch; runtime hubs that mutate
/// state across distant modules fail the test and are skipped instead of
/// gluing unrelated modules together. Executable rendering starts from the
/// same merge and joins the remaining writers in [`executable_segments`]:
/// splitting a writer from its owner would turn the write into an assignment
/// to an imported binding. Edges are processed in
/// sorted order so the result cannot depend on hash iteration order.
fn merge_adjacent_cross_item_writes(graph: &ReferenceGraph, uf: &mut UnionFind) {
    let item_count = graph.writes.len();
    let mut hulls: Vec<(usize, usize)> = (0..item_count).map(|item| (item, item)).collect();
    for item in 0..item_count {
        let root = uf.find(item);
        let (lo, hi) = hulls[root];
        hulls[root] = (lo.min(item), hi.max(item));
    }

    let mut edges: Vec<(usize, usize)> = graph
        .writes
        .iter()
        .enumerate()
        .flat_map(|(writer, targets)| targets.iter().map(move |&target| (writer, target)))
        .collect();
    edges.sort_unstable();
    edges.dedup();

    for (writer, target) in edges {
        let writer_root = uf.find(writer);
        let target_root = uf.find(target);
        if writer_root == target_root {
            continue;
        }
        let (a_lo, a_hi) = hulls[writer_root];
        let (b_lo, b_hi) = hulls[target_root];
        let adjacent = a_lo.max(b_lo) <= a_hi.min(b_hi) + 1;
        if !adjacent {
            continue;
        }
        uf.union(writer, target);
        let merged_root = uf.find(writer);
        hulls[merged_root] = (a_lo.min(b_lo), a_hi.max(b_hi));
    }
}

struct CrossWriteTopology {
    signal_root_by_item: Vec<usize>,
    writer_target_degrees: Vec<usize>,
    write_component_by_root: Vec<usize>,
    component_cluster_count_by_root: Vec<usize>,
    leaf_component_cluster_count_by_root: Vec<usize>,
}

fn analyze_cross_item_writes(graph: &ReferenceGraph, uf: &UnionFind) -> CrossWriteTopology {
    let item_count = graph.writes.len();
    let mut signal_uf = uf.clone();
    let signal_root_by_item: Vec<_> = (0..item_count).map(|item| signal_uf.find(item)).collect();
    let mut writer_targets = vec![HashSet::default(); item_count];
    let mut write_components = UnionFind::new(item_count);

    for (writer, targets) in graph.writes.iter().enumerate() {
        let writer_root = signal_root_by_item[writer];
        for &target in targets {
            let target_root = signal_root_by_item[target];
            if writer_root != target_root {
                writer_targets[writer_root].insert(target_root);
                write_components.union(writer_root, target_root);
            }
        }
    }

    let signal_roots: HashSet<_> = signal_root_by_item.iter().copied().collect();
    let mut component_counts = HashMap::default();
    let mut component_minimums = HashMap::default();
    for &signal_root in &signal_roots {
        let component = write_components.find(signal_root);
        *component_counts.entry(component).or_insert(0usize) += 1;
        component_minimums
            .entry(component)
            .and_modify(|minimum: &mut usize| *minimum = (*minimum).min(signal_root))
            .or_insert(signal_root);
    }

    let mut write_component_by_root = (0..item_count).collect::<Vec<_>>();
    let mut component_cluster_count_by_root = vec![1; item_count];
    for signal_root in signal_roots {
        let component = write_components.find(signal_root);
        write_component_by_root[signal_root] = component_minimums[&component];
        component_cluster_count_by_root[signal_root] = component_counts[&component];
    }

    let writer_target_degrees = writer_targets.iter().map(HashSet::len).collect::<Vec<_>>();
    let mut leaf_components = UnionFind::new(item_count);
    for (writer, targets) in graph.writes.iter().enumerate() {
        let writer_root = signal_root_by_item[writer];
        if writer_target_degrees[writer_root] != 1 {
            continue;
        }
        for &target in targets {
            let target_root = signal_root_by_item[target];
            if writer_root != target_root {
                leaf_components.union(writer_root, target_root);
            }
        }
    }

    let signal_roots: HashSet<_> = signal_root_by_item.iter().copied().collect();
    let mut leaf_component_counts = HashMap::default();
    for &signal_root in &signal_roots {
        let component = leaf_components.find(signal_root);
        *leaf_component_counts.entry(component).or_insert(0usize) += 1;
    }
    let mut leaf_component_cluster_count_by_root = vec![1; item_count];
    for signal_root in signal_roots {
        let component = leaf_components.find(signal_root);
        leaf_component_cluster_count_by_root[signal_root] = leaf_component_counts[&component];
    }

    CrossWriteTopology {
        signal_root_by_item,
        writer_target_degrees,
        write_component_by_root,
        component_cluster_count_by_root,
        leaf_component_cluster_count_by_root,
    }
}

fn retain_inspect_cross_write_edge(
    topology: &CrossWriteTopology,
    writer_root: usize,
    max_component_clusters: usize,
    restore_bounded_leaves: bool,
) -> bool {
    topology.component_cluster_count_by_root[writer_root] <= max_component_clusters
        || (restore_bounded_leaves
            && topology.writer_target_degrees[writer_root] == 1
            && topology.leaf_component_cluster_count_by_root[writer_root] <= max_component_clusters)
}

fn canonical_cluster_ids(uf: &UnionFind, item_count: usize) -> Vec<usize> {
    let mut uf = uf.clone();
    let roots: Vec<_> = (0..item_count).map(|item| uf.find(item)).collect();
    let mut minimum_by_root = HashMap::default();
    for (item, &root) in roots.iter().enumerate() {
        minimum_by_root
            .entry(root)
            .and_modify(|minimum: &mut usize| *minimum = (*minimum).min(item))
            .or_insert(item);
    }
    roots
        .into_iter()
        .map(|root| minimum_by_root[&root])
        .collect()
}

/// Keep useful writer/owner evidence for Inspect without allowing one
/// write-connected runtime component to glue a large plan together. The cap
/// counts clusters already formed by Signals 1–5, not raw top-level items.
/// In an oversized component, tentatively retain only degree-one writer edges
/// whose leaf-only residual component also fits under the cap. This preserves
/// local mutable-owner evidence while pruning write hubs and long leaf chains.
/// Because changing the emitted module count produced mixed corpus tradeoffs
/// (including singleton promotion and purity regressions), back off to the
/// component cap unless each write component preserves the post-folding
/// inspection cluster count exactly when applied in canonical component order.
/// This prevents opposite count changes in independent components from
/// cancelling out. Decisions are computed before any union so edge discovery
/// is independent of hash order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InspectCrossWriteDecision {
    component_cap_output_clusters: usize,
    leaf_candidate_output_clusters: usize,
    bounded_leaf_restoration_accepted: bool,
    restored_components: HashSet<usize>,
}

fn merge_bounded_cross_item_writes(
    items: &[TopLevelItem],
    graph: &ReferenceGraph,
    uf: &mut UnionFind,
    max_component_clusters: usize,
) -> InspectCrossWriteDecision {
    let topology = analyze_cross_item_writes(graph, uf);
    let mut component_cap_uf = uf.clone();
    let mut leaf_candidate_uf = uf.clone();
    let mut leaf_edges_by_component: HashMap<usize, Vec<(usize, usize)>> = HashMap::default();

    for (writer, targets) in graph.writes.iter().enumerate() {
        let writer_root = topology.signal_root_by_item[writer];
        let retained_by_component_cap =
            retain_inspect_cross_write_edge(&topology, writer_root, max_component_clusters, false);
        let retained_by_leaf_candidate =
            retain_inspect_cross_write_edge(&topology, writer_root, max_component_clusters, true);
        if retained_by_component_cap {
            for &target in targets {
                component_cap_uf.union(writer, target);
            }
        }
        if retained_by_leaf_candidate {
            for &target in targets {
                leaf_candidate_uf.union(writer, target);
                if !retained_by_component_cap && topology.signal_root_by_item[target] != writer_root
                {
                    leaf_edges_by_component
                        .entry(topology.write_component_by_root[writer_root])
                        .or_default()
                        .push((writer, target));
                }
            }
        }
    }

    let component_cap_output_clusters = inspection_output_cluster_count(items, &component_cap_uf);
    let leaf_candidate_output_clusters = if leaf_edges_by_component.is_empty() {
        component_cap_output_clusters
    } else {
        inspection_output_cluster_count(items, &leaf_candidate_uf)
    };

    let mut selected_uf = component_cap_uf;
    let mut restored_components = HashSet::default();
    let mut component_ids = leaf_edges_by_component.keys().copied().collect::<Vec<_>>();
    component_ids.sort_unstable();
    for component_id in component_ids {
        let mut candidate_uf = selected_uf.clone();
        for &(writer, target) in &leaf_edges_by_component[&component_id] {
            candidate_uf.union(writer, target);
        }
        if inspection_output_cluster_count(items, &candidate_uf) == component_cap_output_clusters {
            selected_uf = candidate_uf;
            restored_components.insert(component_id);
        }
    }

    let bounded_leaf_restoration_accepted = !restored_components.is_empty();
    *uf = selected_uf;

    InspectCrossWriteDecision {
        component_cap_output_clusters,
        leaf_candidate_output_clusters,
        bounded_leaf_restoration_accepted,
        restored_components,
    }
}

fn inspection_output_cluster_count(items: &[TopLevelItem], uf: &UnionFind) -> usize {
    let mut uf = uf.clone();
    let roots = extract_root_clusters(items, &mut uf);
    extract_inspection_clusters(items, &roots).len()
}

/// Repeated top-level `var` declarations share one hoisted binding even
/// when they are far apart in a concatenated script. Keep every declaring
/// item in one group before resolving writer/owner edges; otherwise a
/// write-based partition sees multiple producers and can synthesize an
/// immutable import beside a local redeclaration of the same binding.
fn union_duplicate_var_declarations(items: &[TopLevelItem], uf: &mut UnionFind) {
    let mut first_var_declaration = HashMap::<Atom, usize>::default();
    for (item_index, item) in items.iter().enumerate() {
        for name in &item.top_level_var_names {
            if let Some(&first_index) = first_var_declaration.get(name) {
                uf.union(first_index, item_index);
            } else {
                first_var_declaration.insert(name.clone(), item_index);
            }
        }
    }
}

#[allow(clippy::needless_range_loop)]
fn apply_merge_signals(items: &[TopLevelItem], graph: &ReferenceGraph, uf: &mut UnionFind) {
    let adjacency_window = 3;

    union_duplicate_var_declarations(items, uf);

    // Signal 1: Mutual references — A references B AND B references A.
    for i in 0..items.len() {
        for &j in &graph.references[i] {
            if graph.references[j].contains(&i) {
                uf.union(i, j);
            }
        }
    }

    // Signal 2: Adjacent dependency chain.
    // Merge (i, i+1) when i+1 references i AND all of i+1's file-local
    // references point to items already in i's cluster. This prevents
    // entry code (which fans out to multiple groups) from chaining into
    // module clusters.
    for i in 0..items.len().saturating_sub(1) {
        let j = i + 1;
        let j_refs_i = items[j]
            .referenced_names
            .iter()
            .any(|name| items[i].declared_names.contains(name));
        if !j_refs_i {
            continue;
        }
        let i_root = uf.find(i);
        let all_in_same_cluster = graph.references[j]
            .iter()
            .all(|&target| uf.find(target) == i_root);
        if all_in_same_cluster {
            uf.union(i, j);
        }
    }

    // Signal 3: Inert helper merge.
    // An "inert" item has no file-local references (e.g. `const _data = new WeakMap()`).
    // If it's exclusively consumed by one item within the adjacency window,
    // it's a private helper — merge unconditionally.
    for b in 0..items.len() {
        if items[b].declared_names.is_empty() || !graph.references[b].is_empty() {
            continue;
        }
        if graph.referenced_by[b].len() != 1 {
            continue;
        }
        let &consumer = graph.referenced_by[b].iter().next().unwrap();
        let dist = consumer.abs_diff(b);
        if dist <= adjacency_window {
            uf.union(b, consumer);
        }
    }

    // Signal 4: Adjacency + shared reference.
    for i in 0..items.len() {
        if items[i].declared_names.is_empty() {
            continue;
        }
        let end = (i + adjacency_window + 1).min(items.len());
        for j in (i + 1)..end {
            if items[j].declared_names.is_empty() {
                continue;
            }
            if uf.find(i) == uf.find(j) {
                continue;
            }
            let has_shared_ref = graph.references[i]
                .iter()
                .any(|target| graph.references[j].contains(target));
            if has_shared_ref {
                uf.union(i, j);
            }
        }
    }

    // Signal 5: Exclusive consumer (conservative).
    // Merge B into A when B is exclusively consumed by A, within adjacency
    // window, AND A's cluster currently references at most 1 other cluster.
    // This prevents entry code (high fan-out across clusters) from absorbing
    // module code.
    for b in 0..items.len() {
        if items[b].declared_names.is_empty() {
            continue;
        }
        if graph.referenced_by[b].len() != 1 {
            continue;
        }
        let &consumer = graph.referenced_by[b].iter().next().unwrap();
        if uf.find(b) == uf.find(consumer) {
            continue;
        }
        let dist = consumer.abs_diff(b);
        if dist > adjacency_window {
            continue;
        }
        let consumer_root = uf.find(consumer);
        let b_root = uf.find(b);
        let cluster_members: Vec<usize> = (0..items.len())
            .filter(|&k| uf.find(k) == consumer_root)
            .collect();
        let mut ref_targets: HashSet<usize> = HashSet::default();
        for k in &cluster_members {
            for &t in &graph.references[*k] {
                let tr = uf.find(t);
                if tr != consumer_root && tr != b_root {
                    ref_targets.insert(tr);
                }
            }
        }
        if ref_targets.len() <= 1 {
            uf.union(b, consumer);
        }
    }
}

// ---------------------------------------------------------------------------
// Phase 4: Extract clusters and identify entry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Cluster {
    item_indices: Vec<usize>,
    is_entry: bool,
}

fn extract_root_clusters(items: &[TopLevelItem], uf: &mut UnionFind) -> Vec<Cluster> {
    let mut root_to_indices: HashMap<usize, Vec<usize>> = HashMap::default();
    for i in 0..items.len() {
        root_to_indices.entry(uf.find(i)).or_default().push(i);
    }

    let mut roots: Vec<Cluster> = root_to_indices
        .into_values()
        .map(|mut item_indices| {
            item_indices.sort_unstable();
            Cluster {
                item_indices,
                is_entry: false,
            }
        })
        .collect();
    roots.sort_by_key(|cluster| cluster.item_indices[0]);
    roots
}

fn extract_inspection_clusters(items: &[TopLevelItem], roots: &[Cluster]) -> Vec<Cluster> {
    // Classify: clusters with enough declarations are "module clusters".
    // Small clusters (< MIN_CLUSTER_DECLARATIONS declarations) and clusters with
    // ModuleDecl items get folded into the entry.
    let mut entry_indices: Vec<usize> = Vec::new();
    let mut module_clusters: Vec<Cluster> = Vec::new();

    for cluster in roots {
        let decl_count = cluster
            .item_indices
            .iter()
            .filter(|&&i| !items[i].declared_names.is_empty())
            .count();
        let has_module_decl = cluster
            .item_indices
            .iter()
            .any(|&i| items[i].is_module_decl);

        if has_module_decl || decl_count < MIN_CLUSTER_DECLARATIONS {
            entry_indices.extend(cluster.item_indices.iter().copied());
        } else {
            module_clusters.push(Cluster {
                item_indices: cluster.item_indices.clone(),
                is_entry: false,
            });
        }
    }

    // Build final result: module clusters + entry.
    if !entry_indices.is_empty() {
        entry_indices.sort();
        module_clusters.push(Cluster {
            item_indices: entry_indices,
            is_entry: true,
        });
    }

    // If we ended up with only an entry (no module clusters), return
    // empty so the caller falls back to single-module output.
    if module_clusters.iter().all(|c| c.is_entry) {
        return vec![];
    }

    module_clusters
}

/// Which clusters run startup effects but are not reachable from the entry
/// along `cluster_graph`, whose edges are the clusters each one imports.
fn unreachable_effectful_clusters(
    body: &[ModuleItem],
    clusters: &[Cluster],
    cluster_graph: &[HashSet<usize>],
) -> Vec<bool> {
    let mut reachable = vec![false; clusters.len()];
    let mut queue: Vec<usize> = (0..clusters.len())
        .filter(|&index| clusters[index].is_entry)
        .collect();
    for &index in &queue {
        reachable[index] = true;
    }
    while let Some(index) = queue.pop() {
        for &target in &cluster_graph[index] {
            if !reachable[target] {
                reachable[target] = true;
                queue.push(target);
            }
        }
    }
    clusters
        .iter()
        .zip(reachable)
        .map(|(cluster, reachable)| {
            !reachable
                && cluster
                    .item_indices
                    .iter()
                    .any(|&item_index| item_executes_startup_effects(&body[item_index]))
        })
        .collect()
}

/// True when executing this item is observable: bare statements, and
/// declarations whose initializers run code.
fn item_executes_startup_effects(item: &ModuleItem) -> bool {
    use crate::analysis::purity::{is_pure_decl, is_pure_default_decl, is_pure_init};
    match item {
        ModuleItem::Stmt(Stmt::Decl(decl)) => !is_pure_decl(decl),
        ModuleItem::Stmt(_) => true,
        ModuleItem::ModuleDecl(decl) => match decl {
            ModuleDecl::Import(_) | ModuleDecl::ExportAll(_) | ModuleDecl::ExportNamed(_) => false,
            ModuleDecl::ExportDecl(export) => !is_pure_decl(&export.decl),
            ModuleDecl::ExportDefaultDecl(export) => !is_pure_default_decl(&export.decl),
            ModuleDecl::ExportDefaultExpr(export) => !is_pure_init(&export.expr),
            _ => true,
        },
    }
}

// ---------------------------------------------------------------------------
// Phase 5: Emit modules
// ---------------------------------------------------------------------------

struct ClusterSymbolLinks {
    imports_by_consumer: Vec<Vec<(usize, Vec<Atom>)>>,
    exports_by_producer: Vec<HashSet<Atom>>,
}

fn build_cluster_symbol_links(
    cluster_declared: &[HashSet<Atom>],
    cluster_referenced: &[HashSet<Atom>],
) -> ClusterSymbolLinks {
    let mut declaring_clusters: HashMap<Atom, Vec<usize>> = HashMap::default();
    for (cluster_index, declared_names) in cluster_declared.iter().enumerate() {
        for name in declared_names {
            declaring_clusters
                .entry(name.clone())
                .or_default()
                .push(cluster_index);
        }
    }

    let mut imports_by_consumer = (0..cluster_referenced.len())
        .map(|_| HashMap::<usize, Vec<Atom>>::default())
        .collect::<Vec<_>>();
    let mut exports_by_producer = vec![HashSet::default(); cluster_declared.len()];

    for (consumer_index, referenced_names) in cluster_referenced.iter().enumerate() {
        for name in referenced_names {
            #[cfg(test)]
            record_emit_relation_symbol_probe();
            let Some(producer_indices) = declaring_clusters.get(name) else {
                continue;
            };
            for &producer_index in producer_indices {
                if producer_index == consumer_index {
                    continue;
                }
                imports_by_consumer[consumer_index]
                    .entry(producer_index)
                    .or_default()
                    .push(name.clone());
                exports_by_producer[producer_index].insert(name.clone());
            }
        }
    }

    let imports_by_consumer = imports_by_consumer
        .into_iter()
        .map(|by_producer| {
            let mut links = by_producer.into_iter().collect::<Vec<_>>();
            for (_, names) in &mut links {
                names.sort();
            }
            links.sort_by_key(|(producer_index, _)| *producer_index);
            links
        })
        .collect();

    ClusterSymbolLinks {
        imports_by_consumer,
        exports_by_producer,
    }
}

/// The input span of each item. A rewrite that splits one statement into
/// several items leaves the whole statement's span on each of them; such an
/// item gets the span of the declarators or the expression it holds.
fn item_spans(body: &[ModuleItem]) -> Vec<Span> {
    let mut uses = HashMap::<Span, usize>::default();
    for item in body {
        *uses.entry(item.span()).or_default() += 1;
    }
    body.iter()
        .map(|item| {
            let span = item.span();
            if uses[&span] == 1 {
                return span;
            }
            let own = match item {
                ModuleItem::Stmt(Stmt::Decl(Decl::Var(var)))
                | ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                    decl: Decl::Var(var),
                    ..
                })) => var
                    .decls
                    .first()
                    .zip(var.decls.last())
                    .map(|(first, last)| first.span.to(last.span)),
                ModuleItem::Stmt(Stmt::Expr(statement)) => Some(statement.expr.span()),
                _ => None,
            };
            own.filter(|own| !own.is_dummy()).unwrap_or(span)
        })
        .collect()
}

/// How the modules of a partition are linked.
enum EmitMode<'a> {
    /// The clusters are source-order segments followed by the entry, which
    /// imports every one of them in that order.
    SourceOrder,
    /// Clusters import what they refer to, and the entry also imports the
    /// effectful clusters no import reaches.
    Inspect { context_by_item: &'a [usize] },
    /// Each cluster is an original file with a known output name. The entry
    /// loads every other module in body order.
    SourceFiles { filenames: Vec<String> },
}

fn emit_clusters(
    body: &[ModuleItem],
    items: &[TopLevelItem],
    clusters: Vec<Cluster>,
    mode: EmitMode<'_>,
    cm: Lrc<SourceMap>,
    positions: SourcePositions,
) -> Option<Vec<UnpackedModule>> {
    let (source_order, inspection_context_by_item, final_filenames) = match mode {
        EmitMode::SourceOrder => (true, None, None),
        EmitMode::Inspect { context_by_item } => (false, Some(context_by_item), None),
        EmitMode::SourceFiles { filenames } => (false, None, Some(filenames)),
    };
    let dynamic_require_helpers = collect_dynamic_require_helpers(body);
    let esbuild_to_esm_helpers = collect_esbuild_to_esm_helpers(body);
    let import_decls = collect_import_decls(body);
    let item_spans = item_spans(body);

    // A fine cluster may use coarse component evidence only when every item
    // in that emitted module belongs to one write component. The synthetic
    // entry often folds unrelated singleton components together; leaving its
    // context empty avoids turning that garbage-bag boundary into new glue.
    let cluster_contexts = inspection_context_by_item.map(|context_by_item| {
        clusters
            .iter()
            .map(|cluster| {
                let mut contexts = cluster
                    .item_indices
                    .iter()
                    .map(|&item| context_by_item[item]);
                let first = contexts.next()?;
                contexts.all(|context| context == first).then_some(first)
            })
            .collect::<Vec<_>>()
    });
    let mut context_cluster_counts = HashMap::default();
    if let Some(cluster_contexts) = &cluster_contexts {
        for context in cluster_contexts.iter().flatten() {
            *context_cluster_counts.entry(*context).or_insert(0usize) += 1;
        }
    }
    let mut context_spans = HashMap::<usize, Vec<Span>>::default();
    if let Some(context_by_item) = inspection_context_by_item {
        for (item, &context) in context_by_item.iter().enumerate() {
            if context_cluster_counts.get(&context).copied().unwrap_or(0) >= 2 {
                context_spans
                    .entry(context)
                    .or_default()
                    .push(item_spans[item]);
            }
        }
    }
    let context_ranges = context_spans
        .into_iter()
        .map(|(context, spans)| (context, spans_byte_ranges(&cm, spans.into_iter())))
        .collect::<HashMap<_, _>>();

    // Pre-compute: which names does each cluster declare?
    let cluster_declared: Vec<HashSet<Atom>> = clusters
        .iter()
        .map(|c| {
            c.item_indices
                .iter()
                .flat_map(|&i| items[i].declared_names.iter().cloned())
                .collect()
        })
        .collect();

    // Pre-compute: which names does each cluster reference?
    let cluster_referenced: Vec<HashSet<Atom>> = clusters
        .iter()
        .map(|c| {
            c.item_indices
                .iter()
                .flat_map(|&i| items[i].referenced_names.iter().cloned())
                .collect()
        })
        .collect();

    // Helper names are omitted from cross-cluster links only where the
    // corresponding emission rewrite actually removes that occurrence. A
    // blanket name-based skip loses surviving references such as
    // `export { __toESM as publicHelper }` and creates an undeclared export.
    let emitted_item_referenced: Vec<HashSet<Atom>> = body
        .iter()
        .zip(items)
        .map(|(source_item, item_info)| {
            let references_runtime_helper = item_info.referenced_names.iter().any(|name| {
                dynamic_require_helpers.contains(name) || esbuild_to_esm_helpers.contains(name)
            });
            if !references_runtime_helper {
                return item_info.referenced_names.clone();
            }
            let mut emitted_item = source_item.clone();
            let mut default_interop_bindings = HashSet::default();
            rewrite_emitted_runtime_helpers(
                &mut emitted_item,
                &item_info.declared_names,
                &dynamic_require_helpers,
                &esbuild_to_esm_helpers,
                &mut default_interop_bindings,
            );
            item_referenced_and_written_names(&emitted_item).0
        })
        .collect();
    let mut cluster_link_referenced: Vec<HashSet<Atom>> = clusters
        .iter()
        .map(|cluster| {
            cluster
                .item_indices
                .iter()
                .flat_map(|&item| emitted_item_referenced[item].iter().cloned())
                .collect()
        })
        .collect();

    // `export const x = …` of the input that sits in another segment exports
    // `x` from there. The entry stands for the input, so it exports `x` too.
    let mut reexported: Vec<Atom> = Vec::new();
    if source_order {
        for (cluster, referenced) in clusters.iter().zip(&mut cluster_link_referenced) {
            if cluster.is_entry {
                referenced.extend(reexported.iter().cloned());
                break;
            }
            for &item in &cluster.item_indices {
                if matches!(
                    body[item],
                    ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(_))
                ) {
                    reexported.extend(items[item].declared_names.iter().cloned());
                }
            }
        }
    }

    let mut symbol_links = build_cluster_symbol_links(&cluster_declared, &cluster_link_referenced);
    let link_export_names: Vec<LinkExportNames> = clusters
        .iter()
        .zip(&symbol_links.exports_by_producer)
        .map(|(cluster, linked)| plan_link_export_names(body, cluster, linked))
        .collect();

    // Inspect keeps a cluster that runs startup effects apart even when no
    // path of symbol links leads to it from the entry, as when a bare
    // statement reads the entry's bindings. The entry imports it for its
    // effects.
    let effect_imports: Vec<usize> = if inspection_context_by_item.is_some() {
        let link_graph: Vec<HashSet<usize>> = symbol_links
            .imports_by_consumer
            .iter()
            .map(|links| links.iter().map(|(producer, _)| *producer).collect())
            .collect();
        unreachable_effectful_clusters(body, &clusters, &link_graph)
            .into_iter()
            .enumerate()
            .filter_map(|(index, needs_import)| needs_import.then_some(index))
            .collect()
    } else {
        Vec::new()
    };

    // Assign final filenames first so synthesized imports point at the same
    // paths the caller will write. Chunk names are derived from minified
    // bindings, so collisions are common in scope-concatenated packages.
    let has_final_filenames = final_filenames.is_some();
    // With final filenames, every module writes its imports as the entry
    // would, like the imports it inherits from the unsplit module; the
    // caller moves them to each module's own directory.
    let import_base = has_final_filenames
        .then(|| clusters.iter().position(|cluster| cluster.is_entry))
        .flatten();
    let filenames: Vec<String> = final_filenames.unwrap_or_else(|| {
        let mut seen_filenames = HashSet::default();
        clusters
            .iter()
            .map(|c| {
                if c.is_entry {
                    dedup_cluster_filename("entry.js", &mut seen_filenames)
                } else {
                    let name = derive_chunk_name(items, c);
                    dedup_cluster_filename(&format!("{name}.js"), &mut seen_filenames)
                }
            })
            .collect()
    });

    let mut modules = Vec::new();

    for (ci, cluster) in clusters.iter().enumerate() {
        let mut module_items: Vec<ModuleItem> = Vec::new();

        // A source split's entry loads every other module in body order.
        if cluster.is_entry && has_final_filenames {
            let mut others: Vec<usize> = (0..clusters.len())
                .filter(|&other| other != ci && !clusters[other].item_indices.is_empty())
                .collect();
            others.sort_by_key(|&other| clusters[other].item_indices[0]);
            module_items.extend(others.into_iter().map(|other| {
                make_named_import_stmt_with_aliases(
                    &[],
                    &relative_import_specifier(&filenames[ci], &filenames[other]),
                )
            }));
        }

        if !cluster.is_entry {
            module_items.extend(imports_for_references(
                &cluster_referenced[ci],
                &import_decls,
            ));
        }

        // The input evaluated every module it requests before its own body, so
        // the entry requests them before the segments that hold that body.
        // Then it loads every segment in source order. A binding that only
        // segments use is imported there.
        let lists_segments = source_order && cluster.is_entry;
        if lists_segments {
            module_items.extend(module_request_imports(
                cluster.item_indices.iter().map(|&i| &body[i]),
                |local| {
                    cluster_referenced[ci].contains(local)
                        || !cluster_referenced.iter().any(|names| names.contains(local))
                },
            ));
            let linked = std::mem::take(&mut symbol_links.imports_by_consumer[ci]);
            let mut linked = linked.into_iter().peekable();
            symbol_links.imports_by_consumer[ci] = (0..ci)
                .map(|producer| {
                    linked
                        .next_if(|(index, _)| *index == producer)
                        .unwrap_or_else(|| (producer, Vec::new()))
                })
                .collect();
        }

        // Synthesize imports from the indexed cross-cluster symbol links.
        for (producer_index, needed) in &symbol_links.imports_by_consumer[ci] {
            debug_assert!(!source_order || *producer_index < ci);
            let aliases = &link_export_names[*producer_index].aliases;
            let names: Vec<(Atom, Atom)> = needed
                .iter()
                .map(|local| (aliases.get(local).unwrap_or(local).clone(), local.clone()))
                .collect();
            module_items.push(make_named_import_stmt_with_aliases(
                &names,
                &relative_import_specifier(
                    &filenames[import_base.unwrap_or(ci)],
                    &filenames[*producer_index],
                ),
            ));
        }

        if cluster.is_entry {
            module_items.extend(effect_imports.iter().map(|&target| {
                make_named_import_stmt_with_aliases(
                    &[],
                    &relative_import_specifier(&filenames[ci], &filenames[target]),
                )
            }));
        }

        // Collect which names this cluster should export. Names the cluster's
        // own export statements already cover, or would collide with, are
        // handled by the link export plan instead.
        let link_exports = &link_export_names[ci];
        let mut exported = std::mem::take(&mut symbol_links.exports_by_producer[ci]);
        exported.retain(|name| {
            !link_exports.existing.contains(name) && !link_exports.aliases.contains_key(name)
        });

        // Original body items, with exported declarations promoted to
        // `export function ...` / `export const ...` / `export class ...`.
        let mut leftover_exports: Vec<Atom> = Vec::new();
        let mut default_interop_bindings = HashSet::default();
        for &i in &cluster.item_indices {
            if lists_segments && matches!(body[i], ModuleItem::ModuleDecl(ModuleDecl::Import(_))) {
                continue;
            }
            let mut item = body[i].clone();
            rewrite_emitted_runtime_helpers(
                &mut item,
                &items[i].declared_names,
                &dynamic_require_helpers,
                &esbuild_to_esm_helpers,
                &mut default_interop_bindings,
            );
            if exported.is_empty() {
                module_items.push(item);
                continue;
            }
            match try_promote_export(&item, &exported) {
                ExportPromotion::Promoted(new_item, promoted_names) => {
                    module_items.push(new_item);
                    for name in &promoted_names {
                        exported.remove(name);
                    }
                }
                ExportPromotion::Split(split_items, names) => {
                    module_items.extend(split_items);
                    for name in &names {
                        exported.remove(name);
                    }
                }
                ExportPromotion::None => {
                    module_items.push(item);
                }
            }
        }
        // Any names that couldn't be promoted inline get a trailing export.
        leftover_exports.extend(exported.iter().cloned());
        if !leftover_exports.is_empty() {
            leftover_exports.sort();
            module_items.push(make_named_export_stmt(&leftover_exports));
        }
        if !link_exports.aliases.is_empty() {
            let mut aliased = link_exports
                .aliases
                .iter()
                .map(|(local, exported)| (local.clone(), exported.clone()))
                .collect::<Vec<_>>();
            aliased.sort();
            module_items.push(make_named_export_stmt_with_aliases(&aliased));
        }

        if lists_segments && !reexported.is_empty() {
            module_items.push(make_named_export_stmt(&reexported));
        }

        if !default_interop_bindings.is_empty() {
            for item in &mut module_items {
                item.visit_mut_with(&mut DefaultInteropMemberRewriter::new(
                    &default_interop_bindings,
                ));
            }
        }

        if cluster.is_entry {
            let statements = module_items
                .iter()
                .filter_map(|item| match item {
                    ModuleItem::Stmt(statement) => Some(statement.clone()),
                    ModuleItem::ModuleDecl(_) => None,
                })
                .collect::<Vec<_>>();
            if super::stmts_have_function_level_return(&statements) {
                let mut imports = Vec::new();
                for item in std::mem::take(&mut module_items) {
                    match item {
                        ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => {
                            imports.push(ModuleItem::ModuleDecl(ModuleDecl::Import(import)));
                        }
                        ModuleItem::Stmt(_) => {}
                        ModuleItem::ModuleDecl(_) => return None,
                    }
                }
                imports.push(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
                    span: DUMMY_SP,
                    expr: Box::new(super::arrow_iife_call(statements)),
                })));
                module_items = imports;
            }
        }

        if module_items.is_empty() {
            continue;
        }

        let id = if cluster.is_entry {
            "entry".to_string()
        } else if has_final_filenames {
            filenames[ci]
                .strip_suffix(".js")
                .unwrap_or(&filenames[ci])
                .to_string()
        } else {
            derive_chunk_name(items, cluster)
        };

        let code = emit_items(module_items, filenames[ci].clone(), cm.clone(), positions);
        modules.push(UnpackedModule {
            id,
            is_entry: cluster.is_entry,
            code: code.code,
            filename: filenames[ci].clone(),
            source_ranges: spans_byte_ranges(
                &cm,
                cluster.item_indices.iter().map(|&i| item_spans[i]),
            ),
            inspection_context_ranges: cluster_contexts
                .as_ref()
                .and_then(|contexts| contexts[ci])
                .and_then(|context| context_ranges.get(&context).cloned())
                .unwrap_or_default(),
            source_input: String::new(),
            generated_source_map: code.points,
            verbatim_source_offset: None,
            mapped_in_every_mode: false,
            to_esm_namespace_imports: false,
        });
    }

    Some(modules)
}

/// How a producer cluster exposes the locals other clusters import from it
/// when its own export statements already use some of those names.
#[derive(Default)]
struct LinkExportNames {
    /// Locals the cluster already exports under their own name.
    existing: HashSet<Atom>,
    /// Locals whose name another export of the cluster already uses (such as
    /// `export { qM as b }` beside a local `b`), mapped to an unused export
    /// name.
    aliases: HashMap<Atom, Atom>,
}

fn plan_link_export_names(
    body: &[ModuleItem],
    cluster: &Cluster,
    linked: &HashSet<Atom>,
) -> LinkExportNames {
    let mut plan = LinkExportNames::default();
    if linked.is_empty() {
        return plan;
    }
    // Exported name -> the local it exports, when it exports a local.
    let mut used: HashMap<Atom, Option<Atom>> = HashMap::default();
    for &i in &cluster.item_indices {
        collect_export_names(&body[i], &mut used);
    }
    let mut reserved: HashSet<Atom> = used.keys().chain(linked).cloned().collect();
    let mut locals = linked.iter().collect::<Vec<_>>();
    locals.sort();
    for local in locals {
        match used.get(local) {
            None => {}
            Some(Some(exported_local)) if exported_local == local => {
                plan.existing.insert(local.clone());
            }
            Some(_) => {
                let alias = (2..)
                    .map(|suffix| Atom::from(format!("{local}${suffix}")))
                    .find(|candidate| reserved.insert(candidate.clone()))
                    .expect("open-ended suffix search must find an unused export name");
                plan.aliases.insert(local.clone(), alias);
            }
        }
    }
    plan
}

fn collect_export_names(item: &ModuleItem, used: &mut HashMap<Atom, Option<Atom>>) {
    let ModuleItem::ModuleDecl(decl) = item else {
        return;
    };
    match decl {
        ModuleDecl::ExportDecl(_) => {
            for name in module_item_declared_names(item) {
                used.insert(name.clone(), Some(name));
            }
        }
        ModuleDecl::ExportDefaultDecl(_) | ModuleDecl::ExportDefaultExpr(_) => {
            used.insert("default".into(), None);
        }
        ModuleDecl::ExportNamed(export) => {
            for specifier in &export.specifiers {
                match specifier {
                    ExportSpecifier::Named(named) => {
                        let exported = named.exported.as_ref().unwrap_or(&named.orig);
                        let local = match (&export.src, &named.orig) {
                            (None, ModuleExportName::Ident(orig)) => Some(orig.sym.clone()),
                            _ => None,
                        };
                        used.insert(module_export_name_atom(exported), local);
                    }
                    ExportSpecifier::Namespace(namespace) => {
                        used.insert(module_export_name_atom(&namespace.name), None);
                    }
                    ExportSpecifier::Default(default) => {
                        used.insert(default.exported.sym.clone(), None);
                    }
                }
            }
        }
        _ => {}
    }
}

fn module_export_name_atom(name: &ModuleExportName) -> Atom {
    match name {
        ModuleExportName::Ident(ident) => ident.sym.clone(),
        ModuleExportName::Str(str_lit) => str_lit.value.as_str().unwrap_or("").into(),
    }
}

fn collect_import_decls(body: &[ModuleItem]) -> Vec<ImportDecl> {
    body.iter()
        .filter_map(|item| match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => Some(import.clone()),
            _ => None,
        })
        .collect()
}

fn imports_for_references(
    referenced_names: &HashSet<Atom>,
    import_decls: &[ImportDecl],
) -> Vec<ModuleItem> {
    import_decls
        .iter()
        .filter_map(|import| import_for_references(import, referenced_names))
        .map(|import| ModuleItem::ModuleDecl(ModuleDecl::Import(import)))
        .collect()
}

fn import_for_references(
    import: &ImportDecl,
    referenced_names: &HashSet<Atom>,
) -> Option<ImportDecl> {
    let specifiers: Vec<ImportSpecifier> = import
        .specifiers
        .iter()
        .filter(|specifier| {
            import_specifier_local(specifier).is_some_and(|local| referenced_names.contains(local))
        })
        .cloned()
        .collect();

    if specifiers.is_empty() {
        return None;
    }

    let mut import = import.clone();
    import.specifiers = specifiers;
    Some(import)
}

fn import_specifier_local(specifier: &ImportSpecifier) -> Option<&Atom> {
    match specifier {
        ImportSpecifier::Named(named) => Some(&named.local.sym),
        ImportSpecifier::Default(default) => Some(&default.local.sym),
        ImportSpecifier::Namespace(namespace) => Some(&namespace.local.sym),
    }
}

enum ExportPromotion {
    Promoted(ModuleItem, Vec<Atom>),
    Split(Vec<ModuleItem>, Vec<Atom>),
    None,
}

fn try_promote_export(item: &ModuleItem, exported: &HashSet<Atom>) -> ExportPromotion {
    if let Some((new_item, names)) = try_promote_fn_class_export(item, exported) {
        return ExportPromotion::Promoted(new_item, names);
    }
    match item {
        // `const x = ..., y = ...` — check if all or some declarators are exported.
        // A declarator is exported only when every name it binds is, so a
        // destructuring pattern never exports a name no cluster asked for.
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var_decl))) => {
            let declarator_names: Vec<Vec<Atom>> = var_decl
                .decls
                .iter()
                .map(|decl| {
                    let mut names = HashSet::default();
                    collect_pat_bindings(&decl.name, &mut names);
                    let mut names = names.into_iter().collect::<Vec<_>>();
                    names.sort();
                    names
                })
                .collect();
            let is_exported: Vec<bool> = declarator_names
                .iter()
                .map(|names| !names.is_empty() && names.iter().all(|name| exported.contains(name)))
                .collect();
            let export_names: Vec<Atom> = declarator_names
                .iter()
                .zip(&is_exported)
                .filter(|(_, exported)| **exported)
                .flat_map(|(names, _)| names.iter().cloned())
                .collect();
            if export_names.is_empty() {
                return ExportPromotion::None;
            }
            if is_exported.iter().all(|exported| *exported) {
                // All declarators exported → `export const x = ..., y = ...`
                let new_item = ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                    span: Default::default(),
                    decl: Decl::Var(var_decl.clone()),
                }));
                ExportPromotion::Promoted(new_item, export_names)
            } else {
                // Partial — split without reordering initializer evaluation.
                let mut items = Vec::new();
                for (decl, is_exported) in var_decl.decls.iter().zip(&is_exported) {
                    let mut split_decl = var_decl.clone();
                    split_decl.decls = vec![decl.clone()];
                    if *is_exported {
                        items.push(ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(ExportDecl {
                            span: Default::default(),
                            decl: Decl::Var(split_decl),
                        })));
                    } else {
                        items.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(split_decl))));
                    }
                }
                ExportPromotion::Split(items, export_names)
            }
        }
        _ => ExportPromotion::None,
    }
}

fn derive_chunk_name(items: &[TopLevelItem], cluster: &Cluster) -> String {
    // Use the first declared class name if there is one.
    for &i in &cluster.item_indices {
        if !items[i].declared_names.is_empty() {
            // Prefer classes — they're often the most meaningful name.
            let name = &items[i].declared_names[0];
            if name.len() > 1 {
                return format!("chunk_{name}");
            }
        }
    }
    // Fallback: first declared name.
    for &i in &cluster.item_indices {
        if !items[i].declared_names.is_empty() {
            return format!("chunk_{}", items[i].declared_names[0]);
        }
    }
    format!("chunk_{}", cluster.item_indices[0])
}

/// The specifier that imports `to` from `from`, both paths relative to one
/// output root. `to` may start with `..` segments that climb above it.
pub(crate) fn relative_import_specifier(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').collect())
        .unwrap_or_default();
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir
        .iter()
        .zip(&to_parts[..to_parts.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let ups = from_dir.len() - common;
    let mut specifier = if ups == 0 {
        "./".to_string()
    } else {
        "../".repeat(ups)
    };
    specifier.push_str(&to_parts[common..].join("/"));
    specifier
}

fn dedup_cluster_filename(filename: &str, seen: &mut HashSet<String>) -> String {
    dedup_filename(
        filename,
        seen,
        FilenameDedupStyle::PathAware {
            fallback_stem: "chunk",
        },
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "scope_hoist_tests.rs"]
mod tests;

// ---------------------------------------------------------------------------
// Partition by original source file
// ---------------------------------------------------------------------------

/// What an input source map says about a scope-hoisted module: the original
/// file each position of its text comes from, and the output filename of
/// each original file.
pub(crate) struct SourcePartition<'a> {
    /// The original file index for a byte offset into the module's text.
    pub(crate) source_at: &'a dyn Fn(u32) -> Option<u32>,
    /// The output filename (relative to the output root) for an original
    /// file index.
    pub(crate) filename: &'a dyn Fn(u32) -> String,
    /// The filename the entry keeps.
    pub(crate) entry_filename: &'a str,
    /// Filenames other modules already hold.
    pub(crate) taken: &'a HashSet<String>,
}

/// Split `module`, parsed into `cm`, into one module per original file named by `partition`.
///
/// Each top-level item goes to the file most of its identifiers map to; a
/// multi-declarator declaration is split per declarator first, since a
/// minifier joins declarations from different files. An item with no mapped
/// identifier stays with the item before it. The entry keeps the module
/// declarations, and the items of the file it is named after, and imports
/// every other module for its effects, in the order their first items ran.
///
/// Every module's relative specifiers are written from the entry's
/// directory, as the unsplit module wrote them; the caller rebases them.
///
/// The modules are linked by `import` with no cycle merging, so the output
/// is for reading: ES module evaluation order can differ from the order the
/// concatenation ran in.
pub(crate) fn split_module_by_source(
    module: &Module,
    cm: Lrc<SourceMap>,
    partition: &SourcePartition<'_>,
    positions: SourcePositions,
) -> Option<UnpackResult> {
    if has_nested_strict_only_syntax(module) {
        return None;
    }
    let body = split_scope_body(module)?;
    let body = split_declarators(&body);
    let labels: Vec<Option<u32>> = body
        .iter()
        .map(|item| majority_source(item, &cm, partition.source_at))
        .collect();
    let items = collect_top_level_items(&body);
    let (mut clusters, cluster_sources) = source_clusters(&body, &items, &labels)?;

    // The module is often named after the file at the concatenation's root:
    // that file's items stay in the entry instead of a renamed sibling.
    let stem = |filename: &str| -> String {
        filename
            .rsplit_once('.')
            .filter(|(_, extension)| !extension.contains('/'))
            .map_or(filename, |(stem, _)| stem)
            .to_string()
    };
    let entry_stem = stem(partition.entry_filename);
    let entry_index = clusters.iter().position(|cluster| cluster.is_entry)?;
    let mut named = Vec::with_capacity(clusters.len());
    let mut kept = Vec::with_capacity(clusters.len());
    for (index, (cluster, source)) in clusters.drain(..).zip(cluster_sources).enumerate() {
        let filename = source.map(|source| (partition.filename)(source));
        if index != entry_index && filename.as_deref().map(stem) == Some(entry_stem.clone()) {
            named.push((index, None, cluster, true));
        } else {
            named.push((index, filename, cluster, false));
        }
    }
    let mut root_items = Vec::new();
    for (_, _, cluster, into_entry) in &mut named {
        if *into_entry {
            root_items.append(&mut cluster.item_indices);
        }
    }
    let mut seen = partition.taken.clone();
    seen.insert(partition.entry_filename.to_string());
    let mut filenames = Vec::with_capacity(named.len());
    for (index, filename, mut cluster, into_entry) in named {
        if into_entry {
            continue;
        }
        if index == entry_index {
            cluster.item_indices.append(&mut root_items);
            cluster.item_indices.sort_unstable();
            filenames.push(partition.entry_filename.to_string());
        } else {
            let filename = filename.unwrap_or_else(|| "module.js".to_string());
            filenames.push(dedup_cluster_filename(&filename, &mut seen));
        }
        kept.push(cluster);
    }
    let clusters = kept;
    if clusters.len() < 2 {
        return None;
    }
    let modules = emit_clusters(
        &body,
        &items,
        clusters,
        EmitMode::SourceFiles { filenames },
        cm,
        positions,
    )?;
    (modules.len() >= 2)
        .then(|| UnpackResult::without_cycle_warnings(modules, BundleFormat::ScopeHoisted))
}

/// The original file most identifiers of `item` map to; ties go to the
/// lower index.
fn majority_source(
    item: &ModuleItem,
    cm: &SourceMap,
    source_at: &dyn Fn(u32) -> Option<u32>,
) -> Option<u32> {
    struct Votes<'a> {
        cm: &'a SourceMap,
        source_at: &'a dyn Fn(u32) -> Option<u32>,
        counts: HashMap<u32, usize>,
    }
    impl Visit for Votes<'_> {
        fn visit_ident(&mut self, ident: &Ident) {
            if ident.span.is_dummy() {
                return;
            }
            let offset = self.cm.lookup_byte_offset(ident.span.lo).pos.0;
            if let Some(source) = (self.source_at)(offset) {
                *self.counts.entry(source).or_default() += 1;
            }
        }
    }
    let mut votes = Votes {
        cm,
        source_at,
        counts: HashMap::default(),
    };
    item.visit_with(&mut votes);
    votes
        .counts
        .into_iter()
        .max_by_key(|&(source, count)| (count, Reverse(source)))
        .map(|(source, _)| source)
}

/// Group items by original file. Returns the clusters in body order, the
/// entry included, and each cluster's original file (`None` for the entry).
/// `None` when fewer than two original files hold items.
fn source_clusters(
    body: &[ModuleItem],
    items: &[TopLevelItem],
    labels: &[Option<u32>],
) -> Option<(Vec<Cluster>, Vec<Option<u32>>)> {
    // Module declarations and the ES module marker belong to the
    // entry; every other item takes its own file, or the file of the item
    // before it.
    let entry_bound =
        |item: &ModuleItem| matches!(item, ModuleItem::ModuleDecl(_)) || is_esmodule_marker(item);
    let mut assigned: Vec<Option<u32>> = Vec::with_capacity(body.len());
    let mut previous = None;
    for (item, label) in body.iter().zip(labels) {
        if entry_bound(item) {
            assigned.push(None);
            continue;
        }
        if label.is_some() {
            previous = *label;
        }
        assigned.push(previous);
    }
    // Items before the first mapped one join it.
    let first = assigned.iter().flatten().next().copied();
    for (index, item) in body.iter().enumerate() {
        if assigned[index].is_none() && !entry_bound(item) {
            assigned[index] = first;
        }
    }
    // A name declared more than once stays in one module: the file of its
    // first declaration.
    let mut owner: HashMap<&Atom, Option<u32>> = HashMap::default();
    for (index, item) in items.iter().enumerate() {
        if assigned[index].is_none() {
            continue;
        }
        let mut moved_to = None;
        for name in &item.declared_names {
            match owner.get(name) {
                Some(&earlier) if earlier != assigned[index] => moved_to = Some(earlier),
                Some(_) => {}
                None => {
                    owner.insert(name, assigned[index]);
                }
            }
        }
        if let Some(earlier) = moved_to {
            assigned[index] = earlier;
        }
    }

    // The entry comes first, so it exists even when it holds no item.
    let mut order: Vec<Option<u32>> = vec![None];
    let mut members: HashMap<Option<u32>, Vec<usize>> = HashMap::default();
    members.insert(None, Vec::new());
    for (index, source) in assigned.iter().enumerate() {
        let key = *source;
        let group = members.entry(key).or_insert_with(|| {
            order.push(key);
            Vec::new()
        });
        group.push(index);
    }
    if order.iter().filter(|source| source.is_some()).count() < 2 {
        return None;
    }
    let mut clusters = Vec::with_capacity(order.len());
    let mut sources = Vec::with_capacity(order.len());
    for key in order {
        clusters.push(Cluster {
            item_indices: members.remove(&key).unwrap_or_default(),
            is_entry: key.is_none(),
        });
        sources.push(key);
    }
    Some((clusters, sources))
}

/// Each multi-declarator `var`/`let`/`const` statement becomes one statement
/// per declarator, carrying that declarator's span.
fn split_declarators(body: &[ModuleItem]) -> Vec<ModuleItem> {
    let mut out = Vec::with_capacity(body.len());
    for item in body {
        match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) if var.decls.len() > 1 => {
                for declarator in &var.decls {
                    out.push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                        span: declarator.span,
                        ctxt: var.ctxt,
                        kind: var.kind,
                        declare: var.declare,
                        decls: vec![declarator.clone()],
                    })))));
                }
            }
            _ => out.push(item.clone()),
        }
    }
    out
}

/// Whether `item` only marks `exports` as an ES module, by shape: webpack's
/// `require.r(exports);`, or the `Object.defineProperty(exports,
/// "__esModule", { value: true });` it is lowered to.
pub(crate) fn is_esmodule_marker(item: &ModuleItem) -> bool {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return false;
    };
    let Expr::Call(call) = &*statement.expr else {
        return false;
    };
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Member(member) = &**callee else {
        return false;
    };
    let Expr::Ident(object) = &*member.obj else {
        return false;
    };
    let Some(prop) = member.prop.as_ident() else {
        return false;
    };
    let is_exports = |arg: &ExprOrSpread| {
        arg.spread.is_none()
            && matches!(&*arg.expr, Expr::Ident(exports) if exports.sym == "exports")
    };
    match (object.sym.as_ref(), prop.sym.as_ref(), call.args.as_slice()) {
        ("require", "r", [target]) => is_exports(target),
        ("Object", "defineProperty", [target, key, descriptor]) => {
            is_exports(target)
                && key.spread.is_none()
                && matches!(&*key.expr, Expr::Lit(Lit::Str(key)) if key.value == *"__esModule")
                && descriptor.spread.is_none()
                && matches!(&*descriptor.expr, Expr::Object(object)
                    if matches!(object.props.as_slice(), [PropOrSpread::Prop(prop)]
                        if matches!(&**prop, Prop::KeyValue(kv)
                            if matches!(&kv.key, PropName::Ident(key) if key.sym == "value")
                                && matches!(&*kv.value, Expr::Lit(Lit::Bool(Bool { value: true, .. }))))))
        }
        _ => false,
    }
}
