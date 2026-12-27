//! Ownership checks for argument declarations decoded from YAML.

use super::*;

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
