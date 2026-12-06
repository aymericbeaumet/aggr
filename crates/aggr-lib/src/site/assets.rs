//! Content-addressed site assets: the media each item needs, gathered on worker threads and
//! published once per path in item order, plus the revisioned install-time lists the service
//! worker precaches from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use super::context::PreviewCtx;
use crate::content;
use crate::model::Item;
use crate::store::Store;

/// Output paths published by this build and the content hash each file was named after.
pub(super) type Published = BTreeMap<String, String>;

/// Everything the service worker fetches at install, as site paths under `base`: the reader
/// frame and the assets that paint it. Collection pages, install icons and articles wait until
/// the reader opens them.
pub(super) fn precache_paths(base: &str, assets: &[String]) -> Vec<String> {
    // The open document is already the navigation response. Installing it again would download
    // the feed a second time before the reader has asked for anything else.
    const SHELLS: [&str; 5] = [
        "browse/",
        "preferences/",
        "404.html",
        "offline.html",
        "manifest.webmanifest",
    ];
    let mut seen = BTreeSet::new();
    SHELLS
        .iter()
        .map(|path| path.to_string())
        .chain(
            assets
                .iter()
                .filter(|name| {
                    // Eager script chunks come from the module graph. Optional chunks stay lazy.
                    // Install icons are named in the manifest and fetched when the app is installed.
                    name.ends_with(".css") || name.starts_with("favicon-")
                })
                .map(|name| format!("assets/{name}")),
        )
        .map(|path| format!("{base}{path}"))
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct PrecacheEntry {
    pub(super) url: String,
    pub(super) revision: String,
    pub(super) required: bool,
}

/// Attach an exact content revision to every install-time resource. A new worker can copy
/// byte-identical responses from the previous precache instead of downloading the whole offline
/// archive after every feed commit.
pub(super) fn precache_entries(
    root: &Path,
    urls: Vec<String>,
    published: &Published,
) -> Result<Vec<PrecacheEntry>> {
    urls.into_iter()
        .map(|url| precache_entry(root, url, published))
        .collect()
}

/// Assets published by this build are content-addressed, so their revision is the hash they were
/// named after and only their presence is checked; rendered pages are read and hashed.
fn precache_entry(root: &Path, url: String, published: &Published) -> Result<PrecacheEntry> {
    let relative = url.trim_start_matches('/');
    if relative.split('/').any(|part| part == "..") {
        bail!("invalid precache path {url:?}");
    }
    let file = if relative.is_empty() {
        root.join("index.html")
    } else if relative.ends_with('/') {
        root.join(relative).join("index.html")
    } else {
        root.join(relative)
    };
    let revision = match published.get(relative) {
        Some(revision) => {
            let metadata = std::fs::metadata(&file)
                .with_context(|| format!("reading precache resource {}", file.display()))?;
            if !metadata.is_file() {
                bail!("precache resource {} is not a file", file.display());
            }
            revision.clone()
        }
        None => {
            let bytes = std::fs::read(&file)
                .with_context(|| format!("reading precache resource {}", file.display()))?;
            crate::model::sha1_hex(&bytes)
        }
    };
    let required = relative.is_empty()
        || relative == "offline.html"
        || (relative.starts_with("items/") && relative.ends_with('/'))
        || (relative.starts_with("assets/")
            && (relative.ends_with(".css") || relative.ends_with(".js")));
    Ok(PrecacheEntry {
        url,
        revision,
        required,
    })
}

/// Everything the media phase reads and decodes for one item. Gathering runs on worker threads;
/// [`ItemMedia::publish`] runs in item order on the build thread, the only writer of output
/// files, so the dedupe map and the archive never depend on timing.
#[derive(Default)]
pub(super) struct ItemMedia {
    preview: Option<PreparedPreview>,
    remote_preview: Option<PreviewCtx>,
    assets: Vec<crate::media::Asset>,
    document: Option<crate::document::Asset>,
}

#[derive(Clone, Copy)]
pub(super) struct MediaPolicy {
    pub previews: crate::config::PreviewPolicy,
    pub images: crate::config::ImagePolicy,
    pub documents: crate::config::DocumentPolicy,
    image_format: crate::config::MediaImageFormat,
}

impl MediaPolicy {
    pub fn defaults(defaults: &crate::config::Defaults) -> Self {
        Self {
            previews: defaults.media.previews(),
            images: defaults.media.images(),
            documents: defaults.media.documents(),
            image_format: crate::config::MediaImageFormat::ProgressiveJpeg,
        }
    }

    pub fn with_image_format(mut self, image_format: crate::config::MediaImageFormat) -> Self {
        self.image_format = image_format;
        self
    }

    pub fn for_item(self, sources: &[crate::config::Source], item: &Item) -> Self {
        sources
            .iter()
            .find(|source| source.slug == item.front.source)
            .map_or(self, |source| Self {
                previews: source.previews,
                images: source.images,
                documents: source.documents,
                image_format: self.image_format,
            })
    }

    fn remote_preview(self, item: &Item) -> Option<PreviewCtx> {
        if !self.previews.remote() {
            return None;
        }
        let preview = item
            .front
            .remote_preview
            .as_ref()
            .filter(|preview| preview.is_valid())?;
        Some(PreviewCtx {
            url: preview.url.clone(),
            width: preview.width.unwrap_or(160),
            height: preview.height.unwrap_or(90),
            alt: preview.alt.clone(),
            color: None,
            // Remote previews have no decoded pixels. Reserve geometry with a transparent PNG.
            placeholder: crate::media::placeholder::Placeholder {
                hash: String::new(),
                data_url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
            },
        })
    }
}

/// A preview image ready to publish: its content-addressed path, the bytes behind it and the
/// reader context that points at it.
struct PreparedPreview {
    path: String,
    revision: String,
    bytes: Vec<u8>,
    ctx: PreviewCtx,
}

impl PreparedPreview {
    fn progressive(self, cache: Option<&Path>) -> Result<Self> {
        if crate::media::compact::is_progressive_jpeg(&self.bytes) {
            return Ok(self);
        }
        let extension = match image::guess_format(&self.bytes)? {
            image::ImageFormat::Jpeg => "jpg",
            image::ImageFormat::Png => "png",
            image::ImageFormat::WebP => "webp",
            image::ImageFormat::Gif => "gif",
            image::ImageFormat::Avif => "avif",
            _ => return Ok(self),
        };
        let asset = crate::media::Asset {
            source_url: self.path.clone(),
            source_hash: self.revision.clone(),
            alt: self.ctx.alt.clone(),
            master_hash: self.revision.clone(),
            master_bytes: self.bytes.clone(),
            master_extension: extension,
            width: self.ctx.width,
            height: self.ctx.height,
            dominant_color: self.ctx.color.clone().unwrap_or_else(|| "#808080".into()),
            placeholder: self.ctx.placeholder.clone(),
            renditions: Vec::new(),
        };
        let asset = super::compressed_media::progressive_cached(asset, cache, false)?;
        if asset.master_hash == self.revision {
            return Ok(self);
        }
        let path = format!("assets/previews/{}.jpg", asset.master_hash);
        Ok(Self {
            ctx: PreviewCtx {
                url: path.clone(),
                width: asset.width,
                height: asset.height,
                placeholder: asset.placeholder,
                ..self.ctx
            },
            path,
            revision: asset.master_hash,
            bytes: asset.master_bytes,
        })
    }
}

impl ItemMedia {
    /// The validated stored preview, the archived article images, and when the item has no
    /// stored preview and the preview policy archives one, a feed thumbnail derived from those images.
    pub(super) fn gather(
        store: &Store,
        item: &Item,
        policy: MediaPolicy,
        memo: &MediaMemo,
        compact: bool,
        compact_cache: Option<&Path>,
    ) -> Result<Self> {
        let mut preview = if policy.previews.archives() {
            Self::stored_preview(store, item, memo)?
        } else {
            None
        };
        let mut assets = if policy.images.archives() {
            store.read_image_assets(item)?
        } else {
            Vec::new()
        };
        if preview.is_none() && policy.previews.archives() {
            preview = derived_preview(&assets, memo)?;
        }
        if policy.image_format == crate::config::MediaImageFormat::ProgressiveJpeg {
            preview = preview
                .map(|preview| preview.progressive(compact_cache))
                .transpose()?;
            assets = assets
                .into_iter()
                .map(|asset| {
                    super::compressed_media::progressive_cached(asset, compact_cache, compact)
                })
                .collect::<Result<_>>()?;
        } else if !compact && policy.images == crate::config::ImagePolicy::Original {
            assets = assets
                .into_iter()
                .map(|asset| super::compressed_media::responsive_cached(asset, compact_cache))
                .collect::<Result<_>>()?;
        } else if compact {
            assets = assets
                .into_iter()
                .map(|asset| super::compressed_media::compact_cached(asset, compact_cache))
                .collect::<Result<_>>()?;
        }
        Ok(Self {
            preview,
            remote_preview: policy.remote_preview(item),
            assets,
            document: if policy.documents.archives() {
                store
                    .read_document(item)?
                    .filter(|asset| crate::document::matches_item(asset, item))
            } else {
                None
            },
        })
    }

    fn stored_preview(
        store: &Store,
        item: &Item,
        memo: &MediaMemo,
    ) -> Result<Option<PreparedPreview>> {
        let mut preview = None;
        if let Some(stored) = &item.front.preview
            && let Some(bytes) = store.read_preview(item)?
        {
            let extension = Path::new(&stored.file)
                .extension()
                .and_then(|value| value.to_str())
                .context("validated preview has a file extension")?;
            let revision = crate::model::sha1_hex(&bytes);
            let path = format!("assets/previews/{revision}.{extension}");
            preview = Some(PreparedPreview {
                ctx: PreviewCtx {
                    url: path.clone(),
                    width: stored.width,
                    height: stored.height,
                    alt: stored.alt.clone(),
                    color: stored.color.clone(),
                    placeholder: memo.placeholder(&revision, &bytes)?,
                },
                path,
                revision,
                bytes,
            });
        }
        Ok(preview)
    }

    /// List pages need only a tiny preview, never every full-sized image in each visible article.
    pub(super) fn gather_preview(
        store: &Store,
        item: &Item,
        policy: MediaPolicy,
        memo: &MediaMemo,
        compact_cache: Option<&Path>,
    ) -> Result<Self> {
        let mut preview = if policy.previews.archives() {
            Self::stored_preview(store, item, memo)?
        } else {
            None
        };
        if preview.is_none() && policy.previews.archives() && policy.images.archives() {
            preview = derived_preview(&store.read_image_assets(item)?, memo)?;
        }
        if policy.image_format == crate::config::MediaImageFormat::ProgressiveJpeg {
            preview = preview
                .map(|preview| preview.progressive(compact_cache))
                .transpose()?;
        }
        Ok(Self {
            preview,
            remote_preview: policy.remote_preview(item),
            ..Self::default()
        })
    }

    /// Writes the preview and every article image once per path; returns the preview context
    /// and the site-local images the article page substitutes for publisher URLs.
    pub(super) fn publish(
        self,
        out: &Path,
        written: &mut Published,
        budget: &mut super::budget::MediaBudget,
    ) -> Result<(Option<PreviewCtx>, Vec<content::LocalImage>, Option<String>)> {
        let document = self
            .document
            .map(|asset| {
                let revision = crate::model::sha1_hex(&asset.bytes);
                let path = format!("assets/documents/{revision}.pdf");
                if !budget.admit([(path.clone(), asset.bytes.len() as u64)]) {
                    return Ok(None);
                }
                publish_asset(out, written, &path, &revision, &asset.bytes)?;
                Ok::<_, anyhow::Error>(Some(path))
            })
            .transpose()?
            .flatten();
        let preview = self
            .preview
            .filter(|preview| budget.admit([(preview.path.clone(), preview.bytes.len() as u64)]))
            .map(|preview| {
                publish_asset(
                    out,
                    written,
                    &preview.path,
                    &preview.revision,
                    &preview.bytes,
                )?;
                Ok::<_, anyhow::Error>(preview.ctx)
            })
            .transpose()?
            .or(self.remote_preview);
        let retained = self.assets.into_iter().filter_map(|mut asset| {
            let master = (
                format!(
                    "assets/images/{}.{}",
                    asset.master_hash, asset.master_extension
                ),
                asset.master_bytes.len() as u64,
            );
            let mut parts: Vec<_> = std::iter::once(master)
                .chain(asset.renditions.iter().map(|rendition| {
                    (
                        format!("assets/images/{}.{}", rendition.hash, rendition.extension),
                        rendition.bytes.len() as u64,
                    )
                }))
                .collect();
            if !budget.fits(&parts) && !asset.renditions.is_empty() {
                // Keep the exact master when optional responsive sizes would crowd it out.
                asset.renditions.clear();
                parts.truncate(1);
            }
            budget.admit(parts).then_some(asset)
        });
        let images = publish_article_images(out, retained.collect(), written)?;
        Ok((preview, images, document))
    }
}

/// The first archived article image that yields a feed thumbnail, in the order the article
/// retained them, skipping status badges and oversized bytes.
fn derived_preview(
    assets: &[crate::media::Asset],
    memo: &MediaMemo,
) -> Result<Option<PreparedPreview>> {
    for asset in assets
        .iter()
        .filter(|asset| crate::media::is_artwork(&asset.source_url))
        .take(12)
    {
        let retained = asset
            .renditions
            .iter()
            .filter(|image| image.width >= 256 && image.height >= 32)
            .map(|image| image.bytes.as_slice())
            .chain(std::iter::once(asset.master_bytes.as_slice()));
        for bytes in retained.filter(|bytes| bytes.len() <= 5 * 1024 * 1024) {
            let Some(thumbnail) = memo.thumbnail(bytes) else {
                continue;
            };
            let revision = crate::model::sha1_hex(&thumbnail.bytes);
            let path = format!("assets/previews/{revision}.{}", thumbnail.extension);
            return Ok(Some(PreparedPreview {
                ctx: PreviewCtx {
                    url: path.clone(),
                    width: thumbnail.width,
                    height: thumbnail.height,
                    alt: asset.alt.clone(),
                    color: Some(thumbnail.color),
                    placeholder: memo.placeholder(&revision, &thumbnail.bytes)?,
                },
                path,
                revision,
                bytes: thumbnail.bytes,
            }));
        }
    }
    Ok(None)
}

/// Derived previews shared by the gather workers. Thumbnails and placeholders are deterministic
/// functions of their input bytes, so a miss (including two workers deriving the same image at
/// once) costs time, never a different output.
#[derive(Default)]
pub(super) struct MediaMemo {
    thumbnails: Mutex<BTreeMap<String, Option<crate::preview::Thumbnail>>>,
    placeholders: Mutex<BTreeMap<String, crate::media::placeholder::Placeholder>>,
    /// Placeholder receipts that outlive the build, so a warm rebuild decodes no image twice.
    receipts: Option<crate::media::StoredAssetCache>,
}

/// Thumbnails keep their encoded bytes, so only the first distinct images seen are memoised;
/// later repeats derive again rather than grow memory with the archive.
const MEMOISED_THUMBNAILS: usize = 64;
const MEMOISED_PLACEHOLDERS: usize = 256;

impl MediaMemo {
    pub(super) fn new(receipts: Option<crate::media::StoredAssetCache>) -> Self {
        Self {
            receipts,
            ..Self::default()
        }
    }

    /// Feed thumbnail for one archived image, or `None` when the bytes yield none.
    fn thumbnail(&self, bytes: &[u8]) -> Option<crate::preview::Thumbnail> {
        let key = crate::model::sha1_hex(bytes);
        if let Some(cached) = lock(&self.thumbnails).get(&key) {
            return cached.clone();
        }
        let thumbnail = crate::preview::thumbnail(bytes, None).ok();
        let mut memo = lock(&self.thumbnails);
        if memo.len() < MEMOISED_THUMBNAILS {
            memo.insert(key, thumbnail.clone());
        }
        thumbnail
    }

    fn placeholder(
        &self,
        revision: &str,
        bytes: &[u8],
    ) -> Result<crate::media::placeholder::Placeholder> {
        if let Some(cached) = lock(&self.placeholders).get(revision) {
            return Ok(cached.clone());
        }
        let placeholder = match self
            .receipts
            .as_ref()
            .and_then(|receipts| receipts.cached_placeholder(revision))
        {
            Some(cached) => cached,
            None => {
                let derived = crate::media::placeholder::from_bytes(bytes)?;
                if let Some(receipts) = &self.receipts {
                    receipts.remember_placeholder(revision, &derived);
                }
                derived
            }
        };
        let mut memo = lock(&self.placeholders);
        if memo.len() < MEMOISED_PLACEHOLDERS {
            memo.insert(revision.to_string(), placeholder.clone());
        }
        Ok(placeholder)
    }
}

fn lock<T>(memo: &Mutex<T>) -> MutexGuard<'_, T> {
    memo.lock().unwrap_or_else(PoisonError::into_inner)
}

