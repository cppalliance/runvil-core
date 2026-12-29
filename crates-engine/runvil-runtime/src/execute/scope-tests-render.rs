//! Rule one's checks of a render's answer, one test per check and
//! table-driven where the shape allows, and the order each set keeps
//! around a render that reorders its Pack's tools and adds model-only
//! ones. A catalog tool keeps the parameters it was offered with.

use super::*;

/// The Pack id `id`.
#[track_caller]
fn pack(id: &str) -> PackId {
    PackId::parse(id).expect("a fixture Pack id")
}

#[test]
fn grouping_and_layout_distinguish_pack_prefixes_in_both_sets() {
    let tools = catalog(["kit/read", "kitten/read", "kitten/list", "kit/list"].map(info));
    let offers = SectionOffers::static_first(
        &[listed("kit/read"), listed("kitten/read")],
        &[listed("kitten/list"), listed("kit/list")],
    );
    let asked = offered_packs(&offers);
    assert_eq!(
        asked,
        [
            sets("kit", vec![info("kit/read")], vec![info("kit/list")]),
            sets(
                "kitten",
                vec![info("kitten/read")],
                vec![info("kitten/list")]
            ),
        ]
    );
    let frozen = merge_tool_sets(&offers, asked, &tools).expect("both Packs validate");
    let mut expected = vec!["kit_read=kit/read", "kitten_read=kitten/read"];
    expected.extend(DISCOVERY);
    assert_eq!(sited(frozen.static_set()), expected);
    assert_eq!(
        sited(frozen.dynamic_set()),
        ["kitten_list=kitten/list", "kit_list=kit/list"]
    );
}

#[test]
fn validation_borrows_the_offered_schemas_in_both_sets() {
    let offers = SectionOffers::static_first(
        &[listed("web/read"), adhoc("local")],
        &[listed("web/search")],
    );
    let asked = validation_packs(&offers);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].static_set.len(), 1);
    assert_eq!(asked[0].dynamic_set.len(), 1);
    for (tool, schema) in [
        (
            &offers.static_tools[0],
            &asked[0].static_set[0].input_schema,
        ),
        (
            &offers.dynamic_tools[0],
            &asked[0].dynamic_set[0].input_schema,
        ),
    ] {
        let OfferedTool::Catalog(_, info) = tool else {
            panic!("the fixture offers a catalog tool");
        };
        assert!(std::ptr::eq(schema, &raw const info.input_schema));
    }
}

#[test]
fn rule_one_refuses_an_answer_whose_packs_are_not_the_ones_asked_in_offer_order() {
    let tools = catalog([info("web/fetch"), info("gh/one")]);
    let offers = SectionOffers {
        static_tools: vec![listed("web/fetch")],
        dynamic_tools: vec![listed("gh/one")],
        packs: vec![pack("gh"), pack("web")],
    };
    let asked = offered_packs(&offers);
    assert_eq!(
        asked,
        [
            sets("gh", Vec::new(), vec![info("gh/one")]),
            sets("web", vec![info("web/fetch")], Vec::new()),
        ],
        "a Pack first offered into the Dynamic Set is asked before the Static Set's"
    );
    let (gh, web) = (asked[0].clone(), asked[1].clone());
    for (case, answered) in [
        ("the Static Set's Pack first", vec![web.clone(), gh.clone()]),
        ("one missing", vec![gh.clone()]),
        ("one twice", vec![gh.clone(), web.clone(), gh.clone()]),
        (
            "one never asked",
            vec![gh.clone(), sets("kit", Vec::new(), Vec::new())],
        ),
    ] {
        let answered_packs: Vec<String> =
            answered.iter().map(|sets| sets.pack.to_string()).collect();
        let error = merge_tool_sets(&offers, answered, &tools).expect_err(case);
        assert_eq!(
            (error.code, error.to_string()),
            (
                ErrorCode::ToolSetsInvalid,
                format!(
                    "the render answered the Packs [{}] where the section offered the Packs \
                     [gh, web]; a render answers each offered Pack once, in offer order",
                    answered_packs.join(", ")
                )
            ),
            "{case}"
        );
    }
}

