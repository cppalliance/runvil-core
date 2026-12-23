//! Whisper model factory, decoder, progress, and error translation.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use runvil_speech_assets::Progress;
use runvil_speech_engine::{
    DecodeMode, DecodeOutput, DecodeRequest, Decoder, EnginePolicy, ModelFactory, TranscribeError,
};
use runvil_speech_whisper_ffi::{
    ContextParams, FullParams, SamplingStrategy, WhisperContext, WhisperError, WhisperLibrary,
    WhisperState,
};

use crate::WhisperConfig;
use crate::guard::{TokenAccumulator, TokenStats, guard_interim};
use crate::profile::{CpuBudget, RoleProfile, available_cores};
use crate::prompt::{GLOSSARY_TOKEN_BUDGET, final_prompt, fit_glossary, interim_prompt};
use crate::words::pass_word_ends;

#[path = "model-warm-up.rs"]
mod warm_up;

const PROGRESS_CHUNK: usize = 256 * 1024;

/// Factory for safe Whisper decoders backed by provisioned runtime artifacts.
#[derive(Debug)]
pub struct WhisperModelFactory {
    config: WhisperConfig,
    library: WhisperLibrary,
    gpu_available: bool,
    cpu: Option<Arc<CpuBudget>>,
    #[cfg(feature = "test-fixtures")]
    skip_warm_up: bool,
}

impl WhisperModelFactory {
    /// Loads the runtime library and validates the configured model paths.
    ///
    /// Model contexts are created later on their owning engine workers, and
    /// each decoder runs one discarded warm-up decode before it is ready.
    ///
    /// # Errors
    /// Returns a backend or model construction failure translated into the
    /// engine's backend-neutral error type.
    pub fn new(config: WhisperConfig) -> Result<Self, TranscribeError> {
        require_model_file(&config.interim_model)?;
        if let Some(final_model) = &config.final_model {
            require_model_file(final_model)?;
        }
        let library =
            WhisperLibrary::load(&config.library).map_err(TranscribeError::initialize_backend)?;
        library.set_log_callback();
        let gpu_available = !config.cpu_only
            && library.gpu_available().unwrap_or_else(|error| {
                tracing::warn!(%error, "could not inspect whisper GPU support");
                false
            });
        let cores = available_cores();
        let cpu = if gpu_available {
            None
        } else {
            CpuBudget::new(cores, config.final_model.is_some()).map(Arc::new)
        };
        Ok(Self {
            config,
            library,
            gpu_available,
            cpu,
            #[cfg(feature = "test-fixtures")]
            skip_warm_up: false,
        })
    }

    /// Builds every decoder without its warm-up decode, so a test can time
    /// a cold first decode.
    #[cfg(feature = "test-fixtures")]
    #[must_use]
    pub fn without_warm_up(mut self) -> Self {
        self.skip_warm_up = true;
        self
    }

    /// Whether GPU acceleration is allowed and reported by the runtime.
    #[must_use]
    pub fn gpu_available(&self) -> bool {
        self.gpu_available
    }

    /// The loaded runtime, which also hosts the Silero speech detector.
    #[must_use]
    pub fn library(&self) -> &WhisperLibrary {
        &self.library
    }
}

impl ModelFactory for WhisperModelFactory {
    fn create(&self, mode: DecodeMode) -> Result<Option<Box<dyn Decoder>>, TranscribeError> {
        let cores = available_cores();
        let (path, role, profile) = match mode {
            DecodeMode::Interim => (
                &self.config.interim_model,
                "interim",
                RoleProfile::interim(self.config.window_seconds, cores),
            ),
            DecodeMode::Final => {
                let Some(path) = &self.config.final_model else {
                    return Ok(None);
                };
                (path, "final", RoleProfile::final_pass(cores))
            }
            _ => return Ok(None),
        };
        let progress = self.config.live_progress();
        let mut params = ContextParams::default();
        if self.config.cpu_only {
            params.set_use_gpu(false);
        }
        let mut decoder =
            WhisperDecoder::load(self, &params, path, role, profile, progress.as_deref())?;
        #[cfg(feature = "test-fixtures")]
        if self.skip_warm_up {
            return Ok(Some(Box::new(decoder)));
        }
        decoder
            .warm_up(mode)
            .map_err(|source| load_model_error(path, source))?;
        Ok(Some(Box::new(decoder)))
    }
}

#[derive(Debug)]
struct WhisperDecoder {
    context: WhisperContext,
    state: WhisperState,
    profile: RoleProfile,
    cpu: Option<Arc<CpuBudget>>,
}

