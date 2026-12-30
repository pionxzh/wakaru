//! Component names taken from the file name of an imported chunk.

use super::*;

const PAGE: &str = r#"
import { d as dc, q as ob, aa as cb, X as ce, J as td } from "./vendor-vue.js";
export const _ = dc({
  __name: "Page",
  setup() {
    return () => (ob(), ce("main", null, [CHILDREN]));
  }
});
"#;

fn recover_page(imports: &str, children: &str) -> String {
    recover_page_with_imports(imports, children, |_| None)
}

fn recover_page_with_imports(
    imports: &str,
    children: &str,
    resolve_import: impl FnMut(&str) -> Option<String>,
) -> String {
    let source = format!("{imports}{}", PAGE.replace("CHILDREN", children));
    recover_source_with_imports(&source, resolve_import)
        .unwrap()
        .unwrap()
}

#[test]
fn hash_only_chunk_does_not_name_a_component() {
    for chunk in [
        "AbCd1234",
        "BcdfGhjK",
        "ABcDeFg1",
        "Ab_c1def",
        "A-BcDeFg",
        "AB-CdEfG",
        "ABCD1E2-",
        "A1234bCD2",
        "ABcd-1ef2",
    ] {
        let output = recover_page(
            &format!(r#"import {{ U, r as r_1 }} from "./{chunk}.js";"#),
            r#"(ob(), cb(U, { key: 0, title: "a" }, null, 8, ["title"]))"#,
        );
        assert!(output.contains("<U :key=\"0\" title=\"a\" />"), "{output}");
        assert!(
            output.contains(&format!("import {{ U }} from \"./{chunk}.js\";")),
            "{output}"
        );
    }
}

#[test]
fn component_of_a_hash_only_chunk_without_a_tag_name_is_dynamic() {
    let output = recover_page(
        r#"import { r as r_1 } from "./Ab1cDEf2.js";"#,
        r#"(ob(), cb(r_1, { key: 0, title: "a" }, null, 8, ["title"]))"#,
    );
    assert!(output.contains("<component :is=\"r_1\""), "{output}");
    assert!(
        output.contains("import { r as r_1 } from \"./Ab1cDEf2.js\";"),
        "{output}"
    );
}

#[test]
fn chunk_name_before_a_hash_names_its_component() {
    for (chunk, name) in [
        ("UserCard-AbCdEfGh", "UserCard"),
        ("Box-BcdfGhjK", "Box"),
        ("Settings", "Settings"),
        ("UserCard", "UserCard"),
        ("AppModal", "AppModal"),
    ] {
        let output = recover_page(
            &format!(r#"import {{ _ as __1 }} from "./{chunk}.js";"#),
            r#"(ob(), cb(__1, { key: 0, title: "a" }, null, 8, ["title"]))"#,
        );
        assert!(
            output.contains(&format!("import {{ _ as {name} }} from \"./{chunk}.js\";")),
            "{output}"
        );
        assert!(output.contains(&format!("<{name} ")), "{output}");
    }
}

#[test]
fn import_named_after_the_whole_chunk_file_drops_the_hash() {
    let output = recover_page(
        r#"import BoxBcdfGhjK from "./Box-BcdfGhjK.js";"#,
        r#"(ob(), cb(BoxBcdfGhjK, { key: 0, title: "a" }, null, 8, ["title"]))"#,
    );
    assert!(
        output.contains("import Box from \"./Box-BcdfGhjK.js\";"),
        "{output}"
    );
    assert!(output.contains("<Box "), "{output}");
}

#[test]
fn chunk_name_does_not_name_several_components() {
    let output = recover_page(
        r#"import { A, B } from "./UserCard-AbCdEfGh.js";"#,
        r#"(ob(), cb(A, { key: 0, title: "a" }, null, 8, ["title"])), (ob(), cb(B, { key: 1, title: "b" }, null, 8, ["title"]))"#,
    );
    assert!(output.contains("<A :key=\"0\""), "{output}");
    assert!(output.contains("<B :key=\"1\""), "{output}");
    assert!(!output.contains("<UserCard"), "{output}");
}

#[test]
fn chunk_name_names_the_component_beside_a_called_helper() {
    let output = recover_page(
        r#"import { U, u as u_1 } from "./UserCard-AbCdEfGh.js"; const label = u_1();"#,
        r#"(ob(), cb(U, { key: 0, title: "a" }, null, 8, ["title"]))"#,
    );
    assert!(output.contains("<UserCard "), "{output}");
}

#[test]
fn chunk_name_goes_to_the_component_that_the_chunk_names_itself() {
    let provider = r#"
const a = { __name: "UserCard", setup() {} };
const b = {};
export { a as A, b as B };
"#;
    let output = recover_page_with_imports(
        r#"import { A, B } from "./UserCard-AbCdEfGh.js";"#,
        r#"(ob(), cb(A, { key: 0, title: "a" }, null, 8, ["title"])), (ob(), cb(B, { key: 1, title: "b" }, null, 8, ["title"]))"#,
        |specifier| specifier.contains("UserCard").then(|| provider.to_string()),
    );
    assert!(output.contains("<UserCard :key=\"0\""), "{output}");
    assert!(output.contains("<B :key=\"1\""), "{output}");
}
