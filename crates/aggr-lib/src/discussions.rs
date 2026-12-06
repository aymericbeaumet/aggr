//! Build-time discovery of conversations about an article. Lookups are cached outside the data
//! branch, bounded, concurrent, and strictly optional: provider misses and failures omit the
//! discussion link from that item's rendered context.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::cache::Namespace;
use crate::config::{NetworkConfig, NetworkProvider};
use crate::http;
use crate::model::{Item, normalize_link, sha1_hex};

const MAX_LOOKUPS: usize = 100;
const CONCURRENCY: usize = 8;
const FOUND_TTL: Duration = Duration::hours(24);
const EMPTY_BASE_DELAY: Duration = Duration::minutes(30);
const EMPTY_MAX_DELAY: Duration = Duration::days(7);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Found {
    pub url: String,
    pub score: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolutionSet(BTreeMap<String, Found>);

impl ResolutionSet {
    pub fn get(&self, provider: NetworkProvider, link: &str) -> Option<&Found> {
        self.0.get(&key(provider, link))
    }

    pub fn fingerprint(&self) -> String {
        sha1_hex(serde_json::to_vec(&self.0).unwrap_or_default())
    }

    fn insert(&mut self, provider: NetworkProvider, link: &str, found: Found) {
        self.0.insert(key(provider, link), found);
    }

    fn remove(&mut self, provider: NetworkProvider, link: &str) {
        self.0.remove(&key(provider, link));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    checked_at: DateTime<Utc>,
    found: Option<Found>,
    /// Consecutive exact-match misses. Old cache entries deserialize as zero and retry once.
    #[serde(default)]
    misses: u32,
}

enum Lookup {
    Found(Found),
    Empty,
    /// Credentials or platform access are unavailable; do not turn that into a negative cache.
    Unavailable,
}

struct Job {
    provider: NetworkProvider,
    link: String,
    cache: PathBuf,
    previous_misses: u32,
}

pub fn by_source(sources: &[crate::config::Source]) -> BTreeMap<String, Vec<NetworkConfig>> {
    sources
        .iter()
        .map(|source| (source.slug.clone(), source.discussions.clone()))
        .collect()
}

/// True when a lookup provider is enabled for some source, or for the site when nothing is
/// subscribed yet.
pub fn any_provider(defaults: &[NetworkConfig], sources: &[crate::config::Source]) -> bool {
    if sources.is_empty() {
        defaults.iter().any(|config| config.provider.is_some())
    } else {
        sources.iter().any(|source| {
            source
                .discussions
                .iter()
                .any(|config| config.provider.is_some())
        })
    }
}

fn has_provider(
    defaults: &[NetworkConfig],
    by_source: &BTreeMap<String, Vec<NetworkConfig>>,
) -> bool {
    defaults.iter().any(|config| config.provider.is_some())
        || by_source
            .values()
            .any(|configs| configs.iter().any(|config| config.provider.is_some()))
}

fn providers_for<'a>(
    defaults: &'a [NetworkConfig],
    by_source: &'a BTreeMap<String, Vec<NetworkConfig>>,
    slug: &str,
) -> impl Iterator<Item = NetworkProvider> + 'a {
    by_source
        .get(slug)
        .map(Vec::as_slice)
        .unwrap_or(defaults)
        .iter()
        .filter_map(|config| config.provider)
}

/// Reuse previous matches while dev refreshes its sources, without waiting for providers.
pub fn cached(
    defaults: &[NetworkConfig],
    by_source: &BTreeMap<String, Vec<NetworkConfig>>,
    items: &[Item],
    cache_root: &Path,
) -> ResolutionSet {
    let root = Namespace::Discussions.dir(cache_root);
    let mut out = ResolutionSet::default();
    for item in items {
        for provider in providers_for(defaults, by_source, &item.front.source) {
            if let Some(found) = read_cache(&cache_path(&root, provider, &item.front.link))
                .and_then(|entry| entry.found)
            {
                out.insert(provider, &item.front.link, found);
            }
        }
    }
    out
}