impl WhisperDecoder {
    fn load(
        factory: &WhisperModelFactory,
        params: &ContextParams,
        path: &Path,
        role: &str,
        profile: RoleProfile,
        progress: Option<&dyn Progress>,
    ) -> Result<Self, TranscribeError> {
        if let Some(activity) = progress {
            prewarm(path, role, activity)?;
            activity.set_text(&format!("Initializing {role} speech model"));
        }
        let context = WhisperContext::with_params(&factory.library, path, params)
            .map_err(|source| load_model_error(path, source))?;
        let state = context
            .create_state()
            .map_err(|source| load_model_error(path, source))?;
        Ok(Self {
            context,
            state,
            profile,
            cpu: factory.cpu.clone(),
        })
    }
}

impl Decoder for WhisperDecoder {
    fn decode(&mut self, request: DecodeRequest) -> Result<DecodeOutput, TranscribeError> {
        let final_pass = request.mode() == DecodeMode::Final;
        if final_pass
            && (request.samples().len() < EnginePolicy::MIN_WINDOW_SAMPLES
                || EnginePolicy::is_silence(request.samples()))
        {
            return Ok(DecodeOutput::default());
        }
        let prompt = if final_pass {
            let glossary = fit_glossary(&self.context, request.guidance(), GLOSSARY_TOKEN_BUDGET);
            if request.finalized().is_empty() {
                glossary
            } else {
                Some(final_prompt(
                    &self.context,
                    glossary.as_deref(),
                    request.finalized(),
                ))
            }
        } else {
            interim_prompt(&self.context, request.guidance())
        };
        let text = transcribe_window(&request, prompt.as_deref(), |prompt| {
            let mut profile = self.profile;
            let _claim = self
                .cpu
                .as_ref()
                .map(|cpu| cpu.claim(request.mode(), &mut profile));
            transcribe_blocking(
                &mut self.state,
                request.samples(),
                prompt,
                &profile,
                request.cancellation(),
            )
        })?;
        let word_ends = if self.profile.token_timestamps && request.wants_word_timings() {
            pass_word_ends(&self.state, request.samples().len()).map_err(inference_error)?
        } else {
            Vec::new()
        };
        let text = guard_role(request.mode(), text, || token_stats(&self.state))
            .map_err(inference_error)?;
        // A guard that drops or collapses words leaves the ends unmatched,
        // and the output drops them.
        Ok(DecodeOutput::with_word_ends(text, word_ends))
    }
}

/// A glossary can make small.en stop after one or two words even on
/// sustained speech. Only forced windows guarantee at least eight seconds
/// of audio from a long speech run. Retry those once on the same worker
/// and PCM, keeping the guided result if the retry is also short.
fn transcribe_window(
    request: &DecodeRequest,
    prompt: Option<&str>,
    mut transcribe: impl FnMut(Option<&str>) -> Result<String, TranscribeError>,
) -> Result<String, TranscribeError> {
    let prompt = prompt.filter(|text| !text.is_empty());
    let text = transcribe(prompt)?;
    let short = |text: &str| text.split_whitespace().nth(2).is_none();
    if request.is_forced_window() && prompt.is_some() && short(&text) {
        tracing::debug!(
            samples = request.samples().len(),
            "retrying a short forced-window transcript without vocabulary guidance"
        );
        let retry = transcribe(None)?;
        if !short(&retry) {
            return Ok(retry);
        }
    }
    Ok(text)
}

/// `text` from a pass in `mode`: a final pass keeps it as decoded without
/// reading `stats`, and any other pass runs the interim guards over it.
fn guard_role(
    mode: DecodeMode,
    text: String,
    stats: impl FnOnce() -> Result<TokenStats, WhisperError>,
) -> Result<String, WhisperError> {
    if mode == DecodeMode::Final {
        return Ok(text);
    }
    Ok(guard_interim(text, stats()?))
}

/// Token evidence from `state`'s most recent pass.
fn token_stats(state: &WhisperState) -> Result<TokenStats, WhisperError> {
    let mut evidence = TokenAccumulator::default();
    for segment in 0..state.segment_count() {
        evidence.segment(state.segment_no_speech_probability(segment)?);
        for token in 0..state.token_count(segment)? {
            evidence.token(state.token_probability(segment, token)?);
        }
    }
    Ok(evidence.finish())
}

fn require_model_file(path: &Path) -> Result<(), TranscribeError> {
    let metadata = std::fs::metadata(path).map_err(|source| load_model_error(path, source))?;
    if metadata.is_file() {
        // Preserve the OS diagnostic for unreadable models before calling C++.
        std::fs::File::open(path)
            .map(drop)
            .map_err(|source| load_model_error(path, source))
    } else {
        Err(load_model_error(
            path,
            std::io::Error::other("model path is not a file"),
        ))
    }
}

