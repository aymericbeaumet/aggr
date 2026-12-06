//! Recognize aggregator feed bookkeeping without treating it as publisher prose.

use std::collections::BTreeMap;

use comrak::nodes::NodeValue;

use crate::model::{ContentKind, FrontMatter};

pub fn normalize_aggregator_metadata(body: &str, front: &mut FrontMatter) -> String {
    // An aggregator's summary describes the submission rather than the article — `Article URL: …
    // Points: …` is machine metadata whichever way the body was captured — so it is extracted and
    // dropped before the extracted-body shortcut below, or extracted articles would lose their
    // discussion link and carry raw bookkeeping as their excerpt.
    if let Some(summary) = front.summary.as_deref() {
        let collapsed = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(metadata) = parse_metadata(&collapsed, &front.link) {
            for (key, value) in metadata {
                front.extra.entry(key).or_insert(value);
            }
            front.summary = None;
        } else if let Some((prefix, metadata)) = split_trailing_discussion_metadata(&collapsed) {
            for (key, value) in metadata {
                front.extra.entry(key).or_insert(value);
            }
            front.summary = (!prefix.is_empty()).then_some(prefix);
        }
    }
    if front
        .summary
        .as_deref()
        .is_some_and(|summary| summary.trim().eq_ignore_ascii_case("comments"))
        && front
            .extra
            .get("comments_url")
            .and_then(serde_yaml_ng::Value::as_str)
            .is_some_and(is_lobsters_discussion_url)
    {
        front.summary = None;
    }
    if front.content == ContentKind::Extracted {
        return body.to_string();
    }
    let Some(cleaned) = clean_feed_body(body, &front.link) else {
        return body.to_string();
    };
    for (key, value) in cleaned.metadata {
        front.extra.entry(key).or_insert(value);
    }
    if front
        .summary
        .as_deref()
        .is_some_and(|summary| summary.trim().eq_ignore_ascii_case("comments"))
        && front
            .extra
            .get("comments_url")
            .and_then(serde_yaml_ng::Value::as_str)
            .is_some_and(is_lobsters_discussion_url)
    {
        front.summary = None;
    }
    cleaned.body
}

/// Recognize aggregator bookkeeping HTML (Lobsters' `<p><a href="…">Comments</a></p>` or
/// Hacker News' `Article URL: … Comments URL: …` summary) so page-backed extractors like YouTube
/// do not mistake submission links for publisher prose.
pub fn is_aggregator_bookkeeping_html(html: &str, article_link: &str) -> bool {
    if lobsters_comments_only_html(html).is_some() {
        return true;
    }
    let text = super::html_to_text(html);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    parse_metadata(&collapsed, article_link).is_some()
}

/// Recognize Lobsters' link-only feed entry `<p><a href="https://lobste.rs/s/...">Comments</a></p>`.
pub fn lobsters_comments_only_html(html: &str) -> Option<String> {
    let fragment = scraper::Html::parse_fragment(html);
    let mut links = Vec::new();
    let mut non_link_text = String::new();
    for node in fragment.tree.nodes() {
        match node.value() {
            scraper::Node::Element(el) if el.name() == "a" => {
                let href = el.attr("href")?;
                if !is_lobsters_discussion_url(href) {
                    return None;
                }
                let text = scraper::ElementRef::wrap(node)
                    .map(|el| el.text().collect::<String>())
                    .unwrap_or_default();
                if !text.trim().eq_ignore_ascii_case("comments") {
                    return None;
                }
                links.push(href.to_string());
            }
            scraper::Node::Element(el)
                if matches!(
                    el.name(),
                    "img" | "video" | "audio" | "iframe" | "pre" | "code"
                ) =>
            {
                return None;
            }
            scraper::Node::Text(text) => {
                let inside_link = node.ancestors().any(|ancestor| {
                    ancestor
                        .value()
                        .as_element()
                        .is_some_and(|el| el.name() == "a")
                });
                if !inside_link {
                    non_link_text.push_str(text);
                }
            }
            _ => {}
        }
    }
    if links.len() == 1 && non_link_text.trim().is_empty() {
        links.into_iter().next()
    } else {
        None
    }
}

fn is_lobsters_discussion_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str() == Some("lobste.rs")
        && url
            .path()
            .strip_prefix("/s/")
            .is_some_and(|path| !path.split('/').next().unwrap_or_default().is_empty())
}

struct CleanedFeedBody {
    body: String,
    metadata: BTreeMap<String, serde_yaml_ng::Value>,
}

