//! RSS / Atom / JSON Feed via feed-rs, with conditional GET and a body-hash short circuit.

use std::borrow::Cow;
use std::io::Read;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use feed_rs::model::{Entry, Feed, Link, Text};
use url::Url;

use super::{Context, Fetch, SourceMeta, Validators};
use crate::config::Source;
use crate::content;
use crate::http::{Body, Request, Response};
use crate::model::{RawItem, sha1_hex};

pub async fn fetch(url: &Url, source: &Source, ctx: &Context<'_>) -> Result<Fetch> {
    if url.scheme() == "file" {
        return fetch_local(url, source, ctx).await;
    }
    let remembered = (ctx.state.identity == source.identity)
        .then_some(ctx.state.resolved_url.as_deref())
        .flatten()
        .and_then(|url| Url::parse(url).ok());
    let endpoint = remembered.as_ref().unwrap_or(url);
    let previous = if ctx.state.identity == source.identity {
        Validators::from_state(ctx.state)
    } else {
        Validators::default()
    };
    let response = match request(endpoint, source, ctx, &previous).await {
        Ok(response) => response,
        Err(err) if endpoint != url => {
            log::debug!(
                "{}: cached endpoint {endpoint} failed, rediscovering: {err:#}",
                source.slug
            );
            return fetch_fresh(url, source, ctx).await;
        }
        Err(primary) => {
            let budget = discovery_budget(ctx.client.timeout());
            return recover(primary, url, source, ctx, budget).await;
        }
    };
    interpret(response, source, ctx, previous, remembered.is_none()).await
}

async fn fetch_local(url: &Url, source: &Source, ctx: &Context<'_>) -> Result<Fetch> {
    let path = url
        .to_file_path()
        .map_err(|()| anyhow::anyhow!("invalid local feed path: {url}"))?;
    let max_body_bytes = ctx.client.max_body_bytes();
    let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let file = std::fs::File::open(&path).context("opening local feed")?;
        let mut bytes = Vec::new();
        file.take((max_body_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .context("reading local feed")?;
        if bytes.len() > max_body_bytes {
            bail!("body exceeds {max_body_bytes} bytes");
        }
        Ok(bytes)
    })
    .await
    .context("reading local feed")??;
    let validators = Validators {
        body_hash: Some(sha1_hex(&bytes)),
        resolved_url: Some(url.to_string()),
        ..Default::default()
    };
    if ctx.state.identity == source.identity && validators.body_hash == ctx.state.body_hash {
        return Ok(Fetch::Unchanged { validators });
    }
    let feed = parse(&bytes, url)?;
    let base = local_document_base(&feed).unwrap_or_else(|| url.clone());
    let feed = if base == *url {
        feed
    } else {
        parse(&bytes, &base)?
    };
    let site_url = pick_link(&feed.links)
        .filter(|link| link.rel.as_deref() != Some("self") && is_web_url(&link.href))
        .map(|link| link.href.clone());
    let mut result = changed(feed, &base, validators, &bytes);
    if let Fetch::Changed { meta, items, .. } = &mut result {
        meta.site_url = site_url;
        items.retain(|item| is_web_url(&item.link));
        for item in items {
            let thumbnail = item
                .extra
                .remove("thumbnail")
                .and_then(|value| value.as_str().and_then(|value| base.join(value).ok()))
                .filter(|url| is_web_url(url.as_str()));
            if let Some(thumbnail) = thumbnail {
                item.extra
                    .insert("thumbnail".into(), thumbnail.to_string().into());
            }
            item.preview_candidates
                .retain(|candidate| is_web_url(&candidate.url));
        }
    }
    Ok(result)
}

fn is_web_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn local_document_base(feed: &Feed) -> Option<Url> {
    // A saved feed's public endpoint preserves relative article and image links.
    feed.links
        .iter()
        .filter(|link| {
            is_web_url(&link.href)
                && matches!(link.rel.as_deref(), None | Some("self" | "alternate"))
        })
        .min_by_key(|link| match link.rel.as_deref() {
            Some("self") => 0,
            None | Some("alternate") => 1,
            _ => 2,
        })
        .and_then(|link| Url::parse(&link.href).ok())
}

async fn fetch_fresh(url: &Url, source: &Source, ctx: &Context<'_>) -> Result<Fetch> {
    let response = match request(url, source, ctx, &Validators::default()).await {
        Ok(response) => response,
        Err(primary) => {
            let budget = discovery_budget(ctx.client.timeout());
            return recover(primary, url, source, ctx, budget).await;
        }
    };
    interpret(response, source, ctx, Validators::default(), true).await
}

/// One deadline for a whole discovery ladder. Every guess already gets the request timeout and
/// its retries, so a dead or hostile publisher advertising dozens of endpoints would otherwise
/// hold a source for minutes; three worst-case requests stay generous for one that answers.
fn discovery_budget(request_timeout: Duration) -> Duration {
    request_timeout
        .saturating_mul(3)
        .max(Duration::from_secs(60))
}

fn budget_exceeded(budget: Duration) -> String {
    format!("feed discovery exceeded its {budget:?} budget")
}

/// The configured URL itself failed, so the conventional endpoints are the last resort.
async fn recover(
    primary: anyhow::Error,
    url: &Url,
    source: &Source,
    ctx: &Context<'_>,
    budget: Duration,
) -> Result<Fetch> {
    match tokio::time::timeout(budget, discover_common(url, source, ctx)).await {
        Ok(Some(discovered)) => Ok(discovered),
        Ok(None) => Err(primary),
        Err(_) => Err(primary.context(budget_exceeded(budget))),
    }
    .context("fetching the configured URL and common feed endpoints")
}

pub(super) async fn request(
    url: &Url,
    source: &Source,
    ctx: &Context<'_>,
    previous: &Validators,
) -> Result<Response> {
    ctx.client
        .get(Request {
            url,
            headers: crate::http::source_headers(source, url),
            etag: previous.etag.as_deref(),
            last_modified: previous.last_modified.as_deref(),
        })
        .await
}

/// Read a discovered publisher endpoint without accepting an unrelated HTML listing.
pub(super) async fn fetch_endpoint(url: &Url, source: &Source, ctx: &Context<'_>) -> Result<Fetch> {
    let Response::Ok(body) = request(url, source, ctx, &Validators::default()).await? else {
        bail!("publisher endpoint returned no feed");
    };
    let feed = parse(&body.bytes, &body.final_url).context("parsing publisher podcast feed")?;
    let validators = Validators {
        etag: body.etag.clone(),
        last_modified: body.last_modified.clone(),
        body_hash: Some(sha1_hex(&body.bytes)),
        resolved_url: Some(body.final_url.to_string()),
    };
    Ok(changed(feed, &body.final_url, validators, &body.bytes))
}

async fn interpret(
    response: Response,
    source: &Source,
    ctx: &Context<'_>,
    previous: Validators,
    first_discovery: bool,
) -> Result<Fetch> {
    let body = match response {
        Response::NotModified => {
            return Ok(Fetch::Unchanged {
                validators: previous,
            });
        }
        Response::Ok(body) => body,
    };

    let validators = Validators {
        etag: body.etag.clone(),
        last_modified: body.last_modified.clone(),
        body_hash: Some(sha1_hex(&body.bytes)),
        resolved_url: Some(body.final_url.to_string()),
    };
    if validators.body_hash == previous.body_hash {
        return Ok(Fetch::Unchanged { validators });
    }

    let unreadable = match parse(&body.bytes, &body.final_url) {
        Ok(feed) => return Ok(changed(feed, &body.final_url, validators, &body.bytes)),
        Err(err) => is_feed_document(&body.bytes).then_some(err),
    };
    let budget = discovery_budget(ctx.client.timeout());
    let discovered = discover(body, source, ctx, validators, first_discovery, budget).await;
    match unreadable {
        // A feed that could not be read is the error, not that the "page" lists no articles.
        Some(err) if discovered.is_err() => Err(err),
        _ => discovered,
    }
}

/// Whether a body is a feed document, readable or not: its root is `rss`, `feed` or `rdf:RDF`.
fn is_feed_document(bytes: &[u8]) -> bool {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(bytes);
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element)) => {
                return matches!(element.local_name().as_ref(), "rss" | "feed" | "RDF");
            }
            Ok(Event::Eof) | Err(_) => return false,
            Ok(_) => {}
        }
    }
}

/// The response is not a feed: advertised endpoints, conventional endpoints, then article cards,
/// all under one deadline.
async fn discover(
    body: Body,
    source: &Source,
    ctx: &Context<'_>,
    validators: Validators,
    first_discovery: bool,
    budget: Duration,
) -> Result<Fetch> {
    let ladder = discovery_ladder(&body, source, ctx, validators, first_discovery);
    match tokio::time::timeout(budget, ladder).await {
        Ok(result) => result,
        Err(_) => {
            Err(anyhow!(budget_exceeded(budget))).context("discovering a feed or article listing")
        }
    }
}

async fn discovery_ladder(
    body: &Body,
    source: &Source,
    ctx: &Context<'_>,
    validators: Validators,
    first_discovery: bool,
) -> Result<Fetch> {
    let page = body.html_text();
    let mut candidates = crate::sources::html::feed_links(&page, &body.final_url);
    candidates.extend(super::podcast::feed_links(&page, &body.final_url));
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|url| seen.insert(url.clone()));
    for candidate in candidates {
        if candidate == body.final_url {
            continue;
        }
        match request(&candidate, source, ctx, &Validators::default()).await {
            Ok(Response::Ok(feed_body)) => match parse(&feed_body.bytes, &feed_body.final_url) {
                Ok(feed) => {
                    return Ok(changed(
                        feed,
                        &feed_body.final_url,
                        Validators {
                            etag: feed_body.etag,
                            last_modified: feed_body.last_modified,
                            body_hash: Some(sha1_hex(&feed_body.bytes)),
                            resolved_url: Some(feed_body.final_url.to_string()),
                        },
                        &feed_body.bytes,
                    ));
                }
                Err(err) => log::debug!(
                    "{}: advertised feed {candidate} did not parse: {err:#}",
                    source.slug
                ),
            },
            Ok(Response::NotModified) => {}
            Err(err) => log::debug!(
                "{}: advertised feed {candidate} failed: {err:#}",
                source.slug
            ),
        }
    }

    if source.content == crate::config::ContentMode::Light {
        let candidates = dedupe(
            section_feed_urls(&body.final_url)
                .into_iter()
                .chain(common_feed_urls(&body.final_url))
                .chain(configured_feed_urls(source.engine.url(), &body.final_url))
                .collect(),
        );
        if let Some(discovered) = probe_feeds(candidates, &body.final_url, source, ctx, true).await
        {
            return Ok(discovered);
        }
        bail!(
            "feed capture only imports RSS, Atom, or JSON Feed; no feed was discovered; use a feed URL or set content_download_strategy = \"article\" for HTML extraction"
        );
    }

    if super::podcast::is_spotify_show(&body.final_url) {
        let (meta, items) = super::podcast::spotify_items(&page, &body.final_url)?;
        return Ok(Fetch::Changed {
            validators,
            meta,
            items,
        });
    }
    if super::podcast::is_deezer_show(&body.final_url) {
        let (meta, items) = super::podcast::deezer_items(&page, &body.final_url)?;
        return Ok(Fetch::Changed {
            validators,
            meta,
            items,
        });
    }

    // A real feed beats heuristic card extraction, so probe the conventional endpoints before
    // reading the listing. Only the first resolution pays for it: afterwards the source remembers
    // whichever endpoint answered.
    if first_discovery && let Some(discovered) = discover_at(&body.final_url, source, ctx).await {
        return Ok(discovered);
    }

    let extracted = crate::sources::html::extract(&page, &body.final_url);
    // A listing that is only the page it came from is not a listing: a single-page app answers
    // every path with its own shell, and accepting that hides a feed the site still publishes.
    // The conventional endpoints are worth the requests before believing it, and after them the
    // scrape is still better than nothing.
    let thin = match &extracted {
        Ok((meta, items)) => is_thin_listing(items, meta, &body.final_url),
        Err(_) => true,
    };
    if thin {
        let configured = source.engine.url();
        let candidates = dedupe(
            common_feed_urls(&body.final_url)
                .into_iter()
                .chain(configured_feed_urls(configured, &body.final_url))
                .collect(),
        );
        if let Some(discovered) = probe_feeds(candidates, &body.final_url, source, ctx, false).await
        {
            return Ok(discovered);
        }
        if let Some(listed) = probe_listings(&body.final_url, source, ctx).await {
            return Ok(listed);
        }
    }
    match extracted {
        Ok((meta, items)) => Ok(Fetch::Changed {
            validators,
            meta,
            items,
        }),
        Err(html_err) => Err(html_err).context("discovering a feed or article listing"),
    }
}

