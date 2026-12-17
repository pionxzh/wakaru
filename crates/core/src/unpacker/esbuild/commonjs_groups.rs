//! Standalone factory groups whose output file name says CommonJS.
//!
//! A non-minified esbuild bundle keys each `__commonJS` factory by its
//! source path (producer esbuild@0.25 `--bundle`), and a factory that keeps
//! its cached callable becomes a standalone group under that name: a
//! `dep.cjs` factory called in a function of an ES module comes out as
//! `dep.cjs`. Node loads a `.cjs`/`.cts` file as CommonJS whatever it
//! contains, so the group cannot export its callable with `export function`.
//!
//! [`plan_commonjs_groups`] picks the groups that can be written as CommonJS
//! instead. Such a file first publishes each callable on `exports`, then
//! requires the callables it calls from other such files, then declares the
//! callables. A callable is a function declaration, so it is defined before
//! the file runs any statement, and publishing it before the first `require`
//! means a cycle of these files meets every callable already set on the
//! partial exports. Node's ES module loader names a CommonJS module's
//! `exports.name = …` assignments as its exports, so an ES module importer
//! keeps its named import.
//!
//! The form holds only callables: a group qualifies when every factory is a
//! CommonJS factory (an `__esm` initializer is ES module code), the group
//! owns no support declaration, state, or relocated writer, no redirect
//! names it, its factories write no top-level binding, and every top-level
//! binding they read from another file is the callable of another group
//! that qualifies. Any other group named so is demoted into the entry,
//! where its factory keeps its cached callable as before
//! ([`super::ownership::plan_demotion`]).

use crate::collections::{HashMap, HashSet};
use crate::output_validate::filename_keeps_commonjs;
use crate::unpacker::BindingId;

use super::ownership::{FactoryOwnership, PendingFactory, TopLevelIndex};

/// The standalone groups written as CommonJS.
#[derive(Default)]
pub(super) struct CommonJsGroups {
    /// Each qualifying group's callables, by binding, with the group file.
    pub(super) callables: HashMap<BindingId, String>,
    /// The qualifying group files.
    pub(super) filenames: HashSet<String>,
    /// The bundle's top level runs strict: every file starts with `"use
    /// strict"`, as the ES module it replaces was strict.
    pub(super) strict: bool,
}

impl CommonJsGroups {
    pub(super) fn contains(&self, filename: &str) -> bool {
        self.filenames.contains(filename)
    }
}

/// The groups named `.cjs`/`.cts` split into those written as CommonJS and
/// those that do not qualify (module doc).
pub(super) fn plan_commonjs_groups(
    standalone_factories: &[PendingFactory],
    index: &TopLevelIndex,
    ownership: &FactoryOwnership,
    strict: bool,
) -> (CommonJsGroups, HashSet<String>) {
    let mut groups: HashMap<&str, Vec<&PendingFactory>> = HashMap::default();
    for factory in standalone_factories {
        if filename_keeps_commonjs(&factory.filename) {
            groups.entry(&factory.filename).or_default().push(factory);
        }
    }
    if groups.is_empty() {
        return (CommonJsGroups::default(), HashSet::default());
    }
    let redirected: HashSet<&str> = ownership.redirects.values().map(String::as_str).collect();
    let mut qualifying: HashSet<&str> = groups
        .iter()
        .filter(|(filename, factories)| {
            factories
                .iter()
                .all(|factory| factory.cjs_params.is_some() && factory.write_bindings.is_empty())
                && ownership
                    .factory_owned_bindings
                    .get(**filename)
                    .is_none_or(HashSet::is_empty)
                && ownership
                    .relocated_writers
                    .get(**filename)
                    .is_none_or(Vec::is_empty)
                && !redirected.contains(**filename)
        })
        .map(|(filename, _)| *filename)
        .collect();
    let callable_file: HashMap<&BindingId, &str> = groups
        .iter()
        .flat_map(|(filename, factories)| {
            factories
                .iter()
                .map(move |factory| (&factory.binding, *filename))
        })
        .collect();
    // The greatest set whose every group reads only callables of the set.
    loop {
        let dropped: Vec<&str> = qualifying
            .iter()
            .filter(|filename| {
                groups[**filename]
                    .iter()
                    .flat_map(|factory| &factory.referenced_bindings)
                    .any(|binding| {
                        if index.external_imports.contains_key(binding) {
                            return true;
                        }
                        match ownership.binding_to_filename.get(binding) {
                            Some(owner) if owner != *filename => {
                                !callable_file.get(binding).is_some_and(|callable_owner| {
                                    callable_owner == owner && qualifying.contains(callable_owner)
                                })
                            }
                            _ => false,
                        }
                    })
            })
            .copied()
            .collect();
        if dropped.is_empty() {
            break;
        }
        for filename in dropped {
            qualifying.remove(filename);
        }
    }
    let others = groups
        .keys()
        .filter(|filename| !qualifying.contains(**filename))
        .map(|filename| filename.to_string())
        .collect();
    let callables = callable_file
        .into_iter()
        .filter(|(_, filename)| qualifying.contains(filename))
        .map(|(binding, filename)| (binding.clone(), filename.to_string()))
        .collect();
    (
        CommonJsGroups {
            callables,
            filenames: qualifying.into_iter().map(str::to_string).collect(),
            strict,
        },
        others,
    )
}