fn clean_lobsters_comments_markdown(markdown: &str) -> Option<CleanedFeedBody> {
    if !markdown.contains("lobste.rs/s/") {
        return None;
    }
    let arena = comrak::Arena::new();
    let root = comrak::parse_document(&arena, markdown, &comrak::Options::default());
    let mut blocks = root.children();
    let paragraph = blocks.next()?;
    if blocks.next().is_some() || !matches!(paragraph.data.borrow().value, NodeValue::Paragraph) {
        return None;
    }
    let mut inlines = paragraph.children();
    let link_node = inlines.next()?;
    if inlines.next().is_some() {
        return None;
    }
    let url = match &link_node.data.borrow().value {
        NodeValue::Link(link) if is_lobsters_discussion_url(&link.url) => link.url.clone(),
        _ => return None,
    };
    let mut label = String::new();
    for child in link_node.children() {
        match &child.data.borrow().value {
            NodeValue::Text(text) => label.push_str(text),
            _ => return None,
        }
    }
    if !label.trim().eq_ignore_ascii_case("comments") {
        return None;
    }
    Some(CleanedFeedBody {
        body: String::new(),
        metadata: BTreeMap::from([("comments_url".to_string(), url.into())]),
    })
}

fn clean_feed_body(markdown: &str, article_link: &str) -> Option<CleanedFeedBody> {
    if let Some(cleaned) = clean_lobsters_comments_markdown(markdown) {
        return Some(cleaned);
    }
    if !markdown.contains("Article URL:") || !markdown.contains("Comments URL:") {
        return None;
    }
    let arena = comrak::Arena::new();
    let root = comrak::parse_document(&arena, markdown, &comrak::Options::default());
    let blocks = root.children().collect::<Vec<_>>();
    let paragraphs = blocks
        .iter()
        .map(|node| {
            if !matches!(node.data.borrow().value, NodeValue::Paragraph) {
                return None;
            }
            let mut text = String::new();
            for child in node.descendants() {
                match &child.data.borrow().value {
                    NodeValue::Text(value) => text.push_str(value),
                    NodeValue::SoftBreak | NodeValue::LineBreak => text.push(' '),
                    NodeValue::Paragraph | NodeValue::Link(_) => {}
                    _ => return None,
                }
            }
            Some(text)
        })
        .collect::<Vec<_>>();
    // Only remove a complete metadata group at an article boundary. Interior examples,
    // fenced code, and quotes remain byte-for-byte intact.
    for start in 0..blocks.len() {
        if !paragraphs[start]
            .as_deref()
            .is_some_and(|text| text.starts_with("Article URL:"))
        {
            continue;
        }
        let mut combined = String::new();
        let mut best = None;
        for (end, paragraph) in paragraphs.iter().enumerate().skip(start).take(4) {
            let Some(paragraph) = paragraph else { break };
            if !combined.is_empty() {
                combined.push(' ');
            }
            combined.push_str(paragraph);
            if let Some(metadata) = parse_metadata(&combined, article_link) {
                if start == 0 || end + 1 == blocks.len() {
                    best = Some((end + 1, metadata));
                }
            } else if paragraph.starts_with("Points:") || paragraph.starts_with("# Comments:") {
                best = None;
                break;
            }
        }
        if let Some((end, metadata)) = best {
            let lines = markdown.split_inclusive('\n').collect::<Vec<_>>();
            let from = blocks[start].data.borrow().sourcepos.start.line - 1;
            let to = blocks[end - 1].data.borrow().sourcepos.end.line;
            let before = lines[..from].concat();
            let after = lines[to..].concat();
            let body = if start == 0 {
                after.trim_start_matches('\n').to_string()
            } else {
                before.trim_end_matches('\n').to_string() + "\n"
            };
            return Some(CleanedFeedBody { body, metadata });
        }
    }
    None
}

fn parse_metadata(
    text: &str,
    article_link: &str,
) -> Option<BTreeMap<String, serde_yaml_ng::Value>> {
    let (article, rest) = text
        .strip_prefix("Article URL: ")?
        .split_once(" Comments URL: ")?;
    let article = url::Url::parse(article).ok()?;
    let original = url::Url::parse(article_link).ok()?;
    if article != original || !matches!(article.scheme(), "http" | "https") {
        return None;
    }
    parse_discussion_tail(rest)
}

/// Split a trailing `Comments URL: <known> [Points: N] [# Comments: M]` suffix appended by
/// aggregators (such as `hnrss.org` on submissions with author text) to the end of a summary.
fn split_trailing_discussion_metadata(
    text: &str,
) -> Option<(String, BTreeMap<String, serde_yaml_ng::Value>)> {
    let marker = "Comments URL: ";
    let start = text.rfind(marker)?;
    if start > 0 && !text.as_bytes()[start - 1].is_ascii_whitespace() {
        return None;
    }
    let metadata = parse_discussion_tail(&text[start + marker.len()..])?;
    Some((text[..start].trim_end().to_string(), metadata))
}