/// One entry that is the page itself, or that repeats the page's own title, is the page rather
/// than a listing of what it publishes.
fn is_thin_listing(items: &[RawItem], meta: &crate::sources::SourceMeta, page: &Url) -> bool {
    match items {
        [] => true,
        [only] => {
            let same = |url: &str| url.trim_end_matches('/').to_owned();
            let same_link = same(&only.link) == same(page.as_str());
            same_link
                || meta
                    .title
                    .as_deref()
                    .is_some_and(|title| title.trim() == only.title.trim())
        }
        _ => false,
    }
}

fn changed(feed: Feed, url: &Url, validators: Validators, bytes: &[u8]) -> Fetch {
    let (meta, mut items) = convert(&feed, url);
    supplement_json_images(bytes, url, &mut items);
    Fetch::Changed {
        validators,
        meta,
        items,
    }
}

fn supplement_json_images(bytes: &[u8], base: &Url, items: &mut [RawItem]) {
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return;
    }
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let Some(entries) = document.get("items").and_then(serde_json::Value::as_array) else {
        return;
    };
    let by_id: std::collections::HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| Some((entry.get("id")?.as_str()?, entry)))
        .collect();
    for item in items {
        let Some(entry) = item.id.as_deref().and_then(|id| by_id.get(id)) else {
            continue;
        };
        for name in ["image", "banner_image"] {
            if let Some(url) = entry
                .get(name)
                .and_then(serde_json::Value::as_str)
                .and_then(|value| base.join(value).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"))
            {
                item.preview_candidates.push(crate::preview::Candidate {
                    url: url.to_string(),
                    alt: None,
                });
            }
        }
    }
}

/// Conventional feed endpoints under the configured section only: a site-wide feed found at the
/// root would quietly replace the section the user asked for.
async fn discover_at(url: &Url, source: &Source, ctx: &Context<'_>) -> Option<Fetch> {
    // A listing that reads fine is only worth replacing by a feed that actually carries entries:
    // sites routinely keep an empty stock feed beside the posts they really publish.
    probe_feeds(section_feed_urls(url), url, source, ctx, true).await
}

async fn discover_common(url: &Url, source: &Source, ctx: &Context<'_>) -> Option<Fetch> {
    probe_feeds(common_feed_urls(url), url, source, ctx, false).await
}

async fn probe_feeds(
    candidates: Vec<Url>,
    url: &Url,
    source: &Source,
    ctx: &Context<'_>,
    require_entries: bool,
) -> Option<Fetch> {
    for candidate in candidates {
        if candidate == *url {
            continue;
        }
        let body = match request(&candidate, source, ctx, &Validators::default()).await {
            Ok(Response::Ok(body)) => body,
            Ok(Response::NotModified) => continue,
            Err(err) => {
                log::debug!("{}: common feed {candidate} failed: {err:#}", source.slug);
                continue;
            }
        };
        let feed = match parse(&body.bytes, &body.final_url) {
            Ok(feed) => feed,
            Err(err) => {
                log::debug!(
                    "{}: common feed {candidate} did not parse: {err:#}",
                    source.slug
                );
                continue;
            }
        };
        if require_entries && feed.entries.is_empty() {
            log::debug!("{}: common feed {candidate} is empty", source.slug);
            continue;
        }
        return Some(changed(
            feed,
            &body.final_url,
            Validators {
                etag: body.etag,
                last_modified: body.last_modified,
                body_hash: Some(sha1_hex(&body.bytes)),
                resolved_url: Some(body.final_url.to_string()),
            },
            &body.bytes,
        ));
    }
    None
}

/// The pages a site keeps its writing on when its root keeps none: `qwen.ai` publishes nothing at
/// `/` and everything at `/blog`, with no feed anywhere. A subscription should be the site, so the
/// sections are read as listings once every feed endpoint has already failed — and only for a URL
/// that names no section itself, since one that does has already said where to look.
async fn probe_listings(page: &Url, source: &Source, ctx: &Context<'_>) -> Option<Fetch> {
    if !is_origin_root(page) {
        return None;
    }
    let root = page.join("/").ok()?;
    for section in FEED_SECTIONS {
        let Ok(candidate) = root.join(section) else {
            continue;
        };
        let body = match request(&candidate, source, ctx, &Validators::default()).await {
            Ok(Response::Ok(body)) => body,
            _ => continue,
        };
        let page = String::from_utf8_lossy(&body.bytes);
        let Ok((meta, items)) = crate::sources::html::extract(&page, &body.final_url) else {
            continue;
        };
        if is_thin_listing(&items, &meta, &body.final_url) {
            continue;
        }
        log::debug!("{}: reading the listing at {candidate}", source.slug);
        return Some(Fetch::Changed {
            validators: Validators {
                etag: body.etag,
                last_modified: body.last_modified,
                body_hash: Some(sha1_hex(&body.bytes)),
                resolved_url: Some(body.final_url.to_string()),
            },
            meta,
            items,
        });
    }
    None
}

fn section_feed_urls(page: &Url) -> Vec<Url> {
    let base = as_directory(page);
    let mut urls = Vec::new();
    for name in [
        "rss.xml",
        "feed.xml",
        "atom.xml",
        "feed.atom",
        "index.xml",
        "feed",
        "rss",
    ] {
        if let Ok(url) = base.join(name) {
            urls.push(url);
        }
    }
    dedupe(urls)
}

/// Conventional endpoints that are a directory rather than a file: `feed/rss` (Slack) and
/// `rss/all.rss` (AWS status) answer nothing at any flat path.
const NESTED_FEED_PATHS: [&str; 5] = [
    "feed/rss",
    "feed/atom",
    "feed/index.xml",
    "rss/all.rss",
    "rss/index.xml",
];

/// Sections a site keeps its writing under when the root publishes nothing: `geohot.github.io`
/// answers 404 everywhere except `/blog/feed.xml`.
const FEED_SECTIONS: [&str; 3] = ["blog", "posts", "news"];
const SECTION_FEED_NAMES: [&str; 3] = ["index.xml", "feed.xml", "rss.xml"];

fn common_feed_urls(page: &Url) -> Vec<Url> {
    let mut urls = section_feed_urls(page);
    if let Ok(mut root) = page.join("/") {
        for name in ["feed.xml", "rss.xml", "atom.xml", "feed.atom", "index.xml"] {
            root.set_path(&format!("/{name}"));
            urls.push(root.clone());
        }
        for name in NESTED_FEED_PATHS {
            root.set_path(&format!("/{name}"));
            urls.push(root.clone());
        }
    }
    let base = as_directory(page);
    for name in NESTED_FEED_PATHS {
        if let Ok(url) = base.join(name) {
            urls.push(url);
        }
    }
    // Only a URL that names no section of its own has sections left to guess, and only once
    // every flat and nested candidate above has already failed.
    if is_origin_root(page)
        && let Ok(mut root) = page.join("/")
    {
        for section in FEED_SECTIONS {
            for name in SECTION_FEED_NAMES {
                root.set_path(&format!("/{section}/{name}"));
                urls.push(root.clone());
            }
        }
    }
    dedupe(urls)
}

fn is_origin_root(page: &Url) -> bool {
    page.path().trim_matches('/').is_empty()
}

/// The configured URL's own candidates, for a response that redirected somewhere else.
/// `status.aws.amazon.com` redirects to a status app that advertises nothing, while the feed
/// never moved from the origin the subscription names.
fn configured_feed_urls(configured: Option<&Url>, final_url: &Url) -> Vec<Url> {
    let Some(configured) = configured else {
        return Vec::new();
    };
    if configured.origin() == final_url.origin() {
        return Vec::new();
    }
    common_feed_urls(configured)
}

/// A listing URL names a section, so `…/blog` and `…/blog/` must resolve the same candidates.
/// A final segment carrying an extension is a document and keeps its parent as the base.
fn as_directory(page: &Url) -> Url {
    let last = page
        .path_segments()
        .and_then(Iterator::last)
        .unwrap_or_default();
    if last.is_empty() || last.contains('.') {
        return page.clone();
    }
    let mut directory = page.clone();
    directory.set_path(&format!("{}/", page.path()));
    directory
}

fn dedupe(mut urls: Vec<Url>) -> Vec<Url> {
    let mut seen = std::collections::HashSet::new();
    urls.retain(|url| seen.insert(url.as_str().to_owned()));
    urls
}

/// RSS, Atom or JSON Feed bytes; relative links resolve against the URL the body came from.
pub fn parse(bytes: &[u8], base: &Url) -> Result<Feed> {
    let normalized = prepare_for_feed_rs(bytes);
    let mut feed = feed_rs::parser::Builder::new()
        .base_uri(Some(base.as_str()))
        .build()
        .parse(normalized.as_ref())
        .context("parsing feed")?;
    restore_entry_media(&mut feed, normalized.as_ref(), base);
    Ok(feed)
}

const ITUNES_NAMESPACE: &str = "http://www.itunes.com/dtds/podcast-1.0.dtd";
const MEDIA_RSS_NAMESPACE: &str = "http://search.yahoo.com/mrss/";

/// What an entry's own media elements say, read from the XML rather than from feed-rs.
#[derive(Debug, Default, PartialEq)]
struct EntryMedia {
    duration: Option<u64>,
    /// The first non-empty `media:description`, and whether it declares itself HTML.
    description: Option<(String, bool)>,
    thumbnails: Vec<String>,
    /// Each `<enclosure>`: its resolved URL, media type and byte length.
    enclosures: Vec<(Url, Option<String>, Option<u64>)>,
}

