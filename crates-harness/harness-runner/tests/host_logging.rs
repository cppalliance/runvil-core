//! Isolate process-wide tracing callsite registration from concurrent Host tests.
use harness_runner::{Host, PromptSet};
use std::sync::Arc;

#[test]
fn host_parse_logs_the_actual_outcome_at_debug_level() {
    use std::fmt;
    use std::sync::Mutex;

    struct Messages(Arc<Mutex<Vec<String>>>);

    struct MessageVisitor(Option<String>);

    impl tracing::field::Visit for MessageVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0 = Some(value.to_owned());
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            if field.name() == "message" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for Messages {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::DEBUG
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = MessageVisitor(None);
            event.record(&mut visitor);
            if let Some(message) = visitor.0 {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(message);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    let mut prompts = PromptSet::new();
    for (name, pack) in [("ok.md", "user"), ("refused.md", "acme/gone")] {
        prompts.insert(name, format!("---\nname: research\ndescription: d\nrunvil: 0\nuses: [{pack}]\n---\n\n## Only\n\nDone.\n"));
    }
    let h = Host::builder(Arc::new(prompts)).build();
    let capture = |name: &str| {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Messages(Arc::clone(&messages));
        let outcome = tracing::subscriber::with_default(subscriber, || h.parse(name));
        let logged = messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (outcome.is_ok(), logged)
    };

    assert_eq!(capture("ok.md"), (true, vec!["prompt parsed".to_owned()]));
    assert_eq!(
        capture("refused.md"),
        (
            false,
            vec!["prompt refused for missing or unavailable packs".to_owned()],
        )
    );
    assert_eq!(
        capture("missing.md"),
        (false, vec!["prompt failed to parse".to_owned()])
    );
}
