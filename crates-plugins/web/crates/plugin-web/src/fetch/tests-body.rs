//! Body tests for [`WebFetch`]: the byte cap refuses an oversized HTML or
//! structured body (declared, streamed, or decompressed) and truncates a
//! flat-text body, `max_chars` truncates on a character boundary and is
//! clamped to the ceiling, HTML routes through extraction or raw render,
//! JSON is returned verbatim, an unsupported or absent content type is
//! refused naming it, and a declared charset decodes the body.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_html_is_refused() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(4096)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/large");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an oversized HTML body is a soft return")
        .text()
        .to_owned();

    assert!(
        result.contains("exceeds") && result.contains("4096"),
        "got: {result}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_content_length_over_cap_is_refused_before_read() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(4096)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/liar");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a declared Content-Length over the cap is a soft return")
        .text()
        .to_owned();

    assert!(
        result.contains("exceeds") && result.contains("4096"),
        "got: {result}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gzip_bomb_refused_on_decompressed_count() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(4096)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/gzip");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a gzip body that decompresses past the cap is a soft return")
        .text()
        .to_owned();

    assert!(result.contains("exceeds"), "got: {result}");
}

/// The whole page is over the default `max_chars`, so falling back to it would
/// return only the menu at its top.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_article_below_a_long_menu_is_returned_and_raw_returns_the_menu() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);
    let url = format!("http://localhost:{port}/archive");

    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an archive fetch must succeed")
        .text()
        .to_owned();
    let (header, body) = split_header(&out);
    assert!(
        header.contains("extraction: readability") && header.contains("truncated: false"),
        "got: {header}"
    );
    assert!(
        body.contains("The article a reader came for"),
        "got: {body}"
    );
    assert!(!body.contains("Archive entry"), "got: {body}");

    let out = tool
        .call(serde_json::json!({ "url": url, "raw": true }))
        .await
        .expect("a raw archive fetch must succeed")
        .text()
        .to_owned();
    let (header, body) = split_header(&out);
    assert!(
        header.contains("extraction: raw-html") && header.contains("truncated: true"),
        "got: {header}"
    );
    assert!(body.contains("Archive entry number 0"), "got: {body}");
    assert!(
        !body.contains("The article a reader came for"),
        "got: {body}"
    );
}

/// `readabilityrs` finds no article, so the whole page is returned and cut
/// at `max_chars`, though it is over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_with_no_article_over_max_chars_returns_the_cut_whole_page() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);
    let url = format!("http://localhost:{port}/topics");

    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a topics fetch must succeed")
        .text()
        .to_owned();
    let (header, body) = split_header(&out);

    assert!(
        header.contains("extraction: raw-html") && header.contains("truncated: true"),
        "got: {header}"
    );
    assert!(body.contains("Forum topic number 0"), "got: {body}");
}