/// feed-rs keeps a media object only when it holds content, a title or a description: an
/// `<itunes:duration>` or episode `<itunes:image>` on its own is dropped, and so is a `media:group`
/// or bare `media:*` that has a description and thumbnails but no `media:content` (YouTube's
/// descriptions, Atom thumbnails). It also keeps an `<enclosure>` only when no `media:content`
/// came first, so a podcast that adds an image or video loses its audio. The same facts are read
/// from the XML and put back wherever the parsed entry lacks them.
fn restore_entry_media(feed: &mut Feed, bytes: &[u8], base: &Url) {
    let found = entry_media(bytes, base);
    // Entries are matched by position, so a disagreement about how many there are leaves feed-rs
    // alone rather than giving one entry another's media.
    if found.is_empty() || found.len() != feed.entries.len() {
        return;
    }
    for (entry, media) in feed.entries.iter_mut().zip(found) {
        for (url, kind, size) in media.enclosures {
            let listed = entry
                .media
                .iter()
                .flat_map(|object| object.content.iter())
                .any(|content| content.url.as_ref() == Some(&url));
            if listed {
                continue;
            }
            let mut object = feed_rs::model::MediaObject::default();
            object.content.push(feed_rs::model::MediaContent {
                url: Some(url),
                content_type: kind.and_then(|kind| kind.parse().ok()),
                height: None,
                width: None,
                duration: None,
                size,
                rating: None,
            });
            entry.media.push(object);
        }
        if let Some(seconds) = media.duration {
            // The duration describes what plays: the object holding the audio (an iTunes
            // duration is a podcast's), else the video, unless that already says how long it is.
            // feed-rs keeps iTunes data in an object of its own, apart from the enclosure.
            let holding = |kind: &str| {
                entry.media.iter().position(|object| {
                    object.content.iter().any(|content| {
                        content
                            .content_type
                            .as_ref()
                            .is_some_and(|content_type| content_type.ty() == kind)
                    })
                })
            };
            let playable = holding("audio").or_else(|| holding("video"));
            let duration = Some(Duration::from_secs(seconds));
            match playable {
                Some(index) => {
                    let object = &mut entry.media[index];
                    if object.duration.is_none()
                        && object
                            .content
                            .iter()
                            .all(|content| content.duration.is_none())
                    {
                        object.duration = duration;
                    }
                }
                None if entry.media.iter().all(|object| object.duration.is_none()) => {
                    media_object(entry, 0).duration = duration;
                }
                None => {}
            }
        }
        if let Some((text, html)) = media.description
            && !entry
                .media
                .iter()
                .any(|object| object.description.is_some())
            && let Ok(content_type) = if html { "text/html" } else { "text/plain" }.parse()
        {
            media_object(entry, 0).description = Some(Text {
                content_type,
                src: None,
                content: text,
            });
        }
        if !media.thumbnails.is_empty()
            && entry
                .media
                .iter()
                .all(|object| object.thumbnails.is_empty())
        {
            media_object(entry, 0).thumbnails = media
                .thumbnails
                .into_iter()
                .map(|uri| feed_rs::model::MediaThumbnail {
                    image: feed_rs::model::Image {
                        uri,
                        title: None,
                        link: None,
                        width: None,
                        height: None,
                        description: None,
                    },
                    time: None,
                })
                .collect();
        }
    }
}

/// The entry's media object at `index`, or a new one when it has none.
fn media_object(entry: &mut Entry, index: usize) -> &mut feed_rs::model::MediaObject {
    if entry.media.is_empty() {
        entry.media.push(feed_rs::model::MediaObject::default());
    }
    let index = index.min(entry.media.len() - 1);
    &mut entry.media[index]
}

/// Each RSS `<item>` or Atom `<entry>`, in document order, with the media elements inside it.
/// URLs resolve as feed-rs resolves them: against the `xml:base` in scope, else the feed's own
/// address. Anything the reader cannot follow yields nothing, which leaves the parsed feed as it is.
fn entry_media(bytes: &[u8], base: &Url) -> Vec<EntryMedia> {
    use quick_xml::{events::Event, name::ResolveResult, reader::NsReader};

    let mentions = |needle: &[u8]| bytes.windows(needle.len()).any(|part| part == needle);
    if !mentions(ITUNES_NAMESPACE.as_bytes()) && !mentions(MEDIA_RSS_NAMESPACE.as_bytes()) {
        return Vec::new();
    }
    let mut reader = NsReader::from_reader(bytes);
    let mut entries = Vec::new();
    let mut depth = 0usize;
    let mut open: Option<usize> = None;
    // The `xml:base` in force, with the depth of the element that declared it.
    let mut bases: Vec<(usize, Url)> = vec![(0, base.clone())];
    loop {
        let Ok((namespace, event)) = reader.read_resolved_event() else {
            return Vec::new();
        };
        let namespace = match namespace {
            ResolveResult::Bound(namespace) => namespace.as_ref().to_string(),
            _ => String::new(),
        };
        match event {
            Event::Start(element) => {
                depth += 1;
                if let Some(declared) = declared_base(&element, &bases) {
                    bases.push((depth, declared));
                }
                let name = element.local_name().as_ref().to_string();
                if open.is_none() {
                    if matches!(name.as_str(), "item" | "entry") {
                        open = Some(depth);
                        entries.push(EntryMedia::default());
                    }
                    continue;
                }
                let Some(media) = entries.last_mut() else {
                    continue;
                };
                let scope = &bases[bases.len() - 1].1;
                match (namespace.as_str(), name.as_str()) {
                    (ITUNES_NAMESPACE, "duration") | (MEDIA_RSS_NAMESPACE, "description") => {
                        let html = element
                            .try_get_attribute("type")
                            .ok()
                            .flatten()
                            .is_some_and(|kind| kind.value.as_ref() == "html");
                        // Reading the text consumes the element's end: leave it as its end would.
                        let Some((_, text, nested)) = element_text(&mut reader) else {
                            return Vec::new();
                        };
                        let text = if nested { String::new() } else { text };
                        depth -= 1;
                        bases.retain(|(declared, _)| *declared <= depth);
                        if name == "duration" {
                            media.duration = media
                                .duration
                                .or_else(|| crate::media_duration::parse(&text))
                                .filter(|seconds| *seconds > 0);
                        } else if media.description.is_none() && !text.trim().is_empty() {
                            media.description = Some((text.trim().to_string(), html));
                        }
                    }
                    (MEDIA_RSS_NAMESPACE, "thumbnail") => thumbnail(&element, "url", scope, media),
                    (ITUNES_NAMESPACE, "image") => thumbnail(&element, "href", scope, media),
                    ("", "enclosure") => enclosure(&element, scope, media),
                    _ => {}
                }
            }
            Event::Empty(element) => {
                let Some(media) = entries.last_mut().filter(|_| open.is_some()) else {
                    continue;
                };
                let scope = declared_base(&element, &bases)
                    .unwrap_or_else(|| bases[bases.len() - 1].1.clone());
                match (namespace.as_str(), element.local_name().as_ref()) {
                    (MEDIA_RSS_NAMESPACE, "thumbnail") => thumbnail(&element, "url", &scope, media),
                    (ITUNES_NAMESPACE, "image") => thumbnail(&element, "href", &scope, media),
                    ("", "enclosure") => enclosure(&element, &scope, media),
                    _ => {}
                }
            }
            Event::End(_) => {
                if open == Some(depth) {
                    open = None;
                }
                depth = depth.saturating_sub(1);
                bases.retain(|(declared, _)| *declared <= depth);
            }
            Event::Eof => return entries,
            _ => {}
        }
    }
}

/// The base an element's own `xml:base` declares, resolved against the one in force around it.
fn declared_base(
    element: &quick_xml::events::BytesStart<'_>,
    bases: &[(usize, Url)],
) -> Option<Url> {
    let declared = element.try_get_attribute("xml:base").ok().flatten()?;
    let declared = declared
        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
        .ok()?;
    let around = &bases.last()?.1;
    Url::parse(declared.trim())
        .or_else(|_| around.join(declared.trim()))
        .ok()
}

