//! The Engine records the usable allowance, not today's generation settings.

use runvil_context::TokenBudget;
pub(crate) use runvil_context::{OverflowReason, exhaustion_detail};
use runvil_types::ModelBinding;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedBudget {
    input_limit: Option<u32>,
}

impl RecordedBudget {
    pub(crate) fn from_binding(binding: Option<&ModelBinding>) -> Self {
        Self {
            input_limit: binding.and_then(|model| {
                TokenBudget::new(&model.render_info(), model.merged_options().max_tokens)
                    .input_limit()
            }),
        }
    }

    pub(crate) fn budget(self) -> TokenBudget {
        TokenBudget::from_input_limit(self.input_limit)
    }
}

#[cfg(test)]
mod tests {
    use super::{OverflowReason, exhaustion_detail};
    use crate::error::make_context_exhausted_error;
    use runvil_types::{ErrorCode, ErrorFact};
    use serde_json::Value;
    #[test]
    fn exhaustion_detail_formats_overflow_reasons() {
        for reason in [OverflowReason::Precheck, OverflowReason::Provider] {
            let error = make_context_exhausted_error(reason.tag());
            assert_eq!(error.code, ErrorCode::ContextExhausted);
            assert_eq!(
                error.facts.get(&ErrorFact::Reason),
                Some(&Value::from(reason.tag()))
            );
            assert_eq!(exhaustion_detail(reason.tag()), reason.to_string());
        }
        assert_eq!(exhaustion_detail("manual"), "manual");
        assert_eq!(exhaustion_detail("provider "), "provider ");
        for (reason, expected) in [
            (
                "precheck",
                "context exhausted: the request precheck overflowed the model's context window",
            ),
            (
                "provider",
                "context exhausted: the provider rejected the request as exceeding the model's context window",
            ),
            ("manual", "context exhausted: manual"),
            ("Precheck", "context exhausted: Precheck"),
        ] {
            assert_eq!(make_context_exhausted_error(reason).message, expected);
        }
    }
}