/// Trimmed, the whole page fits the default `max_chars`, but the fetch cuts
/// it untrimmed, and its leading spaces alone fill the cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_article_under_leading_spaces_is_returned_when_they_push_the_page_over() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);
    let url = format!("http://localhost:{port}/padded");

    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a padded fetch must succeed")
        .text()
        .to_owned();
    let (header, body) = split_header(&out);

    assert!(
        header.contains("extraction: readability") && header.contains("truncated: false"),
        "got: {header}"
    );
    assert!(
        body.contains("The article a reader came for"),
        "got: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_over_max_chars_is_truncated_on_char_boundary() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let max_chars = 25usize;
    let url = format!("http://localhost:{port}/unicode");
    let out = tool
        .call(serde_json::json!({ "url": url, "max_chars": max_chars }))
        .await
        .expect("a unicode fetch through allow_exact must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("truncated: true"), "got: {header}");
    assert_eq!(body.chars().count(), max_chars, "got: {body:?}");
    assert!(
        body.contains('é') || body.contains('ï') || body.contains('ç'),
        "got: {body:?}"
    );
    assert!(!body.contains('\u{FFFD}'), "got: {body:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_call_max_chars_is_clamped_to_the_configured_ceiling() {
    let (port, _hits) = spawn_server().await;
    // A tiny ceiling: a huge per-call request must be clamped to it.
    let config = loopback_builder(port).max_chars(10).build().expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/plainbig");
    let out = tool
        .call(serde_json::json!({ "url": url, "max_chars": 1_000_000 }))
        .await
        .expect("a plain fetch must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("truncated: true"), "got: {header}");
    assert_eq!(
        body.chars().count(),
        10,
        "the per-call max_chars must be clamped to the ceiling, got {} chars",
        body.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_one_byte_under_cap_succeeds_untruncated() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(ARTICLE_HTML.len() + 1)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/");
    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a body one byte under the cap must be accepted")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("truncated: false"), "got: {header}");
    assert!(body.contains("substantial paragraph"), "got: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn html_is_extracted_and_reports_readability() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/");
    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a loopback html fetch must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("extraction: readability"), "got: {header}");
    assert!(body.contains("substantial paragraph"), "got: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_forces_whole_page_render_keeping_table() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/table");
    let out = tool
        .call(serde_json::json!({ "url": url, "raw": true }))
        .await
        .expect("a raw table fetch must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("extraction: raw-html"), "got: {header}");
    assert!(
        body.contains("WIDGETROW") && body.contains("GADGETROW"),
        "got: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_is_returned_verbatim_as_plain() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/json");
    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a json fetch must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("extraction: plain"), "got: {header}");
    assert_eq!(body, JSON_BODY, "got: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_json_is_hard_refused_not_truncated() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(4096)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/jsonbig");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an oversized json body is a soft return")
        .text()
        .to_owned();

    assert!(
        result.contains("exceeds") && result.contains("4096"),
        "got: {result}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flat_text_body_read_failure_is_soft() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/plainbroken");
    // The mid-stream failure must be a soft (recoverable) return, never a
    // hard error: identical to the HTML and structured routes. A `text()`
    // return proves the outcome was soft trusted output.
    let outcome = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a mid-stream flat-text failure must be a soft return, not a hard error");
    assert!(
        outcome.is_trusted(),
        "a soft body-read failure must be trusted output"
    );
    let result = outcome.text().to_owned();
    assert!(
        result.contains("could not be read") || result.contains("network error"),
        "got: {result}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrecognized_charset_is_refused_naming_the_label() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/badcharset");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an unrecognized charset is a soft return")
        .text()
        .to_owned();

    assert!(result.contains("not-a-charset"), "got: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pdf_is_refused_naming_the_type() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/pdf");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a pdf response is a soft return")
        .text()
        .to_owned();

    assert!(result.contains("application/pdf"), "got: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn octet_stream_is_refused() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/octet");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an octet-stream response is a soft return")
        .text()
        .to_owned();

    assert!(result.contains("application/octet-stream"), "got: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_content_type_is_refused() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/notype");
    let result = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an absent content type is a soft return")
        .text()
        .to_owned();

    assert!(result.contains("no content type"), "got: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latin1_page_decodes_with_declared_charset() {
    let (port, _hits) = spawn_server().await;
    let tool = loopback_tool(port);

    let url = format!("http://localhost:{port}/latin1");
    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("a latin-1 fetch must succeed")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("extraction: plain"), "got: {header}");
    assert!(body.contains('é'), "got: {body:?}");
    assert!(!body.contains('\u{FFFD}'), "got: {body:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_text_over_cap_is_truncated_not_refused() {
    let (port, _hits) = spawn_server().await;
    let config = loopback_builder(port)
        .max_bytes(4096)
        .build()
        .expect("valid");
    let tool = on_this_runtime(&FetchClient::try_with_config(config).expect("client builds"));

    let url = format!("http://localhost:{port}/plainbig");
    let out = tool
        .call(serde_json::json!({ "url": url }))
        .await
        .expect("an oversized flat-text body must be truncated, not refused")
        .text()
        .to_owned();

    let (header, body) = split_header(&out);
    assert!(header.contains("truncated: true"), "got: {header}");
    assert!(header.contains("extraction: plain"), "got: {header}");
    assert_eq!(body.len(), 4096, "got {} bytes", body.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strip_links_reclaims_trailing_prose_and_preserves_provenance_headers() {
    let mut items = String::new();
    for i in 0..60 {
        write!(
            items,
            r#"<p>Entry {i} references <a href="/documentation/section/reference/item-{i}/details">item {i}</a>.</p>"#
        )
        .expect("writing to a String cannot fail");
    }
    let html = format!(
        "<html><head><title>Link Heavy</title></head><body><article><h1>Link Heavy</h1>{items}\
         <p>TRAILING SENTINEL PROSE</p></article></body></html>"
    );
    let app = Router::new().route(
        "/links",
        get(move || {
            let body = html.clone();
            async move { Html(body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });

    let tool = loopback_tool(port);
    let url = format!("http://localhost:{port}/links");
    let limit = 2_000usize;
    let kept = tool
        .call(serde_json::json!({ "url": url, "max_chars": limit, "strip_links": false }))
        .await
        .expect("fetch with links succeeds")
        .text()
        .to_owned();
    let stripped = tool
        .call(serde_json::json!({ "url": url, "max_chars": limit, "strip_links": true }))
        .await
        .expect("fetch without links succeeds")
        .text()
        .to_owned();

    let (kept_header, kept_body) = split_header(&kept);
    let (stripped_header, stripped_body) = split_header(&stripped);
    assert!(
        stripped_header.starts_with(&format!("url: {url}\n")),
        "got: {stripped_header}"
    );
    assert!(
        stripped_header.contains("truncated: false")
            && stripped_header.contains("extraction: readability")
            && stripped_header.contains("title: Link Heavy"),
        "got: {stripped_header}"
    );
    assert!(
        kept_header.contains("truncated: true") && !kept_body.contains("TRAILING SENTINEL PROSE"),
        "expected link-heavy fetch to truncate before sentinel: {kept_header}\n{kept_body}"
    );
    assert!(
        stripped_body.contains("TRAILING SENTINEL PROSE")
            && !stripped_body.contains("(http://localhost:"),
        "got: {stripped_body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strip_links_unwraps_mediawiki_and_leaves_plain_and_json_untouched() {
    let wiki = r#"<html><head><title>Wiki Page</title></head><body>
        <div id="mw-content-text"><div class="mw-parser-output">
        <p>See <a href="/wiki/Target">Target topic</a> and <a href="https://ext.example/">External</a>.</p>
        </div></div></body></html>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let port = listener.local_addr().expect("addr").port();
    let app = Router::new()
        .route("/wiki", get(move || async move { Html(wiki) }))
        .route("/json", get(json_route))
        .route(
            "/plain",
            get(|| async { "plain [link](https://example.com)" }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });

    let tool = loopback_tool(port);
    let wiki_out = tool
        .call(serde_json::json!({
            "url": format!("http://localhost:{port}/wiki"),
            "strip_links": true
        }))
        .await
        .expect("wiki fetch succeeds")
        .text()
        .to_owned();
    let (wiki_header, wiki_body) = split_header(&wiki_out);
    assert!(
        wiki_header.contains("extraction: mediawiki") && wiki_header.contains("title: Wiki Page"),
        "got: {wiki_header}"
    );
    assert!(
        wiki_body.contains("Target topic")
            && wiki_body.contains("External")
            && !wiki_body.contains("http://localhost:")
            && !wiki_body.contains("https://ext.example/"),
        "got: {wiki_body}"
    );

    let json_out = tool
        .call(serde_json::json!({
            "url": format!("http://localhost:{port}/json"),
            "strip_links": true
        }))
        .await
        .expect("json fetch succeeds")
        .text()
        .to_owned();
    let (json_header, json_body) = split_header(&json_out);
    assert!(
        json_header.contains("extraction: plain") && !json_header.contains("title:"),
        "got: {json_header}"
    );
    assert_eq!(json_body, JSON_BODY);

    let plain_out = tool
        .call(serde_json::json!({
            "url": format!("http://localhost:{port}/plain"),
            "strip_links": true
        }))
        .await
        .expect("plain fetch succeeds")
        .text()
        .to_owned();
    let (plain_header, plain_body) = split_header(&plain_out);
    assert!(
        plain_header.contains("extraction: plain") && !plain_header.contains("title:"),
        "got: {plain_header}"
    );
    assert_eq!(plain_body, "plain [link](https://example.com)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_readability_reports_kept_of_total_and_title() {
    let prose = "<p>Substantial article prose describing the release in detail.</p>".repeat(6);
    let mut nav = String::new();
    for i in 0..12 {
        write!(nav, r#"<li><a href="/s/{i}">Navigation item {i}</a></li>"#)
            .expect("writing to a String cannot fail");
    }
    let html = format!(
        "<html><head><title>Release Notes</title></head><body>\
         <nav><ul>{nav}</ul></nav><article><h1>Release Notes</h1>{prose}</article></body></html>"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let port = listener.local_addr().expect("addr").port();
    let app = Router::new().route(
        "/notes",
        get(move || {
            let body = html.clone();
            async move { Html(body) }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serves");
    });

    let tool = loopback_tool(port);
    let out = tool
        .call(serde_json::json!({ "url": format!("http://localhost:{port}/notes") }))
        .await
        .expect("notes fetch succeeds")
        .text()
        .to_owned();
    let (header, _body) = split_header(&out);
    let lines: Vec<&str> = header.lines().collect();
    assert_eq!(lines.len(), 4, "got: {header}");
    assert!(
        lines[2].starts_with("extraction: readability, ")
            && lines[2].ends_with(" characters; set raw for the whole page"),
        "got: {}",
        lines[2]
    );
    assert_eq!(lines[3], "title: Release Notes");
}
