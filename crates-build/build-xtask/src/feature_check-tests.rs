use super::{ring_tree_violations, serde_json_preserve_order_violations};

#[test]
fn detects_preserve_order_on_serde_json() {
    let bad = br#"{
        "resolve": {
            "nodes": [
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#serde_json@1.0.140",
                    "features": ["std", "float_roundtrip", "preserve_order"]
                }
            ]
        }
    }"#;
    let violations = serde_json_preserve_order_violations(bad).expect("valid metadata");
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("preserve_order"));

    let good = br#"{
        "resolve": {
            "nodes": [
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#serde_json@1.0.140",
                    "features": ["std", "float_roundtrip"]
                }
            ]
        }
    }"#;
    assert!(
        serde_json_preserve_order_violations(good)
            .expect("valid metadata")
            .is_empty()
    );
}

#[test]
fn detects_ring_in_normal_dependency_tree() {
    let bad = "runvil-agent v0.3.0\nring v0.17.8\nserde v1.0.230\n";
    let violations = ring_tree_violations(bad);
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("ring"));
    assert!(violations[0].contains("0.17.8"));

    let good = "runvil-agent v0.3.0\naws-lc-rs v1.13.0\nserde v1.0.230\n";
    assert!(ring_tree_violations(good).is_empty());
}
