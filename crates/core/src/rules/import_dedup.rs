use crate::collections::{HashMap, HashSet};

use swc_core::atoms::{Atom, Wtf8Atom};
use swc_core::common::SyntaxContext;
use swc_core::ecma::ast::{
    Ident, ImportDecl, ImportPhase, ImportSpecifier, Module, ModuleDecl, ModuleExportName,
    ModuleItem,
};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

use super::eval_utils::DirectEvalAnalyzer;
use super::rename_utils::{rename_bindings_in_module, BindingId, BindingRename, RenameShadowIndex};

/// Deduplicates and merges ESM imports.
///
/// 1. **Dedup**: when the same specifier is imported multiple times from the same
///    module request (common in scope-hoisted bundles), keeps the first binding as
///    canonical, rewrites all uses of duplicates, and removes redundant specifiers.
///
/// 2. **Merge**: consolidates separate import statements with the same module request
///    into a single statement (e.g. three `import ... from "path"` → one).
pub struct ImportDedup;

impl VisitMut for ImportDedup {
    fn visit_mut_module(&mut self, module: &mut Module) {
        dedup_imports(module);
        merge_imports(module);
    }
}

/// Identifies the "imported-from-module" name of a specifier.
/// - `import { foo }` → `Named("foo")`  (shorthand: imported == local)
/// - `import { foo as bar }` → `Named("foo")`
/// - `import defaultExport from "m"` → `Default`
/// - `import * as ns from "m"` → `Namespace`
/// - `import { "string-key" as bar }` → `None` (unsupported, skipped)
#[derive(PartialEq, Eq, Hash, Clone)]
enum ImportKey {
    Named(Atom),
    Default,
    Namespace,
}

#[derive(PartialEq, Eq, Hash, Clone)]
struct ImportRequestKey {
    src: Wtf8Atom,
    with: Option<Vec<(Atom, Wtf8Atom)>>,
    phase: ImportPhase,
}

fn import_request_key(import: &ImportDecl) -> Option<ImportRequestKey> {
    let with = match &import.with {
        Some(attributes) => {
            let attributes = attributes.as_import_with()?;
            let mut seen_keys = HashSet::default();
            let mut normalized = Vec::with_capacity(attributes.values.len());
            for item in attributes.values {
                if !seen_keys.insert(item.key.sym.clone()) {
                    return None;
                }
                normalized.push((item.key.sym, item.value.value));
            }
            // Attribute order is not part of the request identity:
            // `with { a, b }` and `with { b, a }` name the same module.
            normalized.sort_by(|(left, _), (right, _)| left.cmp(right));
            Some(normalized)
        }
        None => None,
    };

    Some(ImportRequestKey {
        src: import.src.value.clone(),
        with,
        phase: import.phase,
    })
}

fn spec_key_and_local(spec: &ImportSpecifier) -> Option<(ImportKey, Atom, SyntaxContext)> {
    match spec {
        ImportSpecifier::Named(named) => {
            let imported_sym = match &named.imported {
                Some(ModuleExportName::Ident(i)) => i.sym.clone(),
                Some(ModuleExportName::Str(_)) => return None, // string re-exports – skip
                None => named.local.sym.clone(), // shorthand: imported name == local name
            };
            Some((
                ImportKey::Named(imported_sym),
                named.local.sym.clone(),
                named.local.ctxt,
            ))
        }
        ImportSpecifier::Default(d) => {
            Some((ImportKey::Default, d.local.sym.clone(), d.local.ctxt))
        }
        ImportSpecifier::Namespace(n) => {
            Some((ImportKey::Namespace, n.local.sym.clone(), n.local.ctxt))
        }
    }
}

