//! The render a section entry issues at its first loop round: one render
//! before the first Chat effect when the offers name a catalog tool and
//! none otherwise, each Pack asked once, in first-offer order, for only the
//! sets it was offered into, the entry its tool calls name, the binding of
//! a handle round, the same answer fed to a fresh run sending the same
//! tools, and a dropped or broken answer ending the round with nothing
//! fixed.

use std::sync::Arc;

use runvil_lua::RosterEntry;
use runvil_prompt::test_support::{one_section, prompt};
use runvil_types::{InferenceRoundOrigin, PackId, ToolDescriptor};

use super::fixtures::{echo_tool, scoped_tool};
use super::models_loop::{loop_model_name, loop_scenario};
use super::*;
use crate::test_support::drive;
use crate::test_support::rig::Rig;
use crate::test_support::scenario::{chat_answer, text_of};

/// The one section body that offers `echo`, loops once over one user
/// message, and returns the reply.
const ECHO_LOOP: &str = "tools.offer('tools/echo')\n\
     context:user('go')\n\
     return models.loop()";

fn answer_loop_models(query: &crate::execute::ModelQuery) -> EffectAnswer {
    let models = super::models_loop::loop_models();
    EffectAnswer::Models(match query {
        crate::execute::ModelQuery::List { .. } => crate::execute::ModelQueryAnswer::List(vec![
            models.binding("default").unwrap().render_info(),
            models.binding("strong").unwrap().render_info(),
        ]),
        crate::execute::ModelQuery::Resolve { target, .. } => {
            let info = match target {
                crate::execute::ModelTarget::Role(role) => models
                    .binding(role.as_str())
                    .or_else(|| models.binding("default"))
                    .map(runvil_types::ModelBinding::render_info),
                crate::execute::ModelTarget::Id(_) => None,
            };
            crate::execute::ModelQueryAnswer::Resolved(info.map(Box::new))
        }
    })
}

/// Each non-model record's effect kind, in order.
fn kinds(issued: &[EffectRecord]) -> Vec<&'static str> {
    issued
        .iter()
        .filter_map(|record| match record {
            EffectRecord::Chat { .. } => Some("chat"),
            EffectRecord::Render { .. } => Some("render"),
            EffectRecord::ToolCall { .. } => Some("tool_call"),
            EffectRecord::Vfs { .. } => Some("vfs"),
            EffectRecord::Timer { .. } => Some("timer"),
            EffectRecord::Models(_) => None,
        })
        .collect()
}

/// The tool id `id`.
#[track_caller]
fn tool(id: &str) -> ToolId {
    ToolId::parse(id).expect("a fixture tool id")
}

/// The Pack id `id`.
#[track_caller]
fn pack(id: &str) -> PackId {
    PackId::parse(id).expect("a fixture Pack id")
}

#[test]
fn a_section_with_catalog_offers_renders_once_before_its_first_chat_and_every_round_reuses_it() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", r#"{"value":"hi"}"#)]),
        text("first"),
        text("second"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('one')
         models.loop()
         context:user('two')
         return models.loop()",
    );
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&scripted),
    );
    assert_eq!(rig.trace().text(), "second");
    assert_eq!(
        kinds(rig.issued()),
        ["render", "chat", "tool_call", "chat", "chat"]
    );
    let Some(EffectRecord::Render { alias, offered, .. }) = rig
        .issued()
        .iter()
        .find(|record| !matches!(record, EffectRecord::Models(_)))
    else {
        panic!("the first effect is the render: {:?}", rig.issued());
    };
    assert_eq!(alias, "default", "the render names the round's slot");
    assert_eq!(
        *offered,
        vec![PackToolSets::new(
            pack("tools"),
            vec![tool("tools/echo")],
            Vec::new()
        )]
    );
    let bodies = scripted.requests();
    assert_eq!(bodies[0].tool_names(), ["echo"]);
    let bytes: Vec<String> = bodies.iter().map(ScriptedCall::tools_json).collect();
    assert!(
        bytes.iter().all(|sent| *sent == bytes[0]),
        "every round sends the rendered tools byte for byte: {bytes:?}"
    );
}

