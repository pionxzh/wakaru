use super::*;

fn split(source: &str) -> Option<Vec<(String, String, bool)>> {
    let result = split_scope_hoisted(source)?;
    Some(
        result
            .modules
            .into_iter()
            .map(|m| (m.filename, m.code, m.is_entry))
            .collect(),
    )
}

fn unwraps_first_iife(source: &str) -> bool {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let module = super::super::parse_es_module(source, "bundle.js", cm)
            .expect("the IIFE fixture should parse");
        unwrap_iife(&module).is_some()
    })
}

fn count_modules(source: &str) -> usize {
    split(source).map(|m| m.len()).unwrap_or(0)
}

fn two_group_fixture(b1: &str) -> String {
    [
        r#"
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }
            "#,
        b1,
        r#"
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }

            const k = a5() + b5();
            console.log(k);
            "#,
    ]
    .join("\n")
}

fn pathological_entry_fixture(region_count: usize) -> String {
    let mut input = String::from("import { external } from \"./dep.js\";\n");
    for region in 0..region_count {
        input.push_str(&format!(
            r#"
                class Type{region} {{}}
                const left{region} = {region};
                function readLeft{region}() {{ return left{region} + external; }}
                const right{region} = {region};
                function readRight{region}() {{ return right{region}; }}
                function make{region}() {{ return new Type{region}(); }}
                const value{region} = make{region}();
            "#
        ));
    }
    input.push_str("export { ");
    for region in 0..region_count {
        input.push_str(&format!("value{region}, "));
    }
    input.push_str("};");
    input
}

fn cross_write_component_fixture(owner_count: usize) -> String {
    let mut input = String::new();
    for owner in 0..owner_count {
        input.push_str(&format!(
            "var state{owner} = 0;\nfunction read{owner}() {{ return state{owner}; }}\n"
        ));
    }
    input.push_str(
        r#"
            function spacer0() { return 0; }
            function spacer1() { return spacer0() + 1; }
            function spacer2() { return spacer1() + 1; }
            function spacer3() { return spacer2() + 1; }
            function mutateAll() {
        "#,
    );
    for owner in 0..owner_count {
        input.push_str(&format!("state{owner}++;\n"));
    }
    input.push_str(
        r#"
                return spacer3();
            }
            function runMutation() { return mutateAll(); }
            console.log(runMutation());
        "#,
    );
    input
}

fn cross_write_hub_with_local_writers_fixture(owner_count: usize) -> String {
    let mut input = String::new();
    for owner in 0..owner_count {
        input.push_str(&format!(
            "var state{owner} = 0;\nfunction read{owner}() {{ return state{owner}; }}\n"
        ));
    }
    input.push_str(
        r#"
            function spacer0() { return 0; }
            function spacer1() { return spacer0() + 1; }
            function spacer2() { return spacer1() + 1; }
            function spacer3() { return spacer2() + 1; }
        "#,
    );
    input.push_str("function mutateLocal0() { state0++; }\n");
    for separator in 0..4 {
        input.push_str(&format!(
            "function localSeparator{separator}() {{ return {separator}; }}\n"
        ));
    }
    input.push_str("function mutateAll() {\n");
    for owner in 0..owner_count {
        input.push_str(&format!("state{owner}++;\n"));
    }
    input.push_str(
        r#"
                return spacer3();
            }
            console.log(mutateAll());
        "#,
    );
    input
}

fn cross_write_hub_with_singleton_leaves_fixture(owner_count: usize) -> String {
    let mut input = String::new();
    for owner in 0..owner_count {
        input.push_str(&format!("var state{owner} = 0;\n"));
    }
    for owner in 0..owner_count {
        input.push_str(&format!(
            "function mutateLocal{owner}() {{ state{owner}++; }}\n"
        ));
    }
    input.push_str("function mutateAll() {\n");
    for owner in 0..owner_count {
        input.push_str(&format!("state{owner}++;\n"));
    }
    input.push_str(
        r#"
            }
            function separateA() { return 1; }
            function separateB() { return separateA() + 1; }
            console.log(mutateAll(), separateB());
        "#,
    );
    input
}

fn cross_write_hub_with_module_leaves_fixture(owner_count: usize) -> String {
    let mut input = String::new();
    for owner in 0..owner_count {
        input.push_str(&format!(
            "var state{owner} = 0;\nfunction read{owner}() {{ return state{owner}; }}\n"
        ));
    }
    for owner in 0..owner_count {
        input.push_str(&format!(
            "function mutateLocal{owner}() {{ state{owner}++; }}\nfunction runLocal{owner}() {{ mutateLocal{owner}(); }}\n"
        ));
    }
    input.push_str("function mutateAll() {\n");
    for owner in 0..owner_count {
        input.push_str(&format!("state{owner}++;\n"));
    }
    input.push_str(
        r#"
            }
            console.log(mutateAll());
        "#,
    );
    input
}

fn assert_splits(source: &str, reason: &str) {
    let n = count_modules(source);
    assert!(n >= 2, "{reason}, got {n} modules");
}

fn assert_does_not_split(source: &str, reason: &str) {
    let n = count_modules(source);
    assert!(n < 2, "{reason}, got {n} modules");
}

#[test]
fn too_few_declarations_returns_none() {
    let input = r#"
            function a() { return 1; }
            function b() { return a(); }
            const c = 3;
        "#;
    assert!(split(input).is_none());
}

#[test]
fn iife_with_function_level_return_restores_callable_entry_boundary() {
    let source = format!(
        "(function() {{\n{}if (window.disabled) return;\n{}console.log(a() + b());\n}})();",
        segment_group("a"),
        segment_group("b")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].1.contains("function a1()"));
    assert!(
        entry.1.contains("return;") && entry.1.contains("(()=>{"),
        "the entry should restore a function boundary around the lifted return:\n{}",
        entry.1
    );
    assert!(entry.1.contains("function b1()"), "{}", entry.1);

    // The return ends everything after it, so nothing after it can leave.
    let source = format!(
        "(function() {{\nif (window.disabled) return;\n{}{}console.log(a() + b());\n}})();",
        segment_group("a"),
        segment_group("b")
    );
    assert_does_not_split(&source, "a leading return guards the whole body");
}

#[test]
fn iife_with_only_nested_returns_can_still_be_unwrapped() {
    let input = r#"
        (function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }

            const result = a5() + b5();
            console.log(result);
        })();
    "#;

    assert!(
        split(input).is_some(),
        "returns owned by nested functions must not block IIFE unwrapping"
    );
}

#[test]
fn minified_bang_iife_can_be_unwrapped() {
    let body = two_group_fixture("function b1() { return 10; }");
    let input = format!("!function() {{\n{body}\n}}();");

    assert!(
        unwraps_first_iife(&input),
        "the minified Rollup IIFE form should expose its scope-hoisted body"
    );
    assert_splits(&input, "the minified Rollup IIFE should split");
}

#[test]
fn generator_iife_cannot_be_unwrapped() {
    let body = two_group_fixture("function b1() { return 10; }");
    let input = format!("(function*() {{\n{body}\n}})();");

    assert!(
        !unwraps_first_iife(&input),
        "calling a generator does not execute its body"
    );
    assert_does_not_split(&input, "a generator body must retain its boundary");
}

#[test]
fn async_iife_cannot_be_unwrapped() {
    let body = two_group_fixture("function b1() { return 10; }");
    let input = format!("(async function() {{\nawait 0;\n{body}\n}})();");

    assert!(
        !unwraps_first_iife(&input),
        "an async IIFE must retain its promise and suspension boundary"
    );
    assert_does_not_split(&input, "an async IIFE body must retain its boundary");
}

#[test]
fn iife_unwrap_declines_cross_scope_binding_collisions() {
    for (name, input) in [
        (
            "nested var and trailing import",
            r#"
                (function () {
                    try {
                        var shared = globalThis;
                    } catch {}
                })();
                import { value as shared } from "./dep.js";
            "#,
        ),
        (
            "inner var and trailing function",
            r#"
                (function () {
                    var shared = 1;
                })();
                function shared() { return 2; }
            "#,
        ),
        (
            "distinct direct vars",
            r#"
                (() => {
                    var shared = 1;
                })();
                var shared = 2;
            "#,
        ),
        (
            "closure capture and trailing var",
            r#"
                (function () {
                    var shared = 1;
                    globalThis.readInner = function () { return shared; };
                })();
                var shared = 2;
            "#,
        ),
    ] {
        assert!(
            !unwraps_first_iife(input),
            "{name} must retain the function boundary"
        );
    }
}

#[test]
fn iife_unwrap_declines_named_function_self_bindings() {
    let input = r#"
        (function shared() {
            globalThis.readInner = () => shared;
        })();
        var shared = 42;
    "#;

    assert!(
        !unwraps_first_iife(input),
        "a named function expression cannot lose its self-binding"
    );
}

#[test]
fn named_iife_self_binding_keeps_wrapper_in_split_output() {
    let input = r#"
        (function shared() {
            globalThis.readInner = () => shared;
        })();
        var shared = 42;

        function a0() { return 1; }
        function a1() { return a0(); }
        function a2() { return a1(); }
        function a3() { return a2(); }
        function a4() { return a3(); }
        function a5() { return a4(); }

        function b0() { return 2; }
        function b1() { return b0(); }
        function b2() { return b1(); }
        function b3() { return b2(); }
        function b4() { return b3(); }
        function b5() { return b4(); }

        console.log(shared, a5(), b5());
    "#;

    let modules = split(input).expect("the guarded named-IIFE fixture should still split");
    assert_valid_modules(&modules);
    let holder = module_containing(&modules, "readInner");
    assert!(
        holder.contains("(function shared()") && holder.contains("var shared = 42"),
        "the named IIFE self-binding needs the retained function boundary:\n{holder}"
    );
}

#[test]
fn iife_unwrap_ignores_bindings_that_keep_a_nested_scope() {
    let input = r#"
        (function () {
            if (globalThis.enabled) {
                let shared = 1;
                console.log(shared);
            }
            function readNested() {
                var other = 2;
                return other;
            }
            globalThis.readNested = readNested;
        })();
        var shared = 3;
        var other = 4;
    "#;

    assert!(
        unwraps_first_iife(input),
        "block lexical and nested-function bindings do not enter module scope"
    );
}

