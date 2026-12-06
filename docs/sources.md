# Configuring sources

Only write values you want to change. The commented
[`config.default.toml`](../config.default.toml) is the complete configuration reference and the
single source of truth for every default.

## Source tables

An ordinary website URL is usually enough. Each `[[sources]]` table has a `url` field and can
appear between any other TOML sections:

```toml
[site]
title = "My reads"

[[sources]]
url = "https://blog.rust-lang.org"
name = "Rust Blog"
labels = ["rust", "language"]

[[sources]]
category = "programming"
url = """
https://example.com
https://example.org/blog
"""

[defaults]
content_download_strategy = "feed"

[[sources]]
category = "science"
url = ["https://example.net", "https://example.edu/news"]
```

`url` accepts a string, a multiline string, or an array of strings, including multiline
strings within an array. All forms share one normalization path: split lines, remove a trailing
comment beginning with exactly ` #`, trim whitespace, discard empty entries, then parse and expand
sources. `https://example.com/feed#section` retains its hash; `https://example.com/feed # note`
removes the comment. Use another `[[sources]]` table to start a group with different options.

The table's options apply to every source it expands. Collections inherit these defaults unless
their entries set explicit options. Complete source tables can be mixed with other sections
anywhere in the file; their fields must stay inside their own table.

All forms reduce to the same source model before validation and discovery, using the same
global defaults, `${ENV}` expansion, collection expansion, and deduplication. Sources are expanded
in declaration order, with the first declaration of an equivalent endpoint winning.

## Defaults

`[defaults]` accepts every `[[sources]]` option. A source table overrides the same key.
Labels combine. A source replaces a request header that uses the same name. `discussions` replaces the whole list. `discussions = []` turns
discussion links off for that source. `collection` applies only to the entry that omits it
and is not copied onto the feeds it expands.

`branch` and `sources` apply only to aggr repositories. `sources = []` on an aggr source
keeps every upstream source and clears a default filter. An explicit `[defaults] slug` is
copied onto every source that does not set one, so those sources then share a slug and
validation fails.

```toml
[defaults]
discussions = ["hackernews", "reddit"]
labels = ["reading"]

[[sources]]
url = "https://example.com/feed"
discussions = ["reddit"]
```

Built-in discussions are `hackernews`, `reddit`, and `x`. A custom search is a `{ name, url }`
table; `{url}` and `{title}` are URL-encoded. The old `[[networks]]` tables are rejected.

## Source names in URLs

Each source gets a directory under `sources/`, named after its `slug`. Set `slug` to choose it;
otherwise it comes from the source's `name`, and failing that from its canonical name: the
publisher's domain, since everything under one domain is normally the same publisher.

```toml
[[sources]]
url = "https://www.example.com/blog/feed.xml"   # -> sources/example-com/
```

Some hosts carry thousands of unrelated publishers, so there the account's path is part of who is
publishing and stays in the name. That list lives in `crates/aggr-lib/src/platform.rs` and covers YouTube, X,
GitHub, GitLab, Codeberg, Reddit, Medium, Bluesky, Twitch, Vimeo and SoundCloud, the podcast
catalogs (Spotify, Apple Podcasts, Pocket Casts, Overcast, Castbox), and the `@handle` convention
on any host. Each platform is named by its own domain, so a short, mobile or regional alias resolves
to it: `youtu.be` and `m.youtube.com` are `youtube.com`, `open.spotify.com` is `spotify.com`, and
`pca.st` is `pocketcasts.com`.

```toml
[[sources]]
url = "https://www.youtube.com/@SomeChannel"    # -> sources/youtube-com-somechannel/

[[sources]]
url = "https://open.spotify.com/show/abc123"    # -> sources/spotify-com-show-abc123/
```

A platform's own pages are not accounts, so a link to one reads as the platform alone:
`medium.com/p/<id>`, `x.com/i/web/status/<id>`, `twitch.tv/videos/<id>` and a Vimeo video's
`vimeo.com/<number>` are all published by their host rather than by a member named `p`, `i` or
`videos`. Those routes are copied from what each platform publishes, never guessed:
GitLab's and Forgejo's reserved-name lists in their own source, the top-level paths of the other
platforms' `robots.txt`, and the platform's API documentation where it names a content path
robots.txt leaves out. A robots.txt also blocks individual members, so any entry that serves a
profile stays an account. `crates/aggr-lib/src/platform/reserved.rs` records each list's source and what was
dropped from it. A route missing from those sources still reads as an account, which is the
safer mistake: a guessed route would quietly fold a real publisher into its host.