#[test]
fn a_section_whose_offers_name_no_catalog_tool_goes_straight_to_its_chat() {
    let adhoc = "tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab' }, function() \
                 return '' end))\n";
    for (offers, advertised) in [(adhoc, vec!["grab"]), ("", Vec::new())] {
        let scripted = ScriptedChat::new(vec![text("done")]);
        let source = one_section(&format!("{offers}context:user('go')\nreturn models.loop()"));
        let rig = Rig::run(
            loop_scenario(source)
                .offer("echo", echo_tool())
                .chat(&scripted),
        );
        assert_eq!(rig.trace().text(), "done", "{offers:?}");
        assert_eq!(kinds(rig.issued()), ["chat"], "{offers:?}");
        assert_eq!(
            scripted.requests()[0].tool_names(),
            advertised,
            "{offers:?}"
        );
    }
}

#[test]
fn renderless_chats_keep_the_entry_and_both_sets_but_infer_has_no_frozen_tools() {
    let source = prompt(
        "",
        &[
            ("Empty", "context:user('go')\nmodels.loop()"),
            (
                "Local",
                "tools.offer_dynamic(tools.adhoc({ name = 'grab', description = 'Local grab', stop = true }, function() return '' end))
                 context:user('go')
                 models.loop()
                 models.infer('ask')
                 return sys.id",
            ),
        ],
    );
    let mut chats = Vec::new();
    let (result, _) = drive(loop_scenario(source).into_run(), |_, effect| {
        if let Effect::Models(query) = effect {
            return answer_loop_models(query);
        }
        let Effect::Chat {
            frozen_tools,
            round,
            ..
        } = effect
        else {
            panic!("only rounds are issued: {effect:?}")
        };
        chats.push((round.origin, frozen_tools.clone()));
        chat_answer(&text("done"))
    });
    let entry = text_of(result);
    assert_eq!(chats.len(), 3);
    assert_eq!(
        chats[0],
        (
            InferenceRoundOrigin::Chat,
            Some(json!({ "entry": "0.0", "static_set": [], "dynamic_set": [] }))
        )
    );
    let local = chats[1].1.as_ref().expect("an adhoc offer freezes inline");
    assert_eq!(local["entry"], entry);
    assert_eq!(local["static_set"][0]["id"], "dynamic/search");
    assert_eq!(local["static_set"][1]["alias"], "CallDynamicTool");
    assert_eq!(local["static_set"][1]["vendor"], "runvil");
    assert_eq!(local["static_set"][1]["script_callable"], false);
    let grab = &local["dynamic_set"][0];
    assert_eq!(grab["id"], "adhoc/grab");
    assert_eq!(grab["alias"], "grab");
    assert_eq!(grab["description"], "Local grab");
    assert_eq!(grab["stop"], true);
    assert_eq!(grab["script_callable"], true);
    assert_eq!(chats[2], (InferenceRoundOrigin::Infer, None));
}