#[test]
fn iife_collision_keeps_wrapper_in_split_output() {
    let input = r#"
        (function () {
            try {
                var shared = globalThis;
                globalThis.readInner = function () { return shared; };
            } catch {}
        })();
        import { value as shared } from "./dep.js";

        var a0 = () => 1;
        function a1() { return a0(); }
        function a2() { return a1(); }
        function a3() { return a2(); }
        function a4() { return a3(); }
        function a5() { return a4(); }

        function b0() { return 2; }
        function b1() { return b0(); }
        function b2() { return b1(); }
        function b3() { return b2(); }
        function b4() { return b3(); }
        function b5() { return b4(); }

        console.log(a5() + b5());
    "#;

    let modules = split(input).expect("the guarded IIFE fixture should still split");
    let holder = module_containing(&modules, "var shared = globalThis");
    assert!(
        holder.contains("(function()"),
        "the import and captured var need the retained function boundary:\n{holder}"
    );
    let entry = module_code(&modules, "entry.js");
    assert!(entry.contains("value as shared"), "{entry}");
}

#[test]
fn recoverably_parsed_sloppy_iife_is_not_split_into_modules() {
    let input = r#"
        (function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }

            with (window.runtimeScope) {
                console.log(a5(), b5(), value);
            }
        })();
    "#;

    assert!(
        split(input).is_none(),
        "a module-goal recovery must not authorize ESM extraction from a sloppy script"
    );
}

#[test]
fn parenthesized_delete_identifier_is_not_split_into_modules() {
    let input = r#"
        (function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }

            var temporary = a5() + b5();
            delete (temporary);
            console.log(temporary);
        })();
    "#;

    assert!(
        split(input).is_none(),
        "sloppy-only delete syntax must not authorize scope-hoist extraction"
    );
}

#[test]
fn repeated_parameter_names_are_not_split_into_modules() {
    // A sloppy function may repeat a parameter name, which the parser
    // accepts without an error; in an ES module it is an early error.
    let sloppy = r#"
        (function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }
            function pick(x, x) { return x; }
            console.log(pick(1, 2));
            console.log(a5(), b5());
        })();
    "#;
    assert!(
        split(sloppy).is_none(),
        "repeated parameter names must not authorize scope-hoist extraction"
    );
    let strict = sloppy.replace("pick(x, x)", "pick(y, x)");
    assert!(
        split(&strict).is_some(),
        "the same input with distinct parameter names still splits"
    );
}

#[test]
fn repeated_block_function_declarations_are_not_split_into_modules() {
    // Two function declarations of one name in one block are legal in a
    // sloppy script (Annex B) and an early error in an ES module.
    let input = r#"
        (function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }
            { function twice() { return 1; } function twice() { return 2; } console.log(twice()); }
            console.log(a5(), b5());
        })();
    "#;
    assert!(
        split(input).is_none(),
        "repeated block function declarations must not authorize scope-hoist extraction"
    );
}

#[test]
fn splits_independent_groups() {
    // Two clearly independent groups of functions + an entry using both.
    let input = r#"
            function helperA1() { return 1; }
            function helperA2() { return helperA1() + 1; }
            function helperA3() { return helperA2() * 2; }
            function publicA() { return helperA3(); }

            function helperB1() { return 10; }
            function helperB2() { return helperB1() + 10; }
            function helperB3() { return helperB2() * 20; }
            function publicB() { return helperB3(); }

            const x = publicA();
            const y = publicB();
            console.log(x, y);
        "#;
    let n = count_modules(input);
    assert!(n >= 2, "expected at least 2 modules, got {n}");
}

#[test]
fn writer_stays_with_mutable_top_level_binding() {
    let input = r#"
        var state = 0;
        function readState() { return state; }
        function formatState() { return `state:${readState()}`; }
        function stateIsEven() { return readState() % 2 === 0; }
        function stateLabel() { return stateIsEven() ? formatState() : "odd"; }

        function increment() { state++; }
        function incrementTwice() { increment(); increment(); }
        function updateState() { incrementTwice(); }
        function runUpdate() { updateState(); }
        function reportUpdate() { runUpdate(); return "updated"; }

        function helperA1() { return 1; }
        function helperA2() { return helperA1() + 1; }
        function helperA3() { return helperA2() * 2; }
        function helperA4() { return helperA3() + 3; }
        function publicA() { return helperA4(); }

        console.log(stateLabel(), reportUpdate(), publicA());
    "#;

    let modules = split(input).expect("the independent reader group should still allow a split");
    let writer = modules
        .iter()
        .find(|(_, code, _)| code.contains("state++"))
        .expect("one output should retain the state write");
    assert!(
        writer.1.contains("var state"),
        "the writer must stay in the module that declares the mutable binding, not import it:\n{}",
        writer.1
    );
}

#[test]
fn duplicate_top_level_var_writers_share_one_output_module() {
    let input = r#"
        var shared = false;
        function firstRead() { return shared; }
        function firstWrite() { shared = true; }
        function firstReset() { shared = false; }
        function firstRun() { firstWrite(); return firstRead(); }

        function helperA1() { return 1; }
        function helperA2() { return helperA1() + 1; }
        function helperA3() { return helperA2() * 2; }
        function helperA4() { return helperA3() + 3; }
        function publicA() { return helperA4(); }

        var shared = false;
        function secondRead() { return shared; }
        function secondWrite() { shared = true; }
        function secondReset() { shared = false; }
        function secondRun() { secondWrite(); return secondRead(); }

        console.log(firstRun(), secondRun(), publicA());
    "#;
    assert_does_not_split(input, "one joined span covers every group");

    let source = format!("{input}{}console.log(c());", segment_group("c"));
    let modules = split(&source).expect("a group after the span should split off");
    assert!(
        modules
            .iter()
            .all(|(_, code, _)| !code.contains("import { shared")),
        "a repeated top-level var is one binding and must never become an imported writer:\n{modules:#?}"
    );
    let first_owner = modules
        .iter()
        .find(|(_, code, _)| code.contains("function firstWrite"))
        .expect("one module should contain the first writer");
    assert!(
        first_owner.1.contains("function secondWrite"),
        "both writers of the repeated var binding must share one owner:\n{}",
        first_owner.1
    );
}

#[test]
fn nested_and_direct_module_var_declarations_share_one_output_module() {
    let input = r#"
        if (gate) {
            var shared = 123;
        }
        function firstRead() { return shared; }
        function firstUse() { return firstRead(); }

        function helperA1() { return 1; }
        function helperA2() { return helperA1() + 1; }
        function helperA3() { return helperA2() * 2; }
        function helperA4() { return helperA3() + 3; }
        function publicA() { return helperA4(); }

        var shared;
        function secondRead() { return shared; }
        function secondUse() { return secondRead(); }

        console.log(firstUse(), secondUse(), publicA());
    "#;
    assert_does_not_split(input, "one joined span covers every group");

    let source = format!("{input}{}console.log(c());", segment_group("c"));
    let modules = split(&source).expect("a group after the span should split off");
    let nested_declaration = modules
        .iter()
        .find(|(_, code, _)| code.contains("if (gate)"))
        .expect("one output should retain the nested var declaration");
    assert!(
        nested_declaration.1.contains("var shared = 123;")
            && nested_declaration.1.contains("var shared;"),
        "both declarations of one module-scoped var must stay together:\n{modules:#?}"
    );
    assert!(
        modules
            .iter()
            .filter(|module| module.0.as_str() != nested_declaration.0.as_str())
            .all(|(_, code, _)| !code.contains("var shared")),
        "no second module may own another copy of the shared binding:\n{modules:#?}"
    );
    let pairs = modules
        .iter()
        .map(|(filename, code, _)| (filename.clone(), code.clone()))
        .collect::<Vec<_>>();
    assert_eq!(crate::validate_output_modules(&pairs), vec![]);
}

#[test]
fn duplicate_var_declarations_follow_a_bare_writer() {
    // The write edge of a bare writer reaches only the last item declaring
    // the name, so the two distant `var shared;` declarations have to join
    // on their own. Otherwise one module imports the binding from the module
    // with the first declaration while also redeclaring it.
    let input = r#"
        var shared;
        function libA1() { return 1; }
        function libA2() { return libA1() + 1; }
        function libA3() { return libA2(); }
        var stateA = { n: libA3() };
        function libB1() { return 10; }
        function libB2() { return libB1() * 2; }
        function libB3() { return libB2(); }
        var stateB = { n: libB3() };
        function entryUse() { return stateA.n + stateB.n; }
        shared = entryUse();
        var shared;
        console.log(shared, stateA, stateB);
    "#;
    assert_does_not_split(input, "one joined span covers every group");

    let source = format!("{input}{}console.log(c());", segment_group("c"));
    let modules = split(&source).expect("a group after the span should split off");
    for (filename, code, _) in &modules {
        assert!(
            !code.contains("import { shared") && !code.contains("shared }"),
            "a hoisted binding must stay with its writer ({filename}):\n{code}"
        );
    }
    let owner = module_containing(&modules, "shared = entryUse()");
    assert_eq!(owner.matches("var shared").count(), 2, "{owner}");
}

fn assert_valid_modules(modules: &[(String, String, bool)]) {
    let pairs = modules
        .iter()
        .map(|(filename, code, _)| (filename.clone(), code.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        crate::validate_output_modules(&pairs),
        vec![],
        "{modules:#?}"
    );
}

fn split_scope_is_borrowed(source: &str) -> bool {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let module = super::super::parse_es_module(source, "bundle.js", cm)
            .expect("the fixture should parse");
        matches!(split_scope_body(&module), Some(Cow::Borrowed(_)))
    })
}

/// Two classic scripts that each carry their own copy of a helper, joined
/// into one Script (shape: producer babel@7.29 preset-env ie11
/// `sourceType: "script"` per file, then terser@5.51 given both files). The
/// copies share one binding and the later body wins from the start.
fn concatenated_scripts_with_repeated_helpers(first_body: &str, second_body: &str) -> String {
    format!(
        r#"
        function describe(value) {{ return {first_body}; }}
        function firstRead(value) {{ return describe(value); }}
        function firstRun() {{ return firstRead(1); }}

        function helperA1() {{ return 1; }}
        function helperA2() {{ return helperA1() + 1; }}
        function helperA3() {{ return helperA2() * 2; }}
        function helperA4() {{ return helperA3() + 3; }}
        function publicA() {{ return helperA4(); }}

        function describe(value) {{ return {second_body}; }}
        function secondRead(value) {{ return describe(value); }}
        function secondRun() {{ return secondRead(2); }}

        function helperB1() {{ return 1; }}
        function helperB2() {{ return helperB1() + 1; }}
        function helperB3() {{ return helperB2() * 2; }}
        function helperB4() {{ return helperB3() + 3; }}

        console.log(firstRun(), secondRun(), publicA(), helperB4());
        "#
    )
}