fn publish_article_images(
    out: &Path,
    assets: Vec<crate::media::Asset>,
    written: &mut Published,
) -> Result<Vec<content::LocalImage>> {
    let mut published = Vec::with_capacity(assets.len());
    for asset in assets {
        let mut publish = |extension: &str, hash: &str, bytes: &[u8]| -> Result<String> {
            let path = format!("assets/images/{hash}.{extension}");
            publish_asset(out, written, &path, hash, bytes)?;
            Ok(path)
        };
        let original = publish(
            asset.master_extension,
            &asset.master_hash,
            &asset.master_bytes,
        )?;
        let mut variants = asset
            .renditions
            .iter()
            .map(|rendition| {
                Ok(content::LocalImageVariant {
                    url: publish(rendition.extension, &rendition.hash, &rendition.bytes)?,
                    width: rendition.width,
                    height: rendition.height,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if matches!(asset.master_extension, "webp" | "jpg")
            && !variants.is_empty()
            && asset
                .renditions
                .iter()
                .all(|rendition| rendition.extension == asset.master_extension)
            && variants.last().map(|variant| variant.width) != Some(asset.width)
        {
            variants.push(content::LocalImageVariant {
                url: original.clone(),
                width: asset.width,
                height: asset.height,
            });
        }
        published.push(content::LocalImage {
            source: asset.source_url,
            original,
            alt: asset.alt,
            variants,
            width: asset.width,
            height: asset.height,
            color: asset.dominant_color,
            placeholder: asset.placeholder,
        });
    }
    Ok(published)
}

/// Writes `bytes` to `path` the first time the build publishes it and records `revision`, the
/// content hash the path was named after, for the precache lists.
fn publish_asset(
    out: &Path,
    written: &mut Published,
    path: &str,
    revision: &str,
    bytes: &[u8],
) -> Result<()> {
    if !written.contains_key(path) {
        super::write(&out.join(path), bytes)?;
        written.insert(path.to_string(), revision.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progressive_publication_keeps_immutable_urls_previews_and_responsive_sizes() {
        use image::ImageEncoder as _;
        fn png(width: u32, height: u32) -> Vec<u8> {
            let image = image::RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
            });
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new_with_quality(
                &mut bytes,
                image::codecs::png::CompressionType::Uncompressed,
                image::codecs::png::FilterType::NoFilter,
            )
            .write_image(
                image.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
            bytes
        }
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let store = Store::open(root.path().join("archive"));
        store.bootstrap().unwrap();
        let original = crate::media::prepare_asset(
            &crate::media::Candidate {
                url: url::Url::parse("https://example.test/photo.png").unwrap(),
                alt: None,
            },
            png(1000, 700),
            &crate::media::MediaLimits::default(),
        )
        .unwrap();
        let preview_image = image::RgbImage::from_fn(160, 112, |x, y| {
            let mut noise = x + y * 160;
            noise = (noise ^ (noise >> 16)).wrapping_mul(0x7feb_352d);
            noise = (noise ^ (noise >> 15)).wrapping_mul(0x846c_a68b);
            let noise = (noise ^ (noise >> 16)).to_le_bytes();
            image::Rgb([noise[0], noise[1], noise[2]])
        });
        let mut preview_bytes = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut preview_bytes)
            .write_image(
                preview_image.as_raw(),
                160,
                112,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        let preview = crate::preview::Thumbnail {
            bytes: preview_bytes,
            extension: "webp",
            width: 160,
            height: 112,
            alt: None,
            color: "#808080".into(),
        };
        let stem = "2026-10-01-photo";
        let dir = "items/blog/2026/10";
        let front = crate::model::FrontMatter {
            title: "Photo".into(),
            source: "blog".into(),
            preview: Some(preview.metadata(stem)),
            images: vec![original.metadata(stem)],
            ..Default::default()
        };
        store
            .write_item(crate::store::NewItem {
                dir,
                stem,
                front: &front,
                body: "![Photo](https://example.test/photo.png)",
                html: None,
                preview: Some(&preview.bytes),
                images: std::slice::from_ref(&original),
            })
            .unwrap();
        let item = store.read_item(&format!("{dir}/{stem}")).unwrap();
        let ordinary = crate::config::Config::parse(
            "[defaults]\nmedia_download_strategy = 'original'\n[site]\nmedia_image_format = 'original'\n",
        )
        .unwrap();
        let progressive = crate::config::Config::parse("[defaults]\nmedia_download_strategy = 'original'\n[site]\nmedia_image_format = 'progressive-jpeg'\n").unwrap();
        let publish = |config: &crate::config::Config, output: &Path| {
            let policy = MediaPolicy::defaults(&config.defaults)
                .with_image_format(config.site.media_image_format);
            let mut written = Published::new();
            let (preview, images, _) = ItemMedia::gather(
                &store,
                &item,
                policy,
                &MediaMemo::default(),
                false,
                Some(&cache),
            )
            .unwrap()
            .publish(
                output,
                &mut written,
                &mut super::super::budget::MediaBudget::new(u64::MAX),
            )
            .unwrap();
            (preview, images, written)
        };
        let output = root.path().join("site");
        let (published_preview, images, written) = publish(&progressive, &output);
        assert!(published_preview.as_ref().unwrap().url.ends_with(".jpg"));
        assert_eq!(images.len(), 1);
        assert!(!images[0].variants.is_empty());
        assert!(
            images[0]
                .variants
                .iter()
                .all(|variant| variant.url.ends_with(".jpg"))
        );
        assert_eq!(images[0].variants.last().unwrap().width, images[0].width);
        for (path, hash) in &written {
            assert!(path.ends_with(".jpg"), "{path}");
            let bytes = std::fs::read(output.join(path)).unwrap();
            assert_eq!(*hash, crate::model::sha1_hex(&bytes));
            assert!(path.ends_with(&format!("{hash}.jpg")));
            assert!(
                bytes.windows(2).any(|marker| marker == [0xff, 0xc2]),
                "{path}"
            );
        }
        let html = crate::content::PreparedMarkdown::new(&item.body).with_images(&images, &[]);
        assert!(html.contains("<source type=\"image/jpeg\""), "{html}");
        assert!(!html.contains("image/webp"), "{html}");
        let cached_payloads: Vec<_> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "image")
            })
            .collect();
        let timestamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for path in &cached_payloads {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(timestamp)
                .unwrap();
        }
        let (second_preview, second_images, second_written) =
            publish(&progressive, &root.path().join("rebuilt"));
        assert_eq!(second_written, written);
        assert_eq!(second_preview.unwrap().url, published_preview.unwrap().url);
        assert_eq!(second_images[0].original, images[0].original);
        for path in &cached_payloads {
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                timestamp
            );
        }
        let (plain_preview, plain_images, _) = publish(&ordinary, &root.path().join("original"));
        assert!(plain_preview.unwrap().url.ends_with(".webp"));
        assert_eq!(
            std::fs::read(root.path().join("original").join(&plain_images[0].original)).unwrap(),
            original.master_bytes
        );
        let remote =
            crate::config::Config::parse("[site]\nmedia_image_format = 'progressive-jpeg'\n")
                .unwrap();
        let (remote_preview, remote_images, remote_written) =
            publish(&remote, &root.path().join("remote"));
        assert!(remote_preview.is_none() && remote_images.is_empty() && remote_written.is_empty());
        assert_eq!(
            store.read_image_assets(&item).unwrap()[0].master_bytes,
            original.master_bytes
        );
        assert_eq!(store.read_preview(&item).unwrap().unwrap(), preview.bytes);
    }

    #[test]
    fn shared_immutable_assets_are_written_once_per_build() {
        let root = tempfile::tempdir().unwrap();
        let mut written = Published::new();
        let path = "assets/images/known.png";
        publish_asset(
            root.path(),
            &mut written,
            path,
            "known",
            b"exact source bytes",
        )
        .unwrap();
        let timestamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(root.path().join(path))
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        publish_asset(
            root.path(),
            &mut written,
            path,
            "known",
            b"exact source bytes",
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(root.path().join(path))
                .unwrap()
                .modified()
                .unwrap(),
            timestamp
        );
        assert_eq!(
            std::fs::read(root.path().join(path)).unwrap(),
            b"exact source bytes"
        );
        assert_eq!(
            written,
            Published::from([(path.to_string(), "known".to_string())])
        );
    }

    #[test]
    fn precache_lists_the_shell_and_the_assets_that_render_it() {
        let paths = precache_paths(
            "/repo/",
            &[
                "style.css",
                "photo.webp",
                "favicon-32-a.png",
                "icon-192-b.png",
                "icon-512-c.png",
                "icon-maskable-512-d.png",
                "apple-touch-icon-e.png",
            ]
            .map(str::to_string),
        );
        assert!(!paths.contains(&"/repo/".to_string()));
        assert!(paths.contains(&"/repo/offline.html".to_string()));
        assert!(paths.contains(&"/repo/browse/".to_string()));
        assert!(paths.contains(&"/repo/preferences/".to_string()));
        assert!(paths.contains(&"/repo/404.html".to_string()));
        assert!(paths.contains(&"/repo/manifest.webmanifest".to_string()));
        assert!(paths.contains(&"/repo/assets/style.css".to_string()));
        assert!(paths.contains(&"/repo/assets/favicon-32-a.png".to_string()));
        // Collection indexes and install icons are not part of the first-visit shell.
        for excluded in [
            "/repo/categories/",
            "/repo/sources/",
            "/repo/tags/",
            "/repo/assets/icon-192-b.png",
            "/repo/assets/icon-512-c.png",
            "/repo/assets/icon-maskable-512-d.png",
            "/repo/assets/apple-touch-icon-e.png",
            "/repo/assets/photo.webp",
        ] {
            assert!(!paths.contains(&excluded.to_string()), "{excluded}");
        }
        assert!(!paths.iter().any(|path| path.starts_with("/repo/items/")));
        assert_eq!(paths.len(), paths.iter().collect::<BTreeSet<_>>().len());
    }

    #[test]
    fn precache_entries_revision_every_resource_and_require_the_app_shell() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::create_dir_all(dir.path().join("items/a/1")).unwrap();
        std::fs::write(dir.path().join("index.html"), "home").unwrap();
        std::fs::write(dir.path().join("offline.html"), "offline").unwrap();
        std::fs::write(dir.path().join("assets/style-a.css"), "css").unwrap();
        std::fs::write(dir.path().join("items/a/1/index.html"), "item").unwrap();

        let entries = precache_entries(
            dir.path(),
            vec![
                "".into(),
                "offline.html".into(),
                "assets/style-a.css".into(),
                "items/a/1/".into(),
            ],
            &Published::new(),
        )
        .unwrap();
        assert!(entries[0].required);
        assert!(entries[1].required);
        assert!(entries[2].required);
        assert!(entries[3].required);
        assert_eq!(entries[0].revision, crate::model::sha1_hex(b"home"));
        assert_eq!(entries[3].revision, crate::model::sha1_hex(b"item"));
    }

    /// A published asset is content-addressed: its recorded hash is the revision, without
    /// reading the file again, but the file must still be there and unpublished paths still hash.
    #[test]
    fn published_assets_reuse_their_recorded_revision_and_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let mut published = Published::new();
        let image = "assets/images/0123456789abcdef0123456789abcdef01234567.webp";
        publish_asset(
            dir.path(),
            &mut published,
            image,
            "0123456789abcdef0123456789abcdef01234567",
            b"encoded pixels",
        )
        .unwrap();
        std::fs::write(dir.path().join("offline.html"), "offline").unwrap();

        let entries = precache_entries(
            dir.path(),
            vec![image.into(), "/offline.html".into()],
            &published,
        )
        .unwrap();
        assert_eq!(
            entries[0],
            PrecacheEntry {
                url: image.into(),
                revision: "0123456789abcdef0123456789abcdef01234567".into(),
                required: false,
            }
        );
        assert_eq!(entries[1].revision, crate::model::sha1_hex(b"offline"));

        published.insert("assets/images/missing.png".into(), "f".repeat(40));
        let error = precache_entries(
            dir.path(),
            vec!["assets/images/missing.png".into()],
            &published,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("missing.png"), "{error:#}");
    }

    #[test]
    fn placeholders_are_remembered_across_builds_sharing_a_receipt_cache() {
        let pixels = image::RgbaImage::from_fn(64, 40, |x, y| {
            image::Rgba([(x * 4) as u8, (y * 6) as u8, ((x + y) * 2) as u8, 255])
        });
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let bytes = encoded.into_inner();
        let revision = crate::model::sha1_hex(&bytes);
        let cache = tempfile::tempdir().unwrap();
        let receipts = crate::media::StoredAssetCache::new(cache.path());
        assert!(receipts.cached_placeholder(&revision).is_none());

        let first = MediaMemo::new(Some(receipts.clone()));
        let derived = first.placeholder(&revision, &bytes).unwrap();
        assert_eq!(
            receipts.cached_placeholder(&revision),
            Some(derived.clone())
        );

        // A later build with a fresh memo reuses the receipt without decoding: corrupt bytes
        // would otherwise fail, so a match proves the cached path was taken.
        let later = MediaMemo::new(Some(receipts));
        let reused = later.placeholder(&revision, b"not an image").unwrap();
        assert_eq!(reused, derived);
        assert!(
            MediaMemo::default()
                .placeholder(&revision, b"not an image")
                .is_err(),
            "without receipts the bytes must decode"
        );
    }

    #[test]
    fn publishing_reconstructed_article_images_does_not_decode_again() {
        let pixels = image::RgbaImage::from_fn(400, 240, |x, y| {
            image::Rgba([
                ((x * 37 + y * 11) % 256) as u8,
                ((x * 13 + y * 41) % 256) as u8,
                ((x * 29 + y * 23) % 256) as u8,
                255,
            ])
        });
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let asset = crate::media::prepare_legacy_asset(
            &crate::media::Candidate {
                url: url::Url::parse("https://publisher.example/diagram.png").unwrap(),
                alt: Some("Diagram".into()),
            },
            encoded.into_inner(),
            &crate::media::MediaLimits::default(),
        )
        .unwrap();
        assert!(!asset.renditions.is_empty());
        let out = tempfile::tempdir().unwrap();

        crate::media::reset_stored_decode_count();
        let mut written = Published::new();
        let published =
            publish_article_images(out.path(), vec![asset.clone()], &mut written).unwrap();

        assert_eq!(crate::media::stored_decode_count(), 0);
        assert_eq!(published.len(), 1);
        assert!(out.path().join(&published[0].original).is_file());
        assert!(
            published[0]
                .variants
                .iter()
                .all(|variant| out.path().join(&variant.url).is_file())
        );
        // Every published path records the hash it was named after as its precache revision.
        assert_eq!(written[&published[0].original], asset.master_hash);
        for (variant, rendition) in published[0].variants.iter().zip(&asset.renditions) {
            assert_eq!(written[&variant.url], rendition.hash);
        }

        let small_out = tempfile::tempdir().unwrap();
        let (_, images, _) = ItemMedia {
            remote_preview: None,
            preview: None,
            document: None,
            assets: vec![asset.clone()],
        }
        .publish(
            small_out.path(),
            &mut Published::new(),
            &mut super::super::budget::MediaBudget::new(asset.master_bytes.len() as u64),
        )
        .unwrap();
        assert_eq!(
            images.len(),
            1,
            "keep a full-quality master when responsive variants do not fit"
        );
        assert!(images[0].variants.is_empty());
        assert_eq!(
            std::fs::read(small_out.path().join(&images[0].original)).unwrap(),
            asset.master_bytes
        );
    }

    #[test]
    fn memoised_previews_are_shared_and_bounded() {
        let memo = MediaMemo::default();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 75)
            .encode_image(&image::DynamicImage::new_rgb8(320, 160))
            .unwrap();
        let first = memo.thumbnail(&jpeg).unwrap();
        let second = memo.thumbnail(&jpeg).unwrap();
        assert_eq!(first, second);
        assert!(memo.thumbnail(b"not an image").is_none());
        assert_eq!(lock(&memo.thumbnails).len(), 2);
        let revision = crate::model::sha1_hex(&first.bytes);
        let placeholder = memo.placeholder(&revision, &first.bytes).unwrap();
        assert_eq!(
            memo.placeholder(&revision, &first.bytes).unwrap(),
            placeholder
        );
        assert_eq!(lock(&memo.placeholders).len(), 1);
    }
}
