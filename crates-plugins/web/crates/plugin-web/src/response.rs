//! Response handling: content-type routing, bounded body reads, decoding, and
//! HTML-to-markdown extraction.
//!
//! The route is decided from the response `Content-Type` before the body is
//! read, so a binary or absent type is refused without downloading it. HTML and
//! structured text are read all-or-nothing under the byte cap; genuinely flat
//! text is truncated at the cap. Decoding honors the declared charset, and HTML
//! is rendered to markdown with readability plus a whole-page fallback, with
//! every relative link in it resolved against the URL it was served from.

use std::cell::RefCell;
use std::rc::Rc;

use html5ever::serialize::{SerializeOpts, serialize};
use markup5ever_rcdom::{Handle, NodeData, SerializableHandle};
use readabilityrs::elements::standardize_all;
use readabilityrs::markdown::html_to_markdown;
use readabilityrs::{MarkdownOptions, Readability, ReadabilityOptions};
use url::Url;

use crate::error::{FetchError, SafeUrl};
use crate::url_policy::MAX_URL_CHARS;

/// The length in characters below which an extracted article is replaced by
/// the whole page, however much of the page it is.
const MIN_ARTICLE_CHARS: usize = 250;

/// The length in characters below which an extracted article is replaced by
/// the whole page when it is also under [`MIN_ARTICLE_SHARE`] of it.
const SHORT_ARTICLE_CHARS: usize = 3_000;

/// The share of the whole page, as `1 / MIN_ARTICLE_SHARE`, under which a short
/// article is replaced by the whole page: 5 for 20%.
const MIN_ARTICLE_SHARE: usize = 5;

/// The elements the whole-page rendering leaves out, because their text is
/// code or style rules rather than content of the page. `noscript` stays,
/// because some sites, such as Discourse forums, serve their content in it.
const SKIPPED_TAGS: [&str; 2] = ["script", "style"];

/// How a response body was turned into the returned text.
///
/// The mode is reported on the provenance header's `extraction:` line so the
/// model knows whether it is holding an extracted article, a whole-page
/// rendering, or decoded plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extraction {
    /// An HTML page's main article, isolated by [`readabilityrs`].
    Readability,
    /// A MediaWiki article with an explicit content container.
    MediaWiki,
    /// A whole HTML document rendered to markdown, with no article extraction.
    RawHtml,
    /// A non-HTML text body decoded and returned verbatim, with no extraction.
    Plain,
}

impl Extraction {
    /// The label written on the provenance header's `extraction:` line.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Extraction::Readability => "readability",
            Extraction::MediaWiki => "mediawiki",
            Extraction::RawHtml => "raw-html",
            Extraction::Plain => "plain",
        }
    }
}

/// How a response's `Content-Type` routes through the fetch pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// `text/html` and `application/xhtml+xml`: readability plus htmd.
    Html,
    /// A non-HTML text body returned as decoded plain text, with no extraction.
    ///
    /// `structured` distinguishes JSON and XML (where a truncated prefix is
    /// invalid, so the body is read all-or-nothing on the byte cap) from
    /// genuinely flat text (where a prefix is a legitimate result, so an
    /// oversized body is truncated and flagged rather than refused).
    Plain {
        /// Whether the body is a structured format (JSON or XML) that must be
        /// read all-or-nothing rather than truncated to a prefix.
        structured: bool,
    },
}

/// Classifies a parsed content type into its fetch [`Route`].
///
/// `text/html` and `application/xhtml+xml` route to [`Route::Html`].
/// `application/json`, `application/xml`, `text/xml`, and any `+json`/`+xml`
/// suffix route to a structured [`Route::Plain`] (all-or-nothing on the byte
/// cap). Every other `text/*` routes to a flat [`Route::Plain`] (truncated on
/// oversize). Everything else (PDF, octet-stream, images, audio, video,
/// archives) returns [`None`], meaning refuse.
pub(crate) fn classify(mime: &mime::Mime) -> Option<Route> {
    let type_ = mime.type_();
    let subtype = mime.subtype();
    let suffix = mime.suffix();

    let is_html = (type_ == mime::TEXT && subtype == mime::HTML)
        || (type_ == mime::APPLICATION && subtype == "xhtml" && suffix == Some(mime::XML));
    if is_html {
        return Some(Route::Html);
    }

    let is_json_or_xml = subtype == mime::JSON
        || subtype == mime::XML
        || suffix == Some(mime::JSON)
        || suffix == Some(mime::XML);

    if type_ == mime::APPLICATION && is_json_or_xml {
        return Some(Route::Plain { structured: true });
    }

    if type_ == mime::TEXT {
        return Some(Route::Plain {
            structured: is_json_or_xml,
        });
    }

    None
}

/// Decodes response bytes to text using the declared charset.
///
/// An absent charset, or UTF-8, decodes as UTF-8 with lossy replacement of
/// invalid sequences. A declared non-UTF-8 charset is decoded through
/// [`encoding_rs`]. The header charset is authoritative: no embedded `meta`
/// charset is consulted.
///
/// # Errors
/// Returns [`FetchError::Undecodable`] if `charset` names a label
/// [`encoding_rs`] does not recognize.
pub(crate) fn decode_body(
    bytes: &[u8],
    charset: Option<&str>,
    url: &str,
) -> Result<String, FetchError> {
    match charset {
        None => Ok(String::from_utf8_lossy(bytes).into_owned()),
        Some(label)
            if label.eq_ignore_ascii_case("utf-8") || label.eq_ignore_ascii_case("utf8") =>
        {
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
        Some(label) => {
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).ok_or_else(|| {
                FetchError::Undecodable {
                    url: SafeUrl::new(url),
                    charset: label.to_string(),
                }
            })?;
            Ok(encoding.decode(bytes).0.into_owned())
        }
    }
}

/// The markdown and metadata returned by [`extract_html`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedHtml {
    /// The rendered markdown body.
    pub(crate) markdown: String,
    /// Which extraction path produced `markdown`.
    pub(crate) extraction: Extraction,
    /// The cleaned single-line page title, when available.
    pub(crate) title: Option<String>,
    /// Trimmed character counts `(kept, total)` comparing the Readability
    /// article against the whole-page rendering, when Readability ran.
    pub(crate) coverage: Option<(usize, usize)>,
}