A catalog names its shows with identifiers nobody reads, so the reader sees the show's own title
in that slot (`spotify.com/underscore`) while the identity underneath stays the real path.

Two feeds from one publisher arrive at the same name, so the path that differs is added to tell
them apart (`example-com` and `example-com-notes`). Set `slug` yourself when you want a specific
name; the same slug written twice is an error rather than something aggr renames for you.

The same canonical name labels each item's publisher in the reader, read from the article's own URL
rather than from whichever subscription carried it: a repository release reads
`github.com/torvalds` whether you follow the repository or found it in another feed. A YouTube watch
URL is the one link that cannot carry its account, so aggr takes the channel from the page it
already downloads and keeps it with the item; items archived before that read `youtube.com` until
they are fetched again.

## How a URL is resolved

aggr tries the URL as a feed, follows RSS/Atom/JSON Feed discovery metadata, probes the
conventional endpoints under that section (`feed.xml`, `rss.xml`, `atom.xml`, `index.xml`, `feed`,
`rss`), the nested shapes some sites use instead (`feed/rss`, `feed/atom`, `rss/all.rss`), and
with `content_download_strategy = "article"` falls back to conservative article discovery on the page itself. A page that redirects to
another origin leaves the subscribed origin's endpoints in the probe set: a status page moving to a
status app does not move the feed. At an origin root that has answered nothing, the sections a site
keeps its writing under (`/blog`, `/posts`, `/news`) are the last thing tried.

A listing that is only the page it came from is not accepted as a listing. A single-page app
answers every path with its own shell, so card extraction reports one "article" that is the page
itself; before believing that, aggr probes the conventional endpoints and prefers any feed that
parses. `aggr check` says which it was, so a feed that quietly became a shell reads as
`2 item(s) (extracted)` rather than as health. A section URL
is treated as a directory, so `https://example.com/blog` and `https://example.com/blog/` probe the
same endpoints. With article capture, a discovered feed that publishes no entries can fall back to the listing.
The endpoint that answered is remembered, so the probe happens once per source.

The default `[defaults] content_download_strategy = "feed"` uses feed content without original-page extraction,
transcript downloads, or optional recording-duration probes. Discovery can request a site's HTML
to find a feed, but a source without a usable feed reports a failure instead of scraping an article
listing. Some feeds provide only summaries; the reader keeps the original link. Set
`content_download_strategy = "article"` globally or on a source to permit HTML discovery and full article extraction.

## Upgrading from 1.12 to 2.0

Version 2 changes the configuration schema. Version 1.12.0 uses the keys in the left column;
version 2 uses those on the right, both in `[defaults]` and in individual `[[sources]]` tables.
The old keys are configuration errors in version 2.

| Version 1.12 | Version 2 |
| --- | --- |
| `content = "light"` | `content_download_strategy = "feed"` |
| `content = "heavy"` | `content_download_strategy = "article"` |
| `media = "remote"` | `media_download_strategy = "remote"` |
| `media = "compressed"` or `{ mode = "compressed", quality = 72, max_axis = 1600 }` | `media_download_strategy` with the same value |
| `media = "local"` | `media_download_strategy = "original"` |
| `max_items` | `count_max` |
| `max_bytes` | `size_max` (integer bytes or a size such as `"1GB"`) |
| `[site.preferences]` | `[preferences]` |
| `[site.identity]` | `[identity]` |
| `[[networks]]` tables | `discussions` list under `[defaults]` or a `[[sources]]` table |

For example, replace `[[networks]]` tables with `discussions = ["hackernews", "reddit"]`.
A custom network becomes `{ name = "Lobsters", url = "https://lobste.rs/search?q={url}" }`
inside that list. Put inherited discussions in `[defaults]`; a source's `discussions` replaces
the whole list. Remove `[site.params]`: version 2 no longer accepts it. `max_age_days`, `since`,
`[fetch]` transport settings, and `[store]` settings keep their names.

