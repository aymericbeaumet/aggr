//! Public Bluesky posts and self-reply threads retrieved through AT Protocol's public AppView API.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use url::Url;

use crate::{cache::ArticleCache, config::Source, content, content::ExtractedArticle, http};

const MAX_POSTS: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(15);
const PUBLIC_APPVIEW: &str = "https://public.api.bsky.app";

pub async fn expand(
    url: &Url,
    source: &Source,
    client: &http::Client,
    cache: &ArticleCache,
) -> Result<Option<ExtractedArticle>> {
    let Some(post) = post_ref(url) else {
        return Ok(None);
    };
    let api = Url::parse(PUBLIC_APPVIEW).context("parsing public Bluesky AppView host")?;
    expand_from(&post, &api, source, client, cache)
        .await
        .map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PostRef {
    actor: String,
    rkey: String,
}

impl PostRef {
    fn at_uri(&self) -> String {
        format!("at://{}/app.bsky.feed.post/{}", self.actor, self.rkey)
    }
}

fn post_ref(url: &Url) -> Option<PostRef> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.host_str(), Some("bsky.app" | "www.bsky.app"))
    {
        return None;
    }
    let parts = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    let ["profile", actor, "post", rkey] = parts.as_slice() else {
        return None;
    };
    if !is_valid_actor(actor) || !is_valid_rkey(rkey) {
        return None;
    }
    Some(PostRef {
        actor: (*actor).to_string(),
        rkey: (*rkey).to_string(),
    })
}

fn is_valid_actor(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 253
        && actor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

fn is_valid_rkey(rkey: &str) -> bool {
    !rkey.is_empty()
        && rkey.len() <= 64
        && rkey
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'~' | b':'))
}

async fn expand_from(
    post: &PostRef,
    api: &Url,
    source: &Source,
    client: &http::Client,
    cache: &ArticleCache,
) -> Result<ExtractedArticle> {
    let mut endpoint = api.join("/xrpc/app.bsky.feed.getPostThread")?;
    endpoint
        .query_pairs_mut()
        .append_pair("uri", &post.at_uri())
        .append_pair("depth", "6")
        .append_pair("parentHeight", "20");
    let headers = http::source_headers(source, &endpoint);
    let cached = cache.load(&endpoint, headers)?;
    let response = tokio::time::timeout(
        TIMEOUT,
        client.get(http::Request {
            url: &endpoint,
            headers,
            etag: cached.as_ref().and_then(|entry| entry.etag.as_deref()),
            last_modified: cached
                .as_ref()
                .and_then(|entry| entry.last_modified.as_deref()),
        }),
    )
    .await
    .context("Bluesky AT Protocol request timed out")?;
    match response {
        Ok(http::Response::Ok(body)) => {
            let article = parse_thread(&body.bytes)?;
            cache.store(&endpoint, headers, &body)?;
            Ok(article)
        }
        Ok(http::Response::NotModified) => {
            let response = cached.context("Bluesky API returned 304 without a cached response")?;
            parse_thread(&response.bytes)
        }
        Err(error) => match cached {
            Some(response) => {
                log::debug!("using cached Bluesky thread after request failed: {error:#}");
                parse_thread(&response.bytes)
            }
            None => Err(error),
        },
    }
}