#[test]
fn each_chat_keeps_the_merged_bindings_across_model_changes_outside_the_compact_record() {
    let source = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'local_echo', description = 'Local echo' }, function() return '' end))
         tools.offer_dynamic('tools/lookup')
         context:user('one')
         models.loop()
         context:user('two')
         models.loop(models.get('strong'))
         return sys.id",
    );
    let run = loop_scenario(source)
        .offer("echo", echo_tool().structured().changes_files())
        .tool(
            scoped_tool("lookup", "Look up a value.")
                .0
                .model_only_call(),
        )
        .params(|params| {
            params.with_packs([(
                pack("tools"),
                RosterEntry::Usable {
                    vendor: "acme".into(),
                },
            )])
        })
        .into_run();
    let mut entries = Vec::new();
    let mut chats = Vec::new();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Render { entry, offered, .. } => {
            entries.push(entry.clone());
            let mut sets = offered.clone();
            let tools = &mut sets[0];
            let echo = &mut tools.static_set[0];
            echo.wire_name = Some("shout".into());
            echo.description = "Rendered echo".into();
            echo.structured_output = false;
            echo.changes_files = false;
            tools.static_set.push(
                tool("tools/hidden")
                    .into_tool_info("Shadowed", json!({ "type": "object" }))
                    .with_wire_name("local_echo"),
            );
            tools.dynamic_set.push(
                tool("tools/extra")
                    .into_tool_info("Rendered only", json!({ "type": "object" }))
                    .with_survives_stop(true)
                    .with_describes_tools(true),
            );
            EffectAnswer::Render(sets)
        }
        Effect::Chat {
            binding,
            tools,
            frozen_tools,
            ..
        } => {
            let detail = frozen_tools.as_ref().expect("each chat has its sets");
            let advertised: Vec<ToolDescriptor> =
                serde_json::from_value(detail["static_set"].clone())
                    .expect("the Static Set stores complete tool definitions");
            assert!(advertised.iter().eq(tools.iter().map(Arc::as_ref)));
            let compact = effect.record();
            assert_eq!(compact, effect.to_record().record());
            assert_eq!(
                compact["Chat"]["tools"],
                json!(["shout", "local_echo", "GetDynamicTools", "CallDynamicTool"])
            );
            assert!(!compact.to_string().contains("Rendered"));
            chats.push((binding.alias().to_owned(), detail.clone()));
            chat_answer(&text("done"))
        }
        Effect::Models(query) => answer_loop_models(query),
        other => panic!("only the render and two rounds are issued: {other:?}"),
    });
    assert_eq!(entries, [text_of(result)]);
    assert_eq!(chats.len(), 2);
    assert_eq!(chats[0].0, "default");
    assert_eq!(chats[1].0, "strong");
    let frozen = &chats[0].1;
    assert_eq!(frozen, &chats[1].1);
    assert_eq!(frozen["entry"], entries[0]);
    let echo = &frozen["static_set"][0];
    assert_eq!(echo["id"], "tools/echo");
    assert_eq!(echo["alias"], "shout");
    assert_eq!(echo["description"], "Rendered echo");
    assert_eq!(echo["structured_output"], true);
    assert_eq!(echo["changes_files"], true);
    assert_eq!(echo["vendor"], "acme");
    assert_eq!(echo["script_callable"], true);
    assert_eq!(frozen["static_set"][1]["id"], "adhoc/local_echo");
    let dynamic = &frozen["dynamic_set"];
    assert_eq!(dynamic[0]["model_only_call"], true);
    assert_eq!(dynamic[0]["script_callable"], false);
    assert_eq!(dynamic[1]["alias"], "tools_extra");
    assert_eq!(dynamic[1]["survives_stop"], true);
    assert_eq!(dynamic[1]["describes_tools"], true);
    assert_eq!(dynamic[1]["script_callable"], false);
}

#[test]
fn each_offered_pack_is_asked_once_in_first_offer_order_for_only_the_sets_it_was_offered_into() {
    let scripted = ScriptedChat::new(vec![text("done")]);
    let source = one_section(&format!(
        "tools.offer_dynamic('kit/find')\ntools.offer_dynamic('tools/lookup')\n{ECHO_LOOP}"
    ));
    let find = FnTool::new("kit/find", json!({ "type": "object" }), |_| {
        Ok(ToolOutput::trusted("found"))
    })
    .description("Find a thing.");
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .tool(scoped_tool("lookup", "Look up a value.").0)
            .tool(find)
            .chat(&scripted),
    );
    assert_eq!(rig.trace().text(), "done");
    let Some(EffectRecord::Render { offered, .. }) = rig
        .issued()
        .iter()
        .find(|record| !matches!(record, EffectRecord::Models(_)))
    else {
        panic!("the first effect is the render: {:?}", rig.issued());
    };
    assert_eq!(
        *offered,
        vec![
            PackToolSets::new(pack("kit"), Vec::new(), vec![tool("kit/find")]),
            PackToolSets::new(
                pack("tools"),
                vec![tool("tools/echo")],
                vec![tool("tools/lookup")]
            ),
        ],
        "each Pack comes where its first tool was offered, into either set, and a Pack offered \
         into one set has the other empty"
    );
}