The default limits remain **250 items, 730 days, and 1 GB of retained article files per feed**.
Sync removes excess articles and their companions from the current tree in ordinary commits;
Git history remains. To keep an unbounded current archive, set `count_max = 0`,
`max_age_days = 0`, `size_max = 0`, and clear any `since` cutoff. To retain full article extraction
and original media, choose `content_download_strategy = "article"` and
`media_download_strategy = "original"`. Sources override each field independently; see
[storage limits](storage.md) for cleanup and recovery behavior.

Update a GitHub instance's reusable workflow reference from `@v1` to `@v2` when migrating its
configuration. The `@v1` channel continues to select version 1 binaries and cannot read the
version 2 schema; `@v2` selects published version 2 binaries. See [hosting](hosting.md).

## Capture defaults and per-source limits

`[defaults]` selects content, media and retained-corpus limits. The same keys on a `[[sources]]`
table override only those values for its feed or expanded source group:

```toml
[defaults]
content_download_strategy = "feed"
media_download_strategy = "remote"
count_max = 250
max_age_days = 730
size_max = 1000000000
# since = "2026-01-01"

[[sources]]
url = "https://example.com/feed.xml"
content_download_strategy = "article"
media_download_strategy = "original"
count_max = 100

[[sources]]
url = "https://history.example/feed.xml"
max_age_days = 0
since = false
```

Limits apply per feed, including repository sources: count, age and total retained bytes, with
article companions included in the byte total. They bound which items are admitted and retained;
they are not a per-run batch size. Candidates outside the count or date limits are skipped before
expensive article and media work. Zero disables the corresponding numeric limit. An absolute
`since` date and `max_age_days` both apply, using the newer cutoff; `since = false` clears an
inherited absolute date without changing the relative-age limit.

Reducing a limit can remove items and companions from the current data tree in ordinary commits.
Historical Git objects remain. These corpus limits are independent of the generated site's
`[site] build_max_bytes` and disposable `[cache]` limits. `[fetch]` configures transport, including
concurrency, request timeouts and retries.

Articles are deduplicated across sources by normalized original URL, so following both Hacker
News and a publisher keeps one copy. Existing archived duplicates appear once in the reader;
their previous item URLs redirect to the selected copy.

Ordinary remote feed/page URLs are resolved without config-time downloads. Remote `.toml`, `.opml`,
and `.txt` paths expand automatically. For an opaque collection endpoint, add `collection = true`
to its `[[sources]]` table. This flag is not inherited by the contained sources.

## Keeping an archive current with aggr itself

Two different things can be out of date. Items the source still lists are re-fetched by
`sync --refresh` using the current content and media policies. Items the source has stopped listing
are improved automatically during sync: changed extraction code or inputs re-derive bodies from
complete retained HTML companions, so cleanup added in a later release reaches the archive
without extra requests. Both paths can replace body edits and write ordinary commits only when
archive bytes change.

Automatic reprocessing recovers anything still present in the retained HTML. It cannot recover content that
article extraction discarded before storing — that needs the original page, and so needs the item
to be listed again.

## Podcasts and video

Public show URLs work for Apple Podcasts, Spotify, Deezer, YouTube, SoundCloud, Podbean,
Buzzsprout, Spreaker, Acast, Libsyn, and Simplecast. They resolve to publisher RSS where available.
Spotify and Deezer can discover a full publisher feed through Apple's public catalog, verifying
show identity and matching episodes before using it. Article capture can use public episode listings
when no feed is available. Podcast enclosures play inside articles and keep playing while you move
through the reader, as does a native video or a YouTube, Vimeo, or Twitch player once it has
started. See [podcast sources](podcasts.md) for accepted
URLs and provider limits. Episode text and artwork are archived; audio/video playback is not
available offline through these adapters.

YouTube videos use their feed descriptions instead of article extraction. YouTube Shorts links
are always excluded, including from other feeds and mirrored archives, with no setting to enable
them. Previously archived Shorts are omitted when the site is rebuilt.

With article capture, YouTube articles also include a timed transcript when the public video page
advertises accessible captions. Timestamp links open the video at that point. Captions are grouped
into short readable paragraphs and fetched directly from YouTube, with no third-party transcript
service or credentials. Videos without accessible captions retain their description and preview;
YouTube may withhold or rate-limit captions. Feed capture does not request video pages or transcripts.

