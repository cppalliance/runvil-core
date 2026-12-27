//! Ownership checks for argument declarations decoded from YAML.

use super::*;

#[test]
fn enum_strings_keep_their_decoded_buffers_in_declaration_order() {
    let names = [String::from("é"), String::from("alpha")];
    let original = names.each_ref().map(|s| s.as_ptr());
    let raw = RawNode {
        kind: Some(TypeWord::String),
        choices: Some(names.into_iter().map(Yaml::String).collect()),
        ..RawNode::default()
    };
    let node = raw.into_node(Place::Field).unwrap();
    let Kind::String {
        choices: Some(list),
    } = node.kind
    else {
        panic!("expected string choices");
    };
    assert_eq!(list, ["é", "alpha"]);
    assert_eq!([list[0].as_ptr(), list[1].as_ptr()], original);
}

#[test]
fn required_names_keep_their_decoded_buffers() {
    let key = String::from("enabled");
    let field = Node {
        kind: Kind::Boolean,
        description: None,
        default: None,
    };
    let fields = BTreeMap::from([(key.clone(), field)]);
    let original = key.as_ptr();
    let obj = object_node(Some(fields), Some(vec![key]), None).unwrap();
    assert_eq!(obj.required.first().unwrap().as_ptr(), original);
}
