use crate::common::{render, render_rule};
use wakaru_core::rules::UnJsx;

fn apply(input: &str) -> String {
    render_rule(input, |mark| {
        UnJsx::new_with_level(mark, wakaru_core::RewriteLevel::Standard)
    })
}

#[test]
fn string_child_trailing_space_becomes_text() {
    let input = r#"React.createElement("h2", null, "Counter: ", count)"#;
    let output = apply(input);
    assert!(
        output.contains("Counter: {count}"),
        "Expected inline JSXText for trailing-space string, got: {}",
        output
    );
}

#[test]
fn string_child_leading_space_becomes_text() {
    let input = r#"React.createElement("span", null, " hello", name)"#;
    let output = apply(input);
    assert!(
        !output.contains(r#"{" hello"}"#),
        "Expected JSXText not expression container for leading-space string, got: {}",
        output
    );
}

#[test]
fn string_child_no_special_chars_becomes_text() {
    let input = r#"React.createElement("span", null, "Hello World")"#;
    let output = apply(input);
    assert!(
        output.contains(">Hello World<"),
        "Expected JSXText for simple string, got: {}",
        output
    );
}

#[test]
fn string_child_with_braces_stays_expr() {
    let input = r#"React.createElement("span", null, "x = {y}")"#;
    let output = apply(input);
    assert!(
        output.contains(r#"{"x = {y}"}"#),
        "Expected JSXExprContainer for string with braces, got: {}",
        output
    );
}

#[test]
fn string_child_with_angle_brackets_stays_expr() {
    let input = r#"React.createElement("span", null, "<div>")"#;
    let output = apply(input);
    assert!(
        output.contains(r#"{"<div>"}"#),
        "Expected JSXExprContainer for string with angle brackets, got: {}",
        output
    );
}

#[test]
fn string_child_with_newline_stays_expr() {
    let input = r#"React.createElement("pre", null, "line1\nline2")"#;
    let output = apply(input);
    assert!(
        output.contains("{\"line1\\nline2\"}"),
        "Expected JSXExprContainer for string with newline, got: {}",
        output
    );
}

#[test]
fn empty_string_child_stays_expr() {
    let input = r#"React.createElement("span", null, "")"#;
    let output = apply(input);
    assert!(
        output.contains(r#"{""}"#),
        "Expected JSXExprContainer for empty string, got: {}",
        output
    );
}

#[test]
fn mixed_text_and_expr_children() {
    let input = r#"React.createElement("p", null, "Hello ", name, "!")"#;
    let output = apply(input);
    assert!(
        output.contains("Hello {name}!"),
        "Expected inline text around expression, got: {}",
        output
    );
}

#[test]
fn switch_to_prefix_renders_inline() {
    let input = r#"React.createElement("button", null, "Switch to ", mode)"#;
    let output = apply(input);
    assert!(
        output.contains("Switch to {mode}"),
        "Expected 'Switch to' as inline text, got: {}",
        output
    );
}

#[test]
fn string_child_with_entity_stays_expr() {
    // JSX text decodes entities, so `&lt;` as text would become `<`.
    for text in ["&lt;br&gt;", "a &amp; b", "&nbsp;", "&#60;", "&#x3C;"] {
        let output = apply(&format!(r#"React.createElement("p", null, "{text}")"#));
        assert!(
            output.contains(&format!(r#"<p>{{"{text}"}}</p>"#)),
            "Expected JSXExprContainer for {text:?}, got: {output}"
        );
    }
}

#[test]
fn string_child_with_plain_ampersand_becomes_text() {
    for text in ["a & b", "Q&A", "a && b;", "x &; y", "&a b;"] {
        let output = apply(&format!(r#"React.createElement("p", null, "{text}")"#));
        assert!(
            output.contains(&format!("<p>{text}</p>")),
            "Expected JSXText for {text:?}, got: {output}"
        );
    }
}

#[test]
fn string_child_with_whitespace_jsx_text_rewrites_stays_expr() {
    // U+2028 and U+2029 end a line of JSX text; a formatter may collapse tabs
    // and runs of spaces.
    for text in [
        r"a\u2028b",
        r"a\u2029b",
        r"a\tb",
        r"\t",
        "a  b",
        "  a",
        "a  ",
    ] {
        let output = apply(&format!(r#"React.createElement("p", null, "{text}")"#));
        assert!(
            output.contains(&format!(r#"<p>{{"{text}"}}</p>"#)),
            "Expected JSXExprContainer for {text:?}, got: {output}"
        );
    }
}

#[test]
fn string_attribute_with_entity_stays_expr() {
    for text in ["a &amp; b", "/x?a=1&lt;", "&#60;", "&#x3C;"] {
        let output = apply(&format!(
            r#"React.createElement("p", {{ title: "{text}" }})"#
        ));
        assert!(
            output.contains(&format!(r#"title={{"{text}"}}"#)),
            "Expected JSXExprContainer for {text:?}, got: {output}"
        );
    }
}

#[test]
fn string_attribute_with_plain_ampersand_stays_literal() {
    for text in ["a & b", "/x?a=1&copy=2"] {
        let output = apply(&format!(
            r#"React.createElement("p", {{ title: "{text}" }})"#
        ));
        assert!(
            output.contains(&format!(r#"title="{text}""#)),
            "Expected a plain attribute for {text:?}, got: {output}"
        );
    }
}

#[test]
fn entity_strings_keep_their_value_through_the_pipeline() {
    let input = r#"
import { jsx } from "react/jsx-runtime";
export const a = jsx("p", { title: "a &amp; b", children: "&lt;br&gt;" });
export const b = jsx("p", { title: "a & b", children: "a\u2028c" });
"#;
    let output = render(input);
    assert!(
        output.contains(r#"<p title={"a &amp; b"}>{"&lt;br&gt;"}</p>"#),
        "got: {output}"
    );
    assert!(
        output.contains(r#"<p title="a & b">{"a\u2028c"}</p>"#),
        "got: {output}"
    );
}