#[test]
fn repeated_function_declarations_keep_only_the_last_copy() {
    let input =
        concatenated_scripts_with_repeated_helpers(r#""first:" + value"#, r#""second:" + value"#);

    let modules = split(&input).expect("the concatenated scripts should still split");
    assert!(modules.len() >= 2, "{modules:#?}");
    assert!(
        modules
            .iter()
            .all(|(_, code, _)| !code.contains("\"first:\"")),
        "the earlier copy is never instantiated and must not reach any module:\n{modules:#?}"
    );
    let owners = modules
        .iter()
        .filter(|(_, code, _)| code.contains("function describe("))
        .collect::<Vec<_>>();
    assert_eq!(
        owners.len(),
        1,
        "exactly one module may declare the shared binding:\n{modules:#?}"
    );
    assert!(
        owners[0].1.contains("\"second:\""),
        "the kept declaration must be the last copy, whose body every call ran:\n{}",
        owners[0].1
    );
    assert_valid_modules(&modules);
}

#[test]
fn repeated_function_declarations_inside_a_lifted_iife_keep_the_last_copy() {
    // shape: producer terser@5.51 `enclose: true` over the same per-file Babel
    // output; the helpers are mangled, and the wrapper is a function body,
    // where repeated declarations share one binding the same way.
    let input = format!(
        "!function () {{ {} }}();",
        concatenated_scripts_with_repeated_helpers(r#""first:" + value"#, r#""second:" + value"#)
    );

    let modules = split(&input).expect("the lifted IIFE body should still split");
    assert!(
        modules
            .iter()
            .all(|(_, code, _)| !code.contains("\"first:\"")),
        "{modules:#?}"
    );
    assert_eq!(
        modules
            .iter()
            .filter(|(_, code, _)| code.contains("function describe("))
            .count(),
        1,
        "{modules:#?}"
    );
    assert_valid_modules(&modules);
}

#[test]
fn repeated_function_name_also_declared_by_var_is_not_split() {
    // In a Script the `var` initializer overwrites the hoisted function when
    // it runs; module scope rejects the pair, so no module output can keep
    // both meanings.
    let input = format!(
        "{}\nvar describe = function (value) {{ return \"third:\" + value; }};",
        concatenated_scripts_with_repeated_helpers(r#""first:" + value"#, r#""second:" + value"#)
    );

    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let module = super::super::parse_es_module(&input, "bundle.js", cm)
            .expect("the fixture should parse");
        assert!(matches!(
            drop_shadowed_function_declarations(&module.body),
            RepeatedFunctionDeclarations::Unsupported
        ));
    });
    assert_does_not_split(
        &input,
        "a function name that a var declaration also binds must keep its Script scope",
    );
}

#[test]
fn single_function_declarations_leave_the_split_scope_unchanged() {
    // A same-named function nested in a block, or a single declaration per
    // name, is not a repeated top-level declaration; the scope is used as is.
    let input = two_group_fixture(
        r#"
            function b1() { if (flag) { function a1() { return 0; } } return 10; }
        "#,
    );

    assert!(
        split_scope_is_borrowed(&input),
        "a scope without repeated function declarations must be partitioned as written"
    );
    assert_splits(&input, "the two helper groups should split");
}

#[test]
fn inspection_bounds_cross_item_write_components() {
    // Seven owner clusters plus the writer cluster sit exactly at the cap, so
    // the mutable bindings remain with their writer as useful same-module
    // evidence even though inspection output is not required to execute.
    let at_limit =
        cross_write_component_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS.saturating_sub(1));
    let at_limit = split_scope_hoisted_with_mode(
        &at_limit,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::NestedModule,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the at-limit fixture should split");
    let at_limit_writer = at_limit
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("inspection output should contain the writer");
    assert!(
        at_limit_writer.code.contains("var state0"),
        "an at-limit write component should remain merged:\n{}",
        at_limit_writer.code
    );

    // Adding one owner takes the write-connected component above the cap. In
    // Inspect mode every write edge in that component is skipped, avoiding a
    // transitive merge of otherwise independent owner clusters.
    let above_limit = cross_write_component_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS);
    let inspection = split_scope_hoisted_with_mode(
        &above_limit,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::NestedModule,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the above-limit fixture should split");
    let inspection_writer = inspection
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("inspection output should contain the writer");
    assert!(
        !inspection_writer.code.contains("var state0"),
        "an oversized write component should preserve its finer boundaries:\n{}",
        inspection_writer.code
    );
    assert_eq!(
        inspection
            .modules
            .iter()
            .filter(|module| module.code.contains("var state"))
            .count(),
        INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS,
        "each mutable owner cluster should remain separately visible"
    );
    let mut oversized_contexts = inspection
        .modules
        .iter()
        .filter(|module| {
            module.code.contains("var state") || module.code.contains("function mutateAll")
        })
        .map(|module| &module.inspection_context_ranges);
    let first_context = oversized_contexts
        .next()
        .expect("oversized component should expose context provenance");
    assert!(
        !first_context.is_empty(),
        "split write-component modules should retain their shared coarse context"
    );
    assert!(
        oversized_contexts.all(|context| context == first_context),
        "every fine module from one write component should share one context range set"
    );

    // Executable mode cannot import a binding and then assign to it, so the
    // writer shares one module with every owner and all that lies between.
    assert_does_not_split(&above_limit, "the writer's span covers the whole source");
    let source = format!("{above_limit}{}console.log(c());", segment_group("c"));
    let executable = split_scope_hoisted(&source).expect("a group after the span should split off");
    let executable_writer = executable
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("executable output should contain the writer");
    for owner in 0..INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS {
        assert!(
            executable_writer
                .code
                .contains(&format!("var state{owner} ")),
            "executable output must keep every mutable owner with the writer:\n{}",
            executable_writer.code
        );
    }
    assert!(
        executable
            .modules
            .iter()
            .all(|module| module.inspection_context_ranges.is_empty()),
        "normal executable output must not expose Inspect-only context"
    );
}

#[test]
fn inspection_retains_bounded_leaf_writes_inside_a_hub_component() {
    let input =
        cross_write_hub_with_local_writers_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS);
    let trace = trace_scope_hoisted(&input).expect("the research trace should parse");
    assert_eq!(
        trace.leaf_candidate_output_cluster_count,
        trace.component_cap_output_cluster_count
    );
    assert!(trace.bounded_leaf_restoration_accepted);
    let inspection = split_scope_hoisted_with_mode(
        &input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::NestedModule,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the hub fixture should split");

    let local_writer = inspection
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateLocal0"))
        .expect("inspection output should contain the local writer");
    assert!(
        local_writer.code.contains("var state0"),
        "a bounded degree-one write should retain its mutable owner:\n{}",
        local_writer.code
    );

    let hub = inspection
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("inspection output should contain the hub writer");
    assert!(
        !hub.code.contains("var state0"),
        "the high-degree writer must not glue the owner clusters together:\n{}",
        hub.code
    );
}

#[test]
fn inspection_backs_off_when_leaf_writes_reduce_module_count() {
    let input =
        cross_write_hub_with_module_leaves_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS);
    let trace = trace_scope_hoisted(&input).expect("the research trace should parse");

    assert!(trace.eligible);
    assert!(
        trace.leaf_candidate_output_cluster_count < trace.component_cap_output_cluster_count,
        "the fixture must exercise module-cluster contraction: {trace:#?}"
    );
    assert!(!trace.bounded_leaf_restoration_accepted);
    assert_eq!(
        trace.post_write_cluster_count, trace.signal_cluster_count,
        "every write edge belongs to the oversized component and should be skipped"
    );
}

#[test]
fn inspection_does_not_accept_offsetting_component_count_changes() {
    fn declaration(name: &str, writes: &[&str]) -> TopLevelItem {
        let written_names: HashSet<Atom> = writes.iter().map(|name| Atom::from(*name)).collect();
        TopLevelItem {
            declared_names: vec![Atom::from(name)],
            top_level_var_names: Vec::new(),
            referenced_names: written_names.clone(),
            written_names,
            is_module_decl: false,
        }
    }

    let items = vec![
        declaration("singletonOwner", &[]),
        declaration("singletonWriter", &["singletonOwner"]),
        declaration("moduleOwnerA", &[]),
        declaration("moduleOwnerB", &[]),
        declaration("moduleWriterA", &["moduleOwnerA"]),
        declaration("moduleWriterB", &[]),
        TopLevelItem {
            declared_names: Vec::new(),
            top_level_var_names: Vec::new(),
            referenced_names: HashSet::default(),
            written_names: HashSet::default(),
            is_module_decl: false,
        },
    ];
    let graph = build_reference_graph(&items);
    let mut uf = UnionFind::new(items.len());
    uf.union(2, 3);
    uf.union(4, 5);
    let before = canonical_cluster_ids(&uf, items.len());

    // With a cap of one, each two-root write component is oversized. Merging
    // the singleton pair would add one output module, while merging the two
    // established module roots would remove one. A file-level count check
    // would see a misleading net zero; component-wise checks reject both.
    let decision = merge_bounded_cross_item_writes(&items, &graph, &mut uf, 1);

    assert_eq!(decision.component_cap_output_clusters, 3);
    assert_eq!(decision.leaf_candidate_output_clusters, 3);
    assert!(!decision.bounded_leaf_restoration_accepted);
    assert!(decision.restored_components.is_empty());
    assert_eq!(canonical_cluster_ids(&uf, items.len()), before);
}

