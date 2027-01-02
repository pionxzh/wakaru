use crate::common::assert_eq_normalized;
use wakaru_core::{decompile, DecompileOptions};

const DECODER: &str = r#"function(p,a,c,k,e,r){e=function(c){return(c<a?'':e(parseInt(c/a)))+((c=c%a)>35?String.fromCharCode(c+29):c.toString(36))};if(!''.replace(/^/,String)){while(c--)r[e(c)]=k[c]||e(c);k=[function(e){return r[e]}];e=function(){return'\\w+'};c=1};while(c--)if(k[c])p=p.replace(new RegExp('\\b'+e(c)+'\\b','g'),k[c]);return p}"#;
const DECODER_2: &str = r#"function(p,a,c,k,e,d){e=function(c){return(c<a?'':e(parseInt(c/a)))+((c=c%a)>35?String.fromCharCode(c+29):c.toString(36))};if(!''.replace(/^/,String)){while(c--){d[e(c)]=k[c]||e(c)}k=[function(e){return d[e]}];e=function(){return'\\w+'};c=1};while(c--){if(k[c]){p=p.replace(new RegExp('\\b'+e(c)+'\\b','g'),k[c])}}return p}"#;

fn wrapper(args: &str) -> String {
    format!("eval({DECODER}({args},0,{{}}));")
}

fn output(source: &str) -> String {
    decompile(source, DecompileOptions::default()).unwrap().code
}

#[test]
fn recovers_then_unminifies() {
    let packed = wrapper("'0.1(!2);',3,3,'console|log|0'.split('|')");
    assert_eq_normalized(&output(&packed), &output("console.log(true);"));
}

#[test]
fn uppercase_base62_token() {
    let dictionary = format!("{}alert", "|".repeat(36));
    let packed = wrapper(&format!("'A();',62,37,'{dictionary}'.split('|')"));
    assert_eq_normalized(&output(&packed), &output("alert();"));
}

#[test]
fn empty_slot_keeps_its_token() {
    let packed = wrapper("'0(1);',2,2,'alert|'.split('|')");
    assert_eq_normalized(&output(&packed), &output("alert(1);"));
}

#[test]
fn preserves_unrecognized_or_invalid_inputs() {
    for packed in [
        wrapper("'0();',2,1,'alert'.split('|')").replace("c+29", "c+28"),
        wrapper("'0();',2,1,'alert'.split('|')").replace("return r[e]", "return d[e]"),
        wrapper("'0();',2,1,getDictionary()"),
        wrapper("'0();',2,1,'if'.split('|')"),
    ] {
        assert!(output(&packed).contains("eval("), "{packed}");
    }
}

#[test]
fn recovers_braced_decoder_and_standard_encoders() {
    let packed = wrapper("'0(1);',2,2,'alert|'.split('|')").replace(DECODER, DECODER_2);
    assert_eq_normalized(&output(&packed), &output("alert(1);"));
    let encoder = DECODER
        .split_once("e=")
        .unwrap()
        .1
        .split_once(';')
        .unwrap()
        .0;
    for (replacement, radix, token, index) in [
        ("String", 10, "10", 10),
        ("function(c){return c.toString(a)}", 16, "10", 16),
        ("function(c){return c.toString(36)}", 36, "z", 35),
    ] {
        let dict = format!("{}alert", "|".repeat(index));
        let packed = wrapper(&format!(
            "'{token}();',{radix},{},'{dict}'.split('|')",
            index + 1
        ))
        .replace(encoder, replacement);
        assert_eq_normalized(&output(&packed), &output("alert();"));
        assert!(output(&packed.replace(&format!(",{radix},"), ",62,")).contains("eval("));
    }
}

#[test]
fn preserves_wrapper_when_any_word_has_no_slot() {
    for token in ["2", "foo", "01", "_x", "toString"] {
        let packed = wrapper(&format!("'0({token});',3,2,'console|log'.split('|')"));
        assert!(output(&packed).contains("eval("), "{token}");
    }
}