pub async fn resolve(
    defaults: &[NetworkConfig],
    by_source: &BTreeMap<String, Vec<NetworkConfig>>,
    items: &[Item],
    client: Arc<http::Client>,
    cache_root: &Path,
    now: DateTime<Utc>,
) -> Result<ResolutionSet> {
    if !has_provider(defaults, by_source) {
        return Ok(ResolutionSet::default());
    }
    let cache_root = Namespace::Discussions.dir(cache_root);
    std::fs::create_dir_all(&cache_root)
        .with_context(|| format!("creating {}", cache_root.display()))?;

    let mut ordered: Vec<_> = items.iter().collect();
    ordered.sort_by(|a, b| {
        b.created_at()
            .cmp(&a.created_at())
            .then_with(|| b.path.cmp(&a.path))
    });
    let mut seen = BTreeSet::new();
    let mut jobs = Vec::new();
    let mut out = ResolutionSet::default();
    for item in ordered {
        for provider in providers_for(defaults, by_source, &item.front.source) {
            let lookup_key = key(provider, &item.front.link);
            if !seen.insert(lookup_key) {
                continue;
            }
            let cache = cache_path(&cache_root, provider, &item.front.link);
            let cached = read_cache(&cache);
            if let Some(entry) = cached.as_ref() {
                // Keep cached matches when stale so items past MAX_LOOKUPS or transient refresh
                // failures retain their links instead of dropping them from .aggr-discussions.json.
                if let Some(found) = &entry.found {
                    out.insert(provider, &item.front.link, found.clone());
                }
                if cache_is_fresh(entry, now) {
                    continue;
                }
            }
            if jobs.len() < MAX_LOOKUPS {
                jobs.push(Job {
                    provider,
                    link: item.front.link.clone(),
                    cache,
                    previous_misses: cached.map_or(0, |entry| entry.misses),
                });
            }
        }
    }

    let semaphore = Arc::new(Semaphore::new(CONCURRENCY));
    let mut tasks = JoinSet::new();
    for job in jobs {
        let permit = Arc::clone(&semaphore).acquire_owned().await?;
        let client = Arc::clone(&client);
        tasks.spawn(async move {
            let _permit = permit;
            let result = lookup(job.provider, &job.link, &client).await;
            (job, result)
        });
    }
    while let Some(result) = tasks.join_next().await {
        let (job, result) = result.context("discussion lookup task stopped")?;
        match result {
            Ok(Lookup::Found(found)) => {
                if let Err(err) = write_cache(
                    &job.cache,
                    &CacheEntry {
                        checked_at: now,
                        found: Some(found.clone()),
                        misses: 0,
                    },
                ) {
                    log::debug!("discussion cache: {err:#}");
                }
                out.insert(job.provider, &job.link, found);
            }
            Ok(Lookup::Empty) => {
                out.remove(job.provider, &job.link);
                if let Err(err) = write_cache(
                    &job.cache,
                    &CacheEntry {
                        checked_at: now,
                        found: None,
                        misses: job.previous_misses.saturating_add(1),
                    },
                ) {
                    log::debug!("discussion cache: {err:#}");
                }
            }
            Ok(Lookup::Unavailable) => {}
            Err(err) => log::debug!(
                "{} discussion lookup for {} was omitted: {err:#}",
                job.provider.as_str(),
                job.link
            ),
        }
    }
    Ok(out)
}

fn key(provider: NetworkProvider, link: &str) -> String {
    format!("{}:{}", provider.as_str(), normalize_link(link))
}

fn cache_path(root: &Path, provider: NetworkProvider, link: &str) -> PathBuf {
    root.join(provider.as_str())
        .join(format!("{}.json", sha1_hex(normalize_link(link))))
}

fn read_cache(path: &Path) -> Option<CacheEntry> {
    let entry = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
    crate::cache::mark_used(path);
    Some(entry)
}

fn write_cache(path: &Path, entry: &CacheEntry) -> Result<()> {
    crate::cache::write(path, &serde_json::to_vec(entry)?)
        .with_context(|| format!("writing {}", path.display()))?;
    crate::cache::mark_used(path);
    Ok(())
}

fn cache_is_fresh(entry: &CacheEntry, now: DateTime<Utc>) -> bool {
    let ttl = if entry.found.is_some() {
        FOUND_TTL
    } else {
        empty_retry_delay(entry.misses)
    };
    now.signed_duration_since(entry.checked_at) < ttl
}