#[test]
fn inspection_backs_off_when_leaf_writes_promote_singletons_to_modules() {
    let input =
        cross_write_hub_with_singleton_leaves_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS);
    let trace = trace_scope_hoisted(&input).expect("the research trace should parse");

    assert!(trace.eligible);
    assert!(
        trace.leaf_candidate_output_cluster_count > trace.component_cap_output_cluster_count,
        "the fixture must exercise singleton promotion: {trace:#?}"
    );
    assert!(!trace.bounded_leaf_restoration_accepted);
    let local_writer_item = trace
        .items
        .iter()
        .find(|item| {
            item.declared_names
                .iter()
                .any(|name| name == "mutateLocal0")
        })
        .expect("the trace should contain the local writer")
        .index;
    let local_owner_item = trace
        .items
        .iter()
        .find(|item| item.declared_names.iter().any(|name| name == "state0"))
        .expect("the trace should contain the local owner")
        .index;
    let local_write_edge = trace
        .cross_write_edges
        .iter()
        .find(|edge| edge.writer_item == local_writer_item && edge.owner_item == local_owner_item)
        .expect("the trace should contain the local writer/owner edge");
    assert!(!local_write_edge.kept_by_inspect_policy);

    let inspection = split_scope_hoisted_with_mode(
        &input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::NestedModule,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the independent pair should preserve a split after backoff");
    assert_eq!(
        inspection.modules.len(),
        trace.component_cap_output_cluster_count,
        "the output-count backoff should restore the component-cap partition"
    );
}

#[test]
fn scope_hoist_trace_reports_cross_write_hub_topology() {
    let input = cross_write_component_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS);
    let trace = trace_scope_hoisted(&input).expect("the research trace should parse");

    assert!(trace.eligible);
    assert!(trace.would_split);
    assert_eq!(
        trace.cross_write_edges.len(),
        INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS
    );
    assert!(trace.items.iter().all(|item| item.source_range.is_some()));
    for edge in &trace.cross_write_edges {
        assert_eq!(
            edge.writer_target_cluster_degree,
            INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS
        );
        assert_eq!(
            edge.component_cluster_count,
            INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS + 1
        );
        assert_eq!(edge.leaf_component_cluster_count, 1);
        assert!(!edge.kept_by_inspect_policy);
        assert_ne!(edge.writer_cluster, edge.owner_cluster);
    }
}

#[test]
fn cluster_filename_dedup_is_case_insensitive() {
    let mut seen = HashSet::default();
    assert_eq!(
        dedup_cluster_filename("chunk_Helper.js", &mut seen),
        "chunk_Helper.js"
    );
    assert_eq!(
        dedup_cluster_filename("chunk_helper.js", &mut seen),
        "chunk_helper_2.js"
    );
    assert_eq!(
        dedup_cluster_filename("chunk_helper.js", &mut seen),
        "chunk_helper_3.js"
    );
}

#[test]
fn entry_gets_module_decls() {
    let input = r#"
            function helperA1() { return 1; }
            function helperA2() { return helperA1() + 1; }
            function helperA3() { return helperA2() * 2; }
            function helperA4() { return helperA3() + 5; }
            function publicA() { return helperA4(); }

            function helperB1() { return 10; }
            function helperB2() { return helperB1() + 10; }
            function helperB3() { return helperB2() * 20; }
            function helperB4() { return helperB3() + 50; }
            function publicB() { return helperB4(); }

            const result = publicA() + publicB();
            export { result };
        "#;
    let modules = split(input).expect("should split");
    let entry = modules.iter().find(|(_, _, is_entry)| *is_entry);
    assert!(entry.is_some(), "should have an entry module");
    let (filename, code, _) = entry.unwrap();
    assert_eq!(filename, "entry.js");
    assert!(
        code.contains("export"),
        "entry should contain export statement"
    );
}

#[test]
fn class_with_private_helpers_stays_together() {
    // A class with WeakMap helpers should cluster together.
    let input = r#"
            function utilA() { return 1; }
            function utilB() { return utilA() + 2; }
            function utilC() { return utilB() + 3; }
            function utilD() { return utilC() * 2; }
            function utilE() { return utilD() - 1; }
            function utilF() { return utilE() + 7; }

            const _data = new WeakMap();
            const _listeners = new WeakMap();
            class Store {
                constructor(initial) {
                    _data.set(this, initial);
                    _listeners.set(this, []);
                }
                get(key) { return _data.get(this)[key]; }
                set(key, value) {
                    _data.get(this)[key] = value;
                    for (const fn1 of _listeners.get(this)) fn1(key, value);
                }
            }

            const s = new Store({});
            s.set("x", utilF());
            console.log(s.get("x"));
        "#;
    let modules = split(input).expect("should split");

    // Find the module containing Store.
    let store_module = modules
        .iter()
        .find(|(_, code, _)| code.contains("class Store"));
    assert!(store_module.is_some(), "should have a Store module");
    let (_, code, _) = store_module.unwrap();
    assert!(
        code.contains("_data") && code.contains("_listeners"),
        "WeakMap helpers should be in the same module as Store"
    );
}

#[test]
fn vite_fixture_clusters() {
    let input = include_str!("../../tests/bundles/vite-gen/dist/es/bundle.mjs");
    let clusters = debug_clusters(input);
    let module_count = clusters.iter().filter(|(_, e)| !e).count();
    // Logger, Store, and API should still be recognized as logical groups. Some
    // groups may share an emitted module when separating them would create a
    // cyclic cluster graph and change eager initialization order.
    assert!(
        module_count >= 2,
        "expected at least 2 safe module clusters from vite fixture, got {module_count}"
    );

    // The algorithm should identify at least these modules:
    // - Logger module (LogLevel + Logger class)
    // - Store module (_data, _subs, CHANGE, RESET, Store)
    // - API module (BASE_URL, request, getUser, getPosts)
    let has_logger = clusters.iter().any(|(names, _)| {
        names.contains(&"LogLevel".to_string()) && names.contains(&"Logger".to_string())
    });
    let has_store = clusters
        .iter()
        .any(|(names, _)| names.contains(&"Store".to_string()));
    let has_api = clusters.iter().any(|(names, _)| {
        names.contains(&"BASE_URL".to_string()) && names.contains(&"request".to_string())
    });

    assert!(has_logger, "should cluster Logger module");
    assert!(has_store, "should cluster Store module");
    assert!(has_api, "should cluster API module");
}

#[test]
fn vite_fixture_import_export() {
    let input = include_str!("../../tests/bundles/vite-gen/dist/es/bundle.mjs");
    let modules = split(input).expect("should split vite fixture");

    // Every non-entry chunk should have an export statement.
    for (filename, code, is_entry) in &modules {
        if *is_entry {
            continue;
        }
        assert!(
            code.contains("export"),
            "{filename} should have export statement"
        );
    }

    // The entry loads every chunk in order and holds only the export.
    let (entry, chunks) = modules.split_last().expect("modules exist");
    assert!(entry.2);
    assert_eq!(
        relative_imports(&entry.1),
        chunks
            .iter()
            .map(|(filename, _, _)| format!("./{filename}"))
            .collect::<Vec<_>>()
    );
    assert!(
        entry
            .1
            .trim_end()
            .ends_with("import { main } from \"./chunk_BASE_URL.js\";\nexport { main };"),
        "{}",
        entry.1
    );

    let app = module_code(&modules, "chunk_BASE_URL.js");
    assert!(
        app.contains(
            "import { LogLevel, Logger, add, capitalize, formatDate, multiply, truncate } from"
        ),
        "the names of one import should be sorted, got:\n{app}"
    );
}

#[test]
fn chunk_references_to_imported_bindings_keep_imports() {
    let input = r#"
            import { constants as ky5 } from "node:os";
            import { value as zE7 } from "./dep.js";

            function groupA1() { return ky5.signals.SIGTERM; }
            function groupA2() { return zE7 + groupA1(); }
            function groupA3() { return groupA2() + 1; }
            function groupA4() { return groupA3() + 1; }
            function publicA() { return groupA4(); }

            function groupB1() { return 10; }
            function groupB2() { return groupB1() + 1; }
            function groupB3() { return groupB2() + 1; }
            function groupB4() { return groupB3() + 1; }
            function publicB() { return groupB4(); }

            const result = publicA() + publicB();
            console.log(result);
        "#;

    let modules = split(input).expect("should split");
    let imported_consumer = modules
        .iter()
        .find(|(_, code, is_entry)| {
            !*is_entry && code.contains("ky5.signals") && code.contains("zE7")
        })
        .expect("should have a non-entry chunk that consumes imported bindings");

    assert!(
        imported_consumer
            .1
            .contains("import { constants as ky5 } from \"node:os\";"),
        "chunk should copy the node:os import for ky5:\n{}",
        imported_consumer.1
    );
    assert!(
        imported_consumer
            .1
            .contains("import { value as zE7 } from \"./dep.js\";"),
        "chunk should copy the relative import for zE7:\n{}",
        imported_consumer.1
    );
}

#[test]
fn destructuring_var_export_covers_every_bound_name() {
    // `b5` consumes names bound by both declarator shapes. Promoting
    // the declaration must count the destructured names as exported.
    let input = r#"
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() + 1; }
            function a4() { return a3() + 1; }
            var make = mark("make"), { forEach: each, slice: cut } = Array.prototype;

            function b1() { return 10; }
            function b2() { return b1() + 1; }
            function b3() { return b2() + 1; }
            function b4() { return b3() + 1; }
            function b5() { return b4() + make + each.length + cut.length; }
            console.log(a4());
        "#;

    let modules = split_valid(input);
    let producer = module_code(&modules, "chunk_a1.js");
    assert!(
        producer.contains("export var make = mark(\"make\");")
            && producer.contains("export var { forEach: each, slice: cut } = Array.prototype;"),
        "the declarations should be exported inline:\n{producer}"
    );
    assert!(
        !producer.contains("export {"),
        "no name should be exported a second time:\n{producer}"
    );
}

#[test]
fn partially_exported_destructuring_declarator_stays_local() {
    // Only `each` is consumed; exporting the declarator would also export
    // `cut`, so it stays a local declaration with a trailing export.
    let input = r#"
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() + 1; }
            function a4() { return a3() + 1; }
            var { forEach: each, slice: cut } = Array.prototype;
            cut.call([]);

            function b1() { return 10; }
            function b2() { return b1() + 1; }
            function b3() { return b2() + 1; }
            function b4() { return b3() + 1; }
            function b5() { return b4() + each.length; }
            console.log(a4());
        "#;

    let modules = split_valid(input);
    let producer = module_code(&modules, "chunk_a1.js");
    assert!(
        producer.contains("var { forEach: each, slice: cut } = Array.prototype;")
            && !producer.contains("export var {")
            && producer.contains("export { each };"),
        "only the consumed name should be exported:\n{producer}"
    );
}