fn dedup_imports(module: &mut Module) {
    let candidate_bindings: HashSet<BindingId> = module
        .body
        .iter()
        .filter_map(|item| {
            let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
                return None;
            };
            Some(import.specifiers.iter().filter_map(|specifier| {
                spec_key_and_local(specifier).map(|(_, sym, ctxt)| (sym, ctxt))
            }))
        })
        .flatten()
        .collect();
    let shadow_index = RenameShadowIndex::for_bindings(module, &candidate_bindings);
    let mut direct_eval: Option<DirectEvalAnalyzer> = None;

    // (module request, ImportKey) → canonical local (sym, ctxt)
    let mut canonical: HashMap<(ImportRequestKey, ImportKey), (Atom, SyntaxContext)> =
        HashMap::default();
    let mut renames: Vec<BindingRename> = Vec::new();
    // Uses of a duplicate, as they read once renamed → the canonical context.
    let mut contexts: HashMap<BindingId, SyntaxContext> = HashMap::default();
    // Set of (module item index, specifier index) for duplicate specifiers.
    let mut to_remove: HashSet<(usize, usize)> = HashSet::default();

    for (item_index, item) in module.body.iter().enumerate() {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        let Some(request) = import_request_key(import) else {
            continue;
        };

        for (specifier_index, spec) in import.specifiers.iter().enumerate() {
            let Some((key, local_sym, local_ctxt)) = spec_key_and_local(spec) else {
                continue;
            };

            let map_key = (request.clone(), key);
            if let Some(entry) = canonical.get(&map_key) {
                let local_id = (local_sym.clone(), local_ctxt);
                if *entry != local_id && shadow_index.rename_causes_shadowing(&local_id, &entry.0) {
                    // Both imports are semantically equivalent, but their
                    // local names are not interchangeable at every use site.
                    // Keep this alias when the canonical name would resolve
                    // to a nested local after printing.
                    continue;
                }
                if entry.0 != local_id.0
                    && direct_eval
                        .get_or_insert_with(|| DirectEvalAnalyzer::of(module))
                        .may_observe(&local_id.0)
                {
                    // A direct eval may read this alias by name.
                    continue;
                }
                // This specifier is a duplicate. Remove the occurrence even
                // when it has the same binding id as the canonical specifier;
                // resolver can assign identical top-level contexts to exact
                // duplicate imports.
                to_remove.insert((item_index, specifier_index));
                if *entry != local_id {
                    contexts.insert((entry.0.clone(), local_ctxt), entry.1);
                    renames.push(BindingRename {
                        old: local_id,
                        new: entry.0.clone(),
                    });
                }
            } else {
                canonical.insert(map_key, (local_sym, local_ctxt));
            }
        }
    }

    if to_remove.is_empty() {
        return;
    }

    // Remove duplicate specifiers first (before renaming, while indexes still match).
    // An import this empties goes with them: the canonical import still loads its
    // module. An import without specifiers (`import "./setup.js"`) stays, since
    // it may be the only one that loads its module.
    let mut item_index = 0;
    module.body.retain_mut(|item| {
        let index = item_index;
        item_index += 1;
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            return true;
        };
        if import.specifiers.is_empty() {
            return true;
        }
        let mut specifier_index = 0;
        import.specifiers.retain(|_| {
            let keep = !to_remove.contains(&(index, specifier_index));
            specifier_index += 1;
            keep
        });
        !import.specifiers.is_empty()
    });

    if !renames.is_empty() {
        // Rewrite all uses of duplicate bindings to the canonical binding: its
        // name, then its context, so that a later rename of the import by
        // binding id reaches them too.
        rename_bindings_in_module(module, &renames);
        module.visit_mut_with(&mut CanonicalContexts { contexts });
    }
}

struct CanonicalContexts {
    contexts: HashMap<BindingId, SyntaxContext>,
}

impl VisitMut for CanonicalContexts {
    fn visit_mut_ident(&mut self, ident: &mut Ident) {
        if let Some(ctxt) = self.contexts.get(&(ident.sym.clone(), ident.ctxt)) {
            ident.ctxt = *ctxt;
        }
    }
}

/// Merges separate import statements with the same module request into one statement.
///
/// ```js
/// import { join } from "path";
/// import { resolve } from "path";
/// // → import { join, resolve } from "path";
/// ```
///
/// Namespace imports (`import * as ns`) are kept as separate statements since they
/// cannot be combined with named/default specifiers.
fn merge_imports(module: &mut Module) {
    let mut first_import: HashMap<ImportRequestKey, usize> = HashMap::default();
    let mut merged_indices: HashSet<usize> = HashSet::default();

    let import_indices: Vec<usize> = module
        .body
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            matches!(item, ModuleItem::ModuleDecl(ModuleDecl::Import(_))).then_some(i)
        })
        .collect();

    for &idx in &import_indices {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &module.body[idx] else {
            continue;
        };

        let has_namespace = import
            .specifiers
            .iter()
            .any(|s| matches!(s, ImportSpecifier::Namespace(_)));
        if has_namespace || import.type_only {
            continue;
        }

        let Some(request) = import_request_key(import) else {
            continue;
        };

        let has_default = import
            .specifiers
            .iter()
            .any(|s| matches!(s, ImportSpecifier::Default(_)));

        if let Some(&first_idx) = first_import.get(&request) {
            let first_has_default = {
                let ModuleItem::ModuleDecl(ModuleDecl::Import(first)) = &module.body[first_idx]
                else {
                    continue;
                };
                first
                    .specifiers
                    .iter()
                    .any(|s| matches!(s, ImportSpecifier::Default(_)))
            };

            // Can't merge two default specifiers into one import statement.
            if has_default && first_has_default {
                continue;
            }

            let specs: Vec<ImportSpecifier> = {
                let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = &module.body[idx] else {
                    continue;
                };
                import.specifiers.clone()
            };

            let ModuleItem::ModuleDecl(ModuleDecl::Import(first)) = &mut module.body[first_idx]
            else {
                continue;
            };
            first.specifiers.extend(specs);
            merged_indices.insert(idx);
        } else {
            first_import.insert(request, idx);
        }
    }

    if merged_indices.is_empty() {
        return;
    }

    let mut i = 0;
    module.body.retain(|_| {
        let keep = !merged_indices.contains(&i);
        i += 1;
        keep
    });
}
