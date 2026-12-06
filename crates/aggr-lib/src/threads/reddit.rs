//! Public Reddit post text and media retrieved through the Arctic Shift public archive API.

use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::Value;
use url::Url;

use crate::{cache::ArticleCache, config::Source, content, content::ExtractedArticle, http};

const TIMEOUT: Duration = Duration::from_secs(15);
const ARCHIVE_API: &str = "https://arctic-shift.photon-reddit.com";

pub async fn expand(
    url: &Url,
    source: &Source,
    client: &http::Client,
    cache: &ArticleCache,
) -> Result<Option<ExtractedArticle>> {
    let Some(post) = post_ref(url) else {
        return Ok(None);
    };
    let api = Url::parse(ARCHIVE_API).context("parsing public Reddit archive API host")?;
    expand_from(&post, &api, source, client, cache).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PostRef {
    id: String,
}

fn post_ref(url: &Url) -> Option<PostRef> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(
            url.host_str(),
            Some(
                "reddit.com"
                    | "www.reddit.com"
                    | "old.reddit.com"
                    | "new.reddit.com"
                    | "np.reddit.com"
                    | "m.reddit.com"
                    | "amp.reddit.com"
            )
        )
    {
        return None;
    }
    let parts = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    let id = match parts.as_slice() {
        ["r", sub, "comments", id] | ["r", sub, "comments", id, _] if !sub.is_empty() => *id,
        ["user", user, "comments", id] | ["user", user, "comments", id, _] if !user.is_empty() => {
            *id
        }
        ["comments", id] | ["comments", id, _] => *id,
        _ => return None,
    };
    if id.is_empty() || id.len() > 16 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(PostRef {
        id: id.to_ascii_lowercase(),
    })
}

async fn expand_from(
    post: &PostRef,
    api: &Url,
    source: &Source,
    client: &http::Client,
    cache: &ArticleCache,
) -> Result<Option<ExtractedArticle>> {
    let mut endpoint = api.join("/api/posts/ids")?;
    endpoint.query_pairs_mut().append_pair("ids", &post.id);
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
    .context("public Reddit archive request timed out")?;
    match response {
        Ok(http::Response::Ok(body)) => {
            let article = parse_post(&body.bytes, &post.id)?;
            if article.is_some() {
                cache.store(&endpoint, headers, &body)?;
            }
            Ok(article)
        }
        Ok(http::Response::NotModified) => {
            let response =
                cached.context("public Reddit archive returned 304 without a cached response")?;
            parse_post(&response.bytes, &post.id)
        }
        Err(error) => match cached {
            Some(response) => {
                log::debug!("using cached Reddit post after request failed: {error:#}");
                parse_post(&response.bytes, &post.id)
            }
            None => Err(error),
        },
    }
}

fn parse_post(bytes: &[u8], expected_id: &str) -> Result<Option<ExtractedArticle>> {
    let document: Value =
        serde_json::from_slice(bytes).context("parsing public Reddit archive JSON")?;
    let Some(post) = document
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(expected_id))
            })
        })
    else {
        return Ok(None);
    };

    let mut html = String::new();
    let mut first_image = None;
    render_post_body(post, &mut html, &mut first_image);
    if html.trim().is_empty()
        && let Some(parent) = post
            .get("crosspost_parent_list")
            .and_then(Value::as_array)
            .and_then(|parents| parents.first())
    {
        render_post_body(parent, &mut html, &mut first_image);
    }
    if html.trim().is_empty() {
        return Ok(None);
    }
    let wrapped = format!("<article data-aggr-thread=\"reddit\">{html}</article>");
    let (sanitized, _) = content::storage_html(&wrapped, 2 * 1024 * 1024);
    Ok(Some(ExtractedArticle {
        html: sanitized,
        image: first_image,
        labels: Vec::new(),
    }))
}