#[test]
fn partial_var_export_preserves_declarator_order() {
    let input = r#"
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() + 1; }
            function a4() { return a3() + 1; }
            const exported = mark("exported"), kept = mark("kept");

            function b1() { return 10; }
            function b2() { return b1() + 1; }
            function b3() { return b2() + 1; }
            function b4() { return b3() + 1; }
            function b5() { return b4() + exported; }
            console.log(a4());
        "#;

    let modules = split_valid(input);
    let producer = module_code(&modules, "chunk_a1.js");
    let exported_pos = producer
        .find("export const exported = mark(\"exported\");")
        .expect("should export the referenced declarator inline");
    let kept_pos = producer
        .find("\nconst kept = mark(\"kept\");")
        .expect("should keep the unreferenced declarator");
    assert!(
        exported_pos < kept_pos,
        "partial var export should preserve declarator order, got:\n{producer}"
    );
}

#[test]
fn executable_partition_does_not_create_a_global_singleton_cycle() {
    const REGION_COUNT: usize = 64;
    let input = pathological_entry_fixture(REGION_COUNT);

    let inspection = split_scope_hoisted_with_mode(
        &input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("inspection mode should split independent regions");
    let executable = split_scope_hoisted(&input).expect("executable mode should split");

    assert_eq!(
        inspection.modules.len(),
        REGION_COUNT * 3 + 1,
        "fixture should expose three clusters per region plus the entry"
    );
    assert_eq!(
        executable.modules.len(),
        inspection.modules.len(),
        "independent singleton roots must not be folded into one entry that makes their clusters cyclic"
    );

    let entry = executable
        .modules
        .iter()
        .find(|module| module.is_entry)
        .expect("export declaration should remain in the entry");
    for class_name in ["Type0", "Type63"] {
        assert!(
            !entry.code.contains(&format!("class {class_name}")),
            "singleton class {class_name} should be assigned to a local cluster:\n{}",
            entry.code
        );
    }

    let result_modules = ["value0 =", "value63 ="].map(|needle| {
        executable
            .modules
            .iter()
            .position(|module| module.code.contains(needle))
            .unwrap_or_else(|| panic!("missing result declaration {needle}"))
    });
    assert_ne!(result_modules[0], result_modules[1]);
}

#[test]
fn emission_relation_planning_scales_with_symbols_not_cluster_product() {
    const REGION_COUNT: usize = 64;
    let input = pathological_entry_fixture(REGION_COUNT);

    reset_emit_relation_symbol_probe_count();
    let result = split_scope_hoisted(&input).expect("fixture should split");
    let probes = emit_relation_symbol_probe_count();

    assert_eq!(result.modules.len(), REGION_COUNT * 3 + 1);
    assert!(
        probes <= result.modules.len() * 16,
        "emission should index cross-cluster symbols instead of probing every cluster pair; \
         observed {probes} symbol probes for {} modules",
        result.modules.len()
    );
}

#[test]
fn eager_initializer_runs_after_the_class_it_constructs() {
    // `result = make()` constructs `A` while the modules load, so the module
    // of `A` has to be complete by then.
    let input = r#"
            class A {}
            const x1 = 1; function f1() { return x1; }
            const x2 = 2; function f2() { return x2; }
            const x3 = 3; function f3() { return x3; }
            const x4 = 4; function f4() { return x4; }
            function make() { return new A(); }
            const result = make();
            console.log(result, f1(), f2(), f3(), f4());
            export { result };
        "#;

    let modules = split_valid(input);
    let index = |needle: &str| {
        modules
            .iter()
            .position(|(_, code, _)| code.contains(needle))
            .unwrap_or_else(|| panic!("no module holds {needle}"))
    };
    let (class, initializer) = (index("class A"), index("result = make()"));
    assert!(class < initializer, "{modules:#?}");
    assert!(
        modules[initializer].1.contains("import { A"),
        "{modules:#?}"
    );
    for (own, (_, code, _)) in modules.iter().enumerate() {
        for specifier in relative_imports(code) {
            let target = modules
                .iter()
                .position(|(filename, _, _)| specifier == format!("./{filename}"))
                .expect("a relative import names a module");
            assert!(
                target < own,
                "an import has to point backwards: {modules:#?}"
            );
        }
    }
}

#[test]
fn inspection_rendering_keeps_synthetic_clusters_separate() {
    let input = r#"
            class A {}
            const x1 = 1; function f1() { return x1; }
            const x2 = 2; function f2() { return x2; }
            const x3 = 3; function f3() { return x3; }
            const x4 = 4; function f4() { return x4; }
            function make() { return new A(); }
            const result = make();
            console.log(result, f1(), f2(), f3(), f4());
            export { result };
        "#;

    let result = split_scope_hoisted_with_mode(
        input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("inspection mode should split");
    assert_eq!(result.modules.len(), 6, "cycle should remain split");
    assert!(
        result
            .modules
            .iter()
            .any(|module| module.code.contains("from \"./entry.js\"")),
        "inspection output should retain the synthetic import cycle"
    );
}

#[test]
fn vite_fixture_minified_clusters() {
    let input = include_str!("../../tests/bundles/vite-gen/dist/es-min/bundle.mjs");
    let clusters = debug_clusters(input);
    let module_count = clusters.iter().filter(|(_, e)| !e).count();
    assert!(
        module_count >= 3,
        "expected at least 3 module clusters from minified vite fixture, got {module_count}"
    );
}

#[test]
fn minified_names_still_split() {
    let input = r#"
            function a() { return 1; }
            function b() { return a() + 1; }
            function c() { return b() * 2; }
            function d() { return c() + 3; }
            function e() { return d() - 1; }

            function f() { return 10; }
            function g() { return f() + 10; }
            function h() { return g() * 20; }
            function i() { return h() + 30; }
            function j() { return i() - 10; }

            const k = d() + j();
            console.log(k);
        "#;
    let n = count_modules(input);
    assert!(
        n >= 2,
        "expected at least 2 modules with minified names, got {n}"
    );
}

#[test]
fn local_shadows_do_not_create_false_refs() {
    for (name, b1) in [
        (
            "local const shadow",
            "function b1() { const a5 = 10; return a5; }",
        ),
        (
            "nested function declaration shadow",
            "function b1() { function a5() { return 10; } return a5(); }",
        ),
        (
            "destructuring shadow",
            "function b1(o) { const { a5 } = o; return a5; }",
        ),
    ] {
        let input = two_group_fixture(b1);
        assert_splits(&input, &format!("{name} should not merge groups"));
    }
}

#[test]
fn shorthand_local_shadow_does_not_create_false_ref() {
    let input = two_group_fixture(
        r#"
            function b1() {
                const a5 = 10;
                return { a5 };
            }
            "#,
    );

    assert_splits(
        &input,
        "shorthand property should respect local binding shadows",
    );
}

#[test]
fn named_function_expression_shadow_does_not_create_false_ref() {
    let input = two_group_fixture(
        r#"
            function b1() {
                const fn = function a5() {
                    return a5;
                };
                return fn();
            }
            "#,
    );

    assert_splits(
        &input,
        "named function expression should bind its own name locally",
    );
}

#[test]
fn named_class_expression_shadow_does_not_create_false_ref() {
    let input = two_group_fixture(
        r#"
            function b1() {
                const C = class a5 {
                    method() {
                        return a5;
                    }
                };
                return C;
            }
            "#,
    );

    assert_splits(
        &input,
        "named class expression should bind its own name locally",
    );
}

#[test]
fn static_super_property_does_not_create_false_ref() {
    let input = two_group_fixture(
        r#"
            function b1() {
                return class extends Base {
                    method() {
                        return super.a5;
                    }
                };
            }
            "#,
    );

    assert_splits(&input, "static super property should not reference a5");
}

#[test]
fn jsx_member_property_does_not_create_false_ref() {
    let input = two_group_fixture(
        r#"
            function b1() {
                return <Foo.a5 />;
            }
            "#,
    );

    assert_splits(&input, "jsx member property should not reference a5");
}

#[test]
fn block_scoped_bindings_do_not_suppress_outer_refs() {
    for (name, b1) in [
        (
            "if-block const",
            "function b1(flag) { if (flag) { const a5 = 10; } return a5(); }",
        ),
        (
            "for-loop let",
            "function b1() { for (let a5 = 0; a5 < 3; a5++) {} return a5(); }",
        ),
    ] {
        let input = two_group_fixture(b1);
        assert_does_not_split(
            &input,
            &format!("{name} should leave later a5() as a top-level ref"),
        );
    }
}

#[test]
fn var_in_block_survives_block_restore() {
    let input = two_group_fixture(
        r#"
            function b1(flag) { if (flag) { var a5 = function(){ return 10; }; } return a5(); }
            "#,
    );
    assert_splits(
        &input,
        "var in block should shadow at function scope after block exit",
    );
}

#[test]
fn binding_pattern_defaults_reference_top_level() {
    for (name, b1) in [
        ("parameter default", "function b1(x = a5()) { return x; }"),
        (
            "destructured parameter default",
            "function b1({x = a5()} = {}) { return x; }",
        ),
        (
            "object binding pattern default",
            "function b1(o) { const {x = a5()} = o; return x; }",
        ),
        (
            "array binding pattern default",
            "function b1(arr) { const [x = a5()] = arr; return x; }",
        ),
    ] {
        let input = two_group_fixture(b1);
        assert_does_not_split(&input, &format!("{name} should detect top-level a5 ref"));
    }
}

#[test]
fn iife_trailing_statements_preserved() {
    // Trailing statements after the IIFE should end up in the output.
    let input = r#"(function() {
            function a1() { return 1; }
            function a2() { return a1() + 1; }
            function a3() { return a2() * 2; }
            function a4() { return a3() + 3; }
            function a5() { return a4() - 1; }

            function b1() { return 10; }
            function b2() { return b1() + 10; }
            function b3() { return b2() * 20; }
            function b4() { return b3() + 30; }
            function b5() { return b4() - 10; }

            var result = a5() + b5();
        })();
        console.log("after");
        "#;
    let modules = split(input).expect("should split IIFE bundle");
    let all_code: String = modules.iter().map(|(_, code, _)| code.as_str()).collect();
    assert!(
        all_code.contains("after"),
        "trailing statement after IIFE should be preserved"
    );
}

