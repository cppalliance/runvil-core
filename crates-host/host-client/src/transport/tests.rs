//! Shared loopback server for client tests.

/// Serves `app` on a loopback port and returns its `http://127.0.0.1:<port>` origin.
pub(crate) async fn spawn_mock(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[test]
fn apply_entry_metadata_preserves_sheet_voices_and_tri_state_images() {
    use runvil_types::{ModelDescriptor, ModelId, ModelWorkload};

    use super::{ModelsListEntry, apply_entry_metadata};

    let base = ModelDescriptor::new(
        ModelId::new("openai", "tts-1").expect("valid id"),
        "TTS",
        None,
        None,
    )
    .with_kind(ModelWorkload::Speech)
    .with_images(false)
    .with_voices(vec!["alloy".to_owned(), "echo".to_owned()]);

    // Empty wire voices and omitted wire images preserve the sheet values.
    let sparse = ModelsListEntry {
        id: "tts-1".to_owned(),
        ..ModelsListEntry::default()
    };
    let merged = apply_entry_metadata(base.clone(), sparse).expect("sparse merge succeeds");
    assert_eq!(merged.kind(), Some(ModelWorkload::Speech));
    assert_eq!(merged.images(), Some(false));
    assert_eq!(merged.voices(), ["alloy", "echo"]);

    // Non-empty wire voices and explicit wire images override the sheet values.
    let explicit = ModelsListEntry {
        id: "tts-1".to_owned(),
        images: Some(true),
        voices: vec!["nova".to_owned()],
        ..ModelsListEntry::default()
    };
    let overridden = apply_entry_metadata(base, explicit).expect("explicit merge succeeds");
    assert_eq!(overridden.images(), Some(true));
    assert_eq!(overridden.voices(), ["nova"]);
}