/// Deterministic exponential retry: 30m, 1h, 2h, …, capped at seven days. A zero count comes
/// from the old cache schema and expires immediately so it enters the new schedule.
fn empty_retry_delay(misses: u32) -> Duration {
    if misses == 0 {
        return Duration::zero();
    }
    let exponent = misses.saturating_sub(1).min(31);
    let minutes = EMPTY_BASE_DELAY
        .num_minutes()
        .checked_shl(exponent)
        .unwrap_or(i64::MAX)
        .min(EMPTY_MAX_DELAY.num_minutes());
    Duration::minutes(minutes)
}

async fn lookup(provider: NetworkProvider, link: &str, client: &http::Client) -> Result<Lookup> {
    match provider {
        NetworkProvider::HackerNews => hacker_news(link, client).await,
        NetworkProvider::Reddit => reddit(link, client).await,
        NetworkProvider::X => x(link, client).await,
    }
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    url: &Url,
    headers: &[(String, String)],
    client: &http::Client,
) -> Result<T> {
    let response = client
        .get(http::Request {
            url,
            headers,
            etag: None,
            last_modified: None,
        })
        .await?;
    let http::Response::Ok(body) = response else {
        anyhow::bail!("unexpected not-modified response")
    };
    serde_json::from_slice(&body.bytes).context("parsing discussion response")
}

#[derive(Deserialize)]
struct HackerNewsResponse {
    #[serde(default)]
    hits: Vec<HackerNewsHit>,
}

#[derive(Deserialize)]
struct HackerNewsHit {
    #[serde(rename = "objectID")]
    id: String,
    url: Option<String>,
    #[serde(default)]
    points: i64,
}

async fn hacker_news(link: &str, client: &http::Client) -> Result<Lookup> {
    let mut url = Url::parse("https://hn.algolia.com/api/v1/search")?;
    url.query_pairs_mut()
        .append_pair("query", link)
        .append_pair("tags", "story")
        .append_pair("restrictSearchableAttributes", "url")
        .append_pair("hitsPerPage", "50");
    let response: HackerNewsResponse = get_json(&url, &[], client).await?;
    Ok(best_hacker_news(link, response.hits)
        .map(Lookup::Found)
        .unwrap_or(Lookup::Empty))
}

fn best_hacker_news(link: &str, hits: Vec<HackerNewsHit>) -> Option<Found> {
    let wanted = normalize_link(link);
    hits.into_iter()
        .filter(|hit| {
            hit.url
                .as_deref()
                .is_some_and(|candidate| normalize_link(candidate) == wanted)
        })
        .max_by_key(|hit| hit.points)
        .map(|hit| Found {
            url: format!("https://news.ycombinator.com/item?id={}", hit.id),
            score: hit.points,
        })
}

#[derive(Deserialize)]
struct RedditResponse {
    data: RedditListing,
}

#[derive(Deserialize)]
struct RedditListing {
    #[serde(default)]
    children: Vec<RedditChild>,
}

#[derive(Deserialize)]
struct RedditChild {
    data: RedditPost,
}

#[derive(Deserialize)]
struct RedditPost {
    url: Option<String>,
    permalink: String,
    #[serde(default)]
    score: i64,
}

async fn reddit(link: &str, client: &http::Client) -> Result<Lookup> {
    let mut url = Url::parse("https://www.reddit.com/search.json")?;
    url.query_pairs_mut()
        .append_pair("q", &format!("url:{link}"))
        .append_pair("sort", "top")
        .append_pair("t", "all")
        .append_pair("limit", "25")
        .append_pair("raw_json", "1");
    let response: RedditResponse = get_json(&url, &[], client).await?;
    Ok(best_reddit(link, response.data.children)
        .map(Lookup::Found)
        .unwrap_or(Lookup::Empty))
}

fn best_reddit(link: &str, children: Vec<RedditChild>) -> Option<Found> {
    let wanted = normalize_link(link);
    children
        .into_iter()
        .map(|child| child.data)
        .filter(|post| {
            post.url
                .as_deref()
                .is_some_and(|candidate| normalize_link(candidate) == wanted)
        })
        .max_by_key(|post| post.score)
        .map(|post| Found {
            url: format!(
                "https://www.reddit.com{}",
                if post.permalink.starts_with('/') {
                    post.permalink
                } else {
                    format!("/{}", post.permalink)
                }
            ),
            score: post.score,
        })
}

#[derive(Deserialize)]
struct XResponse {
    #[serde(default)]
    data: Vec<XPost>,
}

#[derive(Deserialize)]
struct XPost {
    id: String,
    #[serde(default)]
    public_metrics: XMetrics,
}