/// Renders an HTML page to markdown, reporting how it was produced.
///
/// When `raw` is true the whole document is rendered by [`whole_page`] and the
/// mode is [`Extraction::RawHtml`], skipping article extraction entirely.
/// Otherwise [`readabilityrs`] isolates the main article, and the whole page
/// is returned in its place, with the mode [`Extraction::RawHtml`], when the
/// article is under [`MIN_ARTICLE_CHARS`] characters, or under
/// [`SHORT_ARTICLE_CHARS`] and under a fifth of the whole page: such an
/// article is a fragment of a page that is not an article, such as a profile
/// or a list of links. An article with any text keeps its place when the
/// whole page is over `max_chars` characters, the most a fetch returns: the
/// page would be cut, and the cut could drop the article. An empty article
/// always gives way to the whole page, which the caller then cuts at
/// `max_chars`. Rendering never fails: the worst case is an empty string when
/// even the whole-page rendering produces no text.
///
/// When `strip_links` is true, [`unwrap_anchors`] removes `<a>` wrappers on
/// the DOM tree before rendering and before measuring character counts or
/// truncation, leaving anchor text and nested inline elements in place while
/// keeping `<img src>` resolution active.
///
/// When `strip_links` is false, each relative link and image source in what is
/// rendered is made absolute against `base_url`, the URL the page was served
/// from, as [`absolutize`] says, so a model can fetch what the markdown links
/// to. On the readability path this happens after `readabilityrs` has picked
/// each image's source, which may come from `data-src` or `srcset` rather than
/// `src`.
pub(crate) fn extract_html(
    html: &str,
    base_url: Option<&Url>,
    raw: bool,
    max_chars: usize,
    strip_links: bool,
) -> ExtractedHtml {
    let document = parse(html);
    let page_title = document.as_ref().and_then(document_title);
    // Readability strips class names, so remove wiki controls before extraction.
    let cleaned = document
        .as_ref()
        .filter(|_| {
            html.contains("mw-editsection")
                || html.contains("mw-parser-output")
                || html.contains("cite_note-")
        })
        .and_then(clean_wiki);
    let html = cleaned.as_deref().unwrap_or(html);
    let base = document
        .as_ref()
        .zip(base_url)
        .and_then(|(document, page_url)| LinkBase::of(document, page_url));
    let render_whole_page = |document: Option<Handle>| {
        let html = document
            .and_then(|document| render_input(document, base.as_ref(), html.len(), strip_links))
            .unwrap_or_else(|| html.to_owned());
        whole_page(&html)
    };

    if raw {
        return ExtractedHtml {
            markdown: render_whole_page(document),
            extraction: Extraction::RawHtml,
            title: page_title,
            coverage: None,
        };
    }

    let options = ReadabilityOptions::default();
    let markdown_options = MarkdownOptions {
        sanitize_urls: options.sanitize_content,
        preserve_complex_tables: false,
        ..MarkdownOptions::default()
    };

    // An explicit article boundary preserves lists that Readability scores as navigation.
    if let Some(root) = document.as_ref().and_then(wiki_article)
        && let Some(content) = render_input(root, base.as_ref(), html.len(), strip_links)
    {
        let article = compact_tables(html_to_markdown(&content, &markdown_options));
        if !article.trim().is_empty() {
            return ExtractedHtml {
                markdown: article,
                extraction: Extraction::MediaWiki,
                title: page_title,
                coverage: None,
            };
        }
    }

    // What `output_markdown` does inside `readabilityrs`, with the links
    // resolved between picking the image sources and rendering.
    let parsed = Readability::new(html, base_url.map(Url::as_str), Some(options))
        .ok()
        .and_then(Readability::parse);
    let article_title = parsed
        .as_ref()
        .and_then(|article| article.title.as_deref())
        .and_then(clean_title)
        .or(page_title);
    let article_markdown = parsed
        .and_then(|article| {
            let content = standardize_all(&article.content?, article.title.as_deref());
            let content =
                render_input(parse(&content)?, base.as_ref(), content.len(), strip_links)?;
            Some(compact_tables(html_to_markdown(
                &content,
                &markdown_options,
            )))
        })
        .unwrap_or_default();

    let article_chars = article_markdown.trim().chars().count();
    let page_markdown = render_whole_page(document);
    let page_chars = page_markdown.trim().chars().count();
    // The fetch cuts the markdown as it is, untrimmed, so the fit is
    // checked the same way.
    let (_, page_is_cut) = truncate_to_chars(&page_markdown, max_chars);
    let keep_article = article_chars >= SHORT_ARTICLE_CHARS
        || (article_chars >= MIN_ARTICLE_CHARS && article_chars * MIN_ARTICLE_SHARE >= page_chars)
        || page_chars == 0
        || (article_chars > 0 && page_is_cut);
    if keep_article {
        ExtractedHtml {
            markdown: article_markdown,
            extraction: Extraction::Readability,
            title: article_title,
            coverage: Some((article_chars, page_chars)),
        }
    } else {
        ExtractedHtml {
            markdown: page_markdown,
            extraction: Extraction::RawHtml,
            title: article_title,
            coverage: None,
        }
    }
}

