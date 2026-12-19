use super::ProviderStream;
use crate::anthropic::AnthropicStream;

fn stream(usage: bool) -> ProviderStream<AnthropicStream> {
    ProviderStream::start("m", 7, usage)
}

#[test]
fn s16_17_s16_23_pieces_become_chunks_and_the_end_comes_once() {
    let mut translated = stream(false);
    let text = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\r\n\r\n\
                event: content_block_delta\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"h\u{e9}\"}}";
    let bytes = text.as_bytes();
    // Cut inside `é`: nothing for the half event, then the first event.
    let cut = text.find('\u{e9}').unwrap() + 1;
    let (any, sent) = translated.push(&bytes[..20]).unwrap();
    assert!(!any && sent.is_empty());
    let (any, sent) = translated.push(&bytes[20..cut]).unwrap();
    assert!(any);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("\"role\":\"assistant\""));
    let (any, sent) = translated.push(&bytes[cut..]).unwrap();
    assert!(!any && sent.is_empty());
    assert!(!translated.finished());
    // The stream ends without its blank line and without `message_stop`.
    let sent = translated.end().unwrap();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[0].contains("\"content\":\"h\u{e9}\""));
    assert!(sent[1].contains("\"finish_reason\":\"stop\""));
    assert_eq!(sent[2], "data: [DONE]\n\n");
    assert!(translated.finished());
    assert!(translated.end().unwrap().is_empty());
}

#[test]
fn s8_5_s16_17_only_an_event_carrying_data_is_the_first_word() {
    // D-129: blank lines, comments and an event with a name but no `data:`
    // are not the provider's first word.
    let mut translated = stream(false);
    for bytes in [
        &b"\n\n"[..],
        b": keep-alive\n\n",
        b"event: ping\n\n",
        b"id: 1\r\n\r\n",
    ] {
        let (any, sent) = translated.push(bytes).unwrap();
        assert!(!any && sent.is_empty(), "{bytes:?}");
    }
    let (any, _) = translated
        .push(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
        .unwrap();
    assert!(any);
}

#[test]
fn s16_22_an_error_event_finishes_the_translation() {
    let mut translated = stream(true);
    let (any, sent) = translated
        .push(
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow\"}}\n\n\
              event: message_stop\ndata: {}\n\n",
        )
        .unwrap();
    assert!(any);
    assert_eq!(
        sent,
        vec![
            "data: {\"error\":{\"code\":\"upstream_rate_limited\",\"message\":\"slow\",\
             \"type\":\"rate_limit_error\"}}\n\n"
        ]
    );
    assert!(translated.finished());
    assert!(translated.end().unwrap().is_empty());
}