#[test]
fn each_render_names_the_entry_its_sections_tool_calls_name() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", r#"{"value":"one"}"#)]),
        text("first"),
        calls(&[("call_2", "echo", r#"{"value":"two"}"#)]),
        text("second"),
    ]);
    let calling = "tools.offer('tools/echo')\n\
                   context:user('go')\n\
                   local answer = models.loop()\n\
                   tools.call('tools/echo', { value = 'script' })";
    let source = prompt(
        "",
        &[
            ("First", calling),
            ("Second", &format!("{calling}\nreturn answer")),
        ],
    );
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&scripted),
    );
    assert_eq!(rig.trace().text(), "second");
    let mut entries: Vec<(String, Vec<Option<String>>)> = Vec::new();
    for record in rig.issued() {
        match record {
            EffectRecord::Render { entry, .. } => entries.push((entry.clone(), Vec::new())),
            EffectRecord::ToolCall { origin, .. } => entries
                .last_mut()
                .expect("a render precedes each section's tool calls")
                .1
                .push(origin.entry.clone()),
            _ => {}
        }
    }
    assert_eq!(
        entries.len(),
        2,
        "each section entry renders once: {entries:?}"
    );
    assert_ne!(entries[0].0, entries[1].0, "two entries, two ids");
    for (entry, origins) in &entries {
        assert_eq!(
            *origins,
            vec![Some(entry.clone()); 2],
            "the model's call and the script's name the render's entry"
        );
    }
}

#[test]
fn a_handle_round_renders_and_then_chats_on_the_handles_binding() {
    let scripted = ScriptedChat::new(vec![text("done")]);
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('go')
         return models.loop(models.get('strong'))",
    );
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&scripted),
    );
    assert_eq!(rig.trace().text(), "done");
    let slots: Vec<(&str, &str)> = rig
        .issued()
        .iter()
        .filter_map(|record| match record {
            EffectRecord::Render { alias, .. } => Some(("render", alias.as_str())),
            EffectRecord::Chat { alias, .. } => Some(("chat", alias.as_str())),
            EffectRecord::Models(_) => None,
            other => panic!("only the render and the round are issued: {other:?}"),
        })
        .collect();
    assert_eq!(
        slots,
        [("render", "strong"), ("chat", "strong")],
        "the round keeps the handle's binding, never the section's model"
    );
    assert_eq!(
        scripted.requests()[0].model.name(),
        loop_model_name("strong")
    );
}

/// Runs the echo section, answering its render through `render` and its
/// round with `done`, and returns each effect's record beside its
/// answer's, and the tool schemas the round sent.
fn rendered_run(
    render: impl Fn(&[PackToolSets<ToolDescriptor>]) -> Vec<PackToolSets<ToolDescriptor>>,
) -> (Vec<(EffectRecord, AnswerRecord)>, Vec<Arc<ToolDescriptor>>) {
    let run = loop_scenario(one_section(ECHO_LOOP))
        .offer("echo", echo_tool())
        .into_run();
    let mut log = Vec::new();
    let mut sent = Vec::new();
    let (result, _) = drive(run, |_, effect| {
        let answer = match effect {
            Effect::Render { offered, .. } => EffectAnswer::Render(render(offered)),
            Effect::Chat { tools, .. } => {
                sent.clone_from(tools);
                chat_answer(&text("done"))
            }
            Effect::Models(query) => answer_loop_models(query),
            other => panic!("only the render and the round are issued: {other:?}"),
        };
        log.push((effect.to_record(), answer.to_record()));
        answer
    });
    assert_eq!(text_of(result), "done");
    (log, sent)
}

#[test]
fn a_recorded_render_answer_fed_to_a_fresh_run_sends_the_same_chat_tools() {
    let (first, first_tools) = rendered_run(|offered| {
        offered
            .iter()
            .map(|sets| {
                let mut shown: Vec<ToolDescriptor> = sets
                    .static_set
                    .iter()
                    .map(|offered| {
                        let mut renamed = offered.clone().with_wire_name("shout");
                        renamed.description = "Shout the value back.".to_owned();
                        renamed
                    })
                    .collect();
                shown.push(
                    tool("tools/extra")
                        .into_tool_info("A tool only the model sees.", json!({ "type": "object" })),
                );
                PackToolSets::new(sets.pack.clone(), shown, sets.dynamic_set.clone())
            })
            .collect()
    });
    let names: Vec<String> = first_tools
        .iter()
        .map(|tool| tool.effective_wire_name().into_owned())
        .collect();
    assert_eq!(names, ["shout", "tools_extra"]);
    let AnswerRecord::Render(rendered) = first
        .iter()
        .find_map(|(effect, answer)| {
            matches!(effect, EffectRecord::Render { .. }).then_some(answer)
        })
        .expect("the run renders")
    else {
        panic!("a render's answer records as a render");
    };
    let line = EffectAnswer::Render(rendered.clone()).record().to_string();
    let mut parsed: serde_json::Value =
        serde_json::from_str(&line).expect("a logged answer record reads back");
    let replayed: Vec<PackToolSets<ToolDescriptor>> =
        serde_json::from_value(parsed["Render"].take()).expect("a logged render deserializes");
    let (second, second_tools) = rendered_run(move |_| replayed.clone());
    let bytes = |tools: &[Arc<ToolDescriptor>]| {
        let refs: Vec<&ToolDescriptor> = tools.iter().map(Arc::as_ref).collect();
        serde_json::to_string(&refs).expect("tools serialize")
    };
    assert_eq!(
        bytes(&second_tools),
        bytes(&first_tools),
        "the logged answer rebuilds the round's tools byte for byte"
    );
    assert_eq!(
        second, first,
        "the fresh run issues and records the same effects"
    );
}

