use runvil_types::{Error, ErrorFact};
use std::{
    env,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

fn run() -> Result<(), Error> {
    let root = env::var_os("RUNVIL_HELP_DIR").map_or_else(|| PathBuf::from("help"), PathBuf::from);
    let topics = env::args_os().skip(1).map(|arg| {
        arg.into_string().ok().filter(|s| !s.trim().is_empty()).ok_or_else(||
            Error::setup("arguments", "Expected a nonempty UTF-8 topic. Run runvil-help with no arguments for the index."))
    }).collect::<Result<Vec<_>, _>>()?;
    let text = runvil_help::render(&root, &topics)?;
    io::stdout().lock().write_all(text.as_bytes()).map_err(|e| {
        Error::setup("output", format!("Cannot write help: {e}"))
            .with_prose("Cannot write help. Check the output destination.")
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.prose);
            match error.facts.get(&ErrorFact::Reason).and_then(|v| v.as_str()) {
                Some("help_scope") => ExitCode::FAILURE,
                _ => ExitCode::from(2),
            }
        }
    }
}