#[test]
fn top_level_writer_statement_keeps_its_position() {
    // The bare write runs between two reads of the binding, and after an
    // effectful declaration of another group.
    let source = format!(
        "{}let state = 0;\nfunction readState() {{ return state; }}\n\
         console.log(\"before\", readState());\nstate++;\n\
         {}const seen = log(readState());\n{}console.log(a(), b(), c(), seen);",
        segment_group("a"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    let owner = module_containing(&modules, "state++");
    let at = |needle: &str| {
        owner
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}: {owner}"))
    };
    assert!(at("let state = 0") < at("before") && at("before") < at("state++"));
    let index = |needle: &str| {
        modules
            .iter()
            .position(|(_, code, _)| code.contains(needle))
            .unwrap()
    };
    assert!(index("state++") < index("const seen = log(readState())"));

    // A write to a binding at the start reaches over everything between.
    let source = format!(
        "let state = 0;\n{}{}state++;\nconsole.log(state, a(), b());",
        segment_group("a"),
        segment_group("b")
    );
    assert_does_not_split(&source, "the write joins the whole source");
}

#[test]
fn unreachable_effectful_singleton_folds_into_entry() {
    const REGION_COUNT: usize = 64;
    let mut input = pathological_entry_fixture(REGION_COUNT);
    // An unreferenced singleton whose initializer runs code, parked mid-file
    // so the topological attachment picks an interior anchor: wherever
    // partitioning parks it, running the split output must still execute it.
    let mid_marker = "class Type32 ";
    let mid = input
        .find(mid_marker)
        .expect("fixture should have region 32");
    input.insert_str(
        mid,
        "const sideEffectProbe = globalThis.registerPolyfill();\n",
    );

    let executable = split_scope_hoisted(&input).expect("fixture should split");
    let entry = executable
        .modules
        .iter()
        .find(|module| module.is_entry)
        .expect("should have an entry module");

    // BFS over emitted import specifiers from the entry.
    let imports_of = |code: &str| -> Vec<String> {
        code.match_indices("\"./")
            .filter_map(|(start, _)| {
                let rest = &code[start + 3..];
                rest.find('"').map(|end| rest[..end].to_string())
            })
            .collect()
    };
    let mut reachable: HashSet<String> = HashSet::default();
    let mut queue = vec![entry.filename.clone()];
    while let Some(filename) = queue.pop() {
        if !reachable.insert(filename.clone()) {
            continue;
        }
        let Some(module) = executable
            .modules
            .iter()
            .find(|module| module.filename == filename)
        else {
            continue;
        };
        queue.extend(imports_of(&module.code));
    }

    let probe_host = executable
        .modules
        .iter()
        .find(|module| module.code.contains("registerPolyfill"))
        .expect("the effectful singleton must be emitted somewhere");
    assert!(
        reachable.contains(&probe_host.filename),
        "the module holding the side-effectful initializer must be reachable from the entry, \
         or the split output never runs it; it landed unreachable in {} \
         (reachable: {} of {} modules)",
        probe_host.filename,
        reachable.len(),
        executable.modules.len()
    );
}

fn distant_write_hub_fixture() -> &'static str {
    r#"
        var alpha = 0;
        function bumpAlpha() { alpha += 1; return alpha; }
        function alphaView() { return bumpAlpha(); }

        function a1() { return 1; }
        function a2() { return a1() + 1; }
        function a3() { return a2() * 2; }
        function a4() { return a3() + 3; }
        function a5() { return a4() - 1; }

        function b1() { return 7; }
        function b2() { return b1() + 10; }
        function b3() { return b2() * 20; }
        function b4() { return b3() + 30; }
        function b5() { return b4() - 10; }

        function runtimeHub() { alpha += 1; omega += 1; return alpha + omega; }
        var omega = 0;
        function omegaView() { return omega; }

        const total = alphaView() + omegaView() + runtimeHub() + a5() + b5();
        console.log(total);
    "#
}