fn parse_thread(bytes: &[u8]) -> Result<ExtractedArticle> {
    let document: Value = serde_json::from_slice(bytes).context("parsing Bluesky thread JSON")?;
    let thread = document
        .get("thread")
        .context("Bluesky response omitted thread")?;
    let root_post = thread
        .get("post")
        .context("Bluesky thread did not expose a post")?;
    let author_did = root_post
        .pointer("/author/did")
        .and_then(Value::as_str)
        .filter(|did| !did.is_empty())
        .context("Bluesky post omitted author DID")?;

    let mut seen = HashSet::new();
    let mut ancestors = Vec::new();
    let mut cursor = thread.get("parent");
    while let Some(parent) = cursor {
        if ancestors.len() + 1 >= MAX_POSTS {
            break;
        }
        let Some(post) = parent.get("post") else {
            break;
        };
        if post.pointer("/author/did").and_then(Value::as_str) != Some(author_did) {
            break;
        }
        let uri = post
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !uri.is_empty() && !seen.insert(uri) {
            break;
        }
        ancestors.push(post);
        cursor = parent.get("parent");
    }
    ancestors.reverse();

    let mut posts = ancestors;
    if let Some(uri) = root_post.get("uri").and_then(Value::as_str) {
        seen.insert(uri.to_string());
    }
    posts.push(root_post);

    let mut current = thread;
    while posts.len() < MAX_POSTS {
        let Some(replies) = current.get("replies").and_then(Value::as_array) else {
            break;
        };
        let next = replies
            .iter()
            .filter_map(|reply| {
                let post = reply.get("post")?;
                if post.pointer("/author/did").and_then(Value::as_str) != Some(author_did) {
                    return None;
                }
                let uri = post.get("uri").and_then(Value::as_str)?;
                if seen.contains(uri) {
                    return None;
                }
                let created = post
                    .pointer("/record/createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Some((created, uri, reply, post))
            })
            .min_by(|a, b| a.0.cmp(b.0));
        let Some((_, uri, reply_node, post)) = next else {
            break;
        };
        seen.insert(uri.to_string());
        posts.push(post);
        current = reply_node;
    }

    let mut first_image = None;
    let mut html = String::from("<section data-aggr-thread=\"bsky\">");
    let mut rendered_any = false;
    for post in posts {
        let part = render_post(post, &mut first_image, true);
        if part.is_empty() {
            continue;
        }
        rendered_any = true;
        html.push_str("<article data-aggr-thread-post>");
        html.push_str(&part);
        html.push_str("</article>");
    }
    html.push_str("</section>");
    if !rendered_any {
        bail!("Bluesky thread contained no readable text or media");
    }
    let (html, _) = content::storage_html(&html, 2 * 1024 * 1024);
    Ok(ExtractedArticle {
        html,
        image: first_image,
        labels: Vec::new(),
    })
}

fn render_post(post: &Value, first_image: &mut Option<String>, allow_quote: bool) -> String {
    let mut html = String::new();
    if let Some(record) = post.get("record") {
        let text = record
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let facets = record.get("facets").and_then(Value::as_array);
        render_rich_text(text, facets.map(Vec::as_slice).unwrap_or(&[]), &mut html);
    }
    if let Some(embed) = post.get("embed") {
        render_embed(embed, first_image, allow_quote, &mut html);
    }
    html
}

struct FacetSpan {
    start: usize,
    end: usize,
    href: String,
}

fn collect_facets(text: &str, facets: &[Value]) -> Vec<FacetSpan> {
    let mut spans = Vec::new();
    for facet in facets {
        let Some(start) = facet
            .pointer("/index/byteStart")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        else {
            continue;
        };
        let Some(end) = facet
            .pointer("/index/byteEnd")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        else {
            continue;
        };
        if start >= end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        let Some(features) = facet.get("features").and_then(Value::as_array) else {
            continue;
        };
        let href = features.iter().find_map(|feature| {
            let kind = feature.get("$type").and_then(Value::as_str)?;
            match kind {
                "app.bsky.richtext.facet#link" => {
                    safe_http_url(feature.get("uri").and_then(Value::as_str)?)
                }
                "app.bsky.richtext.facet#mention" => {
                    let did = feature.get("did").and_then(Value::as_str)?;
                    is_valid_actor(did).then(|| format!("https://bsky.app/profile/{did}"))
                }
                "app.bsky.richtext.facet#tag" => {
                    let tag = feature.get("tag").and_then(Value::as_str)?.trim();
                    if tag.is_empty() {
                        return None;
                    }
                    let mut url = Url::parse("https://bsky.app/hashtag/").ok()?;
                    url.path_segments_mut().ok()?.pop_if_empty().push(tag);
                    Some(url.to_string())
                }
                _ => None,
            }
        });
        if let Some(href) = href {
            spans.push(FacetSpan { start, end, href });
        }
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut non_overlapping: Vec<FacetSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if non_overlapping
            .last()
            .is_some_and(|prev| span.start < prev.end)
        {
            continue;
        }
        non_overlapping.push(span);
    }
    non_overlapping
}

fn render_rich_text(text: &str, facets: &[Value], out: &mut String) {
    if text.trim().is_empty() {
        return;
    }
    let spans = collect_facets(text, facets);
    let mut span_index = 0usize;
    let mut line_start = 0usize;
    let mut open_paragraph = false;
    let mut lines_in_paragraph = 0usize;
    let bytes = text.as_bytes();

    while line_start <= bytes.len() {
        let mut line_end = line_start;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let content_end = if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        let line = &text[line_start..content_end];
        if line.trim().is_empty() {
            if open_paragraph {
                out.push_str("</p>");
                open_paragraph = false;
                lines_in_paragraph = 0;
            }
        } else {
            if !open_paragraph {
                out.push_str("<p>");
                open_paragraph = true;
            } else if lines_in_paragraph > 0 {
                out.push_str("<br>");
            }
            lines_in_paragraph += 1;
            let mut cursor = line_start;
            while span_index < spans.len() && spans[span_index].end <= line_start {
                span_index += 1;
            }
            let mut probe = span_index;
            while probe < spans.len() && spans[probe].start < content_end {
                let span = &spans[probe];
                let seg_start = span.start.max(cursor);
                let seg_end = span.end.min(content_end);
                if seg_start > cursor {
                    out.push_str(&content::escape_html(&text[cursor..seg_start]));
                }
                if seg_end > seg_start {
                    out.push_str(&format!(
                        "<a href=\"{}\">{}</a>",
                        content::escape_html(&span.href),
                        content::escape_html(&text[seg_start..seg_end])
                    ));
                    cursor = seg_end;
                }
                if span.end <= content_end {
                    probe += 1;
                    span_index = probe;
                } else {
                    break;
                }
            }
            if cursor < content_end {
                out.push_str(&content::escape_html(&text[cursor..content_end]));
            }
        }
        if line_end >= bytes.len() {
            break;
        }
        line_start = line_end + 1;
    }
    if open_paragraph {
        out.push_str("</p>");
    }
}

fn render_embed(
    embed: &Value,
    first_image: &mut Option<String>,
    allow_quote: bool,
    out: &mut String,
) {
    if let Some(media) = embed.get("media") {
        render_embed(media, first_image, false, out);
    }
    if let Some(images) = embed.get("images").and_then(Value::as_array) {
        for image in images {
            let Some(src) = image
                .get("fullsize")
                .or_else(|| image.get("thumb"))
                .and_then(Value::as_str)
                .and_then(safe_http_url)
            else {
                continue;
            };
            if first_image.is_none() {
                *first_image = Some(src.clone());
            }
            let alt = image.get("alt").and_then(Value::as_str).unwrap_or_default();
            out.push_str(&format!(
                "<figure><img src=\"{}\" alt=\"{}\"></figure>",
                content::escape_html(&src),
                content::escape_html(alt)
            ));
        }
    }
    if let Some(external) = embed.get("external") {
        if let Some(thumb) = external
            .get("thumb")
            .and_then(Value::as_str)
            .and_then(safe_http_url)
        {
            if first_image.is_none() {
                *first_image = Some(thumb.clone());
            }
            out.push_str(&format!(
                "<figure><img src=\"{}\" alt=\"\"></figure>",
                content::escape_html(&thumb)
            ));
        }
        let uri = external
            .get("uri")
            .and_then(Value::as_str)
            .and_then(safe_http_url);
        let title = external
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let description = external
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if uri.is_some() || title.is_some() || description.is_some() {
            out.push_str("<blockquote>");
            if let Some(uri) = uri {
                let label = title.unwrap_or(&uri);
                out.push_str(&format!(
                    "<p><a href=\"{}\">{}</a></p>",
                    content::escape_html(&uri),
                    content::escape_html(label)
                ));
            } else if let Some(title) = title {
                out.push_str(&format!("<p>{}</p>", content::escape_html(title)));
            }
            if let Some(description) = description {
                out.push_str(&format!("<p>{}</p>", content::escape_html(description)));
            }
            out.push_str("</blockquote>");
        }
    }
    if embed.get("playlist").is_some()
        && let Some(thumb) = embed
            .get("thumbnail")
            .and_then(Value::as_str)
            .and_then(safe_http_url)
    {
        if first_image.is_none() {
            *first_image = Some(thumb.clone());
        }
        let alt = embed.get("alt").and_then(Value::as_str).unwrap_or_default();
        out.push_str(&format!(
            "<figure><img src=\"{}\" alt=\"{}\"></figure>",
            content::escape_html(&thumb),
            content::escape_html(alt)
        ));
    }
    if allow_quote && let Some(record) = embed.get("record") {
        let quoted = record.get("record").unwrap_or(record);
        render_quote(quoted, first_image, out);
    }
}

fn render_quote(quoted: &Value, first_image: &mut Option<String>, out: &mut String) {
    let Some(value) = quoted.get("value") else {
        return;
    };
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let facets = value
        .get("facets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut inner = String::new();
    let handle = quoted
        .pointer("/author/handle")
        .and_then(Value::as_str)
        .filter(|h| is_valid_actor(h));
    let display = quoted
        .pointer("/author/displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let link = quoted
        .get("uri")
        .and_then(Value::as_str)
        .and_then(|uri| bsky_web_url(uri, handle));
    if let Some(author) = display.or(handle) {
        if let Some(href) = link {
            inner.push_str(&format!(
                "<p><a href=\"{}\">{}</a></p>",
                content::escape_html(&href),
                content::escape_html(author)
            ));
        } else {
            inner.push_str(&format!("<p>{}</p>", content::escape_html(author)));
        }
    }
    render_rich_text(text, facets, &mut inner);
    if let Some(embeds) = quoted.get("embeds").and_then(Value::as_array) {
        for embed in embeds {
            render_embed(embed, first_image, false, &mut inner);
        }
    }
    if !inner.is_empty() {
        out.push_str("<blockquote>");
        out.push_str(&inner);
        out.push_str("</blockquote>");
    }
}

fn bsky_web_url(at_uri: &str, handle: Option<&str>) -> Option<String> {
    let rest = at_uri.strip_prefix("at://")?;
    let mut parts = rest.split('/');
    let did = parts.next()?;
    let collection = parts.next()?;
    let rkey = parts.next()?;
    if collection != "app.bsky.feed.post" || !is_valid_rkey(rkey) {
        return None;
    }
    let actor = handle.unwrap_or(did);
    is_valid_actor(actor).then(|| format!("https://bsky.app/profile/{actor}/post/{rkey}"))
}

fn safe_http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[test]
    fn parses_only_bsky_profile_post_urls() {
        assert_eq!(
            post_ref(
                &Url::parse("https://bsky.app/profile/steverattner.bsky.social/post/3n3txzafd7s2j")
                    .unwrap()
            ),
            Some(PostRef {
                actor: "steverattner.bsky.social".into(),
                rkey: "3n3txzafd7s2j".into(),
            })
        );
        assert_eq!(
            post_ref(
                &Url::parse("https://www.bsky.app/profile/did:plc:abc123/post/3xyz/").unwrap()
            ),
            Some(PostRef {
                actor: "did:plc:abc123".into(),
                rkey: "3xyz".into(),
            })
        );
        for non_post in [
            "https://bsky.app/profile/steverattner.bsky.social",
            "https://bsky.app/profile/steverattner.bsky.social/feed/whats-hot",
            "https://example.com/profile/alice/post/123",
            "https://user:pass@bsky.app/profile/alice/post/123",
        ] {
            assert!(
                post_ref(&Url::parse(non_post).unwrap()).is_none(),
                "{non_post}"
            );
        }
    }

    #[tokio::test]
    async fn expands_same_author_thread_with_facets_images_and_quotes() {
        crate::http::install_crypto_provider();
        let server = MockServer::start_async().await;
        let payload = serde_json::json!({
            "thread": {
                "parent": {
                    "post": {
                        "uri": "at://did:plc:author/app.bsky.feed.post/1parent",
                        "author": { "did": "did:plc:author", "handle": "alice.bsky.social" },
                        "record": {
                            "text": "Opening post with café and https://example.com/report",
                            "createdAt": "2026-12-04T14:00:00Z",
                            "facets": [{
                                "index": { "byteStart": 28, "byteEnd": 54 },
                                "features": [{ "$type": "app.bsky.richtext.facet#link", "uri": "https://example.com/report" }]
                            }]
                        }
                    },
                    "parent": {
                        "post": {
                            "uri": "at://did:plc:other/app.bsky.feed.post/0other",
                            "author": { "did": "did:plc:other", "handle": "other.bsky.social" },
                            "record": { "text": "Unrelated parent by someone else" }
                        }
                    }
                },
                "post": {
                    "uri": "at://did:plc:author/app.bsky.feed.post/2main",
                    "author": { "did": "did:plc:author", "handle": "alice.bsky.social" },
                    "record": {
                        "text": "My @morningjoe.bsky.social Chart",
                        "createdAt": "2026-12-04T14:14:26Z",
                        "facets": [{
                            "index": { "byteStart": 3, "byteEnd": 26 },
                            "features": [{ "$type": "app.bsky.richtext.facet#mention", "did": "did:plc:joe" }]
                        }]
                    },
                    "embed": {
                        "images": [{
                            "fullsize": "https://cdn.bsky.app/img/feed_fullsize/plain/did:plc:author/chart",
                            "alt": "Wealth share chart"
                        }]
                    }
                },
                "replies": [
                    {
                        "post": {
                            "uri": "at://did:plc:other/app.bsky.feed.post/3outsider",
                            "author": { "did": "did:plc:other", "handle": "other.bsky.social" },
                            "record": { "text": "Outsider reply", "createdAt": "2026-12-04T14:15:00Z" }
                        }
                    },
                    {
                        "post": {
                            "uri": "at://did:plc:author/app.bsky.feed.post/3self",
                            "author": { "did": "did:plc:author", "handle": "alice.bsky.social" },
                            "record": { "text": "Follow-up conclusion", "createdAt": "2026-12-04T14:16:00Z" }
                        }
                    }
                ]
            }
        });
        let mock = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/xrpc/app.bsky.feed.getPostThread")
                    .query_param("uri", "at://alice.bsky.social/app.bsky.feed.post/2main")
                    .header_missing("authorization");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(payload);
            })
            .await;

        let config = crate::config::Config::parse(
            "[fetch]\nretries=0\n[[sources]]\nurl='https://news.example/rss'\nheaders={Authorization='source-only'}",
        )
        .unwrap();
        let source = config.sources().unwrap().remove(0);
        let client = http::Client::new(&config.fetch).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let article_cache = ArticleCache::new(cache.path());
        let post = PostRef {
            actor: "alice.bsky.social".into(),
            rkey: "2main".into(),
        };
        let api = Url::parse(&server.url("")).unwrap();
        let extracted = expand_from(&post, &api, &source, &client, &article_cache)
            .await
            .unwrap();
        mock.assert_calls_async(1).await;
        assert_eq!(
            extracted.image.as_deref(),
            Some("https://cdn.bsky.app/img/feed_fullsize/plain/did:plc:author/chart")
        );
        assert!(extracted.html.contains("Opening post with café"));
        assert!(
            extracted
                .html
                .contains("href=\"https://example.com/report\"")
        );
        assert!(
            extracted
                .html
                .contains("href=\"https://bsky.app/profile/did:plc:joe\"")
        );
        assert!(extracted.html.contains("Wealth share chart"));
        assert!(extracted.html.contains("Follow-up conclusion"));
        assert!(!extracted.html.contains("Unrelated parent"));
        assert!(!extracted.html.contains("Outsider reply"));
        let parent_pos = extracted.html.find("Opening post").unwrap();
        let main_pos = extracted.html.find("Chart").unwrap();
        let reply_pos = extracted.html.find("Follow-up conclusion").unwrap();
        assert!(parent_pos < main_pos && main_pos < reply_pos);
    }
}
