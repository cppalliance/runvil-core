//! JSON through the disabled untrusted envelope.

use super::*;

#[test]
fn a_body_after_a_blank_line_decodes_after_the_header() {
    let vm = json_vm();
    let (key, ok): (String, bool) = vm.eval(
        r#"local r = untrusted('url: https://example.com/data.json\ntruncated: false\nextraction: plain\n\n{"key":"value","nested":{"ok":true}}')
local data = json.decode(r:match('\n\n(.*)$'))
return data.key, data.nested.ok"#,
    );
    assert_eq!((key.as_str(), ok), ("value", true));
}

#[test]
fn a_whole_body_decodes_directly() {
    let vm = json_vm();
    let (query, count, marked): (String, i64, bool) = vm.eval(
        r#"local r = untrusted('{"query":"rust","results":[]}')
local data = json.decode(r)
return data.query, #data.results, getmetatable(data.results) == false"#,
    );
    assert_eq!(
        (query.as_str(), count, marked),
        ("rust", 0, true),
        "`results` decodes to an empty marked list"
    );
}

#[test]
fn markup_in_a_body_decodes_verbatim() {
    let vm = json_vm();
    let html: String = vm.eval(
        r#"local r = untrusted('{"html":"<b>hi</b>"}')
return json.decode(r).html"#,
    );
    assert_eq!(html, "<b>hi</b>");
}