/// Remove the article renderer’s alignment padding before measuring and
/// truncating the result. A long link can otherwise cost hundreds of extra
/// spaces per row. Only unescaped cell boundaries outside code fences count.
fn compact_tables(text: String) -> String {
    if !text.contains("    |") {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut fence = 0;
    for line in text.split_inclusive('\n') {
        let ticks = line.trim_start().bytes().take_while(|&b| b == b'`').count();
        if ticks >= 3 && fence == 0 {
            fence = ticks;
        } else if fence > 0 && ticks >= fence {
            fence = 0;
        }
        let row = line.trim_end_matches('\n');
        if fence > 0 || !row.starts_with('|') || !row.ends_with('|') {
            out.push_str(line);
            continue;
        }
        let mut start = 0;
        for (i, _) in row.match_indices('|') {
            let cell = &row[start..i];
            if cell.ends_with('\\') {
                continue;
            }
            if cell.len() >= 3 && cell.bytes().all(|b| b == b'-') {
                out.push_str("---");
            } else if cell.ends_with("  ") {
                out.push_str(cell.trim_end_matches(' '));
                out.push(' ');
            } else {
                out.push_str(cell);
            }
            out.push('|');
            start = i + 1;
        }
        out.push_str(&line[start..]);
    }
    out
}

/// Renders a whole HTML document to markdown, leaving out [`SKIPPED_TAGS`].
fn whole_page(html: &str) -> String {
    htmd::HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .build()
        .convert(html)
        .unwrap_or_default()
}

/// Markdown converters can pass disclosure widgets through verbatim and
/// drop row labels in mixed header/data rows. Represent those as ordinary
/// blocks and cells before either converter sees the tree. Leave column
/// headers in all-header rows alone. When `strip_links` is true, unwrap `<a>`
/// elements before link resolution and serialization.
fn render_input(
    document: Handle,
    base: Option<&LinkBase>,
    budget: usize,
    strip_links: bool,
) -> Option<String> {
    let mut stack = vec![Rc::clone(&document)];
    while let Some(node) = stack.pop() {
        let mut children = node.children.borrow_mut();
        let mixed = matches!(&node.data, NodeData::Element { name, .. } if &*name.local == "tr")
            && children.iter().any(|child| matches!(&child.data, NodeData::Element { name, .. } if &*name.local == "td"));
        for child in children.iter_mut() {
            if let NodeData::Element { name, .. } = &child.data {
                let replacement = match &*name.local {
                    "details" => Some("div"),
                    "summary" => Some("p"),
                    "th" if mixed => Some("td"),
                    _ => None,
                };
                if let Some(tag) = replacement {
                    let mut new_name = name.clone();
                    new_name.local = tag.into();
                    let new = markup5ever_rcdom::Node::new(NodeData::Element {
                        name: new_name,
                        attrs: RefCell::default(),
                        template_contents: RefCell::default(),
                        mathml_annotation_xml_integration_point: false,
                    });
                    new.children.swap(&child.children);
                    *child = new;
                }
            }
            stack.push(Rc::clone(child));
        }
    }
    if strip_links {
        unwrap_anchors(&document);
    }
    match base {
        Some(base) => absolutize(document, base, budget, strip_links),
        None => serialize_tree(document),
    }
}

/// Whether `node` is an `<a>` element.
fn is_anchor(node: &Handle) -> bool {
    matches!(&node.data, NodeData::Element { name, .. } if &*name.local == "a")
}

/// Unwraps every descendant `<a>` element under `root` in document order,
/// lifting its children into its parent and updating their weak parent
/// pointers so `rcdom` stays well-formed for serialization. Uses an explicit
/// post-order stack so deeply nested trees cannot overflow the thread stack.
fn unwrap_anchors(root: &Handle) {
    let mut stack = vec![(Rc::clone(root), false)];
    while let Some((node, visited)) = stack.pop() {
        if !visited {
            stack.push((Rc::clone(&node), true));
            let children = node.children.borrow();
            for child in children.iter().rev() {
                stack.push((Rc::clone(child), false));
            }
            continue;
        }
        if !node.children.borrow().iter().any(is_anchor) {
            continue;
        }
        let parent = Rc::downgrade(&node);
        let mut children = node.children.borrow_mut();
        let old = std::mem::take(&mut *children);
        children.reserve(old.len());
        for child in old {
            if is_anchor(&child) {
                for grand in child.children.borrow_mut().drain(..) {
                    grand.parent.set(Some(parent.clone()));
                    children.push(grand);
                }
            } else {
                children.push(child);
            }
        }
    }
}

/// Collapses whitespace runs so a page title fits on one header line.
fn clean_title(raw: &str) -> Option<String> {
    let mut words = raw.split_whitespace();
    let first = words.next()?;
    let mut title = String::from(first);
    for word in words {
        title.push(' ');
        title.push_str(word);
    }
    Some(title)
}

/// Extracts the cleaned text of the first `<title>` element in `<head>`.
fn document_title(document: &Handle) -> Option<String> {
    let head = descendants(document).find(
        |node| matches!(&node.data, NodeData::Element { name, .. } if &*name.local == "head"),
    )?;
    let title = head.children.borrow().iter().find_map(|child| {
        matches!(&child.data, NodeData::Element { name, .. } if &*name.local == "title")
            .then(|| Rc::clone(child))
    })?;
    let mut text = String::new();
    for node in descendants(&title) {
        if let NodeData::Text { contents } = &node.data {
            text.push_str(&contents.borrow());
        }
    }
    clean_title(&text)
}

/// Only match the article under the main MediaWiki content area.
fn wiki_article(document: &Handle) -> Option<Handle> {
    let main = descendants(document).find(|node| {
        matches!(&node.data,
        NodeData::Element {attrs,..} if attrs.borrow().iter().any(|a|
        &*a.name.local == "id" && &*a.value == "mw-content-text"))
    })?;
    descendants(&main).find(|node| matches!(&node.data,
        NodeData::Element {attrs,..} if attrs.borrow().iter().any(|a|
        &*a.name.local == "class" && a.value.split_ascii_whitespace().any(|c| c=="mw-parser-output"))))
}

/// Drop navigation and edit controls while retaining the article and source links.
fn clean_wiki(document: &Handle) -> Option<String> {
    for node in descendants(document) {
        node.children.borrow_mut().retain(|child| {
            let NodeData::Element { name, attrs, .. } = &child.data else {
                return true;
            };
            if matches!(
                &*name.local,
                "style" | "script" | "noscript" | "template" | "button" | "form" | "nav"
            ) {
                return false;
            }
            // Keep ordinary superscripts and maintenance warnings such as
            // "citation needed". Discard only links to the editing UI or notes.
            if matches!(&*name.local,"sup"|"span")
                && child.children.borrow().iter().any(|n| {
                    matches!(&n.data,
                NodeData::Element {attrs,..} if attrs.borrow().iter().any(|a|
                (&*a.name.local == "href" && (a.value.starts_with("#cite_note-") || a.value.contains("&action=edit"))) ||
                (&*a.name.local == "title" && &*a.value == "Edit this at Wikidata")))
                })
            {
                return false;
            }
            !attrs.borrow().iter().any(|attr| {
                &*attr.name.local == "class"
                    && attr.value.split_ascii_whitespace().any(|class| {
                        matches!(
                            class,
                            "mw-editsection"
                                | "mw-cite-backlink"
                                | "mw-jump-link"
                                | "navbox"
                                | "sistersitebox"
                                | "portal-bar"
                                | "hatnote"
                                | "shortdescription"
                                | "ambox"
                                | "side-box"
                                | "mw-editsection-like"
                        )
                    })
            })
        });
    }
    serialize_tree(Rc::clone(document))
}

/// Parses `html` into the tree `htmd` renders from.
fn parse(html: &str) -> Option<Handle> {
    htmd::HtmlToMarkdown::new().html_to_tree(html).ok()
}

/// What a page's relative references resolve against.
struct LinkBase {
    /// The page's first `<base href>`, resolved against the page URL, when
    /// that is `http` or `https`, and the page URL otherwise.
    url: Url,
    /// Whether `url` names the page itself, so that a link that is only a
    /// fragment points into the page and stays as written.
    is_page: bool,
}

impl LinkBase {
    /// The base of `document`, served from `page_url`, or `None` when it is
    /// over [`MAX_URL_CHARS`]: every reference that resolves against it then
    /// stays as written, and the cost of each resolve stays under the length
    /// of a URL a fetch would take.
    fn of(document: &Handle, page_url: &Url) -> Option<Self> {
        let url = descendants(document)
            .find_map(|node| match &node.data {
                NodeData::Element { name, attrs, .. } if &*name.local == "base" => attrs
                    .borrow()
                    .iter()
                    .find(|attr| &*attr.name.local == "href")
                    .map(|attr| attr.value.trim().to_owned()),
                _ => None,
            })
            .and_then(|href| page_url.join(&href).ok())
            .filter(|base| matches!(base.scheme(), "http" | "https"))
            .unwrap_or_else(|| page_url.clone());
        // A serialized URL is ASCII, so its byte length is its character count.
        if url.as_str().len() > MAX_URL_CHARS {
            return None;
        }
        let is_page = url[..url::Position::AfterQuery] == page_url[..url::Position::AfterQuery];
        Some(Self { url, is_page })
    }
}

/// Serializes `document` with every relative `href` of an `a` (unless
/// `strip_links` is true) and `src` of an `img` resolved against `base` to an
/// absolute `http` or `https` URL, or returns `None` when the tree does not
/// serialize to text.
///
/// A reference that is already absolute, such as a `mailto:` link, is left as
/// written, as is one that does not resolve to `http` or `https`, or that
/// resolves to a URL over [`MAX_URL_CHARS`], which no fetch would take. A
/// reference that is only a fragment is left as written when `base` is the
/// page itself, and resolves like any other when a `<base href>` points it
/// elsewhere, as a browser resolves it.
///
/// `budget` bounds the work, and is given the length of the HTML the tree was
/// parsed from. Each resolve spends from it: one that is kept, the bytes it
/// adds to the page, and one that is thrown away, the length of the URL it
/// built. When the budget runs out, the walk stops and the rest stay as
/// written, so the result is at most about twice the size of the HTML, and
/// resolving costs about as much as one more pass over it.
fn absolutize(
    document: Handle,
    base: &LinkBase,
    mut budget: usize,
    strip_links: bool,
) -> Option<String> {
    'walk: for node in descendants(&document) {
        let NodeData::Element { name, attrs, .. } = &node.data else {
            continue;
        };
        let target = match &*name.local {
            "a" if !strip_links => "href",
            "img" => "src",
            _ => continue,
        };
        for attr in attrs.borrow_mut().iter_mut() {
            if &*attr.name.local != target {
                continue;
            }
            let reference = attr.value.trim();
            if reference.is_empty()
                || (reference.starts_with('#') && base.is_page)
                || Url::parse(reference).is_ok()
            {
                continue;
            }
            let Ok(url) = base.url.join(reference) else {
                continue;
            };
            let len = url.as_str().len();
            let keep = matches!(url.scheme(), "http" | "https") && len <= MAX_URL_CHARS;
            let cost = if keep {
                len.saturating_sub(attr.value.len())
            } else {
                len
            };
            let Some(rest) = budget.checked_sub(cost) else {
                break 'walk;
            };
            budget = rest;
            if keep {
                attr.value = url.as_str().into();
            }
        }
    }
    serialize_tree(document)
}

