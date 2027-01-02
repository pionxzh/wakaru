//! Rewrite rules and pipeline integration tests.

mod arg_rest_rule;
mod arrow_function_rule;
mod arrow_return_rule;
mod class_expression_to_declaration_rule;
mod common;
mod dead_decls_rule;
mod dead_imports_rule;
mod decompile_options_rule;
mod delta_dce_rule;
mod exponent_rule;
mod extract_inlined_function_rule;
mod facts_rule;
mod flip_comparisons_rule;
mod import_dedup_rule;
mod import_source_rename_rule;
mod jsx_text_cleanup_rule;
mod merge_declaration_init_rule;
mod namespace_decomposition_rule;
mod noop_pipeline;
mod obj_shorthand_rule;
mod object_assign_spread_rule;
mod output_validate_check;
mod packer;
mod pipeline_helpers_rule;
mod pipeline_properties;
mod pipeline_ts_async_helpers_rule;
mod relative_namespace_import_rule;
mod remove_void_rule;
mod simplify_sequence_rule;
mod smart_inline_rule;
mod smart_rename_rule;
mod sourcemap_rename;
mod un_argument_spread_rule;
mod un_array_concat_spread_rule;
mod un_assert_this_initialized_rule;
mod un_assignment_merging_rule;
mod un_async_await_rule;
mod un_bracket_notation_rule;
mod un_builtin_aliases_rule;
mod un_builtin_prototype_rule;
mod un_class_call_check_rule;
mod un_class_fields_rule;
mod un_computed_properties_rule;
mod un_conditionals_rule;
mod un_curly_braces_rule;
mod un_define_property_rule;
mod un_destructuring_rule;
mod un_double_negation_rule;
mod un_enum_rule;
mod un_es6_class_rule;
mod un_esbuild_cjs_wrapper_rule;
mod un_esbuild_keep_names_rule;
mod un_esm_rule;
mod un_esmodule_flag_rule;
mod un_export_rename_alias_rule;
mod un_export_rename_rule;
mod un_for_await_rule;
mod un_for_of_rule;
mod un_iife_rule;
mod un_import_rename_rule;
mod un_indirect_call_rule;
mod un_infinity_rule;
mod un_inline_interop_rule;
mod un_interop_require_default_rule;
mod un_interop_require_wildcard_rule;
mod un_jsx_rule;
mod un_namespace_rule;
mod un_nullish_coalescing_rule;
mod un_numeric_literal_rule;
mod un_object_rest_rule;
mod un_object_spread_rule;
mod un_optional_chaining_rule;
mod un_parameters_rule;
mod un_possible_constructor_return_rule;
mod un_prototype_class_rule;
mod un_regenerator_rule;
mod un_rest_array_copy_rule;
mod un_return_rule;
mod un_sliced_to_array_rule;
mod un_spread_array_literal_rule;
mod un_string_escape_rule;
mod un_template_literal_rule;
mod un_to_array_rule;
mod un_to_consumable_array_rule;
mod un_type_constructor_rule;
mod un_typeof_polyfill_rule;
mod un_typeof_rule;
mod un_typeof_strict_rule;
mod un_undefined_init_rule;
mod un_variable_merging_rule;
mod un_webpack_define_getters_rule;
mod un_webpack_interop_rule;
mod un_webpack_object_getters_rule;
mod un_while_loop_rule;
mod unminify_booleans_rule;
mod var_decl_to_let_const_rule;

// Cargo only builds the explicit test targets. A new file without a module
// declaration would otherwise disappear from both cargo test and nextest.
#[test]
fn every_integration_test_has_one_suite() {
    let suites = [include_str!("rules.rs"), include_str!("unpack.rs")];
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for entry in std::fs::read_dir(tests).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let name = path.file_stem().unwrap().to_str().unwrap();
        if matches!(name, "rules" | "unpack") {
            continue;
        }
        let declaration = format!("mod {name};");
        let count = suites
            .iter()
            .flat_map(|suite| suite.lines())
            .filter(|line| *line == declaration)
            .count();
        assert_eq!(
            count, 1,
            "declare `{declaration}` once in rules.rs or unpack.rs"
        );
    }
}
