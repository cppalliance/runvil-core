//! CLI diagnostic format selection and thin adapters over
//! [`agent_host::Diagnostic`].

use std::process::ExitCode;

use agent_host::Redactor;
pub(crate) use agent_host::{Diagnostic, ExitKind};
use clap::ValueEnum;

/// Diagnostic serialization format on `stderr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub(crate) enum ErrorFormat {
    /// Human-readable rustc-style diagnostic text.
    #[default]
    Text,
    /// Single-line redacted JSON object.
    Json,
}

#[must_use]
pub(crate) fn render(diag: &Diagnostic, format: ErrorFormat, redactor: &Redactor) -> String {
    match format {
        ErrorFormat::Text => diag.render_text(redactor),
        ErrorFormat::Json => diag.render_json(redactor),
    }
}

pub(crate) fn exit_code(kind: ExitKind) -> ExitCode {
    ExitCode::from(kind.code())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use agent_host::{HostError, HostFailure, SourceSpan};
    use runvil_types::{Error, ErrorCode, ErrorFact};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn renders_text_diagnostic_with_source_snippet_prose_and_redaction() {
        let diag = Diagnostic::new(
            ExitKind::UsageOrCheck,
            "lua.compile",
            "unexpected symbol near 'then' with secret-token-123",
            "The Lua code does not compile. Fix the syntax at this location.",
            "Check line 42 and re-run `runvil prompts/diligence.md --check`.",
        )
        .with_span(SourceSpan {
            file: String::from("prompts/diligence.md"),
            line: 42,
            column: 18,
            end_line: Some(42),
            end_column: Some(22),
            source_line: Some(String::from("if company == \"\" then return end")),
            label: Some(String::from(
                "Lua parse error in section \"Validate Input\"",
            )),
        });

        let redactor = Redactor::new([String::from("secret-token-123")]);
        let rendered = render(&diag, ErrorFormat::Text, &redactor);
        assert_eq!(
            rendered,
            concat!(
                "error[lua.compile]: unexpected symbol near 'then' with [REDACTED]\n",
                "  --> prompts/diligence.md:42:18\n",
                "   |\n",
                "42 | if company == \"\" then return end\n",
                "   |                  ^^^^ Lua parse error in section \"Validate Input\"\n",
                "   |\n",
                "   = prose: The Lua code does not compile. Fix the syntax at this location.\n",
                "   = fix: Check line 42 and re-run `runvil prompts/diligence.md --check`.",
            )
        );
    }

    #[test]
    fn renders_json_diagnostic_with_prose_and_required_fields() {
        let diag = Diagnostic::new(
            ExitKind::UsageOrCheck,
            "cli.invalid_json",
            "invalid JSON input",
            "A value was missing or not valid.",
            "Fix the JSON syntax.",
        )
        .with_span(SourceSpan {
            file: String::from("input.json"),
            line: 2,
            column: 5,
            end_line: None,
            end_column: None,
            source_line: None,
            label: None,
        })
        .with_fact("reason", Value::from("parse_error"));

        let redactor = Redactor::default();
        let parsed = serde_json::from_str::<Value>(&render(&diag, ErrorFormat::Json, &redactor))
            .expect("valid json");
        assert_eq!(
            parsed,
            json!({
                "code": "cli.invalid_json",
                "file": "input.json",
                "line": 2,
                "column": 5,
                "message": "invalid JSON input",
                "prose": "A value was missing or not valid.",
                "facts": { "reason": "parse_error" },
                "fix": "Fix the JSON syntax.",
            })
        );
    }

    #[test]
    fn classifies_missing_include_and_preserves_model_prose() {
        let mut error = Error::new(
            ErrorCode::NotFound,
            "no prompt named worker.md",
            "No prompt has that name.",
        );
        error
            .facts
            .insert(ErrorFact::Name, Value::from("worker.md"));
        error.at = Some(runvil_types::SourceSpan::line(
            "main.md",
            NonZeroU32::new(7).unwrap(),
        ));

        let failure = HostFailure::new(
            HostError::Parse {
                error: Box::new(error),
                notes: vec![("searched", String::from("prompts, ./shared"))],
                extra_facts: Vec::new(),
            },
            Redactor::default(),
            String::from("prompts/main.md"),
            true,
        );

        let diag = Diagnostic::from_host_failure(&failure);
        assert_eq!(diag.exit_kind().code(), 2);
        assert_eq!(diag.code(), "prompt.missing_include");
        assert_eq!(diag.message(), "included prompt \"worker.md\" not found");
        assert_eq!(diag.prose(), "No prompt has that name.");
        assert_eq!(
            diag.notes(),
            &[(String::from("searched"), String::from("prompts, ./shared"))]
        );
    }

    #[test]
    fn requirements_unmet_lists_installed_packs_in_text_and_json() {
        let error = Error::new(
            ErrorCode::RequirementsUnmet,
            "the environment cannot satisfy this prompt",
            ErrorCode::RequirementsUnmet.prose(),
        );
        let failure = HostFailure::new(
            HostError::Parse {
                error: Box::new(error),
                notes: vec![
                    ("installed_packs", String::from("runvil/bash, runvil/std")),
                    (
                        "searched_plugin_dirs",
                        String::from("prompts, /home/u/.runvil/plugins"),
                    ),
                ],
                extra_facts: vec![
                    ("installed_packs", json!(["runvil/bash", "runvil/std"])),
                    (
                        "searched_plugin_dirs",
                        json!(["prompts", "/home/u/.runvil/plugins"]),
                    ),
                ],
            },
            Redactor::default(),
            String::from("nash.md"),
            false,
        );

        let diag = Diagnostic::from_host_failure(&failure);
        let parsed =
            serde_json::from_str::<Value>(&render(&diag, ErrorFormat::Json, &Redactor::default()))
                .expect("valid json");
        assert_eq!(diag.prose(), ErrorCode::RequirementsUnmet.prose());
        assert_eq!(
            parsed["facts"]["installed_packs"],
            json!(["runvil/bash", "runvil/std"])
        );
        assert_eq!(
            parsed["facts"]["searched_plugin_dirs"],
            json!(["prompts", "/home/u/.runvil/plugins"])
        );
    }
}