fn parse_discussion_tail(rest: &str) -> Option<BTreeMap<String, serde_yaml_ng::Value>> {
    let (comments, counts) = rest.split_once(' ').unwrap_or((rest, ""));
    let comments = url::Url::parse(comments).ok()?;
    if !matches!(comments.scheme(), "http" | "https")
        || !comments.username().is_empty()
        || comments.password().is_some()
    {
        return None;
    }
    let known_discussion = match comments.host_str()? {
        "news.ycombinator.com" => {
            comments.path() == "/item"
                && comments.query_pairs().any(|(key, value)| {
                    key == "id" && !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
                })
        }
        "lobste.rs" => comments
            .path()
            .strip_prefix("/s/")
            .is_some_and(|path| !path.split('/').next().unwrap_or_default().is_empty()),
        _ => false,
    };
    if !known_discussion {
        return None;
    }
    let mut metadata = BTreeMap::from([("comments_url".to_string(), comments.to_string().into())]);
    let mut remaining = counts;
    if let Some(points) = remaining.strip_prefix("Points: ") {
        let (value, tail) = points.split_once(' ').unwrap_or((points, ""));
        metadata.insert("points".into(), value.parse::<u64>().ok()?.into());
        remaining = tail;
    }
    if let Some(comments) = remaining.strip_prefix("# Comments: ") {
        metadata.insert("num_comments".into(), comments.parse::<u64>().ok()?.into());
        remaining = "";
    }
    remaining.is_empty().then_some(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = "http://gameshelf.jmac.org/2008/11/13/GrimPuzzleDoc_small.pdf";
    const COMMENTS: &str = "https://news.ycombinator.com/item?id=49783495";

    fn bookkeeping() -> String {
        format!(
            "Article URL: [{ARTICLE}]({ARTICLE})\n\nComments URL: [{COMMENTS}]({COMMENTS})\n\nPoints: 120\n\n\\# Comments: 21\n"
        )
    }

    #[test]
    fn aggregator_metadata_only_body_becomes_empty() {
        let cleaned = clean_feed_body(&bookkeeping(), ARTICLE).unwrap();
        assert!(cleaned.body.is_empty());
        assert_eq!(cleaned.metadata["comments_url"].as_str(), Some(COMMENTS));
        assert_eq!(cleaned.metadata["points"].as_u64(), Some(120));
        assert_eq!(cleaned.metadata["num_comments"].as_u64(), Some(21));
        let summary =
            format!("Article URL: {ARTICLE} Comments URL: {COMMENTS} Points: 120 # Comments: 21");
        assert!(parse_metadata(&summary, ARTICLE).is_some());
    }

    #[test]
    fn aggregator_metadata_is_feed_only_and_preserves_existing_fields() {
        let summary =
            format!("Article URL: {ARTICLE} Comments URL: {COMMENTS} Points: 120 # Comments: 21");
        let mut front: FrontMatter = serde_yaml_ng::from_str(&format!("title: PDF\nlink: {ARTICLE}\nsource: arbitrary-feed-name\nfirst_seen: 2026-09-21T00:00:00Z\ncontent: feed\n")).unwrap();
        front.summary = Some(summary.clone());
        front.extra.insert("points".into(), 125.into());
        assert!(normalize_aggregator_metadata(&bookkeeping(), &mut front).is_empty());
        assert!(front.summary.is_none());
        assert_eq!(front.extra["points"].as_u64(), Some(125));
        assert_eq!(front.extra["comments_url"].as_str(), Some(COMMENTS));
        front.summary = Some("A meaningful description of the document.".into());
        normalize_aggregator_metadata(&bookkeeping(), &mut front);
        assert_eq!(
            front.summary.as_deref(),
            Some("A meaningful description of the document.")
        );
        // An extracted body is the article's own and is left alone, but the aggregator's summary
        // describes the submission whichever way the body arrived, so its metadata is preserved
        // and the raw summary is dropped.
        front.content = ContentKind::Extracted;
        front.extra.clear();
        front.summary = Some(summary.clone());
        assert_eq!(
            normalize_aggregator_metadata(&bookkeeping(), &mut front),
            bookkeeping()
        );
        assert!(front.summary.is_none());
        assert_eq!(front.extra["comments_url"].as_str(), Some(COMMENTS));
        assert_eq!(front.extra["points"].as_u64(), Some(120));
        assert_eq!(front.extra["num_comments"].as_u64(), Some(21));
        front.content = ContentKind::None;
        front.summary = Some(summary.clone());
        assert!(normalize_aggregator_metadata(&summary, &mut front).is_empty());
        assert!(front.summary.is_none());
    }

    #[test]
    fn lobsters_comments_only_entries_become_empty_with_discussion_metadata() {
        let discussion = "https://lobste.rs/s/abc123/some_story";
        // Lobsters RSS <description> carries only a link to the discussion thread.
        assert_eq!(
            lobsters_comments_only_html(&format!("<p><a href=\"{discussion}\">Comments</a></p>")),
            Some(discussion.to_string())
        );
        assert!(is_aggregator_bookkeeping_html(
            &format!("<p><a href=\"{discussion}\">Comments</a></p>"),
            ARTICLE
        ));
        assert!(is_aggregator_bookkeeping_html(
            &format!(
                "<p>Article URL: <a href=\"{ARTICLE}\">{ARTICLE}</a></p>\
                 <p>Comments URL: <a href=\"{COMMENTS}\">{COMMENTS}</a></p>\
                 <p>Points: 120</p><p># Comments: 21</p>"
            ),
            ARTICLE
        ));
        let mut front: FrontMatter = serde_yaml_ng::from_str(&format!(
            "title: Story\nlink: {ARTICLE}\nsource: lobsters\nfirst_seen: 2026-09-21T00:00:00Z\ncontent: feed\n"
        ))
        .unwrap();
        front.summary = Some("Comments".into());
        assert!(
            normalize_aggregator_metadata(&format!("[Comments]({discussion})\n"), &mut front)
                .is_empty()
        );
        assert!(front.summary.is_none());
        assert_eq!(front.extra["comments_url"].as_str(), Some(discussion));

        // Neighboring cases that must not be stripped.
        for html in [
            format!("<p>Read the <a href=\"{discussion}\">Comments</a> too.</p>"),
            format!("<p><a href=\"{discussion}\">Discussion</a></p>"),
            "<p><a href=\"https://example.com/s/abc123\">Comments</a></p>".into(),
            format!(
                "<p><img src=\"https://example.com/a.png\"><a href=\"{discussion}\">Comments</a></p>"
            ),
        ] {
            assert!(lobsters_comments_only_html(&html).is_none(), "{html}");
        }
        for md in [
            format!("Real prose.\n\n[Comments]({discussion})\n"),
            format!("See [Comments]({discussion}) for details.\n"),
            format!("```markdown\n[Comments]({discussion})\n```\n"),
            format!("[Discussion]({discussion})\n"),
            "[Comments](https://example.com/s/abc123)\n".into(),
        ] {
            assert!(clean_feed_body(&md, ARTICLE).is_none(), "{md}");
        }
    }

    #[test]
    fn trailing_hn_summary_bookkeeping_keeps_author_note_and_extracts_metadata() {
        // hnrss.org omits `Article URL:` when the submitter added an opening note and appends
        // `Comments URL: … Points: … # Comments: …` to the end of the summary.
        let mut front: FrontMatter = serde_yaml_ng::from_str(&format!(
            "title: Launch\nlink: {ARTICLE}\nsource: hacker-news\nfirst_seen: 2026-09-21T00:00:00Z\ncontent: extracted\n"
        ))
        .unwrap();
        front.summary = Some(format!(
            "Author here. Happy to answer questions. Comments URL: {COMMENTS} Points: 800 # Comments: 420"
        ));
        normalize_aggregator_metadata("Full extracted article body.\n", &mut front);
        assert_eq!(
            front.summary.as_deref(),
            Some("Author here. Happy to answer questions.")
        );
        assert_eq!(front.extra["comments_url"].as_str(), Some(COMMENTS));
        assert_eq!(front.extra["points"].as_u64(), Some(800));
        assert_eq!(front.extra["num_comments"].as_u64(), Some(420));

        // Neighboring case: trailing prose or an unknown discussion host stays untouched.
        assert!(
            split_trailing_discussion_metadata(&format!(
                "Note. Comments URL: {COMMENTS} Points: 800 and more text"
            ))
            .is_none()
        );
        assert!(
            split_trailing_discussion_metadata(
                "Note. Comments URL: https://example.com/item?id=1 Points: 800"
            )
            .is_none()
        );
    }

    #[test]
    fn aggregator_metadata_keeps_meaningful_feed_prose() {
        let prose = "A newly recovered puzzle design document.\n";
        for body in [
            format!("{}\n{prose}", bookkeeping()),
            format!("{prose}\n{}", bookkeeping()),
        ] {
            assert_eq!(clean_feed_body(&body, ARTICLE).unwrap().body, prose);
        }
    }

    #[test]
    fn aggregator_metadata_does_not_remove_prose_code_quotes_or_unrelated_urls() {
        let group = bookkeeping();
        for body in [
            format!("An explanation.\n\n{group}\nMore analysis.\n"),
            format!("```markdown\n{group}\n```\n"),
            group.lines().map(|line| format!("> {line}\n")).collect(),
            group.replace(COMMENTS, "https://publisher.example/item?id=12"),
            group.replace(ARTICLE, "https://publisher.example/other.pdf"),
            group.replace("120", "120 points discussed in this essay"),
        ] {
            assert!(clean_feed_body(&body, ARTICLE).is_none(), "{body}");
        }
    }
}
