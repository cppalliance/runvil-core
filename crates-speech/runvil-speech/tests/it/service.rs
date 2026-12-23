//! Public speech-facade integration tests.

use runvil_speech::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
use runvil_speech::{ErrorCode, ErrorFact, SpeechConfig, SpeechModel, SpeechTuning};

use crate::common::fixture_service;

#[test]
fn clones_observe_one_complete_scripted_generation() {
    let factory = ScriptedModelFactory::new(ScriptedDecoder::new())
        .with_final(ScriptedDecoder::new())
        .with_gpu_available(true);
    let service = scripted_service(factory, 15, 500).expect("scripted service starts");
    let clone = service.clone();

    let status = clone.status();
    assert!(status.configured());
    assert!(status.ready());
    assert!(status.gpu());
    assert_eq!(
        clone
            .models()
            .iter()
            .map(runvil_speech::SpeechModelInfo::name)
            .collect::<Vec<_>>(),
        ["scripted-interim", "scripted-final", "realtime-transcribe"]
    );

    service.shutdown();
    assert!(!clone.status().ready());
    assert!(clone.models().is_empty());
}

#[test]
fn logical_realtime_model_requires_both_physical_roles() {
    let service = scripted_service(ScriptedModelFactory::new(ScriptedDecoder::new()), 15, 500)
        .expect("single-model scripted service starts");

    assert_eq!(
        service
            .models()
            .iter()
            .map(runvil_speech::SpeechModelInfo::name)
            .collect::<Vec<_>>(),
        ["scripted-interim"]
    );

    service.shutdown();
}

#[test]
fn physical_models_cannot_claim_the_logical_realtime_identity() {
    let error = SpeechModel::new("realtime-transcribe", "not-provisioned.bin")
        .expect_err("the logical name is reserved");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(error.facts[&ErrorFact::Name], "realtime-transcribe");
}

#[test]
fn duplicate_physical_models_and_invalid_timing_are_rejected_at_construction() {
    let first = SpeechModel::new("speech", "interim.bin").expect("model name is valid");
    let second = SpeechModel::new("speech", "final.bin").expect("model name is valid");
    let error = SpeechConfig::new(
        "whisper".into(),
        "silero".into(),
        first,
        Some(second),
        SpeechTuning::default(),
    )
    .expect_err("the catalog names would collide");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(error.facts[&ErrorFact::Name], "speech");
    assert_eq!(
        SpeechTuning::new(0, 500, Vec::new())
            .expect_err("a window is required")
            .code,
        ErrorCode::InvalidValue
    );
}

#[test]
#[ignore = "requires whisper test fixtures (tests/fixtures/)"]
fn switch_in_loads_and_switch_out_fully_unloads_the_generation() {
    let service = fixture_service(false);
    assert!(service.status().ready());
    assert_eq!(service.models()[0].name(), "speech");
    service.shutdown();
    assert!(!service.status().ready());
    assert!(service.models().is_empty());
}
