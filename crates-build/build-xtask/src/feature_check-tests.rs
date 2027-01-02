use super::{
    diff_features, extract_feature_snapshot, parse_baseline, ring_tree_violations,
    serde_json_preserve_order_violations, serialize_baseline,
};

fn sample_metadata() -> &'static [u8] {
    br#"{
        "packages": [
            { "id": "path+file:///workspace/crates/app#0.1.0", "name": "app" },
            { "id": "path+file:///workspace/crates/lib-a#0.1.0", "name": "lib-a" },
            { "id": "registry+https://github.com/rust-lang/crates.io-index#mid@1.0.0", "name": "mid" },
            { "id": "registry+https://github.com/rust-lang/crates.io-index#leaf@2.0.0", "name": "leaf" },
            { "id": "registry+https://github.com/rust-lang/crates.io-index#bare@0.1.0", "name": "bare" }
        ],
        "workspace_members": [
            "path+file:///workspace/crates/app#0.1.0",
            "path+file:///workspace/crates/lib-a#0.1.0"
        ],
        "resolve": {
            "nodes": [
                {
                    "id": "path+file:///workspace/crates/app#0.1.0",
                    "features": ["default"],
                    "dependencies": [
                        "registry+https://github.com/rust-lang/crates.io-index#mid@1.0.0"
                    ]
                },
                {
                    "id": "path+file:///workspace/crates/lib-a#0.1.0",
                    "features": [],
                    "dependencies": [
                        "registry+https://github.com/rust-lang/crates.io-index#leaf@2.0.0",
                        "registry+https://github.com/rust-lang/crates.io-index#bare@0.1.0"
                    ]
                },
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#mid@1.0.0",
                    "features": ["std"],
                    "dependencies": [
                        "registry+https://github.com/rust-lang/crates.io-index#leaf@2.0.0"
                    ]
                },
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#leaf@2.0.0",
                    "features": ["alloc", "std"],
                    "dependencies": []
                },
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#bare@0.1.0",
                    "features": [],
                    "dependencies": []
                }
            ]
        }
    }"#
}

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

#[test]
fn matching_baseline_passes() {
    let snapshot = extract_feature_snapshot(sample_metadata()).expect("valid snapshot");
    // Workspace members and zero-feature crates are omitted.
    assert!(!snapshot.features.contains_key("app"));
    assert!(!snapshot.features.contains_key("lib-a"));
    assert!(!snapshot.features.contains_key("bare"));

    let serialized = serialize_baseline(&snapshot.features).expect("valid baseline JSON");
    let roundtrip = parse_baseline(serialized.as_bytes()).expect("valid baseline JSON");
    assert!(diff_features(&roundtrip, &snapshot.features, &snapshot.blast_radius).is_empty());
}

#[test]
fn added_feature_fails_with_blast_radius() {
    let snapshot = extract_feature_snapshot(sample_metadata()).expect("valid snapshot");
    let baseline = parse_baseline(
        br#"{
            "leaf": ["std"],
            "mid": ["std"]
        }"#,
    )
    .expect("valid baseline");

    let diffs = diff_features(&baseline, &snapshot.features, &snapshot.blast_radius);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].crate_name, "leaf");
    assert_eq!(diffs[0].added, vec!["alloc"]);
    assert!(diffs[0].removed.is_empty());
    assert_eq!(diffs[0].dependents, vec!["app", "lib-a"]);

    let rendered = diffs[0].to_string();
    assert!(rendered.contains("leaf: +[alloc]"));
    assert!(rendered.contains("app, lib-a"));
}

#[test]
fn removed_feature_fails() {
    let snapshot = extract_feature_snapshot(sample_metadata()).expect("valid snapshot");
    let baseline = parse_baseline(
        br#"{
            "leaf": ["alloc", "serde", "std"],
            "mid": ["std"]
        }"#,
    )
    .expect("valid baseline");

    let diffs = diff_features(&baseline, &snapshot.features, &snapshot.blast_radius);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].crate_name, "leaf");
    assert!(diffs[0].added.is_empty());
    assert_eq!(diffs[0].removed, vec!["serde"]);
    assert_eq!(diffs[0].dependents, vec!["app", "lib-a"]);

    let rendered = diffs[0].to_string();
    assert!(rendered.contains("leaf: -[serde]"));
}