#[test]
fn direct_inspect_skips_distant_cross_write_merges() {
    let result = split_scope_hoisted_with_mode(
        distant_write_hub_fixture(),
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("inspect mode should split the hub fixture");
    let owner = result
        .modules
        .iter()
        .find(|module| module.code.contains("var alpha"))
        .expect("one module should own the distant mutable binding");
    assert!(
        !owner.code.contains("runtimeHub"),
        "a distant runtime hub must not glue onto the mutable owner in a direct asset:\n{}",
        owner.code
    );
    assert!(
        owner.code.contains("bumpAlpha"),
        "the adjacent writer must stay with its mutable owner:\n{}",
        owner.code
    );
}

#[test]
fn direct_inspect_keeps_adjacent_cross_write_merges() {
    let result = split_scope_hoisted_with_mode(
        distant_write_hub_fixture(),
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("inspect mode should split the hub fixture");
    let hub = result
        .modules
        .iter()
        .find(|module| module.code.contains("runtimeHub"))
        .expect("one module should hold the runtime hub");
    assert!(
        hub.code.contains("var omega"),
        "a touching writer/owner pair remains same-module evidence:\n{}",
        hub.code
    );
}

#[test]
fn inspect_entry_imports_only_unreachable_clusters_with_effects() {
    for (effect, imports_group) in [("track(c4());", true), ("", false)] {
        // Nothing reads the `c` group, so no symbol link leads to it.
        let input = two_group_fixture("function b1() { return 10; }").replace(
            "const k =",
            &format!(
                r#"function c1() {{ return 5; }}
                function c2() {{ return c1() + 1; }}
                function c3() {{ return c2() + 2; }}
                function c4() {{ return c3() + 3; }}
                {effect}
                const k ="#
            ),
        );
        for origin in [
            ScopeHoistSource::DirectAsset,
            ScopeHoistSource::NestedModule,
        ] {
            let modules = split_scope_hoisted_with_mode(
                &input,
                ScopeHoistRenderMode::Inspect,
                origin,
                crate::unpacker::SourcePositions::Discard,
            )
            .expect("the fixture should split")
            .modules;
            let group = modules
                .iter()
                .find(|module| module.code.contains("function c1"))
                .expect("one module should hold the group");
            assert!(!group.is_entry);
            assert_eq!(group.code.contains("track("), imports_group);
            let entry = modules
                .iter()
                .find(|module| module.is_entry)
                .expect("the split should have an entry");
            assert_eq!(
                entry
                    .code
                    .contains(&format!("import \"./{}\";", group.filename)),
                imports_group,
                "{}",
                entry.code
            );
        }
    }
}

#[test]
fn nested_inspect_keeps_component_cap_merges() {
    // The same small write component that the adjacency policy splits stays
    // merged on the nested path, where measured contiguity is too weak to
    // trust item order.
    let input =
        cross_write_component_fixture(INSPECT_MAX_CROSS_WRITE_COMPONENT_CLUSTERS.saturating_sub(1));
    let nested = split_scope_hoisted_with_mode(
        &input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::NestedModule,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the fixture should split on the nested path");
    let nested_writer = nested
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("nested output should contain the writer");
    assert!(
        nested_writer.code.contains("var state0"),
        "an at-limit write component stays merged on the nested path:\n{}",
        nested_writer.code
    );

    let direct = split_scope_hoisted_with_mode(
        &input,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the fixture should split on the direct path");
    let direct_writer = direct
        .modules
        .iter()
        .find(|module| module.code.contains("function mutateAll"))
        .expect("direct output should contain the writer");
    assert!(
        !direct_writer.code.contains("var state0"),
        "the same non-adjacent component splits on the direct path:\n{}",
        direct_writer.code
    );
}

fn exported_name_collision_fixture(helper_export: &str) -> String {
    [
        r#"
            function b(list, item) { return list.concat([item]); }
            console.log(b([], 0));
            function q1() { return 1; }
            function q2() { return q1() + 1; }
            function q3() { return q2() * 2; }
            function q4() { return q3() + 5; }
            function qM() { return q4(); }
            function c1(x) { return b(x, 1); }
            function c2(x) { return b(c1(x), 2); }
            function c3(x) { return b(c2(x), 3); }
            function c4(x) { return b(c3(x), 4); }
            function c5(x) { return b(c4(x), 5); }
        "#,
        helper_export,
    ]
    .join("\n")
}

/// The Inspect split of a direct asset. Its entry keeps code, so chunks import
/// from it.
fn split_inspect(source: &str) -> Vec<(String, String, bool)> {
    split_scope_hoisted_with_mode(
        source,
        ScopeHoistRenderMode::Inspect,
        ScopeHoistSource::DirectAsset,
        crate::unpacker::SourcePositions::Discard,
    )
    .expect("the source should split")
    .modules
    .into_iter()
    .map(|module| (module.filename, module.code, module.is_entry))
    .collect()
}

fn module_code<'a>(modules: &'a [(String, String, bool)], filename: &str) -> &'a str {
    &modules
        .iter()
        .find(|(name, _, _)| name == filename)
        .unwrap_or_else(|| panic!("missing {filename} in {modules:#?}"))
        .1
}

#[test]
fn synthesized_export_avoids_an_export_name_the_module_already_uses() {
    // `b` is exported as `qM`, so the chunk that needs the local `b` must
    // import it under a different export name.
    let source = exported_name_collision_fixture("export { qM as b };");
    let modules = split_inspect(&source);
    let entry = module_code(&modules, "entry.js");
    assert!(
        entry.contains("export { qM as b };") && entry.contains("export { b as b$2 };"),
        "entry should keep its own `b` export and add an alias:\n{entry}"
    );
    assert!(
        !entry.contains("export function b"),
        "entry must not export the helper as `b`:\n{entry}"
    );
    let consumer = module_code(&modules, "chunk_c1.js");
    assert!(
        consumer.contains("import { b$2 as b } from \"./entry.js\";"),
        "consumer should import the helper through the alias:\n{consumer}"
    );

    // The Executable entry exports nothing that a chunk imports, so the chunk
    // that declares the helper exports it under its own name.
    let modules = split_valid(&source);
    let entry = module_code(&modules, "entry.js");
    assert!(entry.contains("export { qM as b };"), "{entry}");
    let consumer = module_code(&modules, "chunk_c1.js");
    assert!(consumer.contains("import { b } from"), "{consumer}");
}

#[test]
fn synthesized_export_reuses_an_existing_export_of_the_same_binding() {
    let modules = split_inspect(&exported_name_collision_fixture("export { b };"));
    let entry = module_code(&modules, "entry.js");
    assert_eq!(
        entry.matches("export").count(),
        1,
        "entry should export `b` once:\n{entry}"
    );
    let consumer = module_code(&modules, "chunk_c1.js");
    assert!(
        consumer.contains("import { b } from \"./entry.js\";"),
        "consumer should import the existing export:\n{consumer}"
    );
}

#[test]
fn export_and_import_names_are_not_local_references() {
    // `q2`, `q3`, and `q4` below name bindings of other modules or the
    // exported name, never the chunk's locals, so the entry imports only `qM`.
    let modules = split(&exported_name_collision_fixture(
        r#"
            import { q2 as other } from "./dep.js";
            export { qM as q3 };
            export { q4 as again } from "./dep.js";
            console.log(other);
        "#,
    ))
    .expect("should split");
    let entry = module_code(&modules, "entry.js");
    assert!(
        entry.contains("import { qM } from \"./chunk_q1.js\";"),
        "entry should import only `qM` from the chunk:\n{entry}"
    );
}

/// Whether the second item of a file that starts with `var a = 1;` has a
/// reference edge and a write edge to that declaration.
fn edges_to_top_level_a(item: &str) -> (bool, bool) {
    let trace = trace_scope_hoisted(&format!("var a = 1;\n{item}"))
        .unwrap_or_else(|| panic!("should parse:\n{item}"));
    let item = &trace.items[1];
    (
        item.referenced_items.contains(&0),
        item.written_items.contains(&0),
    )
}

#[test]
fn local_binding_of_a_top_level_name_makes_no_edge() {
    // Each row: an item that binds `a` itself, the same item without that
    // binding, and whether the second one writes the top-level `a`.
    for (local, free, writes) in [
        (
            "function f(a) { return () => a; }",
            "function f(b) { return () => a; }",
            false,
        ),
        (
            "function f() { var a = 0; return v => (a += v); }",
            "function f() { var b = 0; return v => (a += v); }",
            true,
        ),
        (
            "function f(x) { var a = 0; return x ? v => (a += v) : v => (a -= v); }",
            "function f(x) { var b = 0; return x ? v => (a += v) : v => (a -= v); }",
            true,
        ),
        (
            "function f(g) { var a = 0, b = 1; return g(b, v => (a += v)); }",
            "function f(g) { var b = 1; return g(b, v => (a += v)); }",
            true,
        ),
        (
            "function f() { var a = 0; function g() { return 1; } return a; }",
            "function f() { var b = 0; function g() { return 1; } return a; }",
            false,
        ),
        (
            "function f() { function g() { a = 2; } var a; return g; }",
            "function f() { function g() { a = 2; } var b; return g; }",
            true,
        ),
        (
            "function f() { const g = () => { a = 2; }; let a; return g; }",
            "function f() { const g = () => { a = 2; }; let b; return g; }",
            true,
        ),
        (
            "class C { constructor(a) { this.b = a; } }",
            "class C { constructor(b) { this.b = a; } }",
            false,
        ),
        (
            "function f() { for (var a = 0; a < 3; a++); return a; }",
            "function f() { for (var b = 0; a < 3; a++); return b; }",
            true,
        ),
        (
            "function f() { return function a() { return a; }; }",
            "function f() { return function b() { return a; }; }",
            false,
        ),
        (
            "function f() { try {} catch (a) { return a; } }",
            "function f() { try {} catch (b) { return a; } }",
            false,
        ),
        (
            "function f({ a }) { return a; }",
            "function f({ a: b }) { return a; }",
            false,
        ),
        (
            "function f({ a = 1 } = {}) { return a; }",
            "function f({ b = a } = {}) { return b; }",
            false,
        ),
        (
            "function f(o) { let { a, ...r } = o; return () => { a = r; }; }",
            "function f(o) { let { b, ...r } = o; return () => { a = r; }; }",
            true,
        ),
        (
            "function f() { return a(); function a() {} }",
            "function f() { return a(); function b() {} }",
            false,
        ),
        (
            "function f() { if (1) { var a = 2; } return a; }",
            "function f() { if (1) { var b = 2; } return a; }",
            false,
        ),
        (
            "function f() { return { m(a) { return a; }, set s(a) { this.x = a; } }; }",
            "function f() { return { m(b) { return a; }, set s(b) { this.x = a; } }; }",
            false,
        ),
        // Further binding forms.
        (
            "function f(...a) { return () => a; }",
            "function f(...b) { return () => a; }",
            false,
        ),
        (
            "function f() { return new a(); class a {} }",
            "function f() { return new a(); class b {} }",
            false,
        ),
        (
            "function f() { a: for (;;) { break a; } }",
            "function f() { b: for (;;) { a; break b; } }",
            false,
        ),
    ] {
        assert_eq!(edges_to_top_level_a(local), (false, false), "{local}");
        assert_eq!(edges_to_top_level_a(free), (true, writes), "{free}");
    }
}

#[test]
fn jsx_element_name_makes_no_edge() {
    assert_eq!(
        edges_to_top_level_a("function f() { return <a />; }"),
        (false, false)
    );
}

#[test]
fn reference_outside_the_scope_of_a_local_keeps_its_edge() {
    for item in [
        // A parameter default does not see the body's declarations.
        "function f(x = a) { var a; return x; }",
        "var f = (x = a) => { var a; return x; };",
        "class C { constructor(x = a) { var a; } }",
        // A binding ends with its block, function, or class.
        "function f() { { let a; } return a; }",
        "function f() { { function a() {} } return a; }",
        "function f() { try {} catch (a) {} return a; }",
        "function f() { do { let a; } while (a); }",
        "class C { static { var a; } m() { return a; } }",
        // A class field or a property key binds no variable.
        "class C { a = 1; b = a; }",
        "class C { [a]() {} }",
        "class C { static { this.b = a; } }",
        "var o = { a };",
        "var o = { [a]: 1 };",
        "function f() { return typeof a; }",
        "function f(t) { return t`x${a}y`; }",
        "function f() { a.b = 1; }",
        "function f() { return <a.b />; }",
        "export { a as b };",
    ] {
        assert_eq!(edges_to_top_level_a(item), (true, false), "{item}");
    }
    for item in [
        "function f() { a++; }",
        "function f() { (a)++; }",
        "function f() { (a) = 2; }",
        "function f() { a ||= 2; }",
        "function f() { ({ a } = {}); }",
        "function f() { ({ a = 1 } = {}); }",
        "function f() { ({ b: a, ...this.c } = {}); }",
        "function f() { [, ...a] = []; }",
        "function f() { [(a)] = []; }",
        "function f(o) { for (a in o); }",
        "function f(o) { for ({ a } of o); }",
        "a = 2;",
    ] {
        assert_eq!(edges_to_top_level_a(item), (true, true), "{item}");
    }
}

#[test]
fn captured_local_write_does_not_join_the_owner_of_the_same_name() {
    let input = two_group_fixture("function b1() { var a5 = 0; return v => (a5 += v); }");
    assert_splits(
        &input,
        "a write to a captured local should not merge the groups",
    );
}

/// Five functions that form one group, the last one exposing `name`.
fn segment_group(name: &str) -> String {
    format!(
        "function {name}1() {{ return 1; }}\n\
         function {name}2() {{ return {name}1(); }}\n\
         function {name}3() {{ return {name}2(); }}\n\
         function {name}4() {{ return {name}3(); }}\n\
         function {name}() {{ return {name}4(); }}\n"
    )
}

/// The code of the one module that contains `needle`.
fn module_containing<'a>(modules: &'a [(String, String, bool)], needle: &str) -> &'a str {
    let found = modules
        .iter()
        .filter(|(_, code, _)| code.contains(needle))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{needle} in {modules:#?}");
    &found[0].1
}

/// The `./…` specifiers a module imports, in order.
fn relative_imports(code: &str) -> Vec<&str> {
    code.lines()
        .filter(|line| line.starts_with("import "))
        .filter_map(|line| line.split('"').nth(1))
        .filter(|specifier| specifier.starts_with("./"))
        .collect()
}

fn split_valid(source: &str) -> Vec<(String, String, bool)> {
    let modules = split(source).expect("the source should split");
    assert_valid_modules(&modules);
    assert!(
        modules.last().expect("modules exist").2,
        "the entry comes last"
    );
    modules
}

#[test]
fn executable_entry_loads_every_segment_in_source_order() {
    let source = format!(
        "{}globalThis.seen = 1;\n{}globalThis.seen += 1;\n{}console.log(a(), c());\nexport {{ b }};",
        segment_group("a"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    assert!(chunks[0].1.contains("globalThis.seen = 1"));
    assert!(chunks[1].1.contains("globalThis.seen += 1"));
    assert!(chunks[2].1.contains("console.log(a(), c())"));
    // The entry holds none of the input's code, only links.
    assert_eq!(
        entry.1.trim(),
        "import \"./chunk_a1.js\";\n\
         import { b } from \"./chunk_b1.js\";\n\
         import \"./chunk_c1.js\";\n\
         export { b };"
    );
}

#[test]
fn executable_segments_join_across_a_forward_reference_in_a_function_body() {
    let source = format!(
        "function early() {{ return late; }}\nfunction early2() {{ return early(); }}\n{}\
         {}const late = b();\n{}console.log(early2(), c());",
        segment_group("a"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    assert_eq!(modules.len(), 3);
    assert!(modules[0].1.contains("function early()"));
    assert!(modules[0].1.contains("const late = b()"));
    assert!(relative_imports(&modules[0].1).is_empty());
}

#[test]
fn executable_entry_exports_declarations_of_earlier_segments() {
    let source = format!(
        "{}export const first = a();\n{}export default class Shape {{ size() {{ return b(); }} }}\n\
         {}console.log(new Shape(), c());",
        segment_group("a"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    assert!(chunks
        .iter()
        .any(|(_, code, _)| code.contains("first = a()")));
    assert!(chunks
        .iter()
        .any(|(_, code, _)| code.contains("class Shape")));
    assert!(
        entry.1.contains("export { Shape as default }"),
        "{}",
        entry.1
    );
    assert!(entry.1.contains("export { first }"), "{}", entry.1);
    assert!(
        chunks.iter().all(|(_, code, _)| !code.contains("default")),
        "only the entry exports the input's default"
    );
}

#[test]
fn executable_entry_requests_external_modules_before_segments() {
    let source = format!(
        "import {{ one, two, unused }} from \"lib\";\n{}log(one);\n{}import \"setup\";\n\
         export {{ x }} from \"other\";\nimport whole from \"whole\";\n\
         console.log(a(), b(), whole);\nexport {{ two }};",
        segment_group("a"),
        segment_group("b")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    // A binding that only a segment uses is imported there; the entry still
    // evaluates its module at the input's place.
    assert_eq!(
        entry.1.trim(),
        "import { two, unused } from \"lib\";\n\
         import \"setup\";\n\
         import \"other\";\n\
         import \"whole\";\n\
         import \"./chunk_a1.js\";\n\
         import \"./chunk_b1.js\";\n\
         export { x } from \"other\";\n\
         export { two };"
    );
    assert!(chunks[0].1.contains("import { one } from \"lib\""));
    assert!(chunks[1].1.contains("import whole from \"whole\""));
}

#[test]
fn executable_entry_keeps_everything_after_a_top_level_await() {
    let source = format!(
        "{}{}await a();\n{}console.log(b(), c());",
        segment_group("a"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|(_, code, _)| !code.contains("await")));
    assert!(entry.1.contains("await a()") && entry.1.contains("function c1()"));
    assert!(!entry.1.contains("function b1()"), "{}", entry.1);
}

#[test]
fn executable_entry_keeps_an_unnamed_default_export() {
    let source = format!(
        "{}{}console.log(a());\nexport default a() + b();",
        segment_group("a"),
        segment_group("b")
    );
    let modules = split_valid(&source);
    let (entry, chunks) = modules.split_last().unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(chunks[1].1.contains("console.log(a())"));
    assert!(entry.1.contains("export default a() + b()"), "{}", entry.1);
    assert!(!entry.1.contains("console.log"), "{}", entry.1);

    // One group beside an entry that declares nothing is no split.
    let source = format!(
        "{}{}export default a();",
        segment_group("a"),
        segment_group("b").replace("return 1;", "return a();")
    );
    assert_does_not_split(&source, "the program is one group");
}

#[test]
fn executable_split_declines_a_top_level_using_declaration() {
    let source = format!(
        "{}using handle = a();\n{}console.log(b(), handle);",
        segment_group("a"),
        segment_group("b")
    );
    assert_does_not_split(&source, "the resource outlives its segment");
}

#[test]
fn executable_split_divides_merged_declarators_and_sequences() {
    // One `var` list and one sequence span the boundary between two groups.
    let arrows = |name: &str| {
        format!(
            "{name}1 = () => 1, {name}2 = () => {name}1(), {name}3 = () => {name}2(), \
             {name} = () => {name}3()"
        )
    };
    let source = format!(
        "var {}, {};\na(), globalThis.ready = b(), function () {{ b(); }}();\n{}{}\
         console.log(a(), c(), d());",
        arrows("a"),
        arrows("b"),
        segment_group("c"),
        segment_group("d"),
    );
    let modules = split_valid(&source);
    let holder = |needle: &str| {
        modules
            .iter()
            .position(|(_, code, _)| code.contains(needle))
            .unwrap_or_else(|| panic!("no module holds {needle}"))
    };
    assert_eq!(holder("a2 = "), 0);
    assert_eq!(holder("b2 = "), 1);
    assert_eq!(holder("globalThis.ready = "), 1);
    assert!(
        modules[1].1.contains("(function() {"),
        "a function that now begins a statement needs parentheses:\n{}",
        modules[1].1
    );
}

#[test]
fn executable_split_keeps_declarations_in_loop_heads_and_exports_whole() {
    let source = format!(
        "{}for (var i = 0, n = a(); i < n; i++) globalThis.loop = i;\n\
         export const one = a(), two = one + 1;\n{}console.log(b(), i, two);",
        segment_group("a"),
        segment_group("b")
    );
    let modules = split_valid(&source);
    assert!(modules[0].1.contains("for(var i = 0, n = a(); i < n; i++)"));
    assert!(modules[0]
        .1
        .contains("export const one = a(), two = one + 1"));
}

/// The module that declares `function name`.
fn module_declaring<'a>(modules: &'a [(String, String, bool)], name: &str) -> &'a str {
    let pattern = format!("function {name}(");
    let found = modules
        .iter()
        .filter(|(_, code, _)| code.contains(&pattern) || code.contains(&format!("* {name}(")))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{name} in {modules:#?}");
    &found[0].1
}

#[test]
fn function_declaration_moves_to_the_first_segment_that_needs_it() {
    // `a` calls `late`, which calls `later`: both move. The statement that
    // sets a property of `late` keeps its place and stays with the
    // declarations before it.
    let source = format!(
        "{}{}{}function late() {{ return later(); }}\n\
         async function* later() {{ yield late.size; }}\n\
         late.size = c();\nconsole.log(b(), late);",
        segment_group("a").replace("return 1;", "return late;"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    assert_eq!(modules.len(), 4, "{modules:#?}");
    for name in ["late", "later"] {
        assert!(module_declaring(&modules, name).contains("function a1("));
    }
    let writer = module_containing(&modules, "late.size = c();");
    assert!(writer.contains("import { late }"), "{writer}");
    assert!(writer.contains("function c1("), "{writer}");
}

#[test]
fn moved_exported_function_is_exported_from_the_entry() {
    let source = format!(
        "{}{}export function late() {{ return 2; }}\n{}console.log(b(), c());",
        segment_group("a").replace("return 1;", "return late();"),
        segment_group("b"),
        segment_group("c")
    );
    let modules = split_valid(&source);
    assert_eq!(modules.len(), 4, "{modules:#?}");
    assert!(module_declaring(&modules, "late").contains("function a1("));
    let entry = &modules.last().unwrap().1;
    assert!(entry.contains("export { late }"), "{entry}");
}

#[test]
fn moved_function_joins_the_segments_up_to_a_value_it_reads() {
    // `late` reads `limit`, which exists only from the third group on.
    let source = format!(
        "{}{}{}const limit = c();\nfunction late() {{ return limit; }}\n{}console.log(b(), d());",
        segment_group("a").replace("return 1;", "return late();"),
        segment_group("b"),
        segment_group("c"),
        segment_group("d")
    );
    let modules = split_valid(&source);
    assert_eq!(modules.len(), 3, "{modules:#?}");
    let first = module_declaring(&modules, "late");
    assert!(first.contains("limit = c()") && first.contains("function a1("));
    assert!(modules[1].1.contains("function d1("));
}

#[test]
fn only_an_unassigned_function_declaration_moves() {
    for (declaration, moves) in [
        ("function late() { return 2; }", true),
        // The name inside belongs to the declaration itself.
        ("function late() { late = () => 2; return late(); }", true),
        ("function late() { return 2; }\nlate = b;", false),
        ("var late = function() { return 2; };", false),
        ("class late {}", false),
        ("let late; { function inner() {} late = inner; }", false),
    ] {
        let source = format!(
            "{}{}{declaration}\n{}console.log(b(), c());",
            segment_group("a").replace("return 1;", "return late;"),
            segment_group("b"),
            segment_group("c")
        );
        let modules = split_valid(&source);
        let joined = module_declaring(&modules, "a1").contains("function b1(");
        assert_eq!(joined, !moves, "{declaration}: {modules:#?}");
    }
}

#[test]
fn executable_entry_keeps_the_commonjs_exports_of_the_input() {
    let source = format!(
        "{}{}module.exports.first = a;\nfunction last() {{ return b(); }}\nexports.last = last;",
        segment_group("a"),
        segment_group("b")
    );
    let modules = split(&source).expect("the source should split");
    assert_eq!(modules.len(), 3, "{modules:#?}");
    for (filename, code, is_entry) in &modules {
        assert_eq!(code.contains("exports."), *is_entry, "{filename}:\n{code}");
    }
    let entry = &modules.last().unwrap().1;
    assert!(
        entry.contains("import { a } from \"./chunk_a1.js\""),
        "{entry}"
    );
}

#[test]
fn executable_entry_keeps_exports_written_by_a_declaration_or_define_property() {
    for statement in [
        "var api = module.exports = { first: a, last: b };",
        "Object.defineProperty(exports, \"last\", { enumerable: true, get: function() { return b; } });",
        "0, exports.last = b;",
    ] {
        let source = format!("{}{}{statement}", segment_group("a"), segment_group("b"));
        let modules = split(&source).expect("the source should split");
        for (filename, code, is_entry) in &modules {
            assert_eq!(
                code.contains("exports"),
                *is_entry,
                "{statement}: {filename}:\n{code}"
            );
        }
    }
}

#[test]
fn function_that_reads_the_commonjs_exports_does_not_move() {
    // `a` calls `late`, so both stay with the exports that `late` reads.
    let source = format!(
        "{}{}{}function late() {{ return module.exports.limit; }}\nmodule.exports.limit = c();",
        segment_group("b"),
        segment_group("c"),
        segment_group("a").replace("return 1;", "return late();")
    );
    let modules = split(&source).expect("the source should split");
    assert_eq!(modules.len(), 3, "{modules:#?}");
    let entry = &modules.last().unwrap().1;
    assert!(
        entry.contains("function late(") && entry.contains("function a1("),
        "{entry}"
    );
}

#[test]
fn module_probes_and_local_exports_stay_in_their_segment() {
    for statement in [
        // Only tells whether CommonJS is there.
        "globalThis.cjs = typeof module;",
        "(function(module, exports) { module.exports = exports; })({}, {});",
        // A library bundled into the input asks where it runs.
        "if (typeof module === \"object\") module.exports = a;",
        "var root = typeof exports == \"object\" && exports && !exports.nodeType && exports;",
    ] {
        let source = format!(
            "{}{statement}\n{}{}",
            segment_group("a"),
            segment_group("b"),
            segment_group("c")
        );
        let modules = split_valid(&source);
        assert_eq!(modules.len(), 4, "{statement}: {modules:#?}");
        let entry = &modules.last().unwrap().1;
        assert!(
            !entry.contains("module") && !entry.contains("exports"),
            "{statement}:\n{entry}"
        );
    }
}