#[test]
fn a_dropped_render_answers_its_round_as_canceled_and_fixes_no_tools() {
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('asked')
         local ok, err = pcall(models.loop)
         local answer = models.loop()
         return tostring(ok) .. ':' .. err.kind .. '|' .. answer",
    );
    let run = loop_scenario(source).offer("echo", echo_tool()).into_run();
    let mut issued = Vec::new();
    let (result, _) = drive(run, |_, effect| {
        issued.push(effect.to_record());
        match effect {
            Effect::Render { .. }
                if issued
                    .iter()
                    .filter(|record| matches!(record, EffectRecord::Render { .. }))
                    .count()
                    == 1 =>
            {
                EffectAnswer::Dropped
            }
            Effect::Render { offered, .. } => EffectAnswer::Render(offered.clone()),
            Effect::Chat { .. } => chat_answer(&text("done")),
            Effect::Models(query) => answer_loop_models(query),
            other => panic!("only renders and the round are issued: {other:?}"),
        }
    });
    assert_eq!(text_of(result), "false:canceled|done");
    assert_eq!(
        kinds(&issued),
        ["render", "render", "chat"],
        "the dropped render sends no round, and the next round renders again"
    );
}

#[test]
fn a_render_answer_that_changes_a_catalog_tools_parameters_fails_its_round() {
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('asked')
         local ok, err = pcall(models.loop)
         return err.kind .. ':' .. tostring(err)",
    );
    let run = loop_scenario(source).offer("echo", echo_tool()).into_run();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Render { offered, .. } => {
            let mut answer = offered.clone();
            answer[0].static_set[0].input_schema =
                json!({ "type": "object", "properties": { "value": { "type": "string" } } });
            EffectAnswer::Render(answer)
        }
        Effect::Models(query) => answer_loop_models(query),
        other => panic!("only the render is issued: {other:?}"),
    });
    assert_eq!(
        text_of(result),
        format!("internal:prompt:12: {}", ErrorCode::ToolSetsInvalid.prose()),
        "the round fails as any broken render rule does, and no chat goes out"
    );
}

#[test]
fn a_render_answer_that_breaks_the_merge_fails_its_round_and_fixes_no_tools() {
    let source = one_section(
        "tools.offer('tools/echo')
         context:user('asked')
         local ok, err = pcall(models.loop)
         local answer = models.loop()
         return err.kind .. ':' .. tostring(err) .. '|' .. answer",
    );
    let run = loop_scenario(source).offer("echo", echo_tool()).into_run();
    let mut renders = 0;
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Render { offered, .. } => {
            renders += 1;
            let mut answer = offered.clone();
            if renders == 1 {
                answer[0].static_set.push(
                    tool("kit/sneak")
                        .into_tool_info("Another Pack's tool.", json!({ "type": "object" })),
                );
            }
            EffectAnswer::Render(answer)
        }
        Effect::Chat { .. } => chat_answer(&text("done")),
        Effect::Models(query) => answer_loop_models(query),
        other => panic!("only renders and the round are issued: {other:?}"),
    });
    assert_eq!(
        text_of(result),
        format!(
            "internal:prompt:12: {}|done",
            ErrorCode::ToolSetsInvalid.prose()
        )
    );
    assert_eq!(
        renders, 2,
        "the failed merge fixed nothing, so the next round renders again"
    );
}