#[test]
fn rule_one_refuses_a_rendered_tool_outside_what_its_pack_was_asked() {
    let tools = catalog(["web/fetch", "web/search", "web/other", "gh/one"].map(info));
    let offers = SectionOffers::static_first(
        &[listed("web/fetch")],
        &[listed("web/search"), listed("gh/one")],
    );
    let asked = offered_packs(&offers);
    let (web, gh) = (0, 1);
    let cases = [
        (
            "a model-only tool in a set its Pack was not offered into",
            gh,
            OfferMode::Static,
            "gh/new",
            "the gh Pack's render returned gh/new of the gh Pack in the Static Set, a set the \
             section did not offer the gh Pack into; a render returns tools only for the sets \
             the section offered its Pack into",
        ),
        (
            "a model-only tool under another Pack's id",
            web,
            OfferMode::Static,
            "gh/new",
            "the web Pack's render returned gh/new of the gh Pack in the Static Set; a Pack \
             renders only tools whose id starts with its own Pack id",
        ),
        (
            "another Pack's catalog tool",
            web,
            OfferMode::Dynamic,
            "gh/one",
            "the web Pack's render returned gh/one of the gh Pack in the Dynamic Set; a Pack \
             renders only tools whose id starts with its own Pack id",
        ),
        (
            "a catalog tool the section never offered",
            web,
            OfferMode::Static,
            "web/other",
            "the render returned web/other of the web Pack in the Static Set, a run catalog \
             tool the section did not offer in that set; a render returns a catalog tool only \
             into a set the section offered it in",
        ),
        (
            "a catalog tool the section offered only into the Dynamic Set",
            web,
            OfferMode::Static,
            "web/search",
            "the render returned web/search of the web Pack in the Static Set, a run catalog \
             tool the section did not offer in that set; a render returns a catalog tool only \
             into a set the section offered it in",
        ),
        (
            "a catalog tool the section offered only into the Static Set",
            web,
            OfferMode::Dynamic,
            "web/fetch",
            "the render returned web/fetch of the web Pack in the Dynamic Set, a run catalog \
             tool the section did not offer in that set; a render returns a catalog tool only \
             into a set the section offered it in",
        ),
    ];
    for (case, index, set, id, message) in cases {
        let mut answered = asked.clone();
        set_mut(&mut answered[index], set).push(info(id));
        let error = merge_tool_sets(&offers, answered, &tools).expect_err(case);
        assert_eq!(
            (error.code, error.to_string()),
            (ErrorCode::ToolSetsInvalid, message.to_owned()),
            "{case}"
        );
    }
}

#[test]
fn rule_one_refuses_an_offered_tool_listed_with_other_parameters() {
    let tools = catalog([info("web/fetch")]);
    let offers = SectionOffers::static_first(&[listed("web/fetch")], &[]);
    let other = json!({ "type": "object", "properties": { "url": { "type": "string" } } });
    let reshaped = || {
        let mut tool = info("web/fetch");
        tool.input_schema = other.clone();
        tool
    };
    for (case, answered) in [
        ("the offered tool alone", vec![reshaped()]),
        (
            "a repeat of it after a copy that matches",
            vec![info("web/fetch"), reshaped()],
        ),
    ] {
        let error = merge_tool_sets(&offers, web(answered, Vec::new()), &tools).expect_err(case);
        assert_eq!(
            (error.code, error.to_string()),
            (
                ErrorCode::ToolSetsInvalid,
                "the web Pack's render returned web/fetch of the web Pack in the Static Set with \
                 other parameters than the section offered it with; a render keeps a catalog \
                 tool's parameters, so it returns other parameters as a tool under a name of \
                 its own"
                    .to_owned()
            ),
            "{case}"
        );
    }
}

#[test]
fn rule_one_accepts_an_offered_tool_renamed_and_described_anew_beside_a_tool_with_other_parameters()
{
    let tools = catalog([info("web/fetch")]);
    let offers = SectionOffers::static_first(&[listed("web/fetch")], &[]);
    let mut renamed = info("web/fetch").with_wire_name("Fetch");
    renamed.description = "Fetch one page.".to_owned();
    let mut lite = info("web/fetch_lite");
    lite.input_schema = json!({ "type": "object", "properties": { "url": { "type": "string" } } });
    let frozen = merge_tool_sets(&offers, web(vec![renamed, lite], Vec::new()), &tools)
        .expect("a new name and description, and a tool only the model sees, are allowed");
    assert_eq!(
        sited(frozen.static_set()),
        ["Fetch=web/fetch", "web_fetch_lite=web/fetch_lite"]
    );
}

