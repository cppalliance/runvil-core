//! A refused send leaves the last issued request in place.

use runvil_types::InferenceRoundId;

use super::*;
use crate::execute::tests::models_loop::loop_scenario;
use crate::test_support::rig::Rig;

#[test]
fn a_refused_send_writes_no_chat_record() {
    // The loop models' 4096-token window holds the first round, which
    // anchors at 3500 tokens, so 400 characters of new text and the
    // 512-token reserve refuse the second request before it leaves.
    let section = "context:user('xxxxx')\n\
         models.loop()\n\
         context:user(string.rep('y', 400))\n\
         local ok, err = pcall(models.loop)\n\
         assert(not ok and err.reason == 'precheck', 'the precheck refuses the send')\n\
         return err.reason";
    let scripted = ScriptedChat::new(vec![reply_with_usage("ok", 3400, 100, None)]);
    let rig = Rig::run(loop_scenario(one_section(section)).chat(&scripted));
    assert_eq!(
        rig.trace().text(),
        "precheck",
        "the section catches its own overflow"
    );
    let chats: Vec<(InferenceRoundId, Option<InferenceRoundId>, u64, &[Value])> = rig
        .issued()
        .iter()
        .filter_map(|record| match record {
            EffectRecord::Chat {
                round,
                after,
                keep,
                messages,
                ..
            } => Some((*round, *after, *keep, messages.as_slice())),
            _ => None,
        })
        .collect();
    assert_eq!(
        chats.len(),
        1,
        "the refused send is not recorded: {chats:?}"
    );
    assert_eq!(
        chats[0],
        (
            InferenceRoundId::new(0),
            None,
            0,
            &[json!({ "role": "user", "blocks": [{"type":"text", "text":"xxxxx"}] })][..]
        )
    );
}