/// Serializes a prepared document without a second link resolution pass.
fn serialize_tree(document: Handle) -> Option<String> {
    let mut out = Vec::new();
    serialize(
        &mut out,
        &SerializableHandle::from(document),
        SerializeOpts::default(),
    )
    .ok()?;
    String::from_utf8(out).ok()
}

/// Every node under `root`, in document order, walked with a stack rather than
/// recursion, so a page nested thousands of levels deep cannot overflow the
/// thread's stack.
fn descendants(root: &Handle) -> impl Iterator<Item = Handle> {
    let mut stack = vec![Rc::clone(root)];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        stack.extend(node.children.borrow().iter().rev().cloned());
        Some(node)
    })
}

/// Reads a response body into memory, truncating at a decompressed-byte cap.
///
/// Unlike [`read_body_capped`], a body over `max_bytes` is not refused: the read
/// stops at `max_bytes` and the returned flag is `true`, because a flat-text
/// prefix is still useful. The count runs over the decompressed stream, so a
/// compressed payload is measured on its expanded size.
///
/// # Errors
/// Returns [`FetchError::BodyRead`] on a transport failure mid-stream.
pub(crate) async fn read_body_truncating(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), FetchError> {
    let url = response.url().to_string();
    let mut response = response;
    let mut body: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|source| FetchError::BodyRead {
            url: SafeUrl::new(&url),
            source,
        })?
    {
        let remaining = max_bytes - body.len();
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, truncated))
}

