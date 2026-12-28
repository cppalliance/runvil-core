//! The snapshot's renders and its routing by Pack: a render asks each
//! usable Pack once for each set it was offered into, with the section
//! entry and the round's model, and answers every Pack asked in the order
//! asked, a Pack the run cannot use keeping its tools as offered; and a
//! call goes to the Pack its id names when the catalog lacks the tool.

use std::num::NonZeroU32;

use runvil_engine::effect::PackToolSets;
use runvil_types::{ModelDescriptor, ModelId, ThinkingSupport};

use super::*;

/// One render a [`Rendering`] Pack performed.
#[derive(Debug, Clone, PartialEq)]
struct Rendered {
    pack: String,
    entry: String,
    model: Value,
    offered: Vec<String>,
}

thread_local! {static RENDERS: RefCell<Vec<Rendered>> = const {RefCell::new(Vec::new())};}
struct Pair<const FAIL: bool>;
impl<const FAIL: bool> sdk::Plugin for Pair<FAIL> {
    const NAME: &'static str = "pair";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[
        sdk::PackInfo::new("runvil/one"),
        sdk::PackInfo::new("runvil/two"),
        sdk::PackInfo::new("runvil/backed"),
    ];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }
    fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        match pack {
            "runvil/one" => Ok(Box::new(Rendering {
                name: "one",
                fails: false,
            })),
            "runvil/two" => Ok(Box::new(Rendering {
                name: "two",
                fails: FAIL,
            })),
            _ => Err(sdk::Refusal::new("missing backend")),
        }
    }
}
struct Rendering {
    name: &'static str,
    fails: bool,
}
impl sdk::Pack for Rendering {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        let mut tools = vec![sdk::ToolInfo::new("a", "A listed tool.", json!({}))];
        if self.name == "one" {
            tools.push(sdk::ToolInfo::new("b", "Another tool.", json!({})));
        }
        tools
    }
    fn call<'a>(
        &'a self,
        _: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async { Err(sdk::ToolError::new(sdk::ToolErrorKind::Other, "idle")) })
    }
    fn render(
        &self,
        cx: &sdk::RenderContext<'_>,
        mut offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        RENDERS.with_borrow_mut(|renders| {
            renders.push(Rendered {
                pack: self.name.to_owned(),
                entry: cx.entry.to_owned(),
                model: serde_json::from_str(cx.model).unwrap(),
                offered: offered
                    .iter()
                    .map(|tool| format!("{}/{}", self.name, tool.name()))
                    .collect(),
            });
        });
        if self.fails {
            return Err(sdk::Refusal::new("no tools for this model"));
        }
        offered.push(sdk::ToolInfo::new("extra", "Model only.", json!({})));
        Ok(offered)
    }
}

/// The model a render here is asked for.
fn model() -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", "m").unwrap(),
        "The round's model",
        NonZeroU32::new(4096).unwrap(),
        ThinkingSupport::Never,
    )
}

/// The Pack `pack`'s offered tools, `static_set` then `dynamic_set`.
fn sets(pack: &str, static_set: &[&str], dynamic_set: &[&str]) -> PackToolSets<ToolDescriptor> {
    let tools = |ids: &[&str]| ids.iter().map(|id| listed_tool(id)).collect();
    PackToolSets::new(name(pack), tools(static_set), tools(dynamic_set))
}

/// Owned copies of `ids`.
fn owned(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// Each Pack of `answer` with its tool ids per set, in order.
fn ids(answer: &[PackToolSets<ToolDescriptor>]) -> Vec<(String, Vec<String>, Vec<String>)> {
    let ids = |tools: &[ToolDescriptor]| {
        tools
            .iter()
            .map(|tool| tool.qualified_name().into_owned())
            .collect()
    };
    answer
        .iter()
        .map(|sets| {
            (
                sets.pack.to_string(),
                ids(&sets.static_set),
                ids(&sets.dynamic_set),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_render_asks_each_usable_pack_once_per_set_it_was_offered_into_and_answers_in_order() {
    RENDERS.take();
    let host = host::<Pair<false>>();
    let run = begin(&host, BTreeMap::new(), &prompt(""));
    let offered = vec![
        sets("two", &["two/a"], &[]),
        sets("one", &["one/a"], &["one/b"]),
        sets("backed", &[], &["backed/a"]),
    ];
    let answer = run
        .render("0.1".to_owned(), model(), offered)
        .await
        .expect("no Pack's render fails");

    let asked = |pack: &str, offered: &[&str]| Rendered {
        pack: pack.to_owned(),
        entry: "0.1".to_owned(),
        model: json!({"server":"test","name":"m","description":"The round's model","context":4096,"thinking":"never"}),
        offered: owned(offered),
    };
    assert_eq!(
        RENDERS.take(),
        [
            asked("two", &["two/a"]),
            asked("one", &["one/a"]),
            asked("one", &["one/b"]),
        ],
        "each usable Pack is asked once per set it was offered into, with the entry and the \
         model, and never for an empty set"
    );
    assert_eq!(
        ids(&answer),
        [
            ("two".to_owned(), owned(&["two/a", "two/extra"]), owned(&[])),
            (
                "one".to_owned(),
                owned(&["one/a", "one/extra"]),
                owned(&["one/b", "one/extra"])
            ),
            ("backed".to_owned(), owned(&[]), owned(&["backed/a"])),
        ],
        "every Pack asked is answered in the order asked, and the one the run cannot use keeps \
         its tools as offered"
    );
}

#[tokio::test]
async fn a_pack_whose_render_fails_fails_the_whole_render_with_an_error_that_names_it() {
    RENDERS.take();
    let host = host::<Pair<true>>();
    let run = begin(&host, BTreeMap::new(), &prompt(""));
    let offered = vec![sets("one", &["one/a"], &[]), sets("two", &["two/a"], &[])];
    let error = run
        .render("0.1".to_owned(), model(), offered)
        .await
        .expect_err("a failing render fails the whole render");
    let shown = error.to_string();
    assert!(
        shown.contains("the two Pack could not render its tools"),
        "the error names the Pack: {shown}"
    );
    assert!(
        shown.contains("no tools for this model"),
        "the Pack's own error is the cause: {shown}"
    );
    let asked: Vec<String> = RENDERS
        .take()
        .iter()
        .map(|render| render.pack.clone())
        .collect();
    assert_eq!(
        asked,
        ["one", "two"],
        "the Packs before the failing one were asked, and the failing one was too"
    );
}

#[tokio::test]
async fn a_call_goes_to_the_pack_its_id_names_when_the_catalog_lacks_the_tool() {
    listed_plugin!(One,"runvil/one":&["echo"]);
    let host = host::<One>();
    let run = begin(&host, BTreeMap::new(), &prompt(""));
    let extra = ToolId::parse("one/extra").unwrap();
    assert!(
        run.catalog.get(&extra).is_none(),
        "only a render shows one/extra"
    );
    let answer = call(&run, "one/extra")
        .await
        .expect("the call reaches the one Pack");
    assert_eq!(answer.text(), "one:one/extra");
}
