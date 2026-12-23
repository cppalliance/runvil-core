//! Native CPU timings and transcript probe. Linux also reports memory and I/O.
use runvil_speech_backend_whisper::{WhisperConfig, WhisperModelFactory};
use runvil_speech_engine::{DecodeMode, DecodeRequest, EnginePolicy, ModelFactory, SttEngine};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn counter(file: &str, key: &str) -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::fs::read_to_string(file)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn samples(path: &Path) -> Vec<f32> {
    let input = hound::WavReader::open(path).unwrap();
    assert_eq!(
        (input.spec().channels, input.spec().sample_rate),
        (1, 16_000)
    );
    input
        .into_samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32_768.0)
        .collect()
}

// Resolve the same verified installation as the application. Historical
// profile builds can still run against revisions without the asset store.
#[cfg(managed)]
fn assets() {
    use runvil_speech_assets::{AssetStore, Model, Runtime};
    use tokio_util::sync::CancellationToken;

    let store = AssetStore::new(std::env::var_os("RUNVIL_SPEECH_CACHE").unwrap());
    let cancel = CancellationToken::new();
    let runtime = Runtime::for_host().unwrap();
    let lib = store.cached_runtime(runtime, &cancel).unwrap().unwrap();
    let archive = lib
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(runtime.archive_name());
    let model = |id| store.cached_model(id, &cancel).unwrap().unwrap();
    println!(
        "{}",
        json!({
            "library": lib, "archive": archive, "sha256": runtime.sha256(),
            "interim": model(Model::BaseEn), "final": model(Model::SmallEn),
            "platform": runtime.platform()
        })
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let role = args.next().expect("interim, final or pair");
    #[cfg(managed)]
    if role == "assets" {
        return assets();
    }
    let repeats: usize = args.next().unwrap().parse().unwrap();
    let path = |key| PathBuf::from(std::env::var_os(key).expect(key));
    let mut clips = vec![path("RUNVIL_WHISPER_AUDIO")];
    clips.extend(args.map(PathBuf::from));
    let model = path("RUNVIL_WHISPER_MODEL");
    let config = WhisperConfig::new(
        path("RUNVIL_WHISPER_LIBRARY"),
        model.clone(),
        Some(
            std::env::var_os("RUNVIL_WHISPER_FINAL_MODEL")
                .map(PathBuf::from)
                .unwrap_or(model),
        ),
        15,
        None,
    )
    .with_cpu_only(true);
    let factory = WhisperModelFactory::new(config).unwrap();
    let factory = if std::env::var_os("BENCH_COLD").is_some() {
        factory.without_warm_up()
    } else {
        factory
    };
    let mode = match role.as_str() {
        "interim" => DecodeMode::Interim,
        "final" => DecodeMode::Final,
        "pair" => {
            assert_eq!(clips.len(), 1, "pair runs use RUNVIL_WHISPER_AUDIO only");
            return pair(factory, repeats, samples(&clips[0]));
        }
        _ => panic!("expected interim, final or pair"),
    };
    let resident = || counter("/proc/self/status", "VmRSS:");
    let peak = || counter("/proc/self/status", "VmHWM:");
    let read = || counter("/proc/self/io", "rchar:");
    let initial = resident();
    let before = read();
    let start = Instant::now();
    let mut decoder = factory.create(mode).unwrap().unwrap();
    let elapsed = start.elapsed();
    println!(
        "{}",
        json!({"role":role, "stage":"load", "ms":elapsed.as_secs_f64()*1000.0,
        "read_bytes":read().zip(before).map(|(a,b)|a-b), "initial_kib":initial, "rss_kib":resident(), "peak_kib":peak()})
    );
    for clip in clips {
        let pcm = samples(&clip);
        for iteration in 0..=repeats {
            let input = DecodeRequest::new(mode, pcm.clone(), vec![], String::new());
            let start = Instant::now();
            let result = decoder.decode(input).unwrap();
            let elapsed = start.elapsed();
            println!(
                "{}",
                json!({"role":role,"stage":"decode","iteration":iteration,
                "clip":clip.file_name().unwrap().to_str().unwrap(),"ms":elapsed.as_secs_f64()*1000.0,
                "rss_kib":resident(), "peak_kib":peak(), "text":result.text(),"ends":result.word_ends()})
            );
        }
    }
    drop(decoder);
    println!(
        "{}",
        json!({"stage":"drop","rss_kib":resident(),"peak_kib":peak()})
    );
}

fn pair(factory: WhisperModelFactory, repeats: usize, samples: Vec<f32>) {
    let start = Instant::now();
    let engine = SttEngine::new(factory, EnginePolicy::new(15, 500, false).unwrap()).unwrap();
    println!(
        "{}",
        json!({"stage":"load","ms":start.elapsed().as_secs_f64()*1000.0,
        "peak_kib":counter("/proc/self/status","VmHWM:")})
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        for iteration in 0..=repeats {
            let decode = async |mode| {
                let input = DecodeRequest::new(mode, samples.clone(), vec![], String::new());
                let start = Instant::now();
                let result = engine.decode(input).await.unwrap();
                let elapsed = start.elapsed();
                json!({"ms":elapsed.as_secs_f64()*1000.0,"text":result.text(),"ends":result.word_ends()})
            };
            let (interim, final_pass) = tokio::join!(decode(DecodeMode::Interim), decode(DecodeMode::Final));
            println!("{}",json!({"stage":"pair","iteration":iteration,"interim":interim,"final":final_pass,
                "peak_kib":counter("/proc/self/status","VmHWM:")}));
        }
    });
    engine.shutdown().unwrap();
}