## What extraction keeps

Extraction retains article images, figure captions, inline links, footnotes, tables, and code
indentation, with syntax colors for recognized code languages. A code block whose language cannot
be determined is left unlabeled rather than guessed at. Cleanup that only needs the stored
Markdown is reapplied on every build, so an archive written by an older release reads correctly;
cleanup that needs the original HTML reaches an existing item through automatic reprocessing during sync. Custom source
headers stay on the configured origin; redirected or linked article and image requests on other
origins do not receive those headers.

With article capture, a public ActivityPub/Mastodon status is expanded into its public same-author
self-reply thread when the page advertises ActivityStreams data. Parent and reply traversal stays
on the status origin, is tightly bounded, and falls back to ordinary article extraction if the
server withholds or rejects any required data. X/Twitter status links use publicly available
xcancel pages to collect the author's replies, with original links pointing to `x.com`. Posts and
their media keep their original order and read as one article: no separators, per-post links, or
trailing thread counters such as `(1/3)`. The original link in the article metadata reaches the
thread; unavailable continuations are logged. See [public threads](interoperability.md#public-threads).

## Media

`media_download_strategy` controls body images, previews and PDF companions together, globally and per source:

| Value | What is retained |
| --- | --- |
| `"remote"` | Default. Publisher URLs remain remote; no media bytes are downloaded. |
| `"original"` | Stores media locally: exact supported raster originals, small previews and bounded PDF companions. |
| `"compressed"` | Stores media locally: bounded image masters, small previews and bounded PDF companions. |

```toml
[defaults]
media_download_strategy = "original"

[[sources]]
url = "https://blog.rust-lang.org"

[[sources]]
url = "https://example.com/feed.xml"
media_download_strategy = "remote"

[[sources]]
url = "https://heavy.example/feed.xml"
media_download_strategy = { mode = "compressed", quality = 60, max_axis = 1280 }
```

### Progressive JPEG publication

Remote media remains the default. When local preservation is enabled, eligible images and opaque
previews publish as progressive JPEGs by default. Set `media_image_format = "original"` to keep
lossless WebP renditions and exact published masters instead:

```toml
[defaults]
media_download_strategy = "original"

[site]
media_image_format = "progressive-jpeg" # default; set "original" for lossless copies
```

`media_image_format` defaults to `"progressive-jpeg"`. It changes published copies, never archived
masters, and does not download remote images during rendering. Use `sync --backfill-media` to fill
missing media in an existing archive after enabling preservation.

Eligible opaque, 8-bit still images use progressive JPEG at quality 85, with responsive sizes.
For full-resolution publication, masters above 32 megapixels keep their original bytes with
bounded responsive JPEG copies.
Older images eligible for publication compression and `media_download_strategy = "compressed"`
masters use progressive JPEG at quality 72 and a 1,600-pixel bound.
A replacement is used only when smaller; transparency, animations, embedded color profiles,
high-bit-depth images and AVIF keep their existing bytes. Opaque previews encode directly as
progressive JPEG while transparent previews stay lossless WebP.
Derived copies live in a bounded disposable cache. Their published URLs include a content hash,
so unchanged bytes keep their URL and changed bytes get a new one. Publisher-hosted images remain
under the publisher's caching policy.

### Article images

A compressed master is resized to fit `max_axis` with the same high-quality filter the renditions
use, then encoded as JPEG at `quality`; transparency is kept as PNG rather than flattened onto a
background, and an animation stays an animation. `quality` accepts 1-100 and `max_axis` accepts
320-8192, defaulting to 72 and 1600 —
the same bounds a release build applies to older articles' published media, so a compressed archive
already holds the image the site would publish. The reduced copy is kept only when it is actually
smaller than the response it replaces.

Compression can reduce media-heavy archives. It is lossy: the publisher's exact bytes are not
kept, so a later `"original"` run cannot restore discarded detail. Changing these values leaves
archived files untouched. The effective policy controls both new
captures and publication: remote mode skips existing local companions too. Use
`sync --backfill-media` after opting into preservation to fill missing media while keeping retained
bodies and hand edits. Per-feed limits apply before and after backfill; newly saved media can cause
older article families to be removed when the configured byte limit is exceeded.

Under `"original"`, for every accepted JPEG, PNG, GIF, or WebP image, aggr keeps the exact publisher
response as the master. With the default publication format, when the bounded publication budget
permits it, safe static
8-bit images also get responsive
320, 640, 960, 1280, and 1600-pixel renditions where useful, plus a full-width rendition. These
are resized once with a high-quality filter, encoded as lossless WebP, then decoded and
pixel-compared before aggr offers them to the browser. The exact master always remains the
fallback, so choosing a smaller rendition introduces no lossy compression and a high-density
display is never forced to upscale it. A rendition is retained only when it is smaller than the
master. These derived files are cached locally and never newly committed to the archive. Masters
above 32 megapixels skip the full-width encode and pair bounded responsive copies
with the original as the largest candidate; an existing WebP master is not duplicated.

Animated GIF/WebP, images with an ICC color profile, and high-bit-depth images keep only their
exact master, with no renditions.

Under `"compressed"`, an animated GIF wider or taller than `max_axis` is resized and re-encoded as a
GIF, keeping its frames, their timing, and the loop the original asked for. An animation that
already fits usually keeps its exact bytes: publishers' GIFs are frame-differenced, and
re-encoding composites every frame again, which tends to cost more than it saves. The comparison
is made per image and the smaller result wins, so compaction never grows an animation. Animations
longer than 400 frames are left alone rather than spend a re-encode on every frame.

Expect little from `"compressed"` on a long animation that is heavy in bytes but modest in
dimensions; what shrinks it is a smaller `max_axis`, not a lower `quality`, which JPEG uses and
GIF does not. The images a compressed archive cannot reduce at all, and therefore still stores as
publisher bytes, are color-managed and high-bit-depth originals, animated WebP and APNG, which
aggr can decode but not write, and AVIF, which it archives without decoding.

SVG diagrams become passive local PNGs with a bundled font; scripts, external images,
and embedded resources are ignored, and original SVG markup is never published. Other unsupported or
invalid media also keeps its safe publisher URL. Image work is failure isolated: a timeout,
decode error, size rejection, or failed download never prevents the article from being saved.

Every local image gets an inline ThumbHash preview at build time, visible before scripts or image
requests finish. Ordinary sync/build/dev runs repair missing images in retained articles, reuse
existing masters, and retry failed downloads after an hour.

Acquisition is intentionally bounded per article: at most 1,024 candidates are inspected and 512
images retained; one response or rendition may use at most 32 MiB; downloaded and retained media
each have a 256 MiB cumulative budget; and decoded images may not exceed 200 megapixels or 24,000
pixels on either axis. SVG parsing accepts up to 2 MiB and 20,000 XML nodes, rasterized to at most
1,600 pixels per axis. Decoding runs one article image at a time with a 15-second per-image
limit. These media limits are conservative implementation safeguards rather than configuration
knobs.

Rendered pages use intrinsic dimensions and an inline ThumbHash preview to avoid layout jumps.
The first body image loads eagerly at high priority; later images use native lazy loading and
asynchronous decoding. Local files are content-addressed and immutable. In the PWA, media for the
selected recent articles is downloaded with every retained image rendition into a dedicated cache;
other local media enters a bounded cache after a successful view. Preferences reports an article
ready only when its full retained resource set is saved. A publisher-hosted fallback is never
guaranteed offline.

Use `sync --backfill-media` to fill missing media after choosing original or compressed capture.
Exact raster masters increase the append-only data branch and Git history, and normal retention
cannot reclaim historical objects; `"compressed"` bounds how fast that grows, but cannot shrink what
earlier runs already committed. Before publishing an archive, make sure storing and
redistributing a source's images is compatible with its terms and your local law. Use
`media_download_strategy = "remote"` for sources whose media you should not retain.

## Previews

With `media_download_strategy = "remote"`, aggr records a safe publisher URL, alternative text and available
thumbnail dimensions without downloading image bytes. The browser loads the thumbnail lazily.
Unknown geometry uses a stable fallback; remote pictures have no generated ThumbHash. An older
capture without a saved publisher thumbnail URL can omit its thumbnail.

With `media_download_strategy = "original"` or `"compressed"`, aggr creates a suitable preview at most 256 pixels per
side, with validated dimensions and an inline placeholder. A matching retained body image is
reused. Missing previews never prevent article capture. `sync --backfill-media` fills missing
opted-in previews without replacing existing thumbnails or article bodies.

## PDF companions and offline publication

`media_download_strategy = "remote"` keeps the publisher PDF URL without retaining document bytes. `original` and
`compressed` both store media locally and preserve exact bounded PDF companions; compression applies to images.

For a reader with local resources, choose original or compressed media, sync or backfill those
resources, then use `aggr build --hermetic`. That command makes no network requests and refuses
publication when a required asset is missing. Live video, audio and interactive embeds become
links. `build --offline` also makes no requests but permits publisher-hosted resources in the
resulting reader. See [commands](commands.md) and [storage](storage.md).

## Collections

The same `url` field also accepts local paths and remote URLs for aggr TOML, OPML subscription
lists, newline-separated URL lists, RSS, Atom, and JSON Feed. aggr detects the format from the
resource's content. A feed document registers one source; a collection expands into its listed
sources at that position. The table's options become defaults for those sources:

```toml
# aggr.toml
[[sources]]
url = ["./aggr-ai.toml", "./subscriptions.opml", "./feeds.txt"]
category = "ai"
```

```toml
# aggr-ai.toml
[[sources]]
url = """
https://www.anthropic.com/news
https://openai.com/news
"""

[[sources]]
url = "https://example.com/research.xml"
category = "research" # an explicit category wins
```

Local paths resolve relative to the file that names them. Local globs and direct HTTP(S) URLs
are supported. Link to the repository's `aggr.toml` file explicitly; GitHub-hosted configs can use
relative wildcards just like local ones. Collections and feeds can share a table:

```toml
[[sources]]
url = """
https://github.com/aymericbeaumet/aggr-instance/blob/main/aggr.toml
https://example.com/subscriptions.opml
https://example.org/feed.xml
"""
category = "community"

[[sources]]
url = "https://github.com/owner/reader/blob/main/topics/*.toml"
```

Expansion is deterministic and cycle-safe: resources and equivalent source endpoints are loaded
once, in declaration order, with the first declaration winning. Missing, malformed, and unsupported
collections warn and are skipped. By default, a remote collection may expand only relative paths
on the same HTTP origin—and, for GitHub URLs, within the same repository. Its feed and website
entries may use other origins. The trusted root can opt into broader collection chains with
`[fetch] allow_remote_source_chains = true`. GitHub requests automatically use `GITHUB_TOKEN` or
`GH_TOKEN` when present; a private repository must grant that token read access.

Remote collections are live configuration dependencies, not part of the append-only data branch.
Pin their revision, or vendor them into the primary branch, if rebuilding the same site later
matters. Custom domains, network links, headers/secrets, PWA controls, retention, and all
other options are documented directly in [`config.default.toml`](../config.default.toml).

## Copying another aggr instance

An aggr instance can be a source for another one. The copied items keep their ultimate original
URLs and gain provenance pointing to the instance they came through. If both instances already
follow the same article, URL deduplication keeps one local copy.

Use the repository URL; HTTPS, SSH, and `git@host:path` clone addresses are recognized:

```toml
[[sources]]
url = "https://github.com/friend/reads"
category = "friends"
```

For example, an SSH clone URL can name the same source:

```toml
[[sources]]
url = "git@github.com:friend/reads.git"
branch = "aggr"
category = "friends"
```

Equivalent GitHub URL spellings share one source identity. For a custom Git host, use an explicit
`.git` or SSH URL. Sources use `url`; explicit `type` and `repo` fields are not supported.
To import subscriptions instead of stored articles, name the repository's `aggr.toml` file
explicitly (for example, `https://github.com/friend/reads/blob/main/aggr.toml`). Bare repository
URLs import data.

An aggr source copies visible items from the other instance's current data tree within the same
per-source `count_max`, `max_age_days`, `since` and `size_max` limits. Use zero to disable a numeric
limit explicitly. Items that exist only in older commits are not copied, so this is a useful
content replica rather than a clone of the other
repository's complete history. With original or compressed media enabled for the mirror source,
existing local companions are copied with the article without contacting the publisher. Remote
media stays omitted from the local archive.