fn load_model_error(
    path: &Path,
    source: impl std::error::Error + Send + Sync + 'static,
) -> TranscribeError {
    TranscribeError::load_model(path.to_path_buf(), source)
}

fn inference_error(source: impl std::error::Error + Send + Sync + 'static) -> TranscribeError {
    TranscribeError::inference(source)
}

/// Only a live progress display needs a separate read. The native file
/// loader reads the entire model itself but has no progress callback.
fn prewarm(path: &Path, role: &str, progress: &dyn Progress) -> Result<(), TranscribeError> {
    let mut file = std::fs::File::open(path).map_err(|source| load_model_error(path, source))?;
    let total = file
        .metadata()
        .map_err(|source| load_model_error(path, source))?
        .len();
    let mut buffer = vec![0u8; PROGRESS_CHUNK];
    let mut done = 0u64;
    let mut last_percent = None;
    progress.set_text(&format!("Reading {role} speech model"));
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| load_model_error(path, source))?;
        if read == 0 {
            break;
        }
        done += read as u64;
        if let Some(percent) = done.saturating_mul(100).checked_div(total) {
            let percent = percent.min(100);
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                progress.set_text(&format!("Reading {role} speech model {percent}%"));
            }
        }
    }
    Ok(())
}

/// Runs one whisper pass, which `cancellation` ends early once it reads true.
///
/// whisper first reads the flag after an encoder pass, and on the CPU build
/// one pass takes seconds, so a decode whose flag is already set when its
/// worker takes it fails before whisper starts.
fn transcribe_blocking(
    state: &mut WhisperState,
    samples: &[f32],
    prompt: Option<&str>,
    profile: &RoleProfile,
    cancellation: Option<&Arc<AtomicBool>>,
) -> Result<String, TranscribeError> {
    if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(inference_error(std::io::Error::other(
            "decode cancelled before whisper started: its cancellation flag is set",
        )));
    }
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some("en")).map_err(inference_error)?;
    params.set_translate(false);
    params.set_no_context(true);
    params.set_no_timestamps(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_suppress_blank(true);
    params.set_suppress_nst(true);
    profile.apply(&mut params, samples.len());
    if let Some(flag) = cancellation {
        params.set_abort_flag(Arc::clone(flag));
    }
    if let Some(prompt) = prompt {
        // Both prompt builders already remove NULs and fit the byte budget.
        params.set_initial_prompt(prompt).map_err(inference_error)?;
    }
    state.full(&params, samples).map_err(inference_error)?;
    let mut text = String::new();
    for segment in 0..state.segment_count() {
        state
            .append_segment_text(segment, &mut text)
            .map_err(inference_error)?;
    }
    text.truncate(text.trim_end().len());
    let leading = text.len() - text.trim_start().len();
    text.drain(..leading);
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    #[derive(Debug, Default)]
    struct Recorder(std::sync::Mutex<String>);

    impl runvil_speech_assets::Progress for Recorder {
        fn set_text(&self, text: &str) {
            text.clone_into(&mut self.0.lock().expect("progress recorder is available"));
        }
    }

    use super::*;

    const WINDOW_SECONDS: u64 = 15;
    const SPOKEN: &str = "ask not what your country can do for you";
    const VETOING: TokenStats = TokenStats {
        no_speech: Some(0.9),
        mean_log_probability: Some(-2.0),
    };

    #[test]
    fn a_truncated_guided_stride_retries_once_without_a_prompt() {
        let request = DecodeRequest::forced_final(Vec::new(), Arc::from(["papal".to_owned()]));
        let mut prompts = Vec::new();
        let text = transcribe_window(&request, Some("Glossary: papal."), |prompt| {
            prompts.push(prompt.map(str::to_owned));
            Ok(if prompt.is_some() { "The" } else { SPOKEN }.to_owned())
        })
        .expect("both passes succeed");
        assert_eq!(prompts, [Some("Glossary: papal.".to_owned()), None]);
        assert_eq!(text, SPOKEN);
    }

    #[test]
    fn a_short_retry_keeps_the_guided_result_and_stops() {
        let request = DecodeRequest::forced_final(Vec::new(), Arc::from(["papal".to_owned()]));
        let mut calls = 0;
        let text = transcribe_window(&request, Some("Glossary: papal."), |prompt| {
            calls += 1;
            Ok(if prompt.is_some() { "papal legate" } else { "" }.to_owned())
        })
        .expect("both passes succeed");
        assert_eq!(calls, 2);
        assert_eq!(text, "papal legate");
    }

    #[test]
    fn natural_finals_unguided_strides_and_complete_strides_decode_once() {
        let natural =
            DecodeRequest::new(DecodeMode::Final, Vec::new(), Vec::new(), "Hello.".into());
        let forced = DecodeRequest::forced_final(Vec::new(), Arc::from([]));
        for (request, prompt, output) in [
            (&natural, Some("Hello."), "Yes."),
            (&forced, None, "Yes."),
            (&forced, Some(""), "Yes."),
            (&forced, Some("Glossary: papal."), "a papal legate"),
        ] {
            let mut calls = 0;
            let text = transcribe_window(request, prompt, |_| {
                calls += 1;
                Ok(output.to_owned())
            })
            .expect("decode succeeds");
            assert_eq!(calls, 1);
            assert_eq!(text, output);
        }
    }

    #[test]
    fn a_final_pass_bypasses_the_interim_guard_without_reading_token_stats() {
        let read = Cell::new(false);
        let text = guard_role(DecodeMode::Final, SPOKEN.to_owned(), || {
            read.set(true);
            Ok(VETOING)
        })
        .expect("a final pass keeps its text");
        assert_eq!(text, SPOKEN);
        assert!(!read.get(), "a final pass never reads token statistics");
    }

    #[test]
    fn an_interim_pass_runs_the_guard_on_its_token_stats() {
        let text = guard_role(DecodeMode::Interim, SPOKEN.to_owned(), || Ok(VETOING))
            .expect("an interim pass guards its text");
        assert_eq!(text, "", "vetoing token statistics empty an interim pass");
    }

    #[test]
    fn prewarm_of_a_plain_file_writes_the_read_percent() {
        let directory = tempfile::tempdir().expect("temporary model directory");
        let path = directory.path().join("model.bin");
        std::fs::write(&path, vec![0u8; 1024]).expect("fake model writes");
        let activity = Recorder::default();
        prewarm(&path, "interim", &activity).expect("prewarm reads the model");
        assert_eq!(
            *activity.0.lock().expect("progress recorded"),
            "Reading interim speech model 100%"
        );
    }

    #[test]
    fn a_config_whose_load_activity_ended_yields_no_progress_to_a_decoder_build() {
        // `create` resolves its activity through `live_progress`: while the
        // load's guard is alive the decoder build writes into it, and once
        // the guard dropped the same config yields nothing and the hub is
        // idle. `WhisperLibrary` needs the packaged runtime, so the resolve
        // step is exercised here and the full build in the native tests.
        let activity: Arc<dyn Progress> = Arc::new(Recorder::default());
        let config = WhisperConfig::new(
            "unused-library".into(),
            "unused-interim.bin".into(),
            None,
            WINDOW_SECONDS,
            Some(Arc::downgrade(&activity)),
        );
        let live = config
            .live_progress()
            .expect("a live guard resolves to its activity");
        live.set_text("Reading interim speech model");
        assert!(Arc::ptr_eq(&live, &activity));
        drop(live);

        drop(activity);
        assert!(
            config.live_progress().is_none(),
            "the config's weak handle cannot revive the ended activity"
        );
    }

    #[test]
    fn a_config_without_progress_yields_none() {
        let config = WhisperConfig::new(
            "unused-library".into(),
            "unused.bin".into(),
            None,
            WINDOW_SECONDS,
            None,
        );
        assert!(config.live_progress().is_none());
    }

    #[test]
    fn prewarm_failure_is_a_model_error_naming_the_path() {
        let path = Path::new("definitely-missing-prewarm-model.bin");
        let error =
            prewarm(path, "interim", &Recorder::default()).expect_err("missing model must fail");
        assert!(matches!(error, TranscribeError::LoadModel { .. }));
        assert!(
            error
                .to_string()
                .contains("definitely-missing-prewarm-model.bin")
        );
    }

    #[test]
    fn missing_interim_model_fails_before_library_loading() {
        let config = WhisperConfig::new(
            "unused-library".into(),
            "definitely-missing-interim-model.bin".into(),
            None,
            WINDOW_SECONDS,
            None,
        );
        let error = WhisperModelFactory::new(config).expect_err("missing model must fail");
        assert!(matches!(error, TranscribeError::LoadModel { .. }));
        assert!(
            error
                .to_string()
                .contains("definitely-missing-interim-model.bin")
        );
    }

    #[test]
    fn missing_final_model_fails_before_library_loading() {
        let directory = tempfile::tempdir().expect("temporary model directory");
        let interim = directory.path().join("interim.bin");
        std::fs::write(&interim, b"model").expect("interim fixture writes");
        let config = WhisperConfig::new(
            "unused-library".into(),
            interim,
            Some("definitely-missing-final-model.bin".into()),
            WINDOW_SECONDS,
            None,
        );
        let error = WhisperModelFactory::new(config).expect_err("missing model must fail");
        assert!(matches!(error, TranscribeError::LoadModel { .. }));
        assert!(
            error
                .to_string()
                .contains("definitely-missing-final-model.bin")
        );
    }
}
