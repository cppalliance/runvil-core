//! A direct runtime double exercises dynamic dispatch and default rendering.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use runvil_plugin::testing::TestCall;
use runvil_plugin::{Pack, PackDescriptor, RenderContext, ToolContext};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ModelDescriptor, ModelId, ThinkingSupport, ToolDescriptor, ToolId,
    ToolOutput, ToolOutputTrust,
};
use serde_json::{Value, json};

fn greeter() -> Arc<dyn Pack> {
    let tool = ToolId::parse("greeter/greet").expect("valid id");
    let tools = vec![tool.into_tool_info(
        "Greets whoever runs the prompt.",
        json!({"type": "object", "properties": {"mark": {"type": "string"}}}),
    )];
    Arc::new(Greeter {
        greeting: "Hello".into(),
        tools,
    })
}

struct Greeter {
    greeting: Arc<str>,
    tools: Vec<ToolDescriptor>,
}

impl Pack for Greeter {
    fn tools(&self) -> Vec<ToolDescriptor> {
        self.tools.clone()
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(async move {
            match cx.tool().to_string().as_str() {
                "greeter/greet" => {
                    let mark = args.get("mark").and_then(Value::as_str).unwrap_or(".");
                    Ok(ToolOutput::untrusted(format!("{}{mark}", self.greeting)))
                }
                other => Err(Error::from_text(
                    ErrorCode::ToolOther,
                    format!("greeter has no tool named {other}"),
                )),
            }
        })
    }
}

/// Drives a future that never pends to its output.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

#[test]
fn a_call_through_dyn_pack_answers_from_what_its_instance_took() {
    let pack = greeter();
    let call = TestCall::new(ToolId::from_tool_info(&pack.tools()[0]).expect("valid id"));
    let output =
        block_on(pack.call(call.context(), json!({"mark": "!"}))).expect("the greet call succeeds");
    assert_eq!(output.text(), "Hello!");
    assert_eq!(output.trust(), ToolOutputTrust::Untrusted);
}

#[test]
fn the_default_render_returns_the_offered_tools_unchanged() {
    let pack = greeter();
    let model = ModelDescriptor::new(
        ModelId::new("test", "analyst").expect("a valid model id"),
        "A careful analysis model",
        NonZeroU32::new(8_192).expect("a non-zero context window"),
        ThinkingSupport::Never,
    );
    let farewell = ToolId::parse("greeter/farewell")
        .expect("a two-segment tool id parses")
        .into_tool_info(
            "Bids whoever runs the prompt goodbye.",
            json!({"type": "object"}),
        );
    let offered = vec![pack.tools()[0].clone().with_wire_name("hello"), farewell];
    let rendered = block_on(pack.render(RenderContext::new("chat-1", &model), offered.clone()));
    assert_eq!(
        rendered.expect("the default render never fails"),
        offered,
        "a Pack without its own render shows the model what the section offered, in offer order"
    );
}

#[test]
fn descriptor_debug_shows_the_name_but_redacts_source() {
    let descriptor = PackDescriptor {
        fqn: "acme/greeter".into(),
        description: "".into(),
        prelude: Some("local pack = ...".into()),
        help: None,
    };
    let shown = format!("{descriptor:?}");
    assert!(shown.contains("acme/greeter"), "{shown}");
    assert!(shown.contains("prelude: true"), "{shown}");
    assert!(
        !shown.contains("local pack"),
        "the prelude's text is not shown: {shown}"
    );
}