fn render_post_body(post: &Value, html: &mut String, first_image: &mut Option<String>) {
    if let Some(selftext) = post
        .get("selftext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && !matches!(*text, "[removed]" | "[deleted]"))
    {
        html.push_str(&render_reddit_markdown(selftext));
    }

    if post.get("is_gallery").and_then(Value::as_bool) == Some(true)
        && let Some(items) = post
            .pointer("/gallery_data/items")
            .and_then(Value::as_array)
        && let Some(metadata) = post.get("media_metadata").and_then(Value::as_object)
    {
        for item in items {
            let Some(media_id) = item.get("media_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(entry) = metadata.get(media_id) else {
                continue;
            };
            let Some(src) = entry
                .pointer("/s/u")
                .or_else(|| entry.pointer("/s/gif"))
                .and_then(Value::as_str)
                .and_then(unescape_media_url)
            else {
                continue;
            };
            if first_image.is_none() {
                *first_image = Some(src.clone());
            }
            let caption = item
                .get("caption")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            html.push_str(&format!(
                "<figure><img src=\"{}\" alt=\"{}\">",
                content::escape_html(&src),
                content::escape_html(caption)
            ));
            if !caption.is_empty() {
                html.push_str(&format!(
                    "<figcaption>{}</figcaption>",
                    content::escape_html(caption)
                ));
            }
            html.push_str("</figure>");
        }
        return;
    }

    let is_self = post
        .get("is_self")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_self
        && let Some(target) = post
            .get("url")
            .and_then(Value::as_str)
            .and_then(unescape_media_url)
    {
        if is_direct_image_url(&target) {
            if first_image.is_none() {
                *first_image = Some(target.clone());
            }
            let alt = post
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            html.push_str(&format!(
                "<figure><img src=\"{}\" alt=\"{}\"></figure>",
                content::escape_html(&target),
                content::escape_html(alt)
            ));
        } else if !is_reddit_post_url(&target) {
            if let Some(preview) = post
                .pointer("/preview/images/0/source/url")
                .and_then(Value::as_str)
                .and_then(unescape_media_url)
                && first_image.is_none()
            {
                *first_image = Some(preview);
            }
            html.push_str(&format!(
                "<p><a href=\"{}\">{}</a></p>",
                content::escape_html(&target),
                content::escape_html(&target)
            ));
        }
    }
}

fn render_reddit_markdown(markdown: &str) -> String {
    content::render_markdown(markdown)
}

fn unescape_media_url(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace("&amp;", "&");
    let url = Url::parse(&cleaned).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

fn is_direct_image_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if matches!(url.host_str(), Some("i.redd.it")) {
        return true;
    }
    url.path().rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "gif"
        )
    })
}

fn is_reddit_post_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| post_ref(&url).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[test]
    fn parses_reddit_submission_urls_and_skips_comment_permalinks() {
        for link in [
            "https://www.reddit.com/r/googlecloud/comments/1yazk1p/google_sent_me_to_collections_20min_vertex_ai/",
            "https://old.reddit.com/r/rust/comments/1YAZK1P",
            "https://reddit.com/comments/1yazk1p/",
            "https://www.reddit.com/user/alice/comments/abc123/my_post/",
        ] {
            assert!(post_ref(&Url::parse(link).unwrap()).is_some(), "{link}");
        }
        for non_post in [
            "https://www.reddit.com/r/rust/",
            "https://www.reddit.com/r/googlecloud/comments/1yazk1p/slug/commentid123/",
            "https://example.com/r/googlecloud/comments/1yazk1p/slug/",
            "https://user:pass@www.reddit.com/r/rust/comments/1yazk1p/",
        ] {
            assert!(
                post_ref(&Url::parse(non_post).unwrap()).is_none(),
                "{non_post}"
            );
        }
    }

    #[tokio::test]
    async fn expands_selftext_markdown_safely_and_handles_removed_posts() {
        crate::http::install_crypto_provider();
        let server = MockServer::start_async().await;
        let payload = serde_json::json!({
            "data": [{
                "id": "1yazk1p",
                "title": "Google Sent Me to Collections",
                "is_self": true,
                "selftext": "**TL;DR:** Alert fired late.\n\n<script>alert(1)</script>\n\n- Case 1\n- Case 2"
            }]
        });
        let mock = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/api/posts/ids")
                    .query_param("ids", "1yazk1p")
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
            id: "1yazk1p".into(),
        };
        let api = Url::parse(&server.url("")).unwrap();
        let extracted = expand_from(&post, &api, &source, &client, &article_cache)
            .await
            .unwrap()
            .unwrap();
        mock.assert_calls_async(1).await;
        assert!(
            extracted
                .html
                .contains("<strong>TL;DR:</strong> Alert fired late.")
        );
        assert!(extracted.html.contains("<li>Case 1</li>"));
        assert!(!extracted.html.contains("<script"));

        // Removed or deleted posts return Ok(None) rather than archiving "[removed]".
        let removed = serde_json::json!({
            "data": [{ "id": "deleted1", "is_self": true, "selftext": "[removed]" }]
        });
        assert!(
            parse_post(removed.to_string().as_bytes(), "deleted1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn renders_gallery_and_crosspost_content() {
        let gallery = serde_json::json!({
            "data": [{
                "id": "gal1",
                "is_self": false,
                "is_gallery": true,
                "selftext": "Photo essay",
                "gallery_data": {
                    "items": [{ "media_id": "m1", "caption": "First shot" }]
                },
                "media_metadata": {
                    "m1": { "s": { "u": "https://preview.redd.it/photo.jpg?width=800&amp;auto=webp" } }
                }
            }]
        });
        let extracted = parse_post(gallery.to_string().as_bytes(), "gal1")
            .unwrap()
            .unwrap();
        assert_eq!(
            extracted.image.as_deref(),
            Some("https://preview.redd.it/photo.jpg?width=800&auto=webp")
        );
        assert!(extracted.html.contains("Photo essay"));
        assert!(extracted.html.contains("First shot"));
        assert!(
            extracted
                .html
                .contains("https://preview.redd.it/photo.jpg?width=800&amp;auto=webp")
        );
    }
}