fn attribute(element: &quick_xml::events::BytesStart<'_>, name: &str) -> Option<String> {
    element
        .try_get_attribute(name)
        .ok()
        .flatten()
        .and_then(|value| {
            value
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
        })
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// An RSS `<enclosure url type length>`, its URL resolved against `base`.
fn enclosure(element: &quick_xml::events::BytesStart<'_>, base: &Url, media: &mut EntryMedia) {
    let Some(url) = attribute(element, "url") else {
        return;
    };
    let Ok(url) = Url::parse(&url).or_else(|_| base.join(&url)) else {
        return;
    };
    let size = attribute(element, "length").and_then(|length| length.parse().ok());
    media
        .enclosures
        .push((url, attribute(element, "type"), size));
}

/// A `media:thumbnail url` or an episode's `itunes:image href`, resolved against `base`.
fn thumbnail(
    element: &quick_xml::events::BytesStart<'_>,
    name: &str,
    base: &Url,
    media: &mut EntryMedia,
) {
    if let Some(url) = attribute(element, name) {
        let resolved = Url::parse(&url)
            .or_else(|_| base.join(&url))
            .map_or(url, |url| url.to_string());
        media.thumbnails.push(resolved);
    }
}

/// The bytes feed-rs is given, with what it would misread or refuse put right first: everything
/// else about the feed is still feed-rs's reading of it.
fn prepare_for_feed_rs(bytes: &[u8]) -> Cow<'_, [u8]> {
    use quick_xml::{events::Event, name::ResolveResult, reader::NsReader};

    let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|part| part == needle);
    if !contains(b"duration") && !contains(MEDIA_RSS_NAMESPACE.as_bytes()) {
        return Cow::Borrowed(bytes);
    }
    let mut reader = NsReader::from_reader(bytes);
    let mut replacements = Vec::new();
    loop {
        let before = reader.buffer_position() as usize;
        let Ok((namespace, event)) = reader.read_resolved_event() else {
            return Cow::Borrowed(bytes);
        };
        let bound = |uri: &str| matches!(namespace, ResolveResult::Bound(namespace) if namespace.as_ref() == uri);
        let media_text = |name: &str| matches!(name, "title" | "description");
        match event {
            Event::Start(element)
                if element.local_name().as_ref() == "duration" && bound(ITUNES_NAMESPACE) =>
            {
                let start = reader.buffer_position() as usize;
                let Some((end, text, nested)) = element_text(&mut reader) else {
                    return Cow::Borrowed(bytes);
                };
                // feed-rs treats MM:SS as seconds and accepts numeric substrings in invalid values.
                let value = (!nested)
                    .then(|| crate::media_duration::parse(&text))
                    .flatten()
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_default();
                if &bytes[start..end] != value.as_bytes() {
                    replacements.push((start..end, value));
                }
            }
            // feed-rs rejects the whole feed over a `media:title` or `media:description` without
            // text, which YouTube writes for every video published without a description. Saying
            // nothing is the same as not being there.
            Event::Start(element)
                if media_text(element.local_name().as_ref()) && bound(MEDIA_RSS_NAMESPACE) =>
            {
                let Some((_, text, nested)) = element_text(&mut reader) else {
                    return Cow::Borrowed(bytes);
                };
                if !nested && text.trim().is_empty() {
                    replacements.push((before..reader.buffer_position() as usize, String::new()));
                }
            }
            Event::Empty(element)
                if media_text(element.local_name().as_ref()) && bound(MEDIA_RSS_NAMESPACE) =>
            {
                replacements.push((before..reader.buffer_position() as usize, String::new()));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if replacements.is_empty() {
        return Cow::Borrowed(bytes);
    }
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut copied = 0;
    for (range, value) in replacements {
        normalized.extend_from_slice(&bytes[copied..range.start]);
        normalized.extend_from_slice(value.as_bytes());
        copied = range.end;
    }
    normalized.extend_from_slice(&bytes[copied..]);
    Cow::Owned(normalized)
}

/// An element's own text, read up to its end: where that end tag starts, the text, and whether
/// the element held other elements too.
fn element_text(reader: &mut quick_xml::reader::NsReader<&[u8]>) -> Option<(usize, String, bool)> {
    use quick_xml::events::Event;
    let mut text = String::new();
    let mut depth = 1;
    let mut nested = false;
    loop {
        let position = reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            Event::Text(value) if depth == 1 => text.push_str(value.as_ref()),
            Event::CData(value) if depth == 1 => text.push_str(value.as_ref()),
            Event::GeneralRef(value) if depth == 1 => {
                let escaped = format!("&{};", value.as_ref());
                text.push_str(&quick_xml::escape::unescape(&escaped).ok()?);
            }
            Event::Start(_) => {
                depth += 1;
                nested = true;
            }
            Event::Empty(_) => nested = true,
            Event::End(_) => {
                depth -= 1;
                if depth == 0 {
                    return Some((position, text, nested));
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// Pure mapping from a parsed feed to raw items; entries without a usable link are dropped.
pub fn convert(feed: &Feed, feed_url: &Url) -> (SourceMeta, Vec<RawItem>) {
    let meta = SourceMeta {
        title: feed.title.as_ref().map(text_of).filter(|t| !t.is_empty()),
        site_url: pick_link(&feed.links)
            .map(|link| link.href.clone())
            .filter(|href| href != feed_url.as_str()),
        // RSS `<language>`, the Atom `xml:lang` of `<feed>`, or JSON Feed `language`; entries
        // may carry their own `xml:lang`, which a per-item value could use later.
        language: feed.language.as_deref().and_then(super::normalize_language),
        extracted: false,
    };
    let items = feed
        .entries
        .iter()
        .filter_map(|entry| convert_entry(entry, feed_url))
        .collect();
    (meta, items)
}

fn convert_entry(entry: &Entry, feed_url: &Url) -> Option<RawItem> {
    // The whole enclosure is kept: its media type and byte size are republished with the item.
    let audio_content = entry
        .media
        .iter()
        .flat_map(|media| media.content.iter())
        .filter(|content| {
            content
                .content_type
                .as_ref()
                .is_some_and(|kind| kind.ty() == "audio")
        })
        .find(|content| {
            content
                .url
                .as_ref()
                .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
        });
    let audio = audio_content.and_then(|content| content.url.as_ref());
    let link = pick_link(&entry.links)
        .map(|link| link.href.clone())
        .or_else(|| {
            Url::parse(&entry.id)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .map(|url| url.to_string())
        })
        .or_else(|| audio.map(Url::to_string))?;
    let link = feed_url
        .join(&link)
        .map(|url| url.to_string())
        .unwrap_or(link);
    if Url::parse(&link).is_ok_and(|url| super::youtube::is_short_url(&url)) {
        return None;
    }
    let title = entry
        .title
        .as_ref()
        .map(text_of)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| untitled(&link));

    let video_description = Url::parse(&link)
        .is_ok_and(|url| super::youtube::is_video_url(&url))
        .then(|| {
            entry
                .media
                .iter()
                .filter_map(|media| media.description.as_ref())
                .find(|description| !description.content.trim().is_empty())
        })
        .flatten();
    let content_html = entry
        .content
        .as_ref()
        .and_then(|content| content.body.as_deref())
        .map(|body| {
            let is_html = entry.content.as_ref().is_some_and(|c| {
                c.content_type.subty() == "html" || c.content_type.subty() == "xhtml"
            });
            if is_html {
                body.to_string()
            } else {
                text_to_html(body)
            }
        })
        .or_else(|| {
            entry
                .summary
                .as_ref()
                .filter(|summary| is_html(summary))
                .map(|summary| summary.content.clone())
        })
        .filter(|html| !html.trim().is_empty())
        .or_else(|| {
            video_description.map(|description| {
                if is_html(description) {
                    description.content.clone()
                } else {
                    text_to_html(&description.content)
                }
            })
        });

    let summary = entry
        .summary
        .as_ref()
        .map(text_of)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            video_description.map(|description| {
                if is_html(description) {
                    text_of(description)
                } else {
                    description.content.clone()
                }
            })
        });

    let (content_html, summary, lobsters_comments) = match content_html
        .as_deref()
        .and_then(crate::content::lobsters_comments_only_html)
    {
        Some(comments_url) => {
            let summary = summary.filter(|text| !text.trim().eq_ignore_ascii_case("comments"));
            (None, summary, Some(comments_url))
        }
        None => (content_html, summary, None),
    };

    let mut extra = std::collections::BTreeMap::new();
    if let Some(url) = lobsters_comments {
        extra.insert("comments_url".to_string(), url.into());
    }
    if let Some(url) = audio {
        extra.insert("audio_url".to_string(), url.to_string().into());
    }
    if let Some(content) = audio_content {
        if let Some(kind) = &content.content_type {
            extra.insert("audio_type".to_string(), kind.essence().to_string().into());
        }
        if let Some(size) = content.size.filter(|size| *size > 0) {
            extra.insert("audio_length".to_string(), size.into());
        }
    }
    let duration = entry
        .media
        .iter()
        .find_map(|media| {
            media
                .content
                .iter()
                .find(|content| {
                    content
                        .url
                        .as_ref()
                        .is_some_and(|url| Some(url) == audio || url.as_str() == link)
                })
                .and_then(|content| content.duration.or(media.duration))
        })
        .or_else(|| {
            // A single media object may carry iTunes duration independently of its enclosure.
            (entry.media.len() == 1)
                .then(|| &entry.media[0])
                .and_then(|media| {
                    media.duration.or_else(|| {
                        media
                            .content
                            .iter()
                            .filter(|content| {
                                content.content_type.as_ref().is_some_and(|kind| {
                                    matches!(kind.ty().as_str(), "audio" | "video")
                                })
                            })
                            .find_map(|content| content.duration)
                    })
                })
        });
    if let Some(seconds) = duration
        .map(|duration| duration.as_secs())
        .filter(|seconds| *seconds > 0)
    {
        extra.insert("duration_seconds".into(), seconds.into());
    }
    if let Some(thumbnail) = entry
        .media
        .iter()
        .flat_map(|media| media.thumbnails.iter())
        .map(|thumbnail| thumbnail.image.uri.clone())
        .next()
    {
        extra.insert("thumbnail".to_string(), thumbnail.into());
    }

    Some(RawItem {
        id: Some(entry.id.clone()).filter(|id| !id.trim().is_empty()),
        title,
        link,
        published: entry.published.or(entry.updated),
        updated: entry.updated,
        first_seen: None,
        authors: entry.authors.iter().filter_map(person_name).collect(),
        labels: entry
            .categories
            .iter()
            .map(|category| {
                category
                    .label
                    .clone()
                    .unwrap_or_else(|| category.term.clone())
            })
            .map(|tag| tag.trim().to_string())
            .filter(|tag| !tag.is_empty())
            .collect(),
        summary,
        content_html,
        extra,
        preview_candidates: entry
            .media
            .iter()
            .flat_map(|media| {
                media
                    .thumbnails
                    .iter()
                    .map(|thumbnail| crate::preview::Candidate {
                        url: feed_url
                            .join(&thumbnail.image.uri)
                            .map(|url| url.to_string())
                            .unwrap_or_else(|_| thumbnail.image.uri.clone()),
                        alt: thumbnail.image.title.clone(),
                    })
                    .chain(
                        media
                            .content
                            .iter()
                            .filter(|content| {
                                content
                                    .content_type
                                    .as_ref()
                                    .is_some_and(|kind| kind.ty() == "image")
                            })
                            .filter_map(|content| content.url.as_ref())
                            .map(|url| crate::preview::Candidate {
                                url: url.to_string(),
                                alt: None,
                            }),
                    )
            })
            .collect(),
        preview: None,
        remote_preview: None,
        images: Vec::new(),
        document: None,
    })
}

/// The `alternate` HTML link when there is one, else the first link.
fn pick_link(links: &[Link]) -> Option<&Link> {
    links
        .iter()
        .find(|link| {
            link.rel.as_deref().is_none_or(|rel| rel == "alternate")
                && link
                    .media_type
                    .as_deref()
                    .is_none_or(|media_type| media_type.starts_with("text/html"))
        })
        .or_else(|| links.first())
}

fn is_html(text: &Text) -> bool {
    matches!(text.content_type.subty().as_str(), "html" | "xhtml")
}

/// Feeds routinely declare HTML titles and summaries as plain text; stripping is harmless on
/// real plain text, so it is done regardless of the declared type.
fn text_of(text: &Text) -> String {
    content::html_to_text(&text.content)
}

fn text_to_html(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    escaped
        .split("\n\n")
        .map(|para| format!("<p>{}</p>", para.trim().replace('\n', "<br>")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// RSS writes an author as `mail@host (Real Name)`. feed-rs splits it into an email and a name
/// that keeps the parentheses; a person with no name at all may still carry one in its email.
fn person_name(person: &feed_rs::model::Person) -> Option<String> {
    let name = person.name.as_deref().unwrap_or_default().trim();
    let name = name
        .strip_prefix('(')
        .and_then(|name| name.strip_suffix(')'))
        .map_or(name, str::trim);
    if !name.is_empty() && name != "author" {
        return Some(name.to_string());
    }
    let email = person.email.as_deref()?.trim();
    let name = email
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(email);
    (!name.is_empty()).then(|| name.to_string())
}

pub(super) fn untitled(link: &str) -> String {
    Url::parse(link)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_string()))
        .unwrap_or_else(|| "Untitled".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
  <title>Example &amp; Co</title>
  <link>https://example.com/</link>
  <item>
    <title>First &lt;b&gt;post&lt;/b&gt;</title>
    <link>https://example.com/first</link>
    <guid>first-guid</guid>
    <pubDate>Tue, 01 Sep 2026 10:00:00 GMT</pubDate>
    <author>a@example.com (Alice)</author>
    <category>rust</category>
    <description><![CDATA[<p>Hello <em>world</em></p>]]></description>
  </item>
  <item>
    <title></title>
    <link>/relative</link>
    <description>plain text only</description>
  </item>
  <item>
    <title>No link at all</title>
    <description>dropped</description>
  </item>
</channel></rss>"#;

    const ATOM: &str = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:media="http://search.yahoo.com/mrss/">
  <title>Atom</title>
  <link rel="self" href="https://example.com/feed.xml"/>
  <link rel="alternate" type="text/html" href="https://example.com/"/>
  <entry>
    <id>tag:example.com,2026:1</id>
    <title type="html">&lt;i&gt;Fancy&lt;/i&gt; title</title>
    <link rel="enclosure" href="https://example.com/a.mp3"/>
    <link rel="alternate" href="https://example.com/a"/>
    <updated>2026-09-02T10:00:00Z</updated>
    <content type="text">line one
line two</content>
    <media:thumbnail url="https://example.com/a.jpg"/>
  </entry>
</feed>"#;

    fn parse(text: &str, url: &str) -> (SourceMeta, Vec<RawItem>) {
        let url = Url::parse(url).unwrap();
        let feed = super::parse(text.as_bytes(), &url).unwrap();
        convert(&feed, &url)
    }

    #[test]
    fn youtube_uses_media_description_and_drops_shorts() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom" xmlns:media="http://search.yahoo.com/mrss/">
          <title>Videos</title>
          <entry>
            <id>yt:video:long</id><title>Full video</title>
            <link href="https://www.youtube.com/watch?v=long"/>
            <media:group><media:description type="plain">A &lt; B &amp; C

Second paragraph.</media:description></media:group>
          </entry>
          <entry>
            <id>yt:video:short</id><title>Short video</title>
            <link href="https://www.youtube.com/shorts/short"/>
          </entry>
        </feed>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Full video");
        assert_eq!(
            items[0].content_html.as_deref(),
            Some("<p>A &lt; B &amp; C</p>\n<p>Second paragraph.</p>")
        );
        assert_eq!(
            items[0].summary.as_deref(),
            Some("A < B & C\n\nSecond paragraph.")
        );
    }

    #[test]
    fn a_video_published_without_a_description_does_not_fail_its_channel() {
        // YouTube's shape: an empty `media:description`, next to a thumbnail and a rating.
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom" xmlns:media="http://search.yahoo.com/mrss/">
          <title>Videos</title>
          <entry>
            <id>yt:video:quiet</id><title>No description</title>
            <link href="https://www.youtube.com/watch?v=quiet"/>
            <media:group>
              <media:title>No description</media:title>
              <media:thumbnail url="https://i1.ytimg.com/vi/quiet/hqdefault.jpg" width="480" height="360"/>
              <media:description></media:description>
              <media:community><media:starRating count="0" average="0.00" min="1" max="5"/></media:community>
            </media:group>
          </entry>
          <entry>
            <id>yt:video:blank</id><title>Blank title</title>
            <link href="https://www.youtube.com/watch?v=blank"/>
            <media:group><media:title> </media:title><media:description/></media:group>
          </entry>
          <entry>
            <id>yt:video:said</id><title>Described</title>
            <link href="https://www.youtube.com/watch?v=said"/>
            <media:group><media:description>What it is about</media:description></media:group>
          </entry>
        </feed>"#;
        let (_, items) = parse(
            xml,
            "https://www.youtube.com/feeds/videos.xml?channel_id=UC1",
        );
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "No description");
        assert_eq!(
            items[0].extra["thumbnail"].as_str(),
            Some("https://i1.ytimg.com/vi/quiet/hqdefault.jpg"),
            "{:?}",
            items[0].extra
        );
        assert_eq!(items[2].summary.as_deref(), Some("What it is about"));

        // Only the empty elements go: an element with text, or with markup, is left to feed-rs.
        let kept = br#"<rss xmlns:media="http://search.yahoo.com/mrss/" xmlns:other="https://example.com/x"><media:description>Said</media:description><other:description></other:description><description></description></rss>"#;
        assert!(matches!(prepare_for_feed_rs(kept), Cow::Borrowed(_)));
    }

    #[test]
    fn source_language_comes_from_the_feed_and_is_canonicalised() {
        let rss = |language: &str| {
            format!(
                r#"<rss version="2.0"><channel><title>T</title><link>https://example.com/</link>
                <language>{language}</language>
                <item><title>A</title><link>https://example.com/a</link></item></channel></rss>"#
            )
        };
        let (meta, _) = parse(&rss("fr"), "https://example.com/feed.xml");
        assert_eq!(meta.language.as_deref(), Some("fr"));
        // feed-rs lowercases RSS languages; the region casing is restored.
        let (meta, _) = parse(&rss("EN-gb"), "https://example.com/feed.xml");
        assert_eq!(meta.language.as_deref(), Some("en-GB"));
        let (meta, _) = parse(&rss("English (US)"), "https://example.com/feed.xml");
        assert_eq!(meta.language, None);

        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="zh-hant-tw">
            <title>T</title><entry xml:lang="en"><id>a</id><title>A</title>
            <link href="https://example.com/a"/></entry></feed>"#;
        let (meta, _) = parse(atom, "https://example.com/feed.xml");
        assert_eq!(meta.language.as_deref(), Some("zh-Hant-TW"));

        let json = r#"{"version":"https://jsonfeed.org/version/1.1","title":"T","language":"de-DE",
            "items":[{"id":"a","url":"https://example.com/a","title":"A"}]}"#;
        let (meta, _) = parse(json, "https://example.com/feed.json");
        assert_eq!(meta.language.as_deref(), Some("de-DE"));

        let (meta, _) = parse(RSS, "https://example.com/feed.xml");
        assert_eq!(meta.language, None, "no declaration stays unknown");
    }

    #[test]
    fn converts_rss() {
        let (meta, items) = parse(RSS, "https://example.com/feed.xml");
        assert_eq!(meta.title.as_deref(), Some("Example & Co"));
        assert_eq!(meta.site_url.as_deref(), Some("https://example.com/"));
        assert_eq!(items.len(), 2, "entries without a link are dropped");

        let first = &items[0];
        assert_eq!(first.title, "First post");
        assert_eq!(first.link, "https://example.com/first");
        assert_eq!(first.id.as_deref(), Some("first-guid"));
        assert_eq!(
            first.published.unwrap().to_rfc3339(),
            "2026-09-01T10:00:00+00:00"
        );
        assert_eq!(first.authors, vec!["Alice"]);
        assert_eq!(first.labels, vec!["rust"]);
        assert_eq!(first.summary.as_deref(), Some("Hello world"));
        assert_eq!(
            first.content_html.as_deref(),
            Some("<p>Hello <em>world</em></p>")
        );

        let second = &items[1];
        assert_eq!(second.link, "https://example.com/relative");
        assert_eq!(second.title, "example.com");
        assert_eq!(second.summary.as_deref(), Some("plain text only"));
    }

    #[test]
    fn converts_atom() {
        let (meta, items) = parse(ATOM, "https://example.com/feed.xml");
        assert_eq!(meta.site_url.as_deref(), Some("https://example.com/"));
        let item = &items[0];
        assert_eq!(item.title, "Fancy title");
        assert_eq!(
            item.link, "https://example.com/a",
            "alternate wins over enclosure"
        );
        assert_eq!(
            item.published, item.updated,
            "published falls back to updated"
        );
        assert_eq!(
            item.content_html.as_deref(),
            Some("<p>line one<br>line two</p>")
        );
        assert_eq!(
            item.extra["thumbnail"],
            serde_yaml_ng::Value::from("https://example.com/a.jpg")
        );
    }

    #[test]
    fn podcast_without_an_episode_page_keeps_its_audio_link() {
        let xml = r#"<rss version="2.0"><channel><title>Podcast</title><link>https://example.com</link><description>Show</description><item><guid isPermaLink="false">episode-id</guid><title>Episode</title><description>Notes</description><enclosure url="https://example.com/episode.mp3" type="audio/mpeg" length="100"/></item></channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].link, "https://example.com/episode.mp3");
        assert_eq!(
            items[0].extra["audio_url"].as_str(),
            Some("https://example.com/episode.mp3")
        );
        assert_eq!(items[0].extra["audio_type"].as_str(), Some("audio/mpeg"));
        assert_eq!(items[0].extra["audio_length"].as_u64(), Some(100));
    }

    #[test]
    fn enclosure_metadata_is_optional_and_never_invented() {
        let xml = r#"<rss version="2.0"><channel><title>Podcast</title><link>https://example.com</link><description>Show</description><item><guid isPermaLink="false">episode-id</guid><title>Episode</title><link>https://example.com/episodes/1</link><enclosure url="https://example.com/episode.m4a" type="audio/mp4; codecs=aac" length="0"/></item></channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].extra["audio_url"].as_str(),
            Some("https://example.com/episode.m4a")
        );
        assert_eq!(
            items[0].extra["audio_type"].as_str(),
            Some("audio/mp4"),
            "parameters are not part of the media type"
        );
        assert!(
            !items[0].extra.contains_key("audio_length"),
            "a zero length is unknown, not zero bytes"
        );
        let xml = r#"<rss version="2.0"><channel><title>Blog</title><link>https://example.com</link><description>Posts</description><item><guid>post</guid><title>Post</title><link>https://example.com/post</link></item></channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert!(!items[0].extra.contains_key("audio_url"));
        assert!(!items[0].extra.contains_key("audio_type"));
        assert!(!items[0].extra.contains_key("audio_length"));
    }

    #[test]
    fn duration_normalization_respects_namespaces_and_preserves_article_markup() {
        let xml = br#"<rss version="2.0" xmlns:pod="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:other="https://example.com/extensions"><channel><title>Podcast</title><item><guid>one</guid><title>Episode</title><link>https://example.com/episode</link><enclosure url="https://example.com/audio.mp3" type="audio/mpeg" length="987654"/><pod:duration>27&#58;51</pod:duration><other:duration>15:20</other:duration><description><![CDATA[<p>The example is <pod:duration>12:00</pod:duration>.</p>]]></description></item></channel></rss>"#;
        let expected = String::from_utf8(xml.to_vec())
            .unwrap()
            .replace("27&#58;51", "1671");
        assert_eq!(prepare_for_feed_rs(xml).as_ref(), expected.as_bytes());
        assert!(
            matches!(prepare_for_feed_rs(expected.as_bytes()), Cow::Borrowed(_)),
            "canonical feed durations do not copy the response again"
        );
        let base = Url::parse("https://example.com/feed").unwrap();
        let feed = super::parse(xml, &base).unwrap();
        let raw = convert_entry(&feed.entries[0], &base).unwrap();
        assert_eq!(raw.extra["duration_seconds"].as_u64(), Some(1671));
        assert!(
            raw.content_html
                .unwrap()
                .contains("<pod:duration>12:00</pod:duration>")
        );
    }

    #[test]
    fn media_the_parser_drops_is_restored_to_its_own_entry_without_overriding_it() {
        let xml = r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:media="http://search.yahoo.com/mrss/"><channel><title>Mixed</title>
          <item><guid>a</guid><title>A</title><link>https://example.com/a</link><media:content url="https://example.com/a.mp4" type="video/mp4" duration="30"/><itunes:duration>99</itunes:duration></item>
          <item><guid>b</guid><title>B</title><link>https://example.com/b</link><enclosure url="https://example.com/b.mp3" type="audio/mpeg" length="1"/><itunes:duration>1:01</itunes:duration><media:thumbnail url="https://example.com/b.jpg"/></item>
          <item><guid>c</guid><title>C</title><link>https://example.com/c</link><media:group><media:description type="html">&lt;p&gt;Notes&lt;/p&gt;</media:description></media:group></item>
        </channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        let field = |item: &RawItem, key: &str| item.extra.get(key).cloned();
        // The parser's own duration stands; one it dropped comes back to the entry it was in.
        assert_eq!(
            items
                .iter()
                .map(|item| field(item, "duration_seconds").and_then(|value| value.as_u64()))
                .collect::<Vec<_>>(),
            [Some(30), Some(61), None]
        );
        assert_eq!(
            items
                .iter()
                .map(|item| field(item, "thumbnail")
                    .and_then(|value| value.as_str().map(str::to_string)))
                .collect::<Vec<_>>(),
            [None, Some("https://example.com/b.jpg".to_string()), None]
        );
        assert_eq!(
            items[2].content_html, None,
            "a media description is not article content"
        );
        let base = Url::parse("https://example.com/feed.xml").unwrap();
        let found = entry_media(xml.as_bytes(), &base);
        assert_eq!(
            found[2].description,
            Some(("<p>Notes</p>".to_string(), true))
        );
        // A document the reader cannot follow restores nothing rather than guessing.
        assert!(
            entry_media(
                b"<rss xmlns:media=\"http://search.yahoo.com/mrss/\"><item><title>x</item>",
                &base
            )
            .is_empty()
        );
    }

    #[test]
    fn restored_media_urls_resolve_against_the_xml_base_in_scope() {
        let xml = r#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"><channel xml:base="https://cdn.example.net/show/"><title>Show</title>
          <item xml:base="episodes/"><guid>a</guid><title>A</title><link>https://example.com/a</link><media:content url="https://example.com/a.mp4" type="video/mp4"/><enclosure url="a.mp3" type="audio/mpeg" length="1"/><itunes:image href="a.jpg"/></item>
          <item><guid>b</guid><title>B</title><link>https://example.com/b</link><media:content url="https://example.com/b.mp4" type="video/mp4"/><enclosure xml:base="/other/" url="b.mp3" type="audio/mpeg" length="1"/></item>
        </channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert_eq!(
            items[0].extra["audio_url"].as_str(),
            Some("https://cdn.example.net/show/episodes/a.mp3")
        );
        assert_eq!(
            items[1].extra["audio_url"].as_str(),
            Some("https://cdn.example.net/other/b.mp3"),
            "an element's own xml:base applies to it, and the item's scope ends with the item"
        );
        let found = entry_media(
            xml.as_bytes(),
            &Url::parse("https://example.com/feed.xml").unwrap(),
        );
        assert_eq!(
            found[0].thumbnails,
            ["https://cdn.example.net/show/episodes/a.jpg"]
        );
    }

    #[test]
    fn a_podcast_duration_goes_to_the_audio_even_behind_a_video() {
        let xml = r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:media="http://search.yahoo.com/mrss/"><channel><title>Show</title>
          <item><guid>a</guid><title>A</title><link>https://example.com/a</link><media:content url="https://example.com/a.mp4" type="video/mp4"/><enclosure url="https://example.com/a.mp3" type="audio/mpeg" length="1"/><itunes:duration>1:01</itunes:duration></item>
        </channel></rss>"#;
        let (_, items) = parse(xml, "https://example.com/feed.xml");
        assert_eq!(
            items[0].extra["audio_url"].as_str(),
            Some("https://example.com/a.mp3")
        );
        assert_eq!(items[0].extra["duration_seconds"].as_u64(), Some(61));
    }

    #[test]
    fn media_duration_preserves_publisher_seconds_instead_of_enclosure_byte_lengths() {
        let base = Url::parse("https://example.com/feed").unwrap();
        for (element, expected) in [
            ("<itunes:duration>1:00:01</itunes:duration>", Some(3601)),
            ("<itunes:duration>61</itunes:duration>", Some(61)),
            ("<itunes:duration>27:51</itunes:duration>", Some(1671)),
            (
                "<itunes:duration><![CDATA[18:26]]></itunes:duration>",
                Some(1106),
            ),
            ("<itunes:duration>0</itunes:duration>", None),
            ("<itunes:duration>unknown</itunes:duration>", None),
            ("<itunes:duration>27 minutes</itunes:duration>", None),
            ("<itunes:duration>2:99</itunes:duration>", None),
            (
                "<itunes:duration>184467440737095516150</itunes:duration>",
                None,
            ),
            ("", None),
        ] {
            let xml = format!(
                r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"><channel><title>Podcast</title><item><guid>one</guid><title>Episode</title><link>https://example.com/episode</link><enclosure url="https://example.com/audio.mp3" type="audio/mpeg" length="12345"/>{element}</item></channel></rss>"#
            );
            let feed = super::parse(xml.as_bytes(), &base).unwrap();
            let raw = convert_entry(&feed.entries[0], &base).unwrap();
            assert_eq!(
                raw.extra
                    .get("duration_seconds")
                    .and_then(serde_yaml_ng::Value::as_u64),
                expected,
                "{element}"
            );
        }
        let xml = br#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"><channel><title>Videos</title><item><guid>movie</guid><title>Movie</title><link>https://example.com/movie.mp4</link><media:content url="https://example.com/movie.mp4" type="video/mp4" duration="125"/></item></channel></rss>"#;
        let feed = super::parse(xml, &base).unwrap();
        assert_eq!(
            convert_entry(&feed.entries[0], &base).unwrap().extra["duration_seconds"].as_u64(),
            Some(125)
        );
    }

    #[tokio::test]
    async fn embedded_podcast_feed_is_remembered_and_conditionally_fetched() {
        let server = MockServer::start_async().await;
        let endpoint = server.url("/opaque-feed-id");
        let page = server.mock_async(|when, then| {
            when.method(GET).path("/show");
            then.status(200).body(format!(r#"<script type="application/json">{{"podcast":{{"rssFeedUrl":"{endpoint}"}}}}</script>"#));
        }).await;
        let rss = server
            .mock_async(|when, then| {
                when.method(GET).path("/opaque-feed-id");
                then.status(200).header("etag", "podcast-v1").body(RSS);
            })
            .await;
        let configured = Url::parse(&server.url("/show")).unwrap();
        let source = source(configured.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut state = crate::store::SourceState::default();
        let result = fetch(
            &configured,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await
        .unwrap();
        let Fetch::Changed {
            validators, items, ..
        } = result
        else {
            panic!("expected podcast episodes");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(validators.resolved_url.as_deref(), Some(endpoint.as_str()));
        validators.apply(&mut state);
        state.identity = source.identity.clone();
        rss.delete_async().await;
        let cached = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/opaque-feed-id")
                    .header("if-none-match", "podcast-v1");
                then.status(304);
            })
            .await;
        let result = fetch(
            &configured,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(result, Fetch::Unchanged { .. }));
        page.assert_calls_async(1).await;
        cached.assert_calls_async(1).await;
    }

    #[test]
    fn escapes_plain_text_content() {
        assert_eq!(
            text_to_html("a < b\n\nc & d"),
            "<p>a &lt; b</p>\n<p>c &amp; d</p>"
        );
    }

    fn source(url: Url) -> Source {
        let public_url = url.to_string();
        Source {
            slug: "site".into(),
            name: None,
            category: None,
            labels: vec![],
            identity: "site-v1".into(),
            public_url: Some(public_url),
            persist_endpoint: true,
            headers: vec![],
            html: true,
            previews: crate::config::PreviewPolicy::Disabled,
            images: crate::config::ImagePolicy::Original,
            documents: crate::config::DocumentPolicy::Original,
            limits: crate::config::Limits::default(),
            content: crate::config::ContentMode::Light,
            discussions: Vec::new(),
            engine: crate::config::Engine::Feed { url },
        }
    }

    #[tokio::test]
    async fn local_feed_documents_share_parsing_and_body_hash_validation() {
        let directory = tempfile::tempdir().unwrap();
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let json = r#"{"version":"https://jsonfeed.org/version/1.1","title":"JSON","home_page_url":"https://example.com/","feed_url":"https://example.com/feed.json","items":[{"id":"post","url":"https://example.com/post","content_text":"Body","image":"/image.jpg"}]}"#;
        for (name, body, expected_count) in [
            ("rss.xml", RSS, 2),
            ("atom.xml", ATOM, 1),
            ("feed.json", json, 1),
        ] {
            let path = directory.path().join(name);
            std::fs::write(&path, body).unwrap();
            let url = Url::from_file_path(&path).unwrap();
            let source = source(url.clone());
            let mut state = crate::store::SourceState::default();
            let first = fetch(
                &url,
                &source,
                &Context {
                    client: &client,
                    state: &state,
                    cache_dir: directory.path(),
                },
            )
            .await
            .unwrap();
            let Fetch::Changed {
                validators,
                items,
                meta,
            } = first
            else {
                panic!("expected local feed items")
            };
            assert_eq!(items.len(), expected_count);
            assert_eq!(meta.site_url.as_deref(), Some("https://example.com/"));
            assert!(
                items
                    .iter()
                    .all(|item| item.link.starts_with("https://example.com/"))
            );
            assert_eq!(validators.body_hash, Some(sha1_hex(body.as_bytes())));
            assert_eq!(validators.resolved_url.as_deref(), Some(url.as_str()));
            if name == "feed.json" {
                assert_eq!(
                    items[0].preview_candidates[0].url,
                    "https://example.com/image.jpg"
                );
            }
            validators.apply(&mut state);
            state.identity = source.identity.clone();
            let second = fetch(
                &url,
                &source,
                &Context {
                    client: &client,
                    state: &state,
                    cache_dir: directory.path(),
                },
            )
            .await
            .unwrap();
            assert!(matches!(second, Fetch::Unchanged { .. }));
            std::fs::write(
                &path,
                body.replace("Example", "Changed")
                    .replace("Atom", "Changed")
                    .replace("JSON", "Changed"),
            )
            .unwrap();
            let third = fetch(
                &url,
                &source,
                &Context {
                    client: &client,
                    state: &state,
                    cache_dir: directory.path(),
                },
            )
            .await
            .unwrap();
            assert!(matches!(third, Fetch::Changed { .. }));
        }
    }

    #[tokio::test]
    async fn local_feed_without_public_base_drops_filesystem_article_links() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("feed.xml");
        let body = RSS.replace("<link>https://example.com/</link>", "");
        std::fs::write(&path, body).unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let Fetch::Changed { items, meta, .. } = fetch(
            &url,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected local feed items")
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].link, "https://example.com/first");
        assert!(meta.site_url.is_none());
    }

    #[tokio::test]
    async fn local_feed_without_public_base_drops_filesystem_media_links() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("feed.xml");
        let body = ATOM
            .replace(
                "<link rel=\"self\" href=\"https://example.com/feed.xml\"/>",
                "",
            )
            .replace(
                "<link rel=\"alternate\" type=\"text/html\" href=\"https://example.com/\"/>",
                "",
            )
            .replace("https://example.com/a.jpg", "image.jpg");
        std::fs::write(&path, body).unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let Fetch::Changed { items, .. } = fetch(
            &url,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected local feed items")
        };
        assert_eq!(items.len(), 1);
        assert!(!items[0].extra.contains_key("thumbnail"));
        assert!(items[0].preview_candidates.is_empty());
    }

    #[tokio::test]
    async fn local_feed_read_errors_do_not_expose_filesystem_paths() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.xml");
        let url = Url::from_file_path(&path).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let error = fetch(
            &url,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await
        .err()
        .expect("missing local file must fail");
        let message = format!("{error:#}");
        assert!(message.contains("opening local feed"));
        assert!(!message.contains(directory.path().to_str().unwrap()));
        assert!(!message.contains("file://"));
    }

    #[test]
    fn local_document_base_prefers_the_public_feed_endpoint() {
        let url = Url::parse("file:///tmp/feed.xml").unwrap();
        let atom = ATOM.replace(
            "https://example.com/feed.xml",
            "https://example.com/news/feed.xml",
        );
        let feed = super::parse(atom.as_bytes(), &url).unwrap();
        assert_eq!(
            local_document_base(&feed).unwrap().as_str(),
            "https://example.com/news/feed.xml"
        );
    }

    #[tokio::test]
    async fn local_feed_documents_enforce_the_configured_body_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("feed.xml");
        std::fs::write(&path, RSS).unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig {
            max_body_bytes: 64,
            ..Default::default()
        })
        .unwrap();
        let state = crate::store::SourceState::default();
        let result = fetch(
            &url,
            &source,
            &Context {
                client: &client,
                state: &state,
                cache_dir: directory.path(),
            },
        )
        .await;
        let error = result.err().expect("oversized local feed must fail");
        assert!(format!("{error:#}").contains("body exceeds 64 bytes"));
    }

    #[test]
    fn conventional_feed_endpoints_treat_a_listing_path_as_a_section() {
        let expected = [
            "https://example.com/blog/rss.xml",
            "https://example.com/blog/feed.xml",
            "https://example.com/blog/atom.xml",
            "https://example.com/blog/feed.atom",
            "https://example.com/blog/index.xml",
            "https://example.com/blog/feed",
            "https://example.com/blog/rss",
        ];
        for page in ["https://example.com/blog", "https://example.com/blog/"] {
            let urls = section_feed_urls(&Url::parse(page).unwrap());
            assert_eq!(
                urls.iter().map(Url::as_str).collect::<Vec<_>>(),
                expected,
                "{page}"
            );
        }
        // A section probe never reaches the root: a site-wide feed is not what the user asked for.
        assert!(
            section_feed_urls(&Url::parse("https://example.com/blog").unwrap())
                .iter()
                .all(|url| url.path().starts_with("/blog/"))
        );
        assert!(
            common_feed_urls(&Url::parse("https://example.com/blog").unwrap())
                .iter()
                .any(|url| url.path() == "/feed.xml")
        );
        // A document keeps its directory as the base instead of growing a segment.
        assert!(
            section_feed_urls(&Url::parse("https://example.com/blog/index.html").unwrap())
                .iter()
                .all(|url| url.path().starts_with("/blog/") && !url.path().contains("index.html"))
        );
    }

    #[test]
    fn conventional_endpoints_are_ordered_deduplicated_and_relative_to_the_section() {
        let section = [
            "https://x.test/blog/rss.xml",
            "https://x.test/blog/feed.xml",
            "https://x.test/blog/atom.xml",
            "https://x.test/blog/feed.atom",
            "https://x.test/blog/index.xml",
            "https://x.test/blog/feed",
            "https://x.test/blog/rss",
            "https://x.test/feed.xml",
            "https://x.test/rss.xml",
            "https://x.test/atom.xml",
            "https://x.test/feed.atom",
            "https://x.test/index.xml",
            "https://x.test/feed/rss",
            "https://x.test/feed/atom",
            "https://x.test/feed/index.xml",
            "https://x.test/rss/all.rss",
            "https://x.test/rss/index.xml",
            "https://x.test/blog/feed/rss",
            "https://x.test/blog/feed/atom",
            "https://x.test/blog/feed/index.xml",
            "https://x.test/blog/rss/all.rss",
            "https://x.test/blog/rss/index.xml",
        ];
        for page in ["https://x.test/blog/", "https://x.test/blog"] {
            let urls = common_feed_urls(&Url::parse(page).unwrap());
            assert_eq!(
                urls.iter().map(Url::as_str).collect::<Vec<_>>(),
                section,
                "{page}"
            );
        }
        // At the root the section and site-wide guesses coincide: each endpoint is probed once,
        // and the sections a site keeps its writing under are the last thing tried.
        let root = common_feed_urls(&Url::parse("https://x.test/").unwrap());
        assert_eq!(
            root.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://x.test/rss.xml",
                "https://x.test/feed.xml",
                "https://x.test/atom.xml",
                "https://x.test/feed.atom",
                "https://x.test/index.xml",
                "https://x.test/feed",
                "https://x.test/rss",
                "https://x.test/feed/rss",
                "https://x.test/feed/atom",
                "https://x.test/feed/index.xml",
                "https://x.test/rss/all.rss",
                "https://x.test/rss/index.xml",
                "https://x.test/blog/index.xml",
                "https://x.test/blog/feed.xml",
                "https://x.test/blog/rss.xml",
                "https://x.test/posts/index.xml",
                "https://x.test/posts/feed.xml",
                "https://x.test/posts/rss.xml",
                "https://x.test/news/index.xml",
                "https://x.test/news/feed.xml",
                "https://x.test/news/rss.xml",
            ]
        );
        // A URL that names a section already says where to look; guessing others would be noise.
        assert!(
            !common_feed_urls(&Url::parse("https://x.test/blog/").unwrap())
                .iter()
                .any(|url| url.path().starts_with("/posts/"))
        );
        // A redirect away from the subscribed origin leaves that origin's endpoints to try.
        let configured = Url::parse("https://status.x.test/").unwrap();
        let moved = Url::parse("https://health.x.test/health/status").unwrap();
        assert!(
            configured_feed_urls(Some(&configured), &moved)
                .iter()
                .any(|url| url.as_str() == "https://status.x.test/rss/all.rss")
        );
        // A redirect inside the same origin has nothing extra to offer.
        let same = Url::parse("https://status.x.test/current").unwrap();
        assert!(configured_feed_urls(Some(&configured), &same).is_empty());
    }

    #[test]
    fn discovery_budget_allows_three_worst_case_requests_but_never_less_than_a_minute() {
        assert_eq!(
            discovery_budget(Duration::from_secs(20)),
            Duration::from_secs(60)
        );
        assert_eq!(
            discovery_budget(Duration::from_secs(45)),
            Duration::from_secs(135)
        );
        assert_eq!(
            discovery_budget(Duration::from_secs(1)),
            Duration::from_secs(60)
        );
        assert_eq!(discovery_budget(Duration::MAX), Duration::MAX);
    }

    #[tokio::test]
    async fn a_failing_configured_url_falls_back_to_conventional_endpoints() {
        let server = MockServer::start_async().await;
        let configured = server
            .mock_async(|when, then| {
                when.method(GET).path("/blog");
                then.status(404);
            })
            .await;
        let section = server
            .mock_async(|when, then| {
                when.method(GET).path("/blog/feed.xml");
                then.status(404);
            })
            .await;
        let site = server
            .mock_async(|when, then| {
                when.method(GET).path("/feed.xml");
                then.status(200).body(RSS);
            })
            .await;
        let others = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(404);
            })
            .await;
        let url = Url::parse(&server.url("/blog")).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let state = crate::store::SourceState::default();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            validators, items, ..
        } = fetch(&url, &source, &ctx).await.unwrap()
        else {
            panic!("expected the site feed");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/feed.xml").as_str())
        );
        // The configured URL, the seven section guesses, then the first site-wide guess answers.
        assert_eq!(configured.calls_async().await, 1);
        assert_eq!(section.calls_async().await, 1);
        assert_eq!(others.calls_async().await, 6);
        assert_eq!(site.calls_async().await, 1);
    }

    #[tokio::test]
    async fn a_feed_that_cannot_be_read_says_so() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/feed.xml");
                // An Atom `content` that points at nothing: feed-rs refuses the whole feed.
                then.status(200)
                    .header("content-type", "application/atom+xml")
                    .body(r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>Blog</title><entry><id>a</id><title>A</title><link href="https://example.com/a"/><content type="image/png"></content></entry></feed>"#);
            })
            .await;
        let url = Url::parse(&server.url("/feed.xml")).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let state = crate::store::SourceState::default();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Err(err) = fetch(&url, &source, &ctx).await else {
            panic!("an unreadable feed is not a listing");
        };
        let message = format!("{err:#}");
        assert!(message.contains("parsing feed"), "{message}");
        assert!(!message.contains("no advertised feed"), "{message}");

        assert!(is_feed_document(
            b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<!-- c --><rss/>"
        ));
        assert!(is_feed_document(b"<rdf:RDF xmlns:rdf=\"x\"></rdf:RDF>"));
        assert!(!is_feed_document(
            b"<!doctype html><html><body>Blog</body></html>"
        ));
        assert!(!is_feed_document(
            b"{\"version\": \"https://jsonfeed.org/version/1.1\"}"
        ));
    }

    async fn page(url: &Url, source: &Source, ctx: &Context<'_>) -> Body {
        match request(url, source, ctx, &Validators::default())
            .await
            .unwrap()
        {
            Response::Ok(body) => body,
            Response::NotModified => panic!("expected a page"),
        }
    }

    #[tokio::test]
    async fn discovery_shares_one_deadline_across_every_candidate() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/blog");
                then.status(200).body(
                    r#"<link rel="alternate" type="application/rss+xml" href="/slow"><link rel="alternate" type="application/rss+xml" href="/feed.xml">"#,
                );
            })
            .await;
        for path in ["/slow", "/blog/rss.xml"] {
            server
                .mock_async(|when, then| {
                    when.method(GET).path(path);
                    then.status(404).delay(Duration::from_millis(600));
                })
                .await;
        }
        let feed = server
            .mock_async(|when, then| {
                when.method(GET).path("/feed.xml");
                then.status(200).body(RSS);
            })
            .await;
        let url = Url::parse(&server.url("/blog")).unwrap();
        let source = source(url.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig {
            retries: 0,
            ..Default::default()
        })
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let state = crate::store::SourceState::default();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let listing = page(&url, &source, &ctx).await;

        // The slow candidate answers within its own request timeout, yet the ladder as a whole
        // stops at the shared deadline before the good candidate is ever asked.
        let started = tokio::time::Instant::now();
        let error = discover(
            listing,
            &source,
            &ctx,
            Validators::default(),
            true,
            Duration::from_millis(200),
        )
        .await
        .err()
        .expect("the deadline must end discovery");
        let message = format!("{error:#}");
        assert!(
            message.contains("discovering a feed or article listing")
                && message.contains("exceeded its 200ms budget"),
            "{message}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(feed.calls_async().await, 0);

        // With time to spare the same ladder resolves the good candidate.
        let listing = page(&url, &source, &ctx).await;
        let Fetch::Changed { validators, .. } = discover(
            listing,
            &source,
            &ctx,
            Validators::default(),
            true,
            Duration::from_secs(5),
        )
        .await
        .unwrap() else {
            panic!("expected the advertised feed");
        };
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/feed.xml").as_str())
        );
        assert_eq!(feed.calls_async().await, 1);

        // The last resort after a failing configured URL keeps the failure and the deadline.
        let error = recover(
            anyhow!("HTTP 404"),
            &url,
            &source,
            &ctx,
            Duration::from_millis(200),
        )
        .await
        .err()
        .expect("the deadline must end recovery");
        let message = format!("{error:#}");
        assert!(
            message.contains("fetching the configured URL and common feed endpoints")
                && message.contains("exceeded its 200ms budget")
                && message.ends_with("HTTP 404"),
            "{message}"
        );
        assert_eq!(feed.calls_async().await, 1);
    }

    #[test]
    fn json_feed_images_survive_feed_rs_conversion() {
        let url = Url::parse("https://example.com/feed.json").unwrap();
        let bytes = br#"{"version":"https://jsonfeed.org/version/1.1","title":"Example","items":[{"id":"post","url":"https://example.com/post","content_text":"Body","image":"/image.jpg","banner_image":"/banner.webp"}]}"#;
        let Fetch::Changed { items, .. } = changed(
            super::parse(bytes, &url).unwrap(),
            &url,
            Validators::default(),
            bytes,
        ) else {
            panic!("changed feed")
        };
        assert_eq!(
            items[0]
                .preview_candidates
                .iter()
                .map(|image| image.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://example.com/image.jpg",
                "https://example.com/banner.webp"
            ]
        );
    }

    #[test]
    fn configured_headers_do_not_follow_unrelated_article_origins() {
        let mut source = source(Url::parse("https://example.com/feed").unwrap());
        source
            .headers
            .push(("Authorization".into(), "Bearer private".into()));
        assert_eq!(
            crate::http::source_headers(
                &source,
                &Url::parse("https://example.com/article").unwrap()
            ),
            source.headers
        );
        assert!(
            crate::http::source_headers(
                &source,
                &Url::parse("https://other.example/article").unwrap()
            )
            .is_empty()
        );
        assert!(
            crate::http::source_headers(
                &source,
                &Url::parse("https://example.com:8443/article").unwrap()
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn a_single_page_app_shell_never_passes_for_the_feed_it_hides() {
        let server = MockServer::start_async().await;
        // cursor.com: every path answers with the same shell, so card extraction reports one
        // "article" that is the page itself.
        let shell = server
            .mock_async(|when, then| {
                when.method(GET).path("/");
                then.status(200).body(
                    "<html><head><title>Ambitious Software</title></head><body>\
                     <a href=\"/\">Ambitious Software</a></body></html>",
                );
            })
            .await;
        let feed = server
            .mock_async(|when, then| {
                when.method(GET).path("/atom.xml");
                then.status(200).body(RSS);
            })
            .await;
        let configured = Url::parse(&server.url("/")).unwrap();
        let source = source(configured.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        // The shell already resolved once, so nothing is remembered as a first discovery.
        let state = crate::store::SourceState {
            identity: source.identity.clone(),
            resolved_url: Some(server.url("/")),
            ..Default::default()
        };
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            validators, items, ..
        } = fetch(&configured, &source, &ctx).await.unwrap()
        else {
            panic!("expected the feed behind the shell");
        };
        assert_eq!(items.len(), 2, "the feed's entries, not the shell");
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/atom.xml").as_str())
        );
        shell.assert_calls_async(1).await;
        feed.assert_calls_async(1).await;
    }

    #[test]
    fn a_listing_of_the_page_itself_is_not_a_listing() {
        let page = Url::parse("https://x.test/").unwrap();
        let meta = crate::sources::SourceMeta {
            title: Some("Ambitious Software".into()),
            ..Default::default()
        };
        let entry = |link: &str, title: &str| RawItem {
            link: link.into(),
            title: title.into(),
            ..Default::default()
        };
        // The page linking to itself, and an entry repeating the page's own title.
        assert!(is_thin_listing(
            &[entry("https://x.test/", "Home")],
            &meta,
            &page
        ));
        assert!(is_thin_listing(
            &[entry("https://x.test/x", "Ambitious Software")],
            &meta,
            &page
        ));
        assert!(is_thin_listing(&[], &meta, &page));
        // One real article is a listing, and so is a page that links elsewhere.
        assert!(!is_thin_listing(
            &[entry("https://x.test/posts/one", "A first post")],
            &meta,
            &page
        ));
        assert!(!is_thin_listing(
            &[
                entry("https://x.test/", "Home"),
                entry("https://x.test/posts/one", "A first post"),
            ],
            &meta,
            &page
        ));
    }

    #[tokio::test]
    async fn discovers_then_reuses_the_feed_endpoint() {
        let server = MockServer::start_async().await;
        let homepage = server
            .mock_async(|when, then| {
                when.method(GET).path("/blog");
                then.status(200).body(
                    "<link rel=\"alternate\" type=\"application/rss+xml\" href=\"/feed.xml\">",
                );
            })
            .await;
        let first_feed = server
            .mock_async(|when, then| {
                when.method(GET).path("/feed.xml");
                then.status(200).header("etag", "\"v1\"").body(RSS);
            })
            .await;
        let configured = Url::parse(&server.url("/blog")).unwrap();
        let source = source(configured.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let mut state = crate::store::SourceState::default();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            validators, items, ..
        } = fetch(&configured, &source, &ctx).await.unwrap()
        else {
            panic!("expected discovered feed");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/feed.xml").as_str())
        );
        validators.apply(&mut state);
        state.identity = source.identity.clone();
        first_feed.delete_async().await;

        let conditional = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/feed.xml")
                    .header("if-none-match", "\"v1\"");
                then.status(304);
            })
            .await;
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        assert!(matches!(
            fetch(&configured, &source, &ctx).await.unwrap(),
            Fetch::Unchanged { .. }
        ));
        homepage.assert_calls_async(1).await;
        conditional.assert_calls_async(1).await;
    }

    #[tokio::test]
    async fn light_mode_rejects_html_items_without_requesting_articles_or_more_listings() {
        let server = MockServer::start_async().await;
        let homepage = server
            .mock_async(|when, then| {
                when.method(GET).path("/");
                then.status(200).body(
                    "<title>News</title><article><h2><a href=\"/story\">One story</a></h2><p>HTML article body.</p></article>",
                );
            })
            .await;
        let article = server
            .mock_async(|when, then| {
                when.method(GET).path("/story");
                then.status(200).body("<article>Full article.</article>");
            })
            .await;
        let listing = server
            .mock_async(|when, then| {
                when.method(GET).path("/blog");
                then.status(200).body("<article>Another listing.</article>");
            })
            .await;
        let configured = Url::parse(&server.url("/")).unwrap();
        let source = source(configured.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig {
            retries: 0,
            ..Default::default()
        })
        .unwrap();
        let state = crate::store::SourceState::default();
        let cache = tempfile::tempdir().unwrap();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let error = match fetch(&configured, &source, &ctx).await {
            Err(error) => error,
            Ok(_) => panic!("feed capture cannot import HTML article cards"),
        };
        assert!(format!("{error:#}").contains("content_download_strategy = \"article\""));
        homepage.assert_calls_async(1).await;
        article.assert_calls_async(0).await;
        listing.assert_calls_async(0).await;
    }

    #[tokio::test]
    async fn falls_back_to_article_cards_when_a_site_has_no_feed() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/news");
                then.status(200).body(
                    "<title>News</title><article><h2><a href=\"/news/one\">One story</a></h2><time datetime=\"2026-09-02\"></time></article>",
                );
            })
            .await;
        let configured = Url::parse(&server.url("/news")).unwrap();
        let source = Source {
            content: crate::config::ContentMode::Heavy,
            ..source(configured.clone())
        };
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let cache = tempfile::tempdir().unwrap();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            items, validators, ..
        } = fetch(&configured, &source, &ctx).await.unwrap()
        else {
            panic!("expected HTML fallback");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].link, server.url("/news/one"));
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(configured.as_str())
        );
    }

    #[tokio::test]
    async fn an_origin_that_publishes_nothing_is_read_from_the_section_that_does() {
        let server = MockServer::start_async().await;
        // qwen.ai: the root is a landing page with no feed and no entries, and everything the
        // site publishes lives one section down.
        server
            .mock_async(|when, then| {
                when.method(GET).path("/");
                then.status(200)
                    .body("<title>Landing</title><p>Nothing here.</p>");
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/blog");
                then.status(200).body(
                    "<title>Blog</title><article><h2><a href=\"/blog/one\">One story</a></h2><time datetime=\"2026-09-02\"></time></article><article><h2><a href=\"/blog/two\">Another story</a></h2><time datetime=\"2026-09-03\"></time></article>",
                );
            })
            .await;
        let configured = Url::parse(&server.url("/")).unwrap();
        let source = Source {
            content: crate::config::ContentMode::Heavy,
            ..source(configured.clone())
        };
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let cache = tempfile::tempdir().unwrap();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            items, validators, ..
        } = fetch(&configured, &source, &ctx).await.unwrap()
        else {
            panic!("expected the section listing");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/blog").as_str()),
            "the section that answered is what the source remembers"
        );
    }

    #[tokio::test]
    async fn a_bare_section_url_prefers_its_conventional_feed_over_article_cards() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/news");
                then.status(200).body(
                    "<title>News</title><article><h2><a href=\"/news/one\">One story</a></h2><time datetime=\"2026-09-02\"></time></article>",
                );
            })
            .await;
        // The first conventional candidate exists but publishes nothing, so probing continues.
        server
            .mock_async(|when, then| {
                when.method(GET).path("/news/rss.xml");
                then.status(200)
                    .body("<rss version=\"2.0\"><channel><title>Empty</title></channel></rss>");
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/news/feed.xml");
                then.status(200).body(
                    "<rss version=\"2.0\"><channel><title>News</title><item><title>One story</title><link>https://example.com/news/one</link></item></channel></rss>",
                );
            })
            .await;
        let configured = Url::parse(&server.url("/news")).unwrap();
        let source = source(configured.clone());
        let client = crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap();
        let state = crate::store::SourceState::default();
        let cache = tempfile::tempdir().unwrap();
        let ctx = Context {
            client: &client,
            state: &state,
            cache_dir: cache.path(),
        };
        let Fetch::Changed {
            items, validators, ..
        } = fetch(&configured, &source, &ctx).await.unwrap()
        else {
            panic!("expected the discovered feed");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(
            validators.resolved_url.as_deref(),
            Some(server.url("/news/feed.xml").as_str())
        );
    }

    #[test]
    fn lobsters_comments_only_description_becomes_comments_metadata_without_fake_body() {
        let xml = r#"<rss version="2.0"><channel><title>Lobsters</title>
            <item>
                <title>From Paper to Screen</title>
                <link>https://behdad.org/doc/from-paper-to-screen.pdf</link>
                <comments>https://lobste.rs/s/abc123/from_paper_to_screen</comments>
                <description>&lt;p&gt;&lt;a href="https://lobste.rs/s/abc123/from_paper_to_screen"&gt;Comments&lt;/a&gt;&lt;/p&gt;</description>
            </item>
            <item>
                <title>Ask Lobsters</title>
                <link>https://lobste.rs/s/xyz999/ask_lobsters</link>
                <description>&lt;p&gt;What tools do you use?&lt;/p&gt;&lt;p&gt;&lt;a href="https://lobste.rs/s/xyz999/ask_lobsters"&gt;Comments&lt;/a&gt;&lt;/p&gt;</description>
            </item>
        </channel></rss>"#;
        let (_, items) = parse(xml, "https://lobste.rs/rss");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content_html, None);
        assert_eq!(items[0].summary, None);
        assert_eq!(
            items[0]
                .extra
                .get("comments_url")
                .and_then(serde_yaml_ng::Value::as_str),
            Some("https://lobste.rs/s/abc123/from_paper_to_screen")
        );
        // Self-posts with real text keep their HTML body untouched.
        assert!(
            items[1]
                .content_html
                .as_deref()
                .is_some_and(|html| html.contains("What tools do you use?"))
        );
        assert!(!items[1].extra.contains_key("comments_url"));
    }
}
