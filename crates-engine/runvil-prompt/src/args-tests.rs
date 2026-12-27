//! Ownership checks for argument declarations decoded from YAML.

use super::*;

#[test]
fn both_enum_sizes_keep_order_and_stop_at_the_first_error() {
    for count in [16, 17, 1_024] {
        let names: Vec<_> = (0..count).rev().map(|n| format!("choice{n}")).collect();
        let mut listed: Vec<_> = names.iter().cloned().map(Yaml::String).collect();
        assert_eq!(string_choices(listed.clone()).unwrap(), names);
        let invalid = Yaml::Bool(false);
        let duplicate = listed[1].clone();
        listed[2] = duplicate;
        listed[3] = invalid;
        let error = string_choices(listed.clone()).unwrap_err();
        assert_eq!(error, format!("`enum` lists {:?} twice", names[1]));
        listed.swap(2, 3);
        assert!(
            string_choices(listed)
                .unwrap_err()
                .contains("lists strings")
        );
    }
}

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