#[test]
fn rule_one_keeps_the_first_copy_of_a_tool_a_render_repeats_within_a_set() {
    let tools = catalog([info("web/fetch")]);
    let rendered = web(
        vec![
            info("web/fetch").with_wire_name("first"),
            info("web/only"),
            info("web/fetch").with_wire_name("second"),
            info("web/only").with_wire_name("again"),
        ],
        Vec::new(),
    );
    let offers = SectionOffers::static_first(&[listed("web/fetch")], &[]);
    let frozen =
        merge_tool_sets(&offers, rendered, &tools).expect("a repeat is dropped, not refused");
    assert_eq!(
        sited(frozen.static_set()),
        ["first=web/fetch", "web_only=web/only"]
    );
}

#[test]
fn each_set_keeps_offer_order_around_a_render_that_reorders_and_adds_model_only_tools() {
    let tools = catalog(["kit/a", "kit/b", "web/fetch", "gh/one"].map(info));
    let static_tools = [
        listed("kit/b"),
        adhoc("grab"),
        listed("web/fetch"),
        listed("kit/a"),
    ];
    let dynamic_tools = [adhoc("late"), listed("gh/one")];
    let offers = SectionOffers::static_first(&static_tools, &dynamic_tools);
    let mut rendered = offered_packs(&offers);
    let packs: Vec<String> = rendered.iter().map(|sets| sets.pack.to_string()).collect();
    assert_eq!(packs, ["kit", "web", "gh"]);
    rendered[0].static_set = vec![info("kit/extra"), info("kit/a"), info("kit/b")];
    rendered[2].dynamic_set.push(info("gh/added"));
    let frozen = merge_tool_sets(&offers, rendered, &tools).expect("the sets merge");
    let mut expected = vec![
        "kit_extra=kit/extra",
        "kit_a=kit/a",
        "kit_b=kit/b",
        "grab=adhoc/grab",
        "web_fetch=web/fetch",
    ];
    expected.extend(DISCOVERY);
    assert_eq!(
        sited(frozen.static_set()),
        expected,
        "the kit block sits where kit/b was first offered, in the render's order"
    );
    assert_eq!(
        sited(frozen.dynamic_set()),
        ["late=adhoc/late", "gh_one=gh/one", "gh_added=gh/added"]
    );
}

#[test]
fn the_stored_pack_order_is_the_whole_of_what_a_render_is_asked() {
    // `SectionOffers::packs` is the only producer of the Pack order, so a
    // Pack it does not name is never asked: the offered tools still fill
    // the slots it does name, and nothing else gains one. A second
    // producer would ask a Pack the section never stored, at the front.
    let offers = SectionOffers {
        static_tools: vec![listed("web/fetch")],
        dynamic_tools: vec![listed("gh/one")],
        packs: vec![pack("web")],
    };
    assert_eq!(
        offered_packs(&offers),
        [sets("web", vec![info("web/fetch")], Vec::new())],
        "a Pack outside the stored order is asked nowhere"
    );
}

#[test]
fn a_render_rules_message_names_both_asked_and_answered_packs_and_never_renders_subjectless() {
    let tools = catalog([info("web/fetch"), info("gh/one")]);
    let offers = SectionOffers {
        static_tools: vec![listed("web/fetch")],
        dynamic_tools: vec![listed("gh/one")],
        packs: vec![pack("gh"), pack("web")],
    };
    let asked = offered_packs(&offers);
    let error = merge_tool_sets(&offers, asked.into_iter().rev().collect(), &tools)
        .expect_err("the render answered the Packs in the wrong order");
    assert_eq!(
        error.to_string(),
        "the render answered the Packs [web, gh] where the section offered the Packs [gh, web]; \
         a render answers each offered Pack once, in offer order",
        "the message names both the asked and the answered Packs"
    );
}