#[derive(Default, Deserialize)]
struct XMetrics {
    #[serde(default)]
    like_count: i64,
    #[serde(default)]
    retweet_count: i64,
    #[serde(default)]
    quote_count: i64,
    #[serde(default)]
    reply_count: i64,
}

impl XMetrics {
    fn score(&self) -> i64 {
        self.like_count + self.retweet_count + self.quote_count + self.reply_count
    }
}

async fn x(link: &str, client: &http::Client) -> Result<Lookup> {
    let Some(token) = std::env::var("X_BEARER_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
    else {
        return Ok(Lookup::Unavailable);
    };
    let mut url = Url::parse("https://api.x.com/2/tweets/search/recent")?;
    url.query_pairs_mut()
        .append_pair("query", &format!("url:\"{link}\""))
        .append_pair("max_results", "100")
        .append_pair("tweet.fields", "public_metrics");
    let headers = vec![("Authorization".into(), format!("Bearer {token}"))];
    let response: XResponse = get_json(&url, &headers, client).await?;
    Ok(response
        .data
        .into_iter()
        .max_by_key(|post| post.public_metrics.score())
        .map(|post| {
            Lookup::Found(Found {
                url: format!("https://x.com/i/web/status/{}", post.id),
                score: post.public_metrics.score(),
            })
        })
        .unwrap_or(Lookup::Empty))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_resolution_reuses_matches_even_after_their_refresh_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let link = "https://example.test/article";
        let found = Found {
            url: "https://news.ycombinator.com/item?id=42".into(),
            score: 42,
        };
        write_cache(
            &cache_path(
                &Namespace::Discussions.dir(dir.path()),
                NetworkProvider::HackerNews,
                link,
            ),
            &CacheEntry {
                checked_at: now - Duration::days(7),
                found: Some(found.clone()),
                misses: 0,
            },
        )
        .unwrap();
        let config =
            crate::config::Config::parse("[defaults]\ndiscussions = [\"hackernews\"]\n").unwrap();
        let item = Item {
            path: "items/blog/article".into(),
            front: crate::model::FrontMatter {
                link: format!("{link}?utm_source=feed"),
                ..Default::default()
            },
            body: String::new(),
        };
        let resolutions = cached(
            &config.defaults.discussions,
            &BTreeMap::new(),
            std::slice::from_ref(&item),
            dir.path(),
        );
        assert_eq!(
            resolutions.get(NetworkProvider::HackerNews, link),
            Some(&found)
        );
        assert!(
            cached(
                &[],
                &BTreeMap::new(),
                std::slice::from_ref(&item),
                dir.path()
            )
            .get(NetworkProvider::HackerNews, link)
            .is_none()
        );
        assert!(
            cached(
                &config.defaults.discussions,
                &BTreeMap::new(),
                &[],
                dir.path()
            )
            .get(NetworkProvider::HackerNews, link)
            .is_none()
        );
    }

    #[test]
    fn hn_requires_an_exact_normalized_link_and_uses_the_highest_score() {
        let hits = vec![
            HackerNewsHit {
                id: "wrong".into(),
                url: Some("https://example.com/other".into()),
                points: 999,
            },
            HackerNewsHit {
                id: "low".into(),
                url: Some("http://www.example.com/post/?utm_source=x".into()),
                points: 4,
            },
            HackerNewsHit {
                id: "high".into(),
                url: Some("https://example.com/post".into()),
                points: 42,
            },
        ];
        assert_eq!(
            best_hacker_news("https://example.com/post#section", hits),
            Some(Found {
                url: "https://news.ycombinator.com/item?id=high".into(),
                score: 42,
            })
        );
    }

    #[test]
    fn misses_retry_on_a_deterministic_exponential_schedule() {
        let now = Utc::now();
        let first_miss = CacheEntry {
            checked_at: now - Duration::minutes(29),
            found: None,
            misses: 1,
        };
        let hit = CacheEntry {
            checked_at: now - Duration::hours(7),
            found: Some(Found {
                url: "https://example.com".into(),
                score: 1,
            }),
            misses: 0,
        };
        assert!(cache_is_fresh(&first_miss, now));
        assert!(!cache_is_fresh(
            &CacheEntry {
                checked_at: now - Duration::minutes(30),
                ..first_miss
            },
            now
        ));
        assert!(cache_is_fresh(&hit, now));
        assert_eq!(empty_retry_delay(1), Duration::minutes(30));
        assert_eq!(empty_retry_delay(2), Duration::hours(1));
        assert_eq!(empty_retry_delay(3), Duration::hours(2));
        assert_eq!(empty_retry_delay(32), Duration::days(7));
    }

    #[test]
    fn old_negative_cache_entries_retry_immediately() {
        let now = Utc::now();
        let entry: CacheEntry = serde_json::from_value(serde_json::json!({
            "checked_at": now,
            "found": null
        }))
        .unwrap();
        assert_eq!(entry.misses, 0);
        assert!(!cache_is_fresh(&entry, now));
    }

    #[test]
    fn reddit_requires_an_exact_normalized_link_and_uses_the_highest_score() {
        let post = |url: &str, permalink: &str, score| RedditChild {
            data: RedditPost {
                url: Some(url.into()),
                permalink: permalink.into(),
                score,
            },
        };
        let children = vec![
            post("https://example.com/elsewhere", "/r/rust/wrong", 900),
            post(
                "http://www.example.com/post/?utm_source=reddit",
                "r/rust/low",
                3,
            ),
            post("https://example.com/post", "/r/programming/high", 81),
        ];
        assert_eq!(
            best_reddit("https://example.com/post#comments", children),
            Some(Found {
                url: "https://www.reddit.com/r/programming/high".into(),
                score: 81,
            })
        );
    }

    #[test]
    fn x_engagement_score_includes_every_public_metric() {
        assert_eq!(
            XMetrics {
                like_count: 5,
                retweet_count: 3,
                quote_count: 2,
                reply_count: 1,
            }
            .score(),
            11
        );
    }

    #[test]
    fn resolution_fingerprint_is_stable_and_lookup_uses_normalized_urls() {
        let mut first = ResolutionSet::default();
        first.insert(
            NetworkProvider::HackerNews,
            "http://www.example.com/a/?utm_source=x",
            Found {
                url: "https://news.ycombinator.com/item?id=1".into(),
                score: 5,
            },
        );
        assert_eq!(
            first
                .get(NetworkProvider::HackerNews, "https://example.com/a")
                .unwrap()
                .score,
            5
        );
        assert_eq!(first.fingerprint(), first.fingerprint());
    }

    #[tokio::test]
    async fn stale_cached_discussions_survive_lookup_cap_and_unavailable_providers() {
        let cache = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let stale = now - Duration::days(3);
        let cache_root = Namespace::Discussions.dir(cache.path());
        let mut items = Vec::new();
        for idx in 0..=MAX_LOOKUPS {
            let link = format!("https://example.com/post-{idx}");
            let found = Found {
                url: format!("https://x.com/i/status/{idx}"),
                score: idx as i64 + 1,
            };
            write_cache(
                &cache_path(&cache_root, NetworkProvider::X, &link),
                &CacheEntry {
                    checked_at: stale,
                    found: Some(found),
                    misses: 0,
                },
            )
            .unwrap();
            items.push(crate::model::Item {
                path: format!("items/blog/2026/09/2026-09-01-post-{idx:03}.md"),
                front: crate::model::FrontMatter {
                    title: format!("Post {idx}"),
                    link,
                    source: "blog".into(),
                    published: Some(stale - Duration::minutes((MAX_LOOKUPS - idx) as i64)),
                    ..Default::default()
                },
                body: String::new(),
            });
        }
        let config = crate::config::Config::parse("[defaults]\ndiscussions = [\"x\"]\n").unwrap();
        let client =
            Arc::new(crate::http::Client::new(&crate::config::FetchConfig::default()).unwrap());
        // Without X_BEARER_TOKEN, queued lookups return Lookup::Unavailable and the oldest item
        // sits past MAX_LOOKUPS; every cached link must survive in the resolved set.
        let resolved = resolve(
            &config.defaults.discussions,
            &BTreeMap::new(),
            &items,
            client,
            cache.path(),
            now,
        )
        .await
        .unwrap();
        for idx in 0..=MAX_LOOKUPS {
            let link = format!("https://example.com/post-{idx}");
            let found = resolved
                .get(NetworkProvider::X, &link)
                .unwrap_or_else(|| panic!("lost cached match for {link}"));
            assert_eq!(found.url, format!("https://x.com/i/status/{idx}"));
        }
    }
}