/// Reads a response body into memory under a decompressed-byte cap.
///
/// A declared `Content-Length` greater than `max_bytes` is refused before the
/// body is read. Otherwise the body is streamed and counted as it arrives
/// (reqwest decompresses in the stream, so the count is on decompressed bytes),
/// and the read is aborted the moment the running total exceeds `max_bytes`. A
/// body of exactly `max_bytes` is accepted.
///
/// # Errors
/// Returns [`FetchError::TooLarge`] if the response exceeds `max_bytes`, or
/// [`FetchError::BodyRead`] on a transport failure mid-stream.
pub(crate) async fn read_body_capped(
    mut response: reqwest::Response,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    let too_large = || FetchError::TooLarge {
        url: SafeUrl::new(url),
        limit: max_bytes,
    };

    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(too_large());
    }

    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|source| FetchError::BodyRead {
            url: SafeUrl::new(url),
            source,
        })?
    {
        if body.len() + chunk.len() > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Truncates `text` to at most `max_chars` characters on a character boundary.
///
/// Returns the (possibly shortened) text and whether it was truncated. The cut
/// falls on a [`char`] boundary, so a multibyte character is never split. Text
/// of exactly `max_chars` characters is returned untruncated.
pub(crate) fn truncate_to_chars(text: &str, max_chars: usize) -> (&str, bool) {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => (&text[..idx], true),
        None => (text, false),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use url::Url;

    use super::{
        ExtractedHtml, Extraction, LinkBase, absolutize, document_title, parse, unwrap_anchors,
    };
    use crate::url_policy::MAX_URL_CHARS;

    /// [`super::extract_html`] with no cap on the length of the result and links kept.
    fn extract_html(html: &str, base_url: Option<&Url>, raw: bool) -> (String, Extraction) {
        let extracted = super::extract_html(html, base_url, raw, usize::MAX, false);
        (extracted.markdown, extracted.extraction)
    }

    /// [`super::extract_html`] returning the full [`ExtractedHtml`] result.
    fn extract_full(
        html: &str,
        base_url: Option<&Url>,
        raw: bool,
        strip_links: bool,
    ) -> ExtractedHtml {
        super::extract_html(html, base_url, raw, usize::MAX, strip_links)
    }

    /// Parses `s` into a [`Url`], panicking with context on failure.
    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url must parse")
    }

    /// `html` with its links resolved as [`extract_html`] resolves them on a
    /// page served from `page_url`.
    fn absolutize_page(html: &str, page_url: &str) -> String {
        let document = parse(html).expect("the page parses");
        let base = LinkBase::of(&document, &url(page_url)).expect("the base is short enough");
        absolutize(document, &base, html.len(), false).expect("the page serializes")
    }

    /// A page whose article readability keeps, with `links` as its last
    /// paragraph.
    fn article(links: &str) -> String {
        let prose = "<p>This paragraph is long enough for the extractor to treat it as \
                     real article content rather than navigation or boilerplate.</p>"
            .repeat(4);
        format!(
            "<html><head><title>T</title></head><body><article><h1>Title</h1>\
             {prose}<p>{links}</p></article></body></html>"
        )
    }

    #[test]
    fn extracts_article_body_and_drops_boilerplate() {
        let html = r#"
            <html>
              <body>
                <nav><a href="/home">Home</a><a href="/about">About Us Navigation</a></nav>
                <article>
                  <h1>The Title Of The Piece</h1>
                  <p>This is the first substantial paragraph of the article body,
                     long enough to be treated as real content by the extractor.</p>
                  <p>Here is a second paragraph that continues the discussion with
                     even more prose so the reader has plenty of material to read.</p>
                  <p>A third and final paragraph rounds out the article nicely and
                     keeps the character count comfortably above the threshold.</p>
                </article>
                <footer>Copyright boilerplate footer text here.</footer>
              </body>
            </html>
        "#;

        let (markdown, _mode) =
            extract_html(html, Some(&url("https://example.com/article")), false);

        assert!(
            markdown.contains("first substantial paragraph"),
            "expected article body in output, got: {markdown}"
        );
        assert!(
            !markdown.contains("About Us Navigation"),
            "navigation boilerplate should be stripped, got: {markdown}"
        );
    }

    #[test]
    fn falls_back_for_non_article_html() {
        let html = "<div>short</div>";

        let (markdown, _mode) = extract_html(html, None, false);

        assert!(
            !markdown.trim().is_empty(),
            "fallback conversion should return non-empty markdown, got: {markdown:?}"
        );
        assert!(
            markdown.contains("short"),
            "fallback should preserve the page text, got: {markdown}"
        );
    }

    #[test]
    fn an_article_links_absolutely_to_what_it_names() {
        let html = article(
            r#"See <a href="/learn">learn</a>, <a href="guide/intro.html">intro</a>, and <img src="../img/a.png" alt="a">."#,
        );

        let (markdown, mode) = extract_html(
            &html,
            Some(&url("https://www.rust-lang.org/tools/install")),
            false,
        );

        assert_eq!(mode, Extraction::Readability, "got: {markdown}");
        for link in [
            "(https://www.rust-lang.org/learn)",
            "(https://www.rust-lang.org/tools/guide/intro.html)",
            "(https://www.rust-lang.org/img/a.png)",
        ] {
            assert!(markdown.contains(link), "expected {link} in: {markdown}");
        }
    }

    #[test]
    fn a_raw_page_links_absolutely_to_what_it_names() {
        let html = r#"<nav><a href="/docs">Docs</a> <a href="//cdn.example.org/x">CDN</a></nav>"#;

        let (markdown, mode) = extract_html(html, Some(&url("https://example.com/a/b")), true);

        assert_eq!(mode, Extraction::RawHtml);
        assert!(
            markdown.contains("(https://example.com/docs)"),
            "got: {markdown}"
        );
        assert!(
            markdown.contains("(https://cdn.example.org/x)"),
            "got: {markdown}"
        );
    }

    #[test]
    fn a_base_element_moves_where_links_resolve() {
        let html = r#"<head><base href="https://mirror.example.net/v2/"></head><body><a href="page">Page</a></body>"#;

        let (markdown, _mode) = extract_html(html, Some(&url("https://example.com/a/b")), true);

        assert!(
            markdown.contains("(https://mirror.example.net/v2/page)"),
            "got: {markdown}"
        );
    }

    #[test]
    fn a_base_element_that_is_not_http_is_ignored() {
        let html =
            r#"<head><base href="ftp://example.net/"></head><body><a href="page">Page</a></body>"#;

        let (markdown, _mode) = extract_html(html, Some(&url("https://example.com/a/b")), true);

        assert!(
            markdown.contains("(https://example.com/a/page)"),
            "got: {markdown}"
        );
    }

    #[test]
    fn links_that_need_no_resolving_stay_as_written() {
        let html = r##"<p><a href="#top">Top</a> <a href="mailto:a@example.com">Mail</a> <a href="https://other.example/x">Other</a> <a href="javascript:void(0)">Js</a></p>"##;

        let (markdown, _mode) = extract_html(html, Some(&url("https://example.com/a")), true);

        for link in [
            "(#top)",
            "(mailto:a@example.com)",
            "(https://other.example/x)",
            "(javascript:void",
        ] {
            assert!(markdown.contains(link), "expected {link} in: {markdown}");
        }
    }

    #[test]
    fn without_a_base_url_links_stay_as_written() {
        let html = r#"<p><a href="/docs">Docs</a></p>"#;

        let (markdown, _mode) = extract_html(html, None, true);

        assert!(markdown.contains("(/docs)"), "got: {markdown}");
    }

    #[test]
    fn a_base_too_long_to_fetch_leaves_every_link_as_written() {
        let base = format!("https://example.com/{}/", "a".repeat(MAX_URL_CHARS));
        let html = format!(
            r#"<head><base href="{base}"></head><body><a href="page">Page</a> <a href="/root">Root</a></body>"#
        );

        let (markdown, _mode) = extract_html(&html, Some(&url("https://example.com/")), true);

        assert!(markdown.contains("(page)"), "got: {markdown}");
        assert!(markdown.contains("(/root)"), "got: {markdown}");
    }

    #[test]
    fn a_link_too_long_to_fetch_stays_as_written() {
        // The base is two characters short of the limit, so `page` goes over it.
        let base = format!("https://example.com/{}/", "a".repeat(MAX_URL_CHARS - 23));
        let html =
            format!(r#"<head><base href="{base}"></head><body><a href="page">Page</a></body>"#);

        let (markdown, _mode) = extract_html(&html, Some(&url("https://example.com/")), true);

        assert!(markdown.contains("(page)"), "got: {markdown}");
    }

    #[test]
    fn links_thrown_away_as_too_long_still_spend_the_budget() {
        let base = format!("https://example.com/{}/", "a".repeat(MAX_URL_CHARS - 23));
        let long = r#"<a href="page">x</a>"#.repeat(100);
        let html = format!(
            r#"<html><head><base href="{base}"></head><body>{long}<a href="/ok">ok</a></body></html>"#
        );

        let out = absolutize_page(&html, "https://example.com/");

        assert!(
            out.ends_with(r#"<a href="/ok">ok</a></body></html>"#),
            "the walk stops before the last link"
        );
    }

    #[test]
    fn a_fragment_resolves_against_a_base_elsewhere() {
        let html =
            r##"<head><base href="/manual/"></head><body><a href="#section">Section</a></body>"##;

        let (markdown, _mode) = extract_html(html, Some(&url("https://example.com/guide/")), true);

        assert!(
            markdown.contains("(https://example.com/manual/#section)"),
            "got: {markdown}"
        );
    }

    #[test]
    fn a_fragment_stays_bare_when_the_base_is_the_page() {
        let html = r##"<head><base href="/guide/#intro"></head><body><a href="#section">Section</a></body>"##;

        let (markdown, _mode) = extract_html(html, Some(&url("https://example.com/guide/")), true);

        assert!(markdown.contains("(#section)"), "got: {markdown}");
    }

    #[test]
    fn an_article_image_resolves_the_source_readability_picks() {
        let html = article(
            r#"<img src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7" data-src="img/lazy.png" alt="lazy">
               <img src="img/small.png" srcset="img/small.png 400w, img/large.png 1200w" alt="wide">"#,
        );

        let (markdown, mode) = extract_html(&html, Some(&url("https://example.com/a/b")), false);

        assert_eq!(mode, Extraction::Readability, "got: {markdown}");
        for link in [
            "(https://example.com/a/img/lazy.png)",
            "(https://example.com/a/img/large.png)",
        ] {
            assert!(markdown.contains(link), "expected {link} in: {markdown}");
        }
    }

    #[test]
    fn resolving_at_most_doubles_the_page() {
        let base = format!("https://example.com/{}/", "a".repeat(1_900));
        let links = r#"<a href="b">x</a>"#.repeat(1_000);
        let html = format!(r#"<html><head><base href="{base}"></head><body>{links}</body></html>"#);

        let out = absolutize_page(&html, "https://example.com/");

        assert!(
            out.len() <= 2 * html.len(),
            "{} bytes resolved from {}",
            out.len(),
            html.len()
        );
        assert!(
            out.contains(&format!(r#"href="{base}b""#)),
            "the first links resolve"
        );
        assert!(
            out.ends_with(r#"<a href="b">x</a></body></html>"#),
            "the last link stays as written"
        );
    }

    #[test]
    fn a_table_with_a_long_cell_stays_under_four_times_its_size_on_both_paths() {
        let cell = "word ".repeat(1_000);
        let rows = format!("<tr><td>{cell}</td><td>short</td></tr>").repeat(4);
        let html = format!(
            "<html><body><table><tr><th>Long</th><th>Short</th></tr>{rows}</table></body></html>"
        );

        for raw in [false, true] {
            let (markdown, _mode) = extract_html(&html, Some(&url("https://example.com/")), raw);

            assert!(
                markdown.len() < 4 * html.len(),
                "raw {raw}: {} bytes from {}",
                markdown.len(),
                html.len()
            );
        }
    }

    const PROFILE: &str = r#"<!doctype html>
<html>
  <head>
    <title>Jane Doe</title>
    <style>.card { color: red; }</style>
    <script type="application/json">{"featureFlags":["one","two"]}</script>
  </head>
  <body>
    <nav><a href="/">Home</a> <a href="/login">Sign in</a></nav>
    <div class="profile">
      <h1>Jane Doe</h1>
      <ul>
        <li>Turku, Finland</li>
        <li><a href="https://example.com/jane">example.com/jane</a></li>
      </ul>
    </div>
    <div class="pinned">
      <h2>Pinned</h2>
      <ol>
        <li>
          <p>Neon: Serverless Postgres. We separated storage and compute to offer autoscaling, code-like database branching, and scale to zero.</p>
        </li>
      </ol>
    </div>
  </body>
</html>"#;

    #[test]
    fn default_result_keeps_the_profile() {
        let (markdown, mode) = extract_html(PROFILE, None, false);

        assert!(
            markdown.contains("Jane Doe") && markdown.contains("Turku, Finland"),
            "mode {mode:?}, got: {markdown}"
        );
    }

    #[test]
    fn compact_tables_keeps_escaped_pipes_and_fenced_examples() {
        let code = "```text\n| a        |\n```\n";
        let table = "| A        | B      |\n|----------|--------|\n| x\\|y      | z      |";
        assert_eq!(
            super::compact_tables(format!("{code}{table}")),
            format!("{code}| A | B |\n|---|---|\n| x\\|y | z |")
        );
    }

    #[test]
    fn complex_infobox_and_disclosure_keep_text_and_links_without_html() {
        let intro = "The board published a report on ownership and operations. ".repeat(24);
        let html = format!(
            r#"<article><h1>Record</h1><p>{intro}</p>
            <table class="infobox"><tr><th colspan="2">Profile</th></tr>
            <tr><th scope="row">Owner</th><td><a href="/owner">Ferry Group</a></td></tr>
            <tr><th>Founded</th><td>1981</td></tr></table>
            <details open><summary>History</summary><p>Early routes</p></details>
            <p>{intro}</p></article>"#
        );
        for raw in [false, true] {
            let (text, mode) = extract_html(&html, Some(&url("https://example.org/")), raw);
            assert_eq!(
                mode,
                if raw {
                    Extraction::RawHtml
                } else {
                    Extraction::Readability
                }
            );
            for needle in [
                "Owner",
                "[Ferry Group](https://example.org/owner)",
                "Founded",
                "1981",
                "Early routes",
            ] {
                assert!(text.contains(needle), "missing {needle} in {text}");
            }
            assert!(!text.contains('<'), "{text}");
        }
    }

    #[test]
    fn raw_result_holds_no_script_or_style_text() {
        let (markdown, _mode) = extract_html(PROFILE, None, true);

        assert!(
            !markdown.contains("color: red") && !markdown.contains("featureFlags"),
            "got: {markdown}"
        );
    }

    /// A page with an article of `prose_repeats` copies of one sentence, about
    /// 90 characters each, and a list of `links` stories outside it.
    fn article_beside_a_list(prose_repeats: usize, links: usize) -> String {
        let prose =
            "This sentence belongs to the article, which a reader came to the page to read. "
                .repeat(prose_repeats);
        let mut list = String::new();
        for i in 0..links {
            write!(
                list,
                r#"<li><a href="/s/{i}">Story number {i}, with a title of some length</a></li>"#
            )
            .expect("writing to a String cannot fail");
        }
        format!(
            "<html><head><title>T</title></head><body><ul>{list}</ul>\
             <article><h1>Title</h1><p>{prose}</p></article></body></html>"
        )
    }

    #[test]
    fn a_short_article_under_a_fifth_of_the_page_gives_way_to_the_whole_page() {
        let html = article_beside_a_list(5, 100);

        let (markdown, mode) = extract_html(&html, None, false);

        assert_eq!(mode, Extraction::RawHtml, "got: {markdown}");
        assert!(markdown.contains("Story number 99"), "got: {markdown}");
        assert!(
            markdown.contains("belongs to the article"),
            "got: {markdown}"
        );
    }

    #[test]
    fn a_short_article_that_is_most_of_the_page_stays_the_result() {
        let html = article_beside_a_list(5, 3);

        let (markdown, mode) = extract_html(&html, None, false);

        assert_eq!(mode, Extraction::Readability, "got: {markdown}");
        assert!(!markdown.contains("Story number"), "got: {markdown}");
    }

    #[test]
    fn a_short_article_stays_the_result_when_the_whole_page_is_over_max_chars() {
        let html = article_beside_a_list(5, 100);
        let (page, _mode) = extract_html(&html, None, true);
        let page_chars = page.chars().count();

        let (fits, mode) = {
            let e = super::extract_html(&html, None, false, page_chars, false);
            (e.markdown, e.extraction)
        };
        assert_eq!(mode, Extraction::RawHtml, "got: {fits}");

        let (markdown, mode) = {
            let e = super::extract_html(&html, None, false, page_chars - 1, false);
            (e.markdown, e.extraction)
        };
        assert_eq!(mode, Extraction::Readability, "got: {markdown}");
        assert!(!markdown.contains("Story number"), "got: {markdown}");
    }

    #[test]
    fn whitespace_the_trim_drops_still_counts_toward_max_chars() {
        let html = article_beside_a_list(5, 100)
            .replacen("<title>T</title>", "", 1)
            .replacen(
                "<body>",
                &format!("<body><p>{}</p>", "&nbsp;".repeat(2_000)),
                1,
            );
        let (page, _mode) = extract_html(&html, None, true);
        let page_chars = page.chars().count();
        assert!(
            page.trim().chars().count() + 2_000 <= page_chars,
            "got: {page:?}"
        );

        let (fits, mode) = {
            let e = super::extract_html(&html, None, false, page_chars, false);
            (e.markdown, e.extraction)
        };
        assert_eq!(mode, Extraction::RawHtml, "got: {fits}");

        let (markdown, mode) = {
            let e = super::extract_html(&html, None, false, page_chars - 1, false);
            (e.markdown, e.extraction)
        };
        assert_eq!(mode, Extraction::Readability, "got: {markdown}");
    }

    #[test]
    fn an_empty_article_gives_way_to_the_whole_page_even_over_max_chars() {
        let rows = "<li>A topic in the list</li>".repeat(50);
        let html = format!("<html><body><noscript><ul>{rows}</ul></noscript></body></html>");
        let (page, _mode) = extract_html(&html, None, true);
        assert!(!page.trim().is_empty(), "got: {page}");

        let (markdown, mode) = {
            let e = super::extract_html(&html, None, false, 1, false);
            (e.markdown, e.extraction)
        };

        assert_eq!(mode, Extraction::RawHtml, "got: {markdown}");
        assert_eq!(markdown, page);
    }

    #[test]
    fn the_whole_page_skips_script_and_style_and_keeps_noscript() {
        let html = r#"<html><head><style>.card { color: red; }</style></head><body>
            <script>window.boot = {"flags": 1};</script>
            <noscript><p>The topic list, served for readers without scripts.</p></noscript>
            <p>Status: up.</p></body></html>"#;

        for raw in [false, true] {
            let (markdown, mode) = extract_html(html, None, raw);

            assert_eq!(mode, Extraction::RawHtml, "raw {raw}: {markdown}");
            assert!(
                !markdown.contains("color: red") && !markdown.contains("window.boot"),
                "raw {raw}: {markdown}"
            );
            assert!(
                markdown.contains("The topic list") && markdown.contains("Status: up."),
                "raw {raw}: {markdown}"
            );
        }
    }

    #[test]
    fn wiki_prose_has_no_citation_runs_and_keeps_leadership_lists() {
        let html = r##"<nav>CHROME</nav><div id="mw-content-text"><div class="mw-parser-output">
            <style>.mw-parser-output {color:red}</style><script>alert(123)</script>
            <div class="ambox">TEMPLATE</div>
            <sup><a href="/w/index.php?title=X&amp;action=edit">UPDATE</a></sup>
            <span><a title="Edit this at Wikidata" href="/wiki/Q1">BUTTON</a></span>
            <sup class="noprint">citation needed</sup>
            <p>Sold<sup class="reference"><a href="#cite_note-A-1">[1]</a></sup><sup><a href="#cite_note-2">[2]</a></sup> for $4 billion.</p>
            <h2>Leadership</h2><ul><li>Chair 2001–2023</li></ul><p>Area in m<sup>2</sup>.</p>
            <ol><li><a href="https://example.org/">Source</a></li></ol></div></div>"##;
        let (text, mode) = extract_html(html, None, false);
        assert_eq!(mode, Extraction::MediaWiki);
        assert!(
            text.contains("Sold for $4 billion.") && text.contains("Chair 2001–2023"),
            "{text}"
        );
        assert!(!text.contains("CHROME") && !text.contains("cite_note"));
        assert!(text.contains("citation needed"));
        for noise in [
            "mw-parser-output",
            "alert(123)",
            "TEMPLATE",
            "UPDATE",
            "BUTTON",
        ] {
            assert!(!text.contains(noise), "{text}");
        }
        assert!(text.contains("https://example.org/"));
        assert!(
            text.lines()
                .any(|line| line.contains("Area") && line.contains('2'))
        );
    }

    #[test]
    fn wiki_edit_controls_are_removed_but_source_links_survive() {
        let html = r#"<article><h2>History<span class="x mw-editsection">EDITME</span></h2>
            <p>Article text <a href="https://example.org/">Source</a></p>
            <div class="navbox">NAVIGATION</div></article>"#;
        for raw in [true, false] {
            let (text, _) = extract_html(html, None, raw);
            assert!(!text.contains("EDITME") && !text.contains("NAVIGATION"));
            assert!(text.contains("History") && text.contains("https://example.org/"));
        }
    }

    #[test]
    fn strip_links_unwraps_article_links_and_keeps_inline_formatting_and_images() {
        let html = article(
            r#"Read <a href="/docs"><strong>Revenue</strong> was <em>$12B</em></a>, \
               check <a href="https://other.example/x"><code>cli</code></a>, \
               bare <a href="https://bare.example/path">https://bare.example/path</a>, \
               empty <a href="/empty"></a>, and \
               <a href="/full"><img alt="Chart" src="/chart.png"></a>."#,
        );
        let result = extract_full(
            &html,
            Some(&url("https://example.com/news/post")),
            false,
            true,
        );
        assert_eq!(result.extraction, Extraction::Readability);
        assert!(
            result.markdown.contains("**Revenue** was *$12B*"),
            "got: {}",
            result.markdown
        );
        assert!(
            result.markdown.contains("`cli`"),
            "got: {}",
            result.markdown
        );
        assert!(
            result.markdown.contains("https://bare.example/path"),
            "got: {}",
            result.markdown
        );
        assert!(
            result
                .markdown
                .contains("![Chart](https://example.com/chart.png)"),
            "got: {}",
            result.markdown
        );
        for unwanted in [
            "(https://example.com/docs)",
            "(https://other.example/x)",
            "(https://bare.example/path)",
            "(https://example.com/empty)",
            "(https://example.com/full)",
            "[]()",
        ] {
            assert!(
                !result.markdown.contains(unwanted),
                "unexpected {unwanted} in: {}",
                result.markdown
            );
        }
    }

    #[test]
    fn strip_links_unwraps_raw_navigation_and_list_links() {
        let html = r#"<nav><a href="/home">Home</a></nav><ul><li><a href="/one">One</a></li><li><a href="/two">Two</a></li></ul>"#;
        let result = extract_full(html, Some(&url("https://example.com/")), true, true);
        assert_eq!(result.extraction, Extraction::RawHtml);
        assert!(result.markdown.contains("Home"), "got: {}", result.markdown);
        assert!(
            result.markdown.contains("One") && result.markdown.contains("Two"),
            "got: {}",
            result.markdown
        );
        assert!(
            !result.markdown.contains("https://example.com/"),
            "got: {}",
            result.markdown
        );
    }

    #[test]
    fn strip_links_unwraps_mediawiki_links_and_infobox_tables() {
        let html = r#"<div id="mw-content-text"><div class="mw-parser-output">
            <table class="infobox"><tr><th colspan="2">Company</th></tr>
            <tr><th scope="row">Founder</th><td><a href="/wiki/Alice">Alice</a></td></tr>
            <tr><th scope="row">Site</th><td><a href="https://corp.example/">corp.example</a></td></tr></table>
            <p>Founded by <a href="/wiki/Alice">Alice</a> in <a href="/wiki/1999">1999</a>.</p>
            <ol><li><a href="https://ref.example/1">Primary source</a></li></ol></div></div>"#;
        let result = extract_full(
            html,
            Some(&url("https://en.example.org/wiki/X")),
            false,
            true,
        );
        assert_eq!(result.extraction, Extraction::MediaWiki);
        for kept in [
            "Company",
            "Founder",
            "Alice",
            "corp.example",
            "1999",
            "Primary source",
        ] {
            assert!(
                result.markdown.contains(kept),
                "missing {kept} in: {}",
                result.markdown
            );
        }
        for dropped in [
            "en.example.org/wiki/",
            "https://corp.example/",
            "https://ref.example/1",
        ] {
            assert!(
                !result.markdown.contains(dropped),
                "unexpected {dropped} in: {}",
                result.markdown
            );
        }
    }

    #[test]
    fn strip_links_keeps_literal_markdown_inside_code_blocks() {
        let html = r"<pre><code>[keep](https://example.com)</code></pre>";
        let result = extract_full(html, Some(&url("https://example.com/")), true, true);
        assert!(
            result.markdown.contains("[keep](https://example.com)"),
            "got: {}",
            result.markdown
        );
    }

    #[test]
    fn absolutize_skips_anchor_href_when_strip_links_is_true() {
        let html = r#"<p><a href="/docs">Docs</a><img src="/pic.png" alt="pic"></p>"#;
        let document = parse(html).expect("the page parses");
        let base = LinkBase::of(&document, &url("https://example.com/a/")).expect("valid base");
        let out = absolutize(document, &base, html.len(), true).expect("serializes");
        assert!(out.contains(r#"href="/docs""#), "got: {out}");
        assert!(
            out.contains(r#"src="https://example.com/pic.png""#),
            "got: {out}"
        );
    }

    #[test]
    fn unwrap_anchors_handles_deeply_nested_trees_and_updates_parent_pointers() {
        use std::rc::Rc;

        use markup5ever_rcdom::{Node, NodeData};

        let make_el = |tag: &str| {
            Node::new(NodeData::Element {
                name: html5ever::QualName::new(
                    None,
                    html5ever::ns!(html),
                    html5ever::LocalName::from(tag),
                ),
                attrs: std::cell::RefCell::default(),
                template_contents: std::cell::RefCell::default(),
                mathml_annotation_xml_integration_point: false,
            })
        };
        let root = make_el("div");
        let mut current = Rc::clone(&root);
        for _ in 0..3_000 {
            let next = make_el("div");
            next.parent.set(Some(Rc::downgrade(&current)));
            current.children.borrow_mut().push(Rc::clone(&next));
            current = next;
        }
        let anchor = make_el("a");
        let leaf = make_el("span");
        anchor.parent.set(Some(Rc::downgrade(&current)));
        leaf.parent.set(Some(Rc::downgrade(&anchor)));
        anchor.children.borrow_mut().push(Rc::clone(&leaf));
        current.children.borrow_mut().push(anchor);

        unwrap_anchors(&root);

        let lifted = Rc::clone(&current.children.borrow()[0]);
        assert!(Rc::ptr_eq(&lifted, &leaf));
        let new_parent = lifted
            .parent
            .take()
            .and_then(|weak| weak.upgrade())
            .expect("lifted child keeps a live parent pointer");
        assert!(Rc::ptr_eq(&new_parent, &current));
    }

    #[test]
    fn extract_html_reports_title_and_coverage_even_above_short_threshold() {
        let prose =
            "<p>This paragraph is long enough for readability to retain the article body.</p>"
                .repeat(60);
        let mut nav = String::new();
        for i in 0..30 {
            write!(
                nav,
                r#"<li><a href="/nav/{i}">Sidebar item number {i}</a></li>"#
            )
            .expect("writing to a String cannot fail");
        }
        let html = format!(
            "<html><head><title>  Quarterly\n  Report  </title></head>\
             <body><nav><ul>{nav}</ul></nav><article><h1>Quarterly Report</h1>{prose}</article></body></html>"
        );
        let extracted = extract_full(
            &html,
            Some(&url("https://example.com/report")),
            false,
            false,
        );
        assert_eq!(extracted.extraction, Extraction::Readability);
        assert_eq!(extracted.title.as_deref(), Some("Quarterly Report"));
        let (kept, total) = extracted
            .coverage
            .expect("readability reports character coverage");
        assert!(kept >= 3_000 && kept < total, "kept {kept}, total {total}");
    }

    #[test]
    fn document_title_ignores_svg_title_and_blank_head_title() {
        let blank = parse("<html><head><title>  \n\t </title></head><body><svg><title>Icon</title></svg></body></html>")
            .expect("parses");
        assert_eq!(document_title(&blank), None);
        let profile = parse(PROFILE).expect("parses");
        assert_eq!(document_title(&profile).as_deref(), Some("Jane Doe"));
    }
}
