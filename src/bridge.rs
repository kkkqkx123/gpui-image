//! GPUI rendering bridge: turn core output into something `img()` can show.
//!
//! GPUI has no `ImageSource::Bytes` variant: already-encoded bytes travel as
//! [`ImageSource::Image`], whose payload (`gpui::platform::Image`) this module
//! constructs with a process-unique id. Remote locations, files and embedded
//! assets keep using [`ImageSource::Resource`]; this bridge only covers the
//! "bytes we decoded or processed ourselves" path, plus an in-memory
//! [`ImageCache`] for derived thumbnails, plus the async [`ImageLoader`]
//! entity (see `docs/plan/image-loader-design.md`) that fetches and processes
//! off the main thread and reports back through the cache.
//!
//! ## GPUI flavors
//!
//! Select exactly one flavor: `gpui-kit` (GPUI Kit's `gpui-pre` types) or
//! `gpui-fast` (GPUI Fast). The selected flavor must be the GPUI the
//! application itself builds against.

#[cfg(all(feature = "gpui-kit", feature = "gpui-fast"))]
compile_error!(
    "features `gpui-kit` and `gpui-fast` are mutually exclusive; use default-features = false and select exactly one backend"
);

#[cfg(not(any(feature = "gpui-kit", feature = "gpui-fast")))]
compile_error!("enable exactly one of the `gpui-kit` or `gpui-fast` features");

// Both flavors arrive under a renamed dependency, so the selected one takes
// the name `gpui` here.
#[cfg(all(feature = "gpui-fast", not(feature = "gpui-kit")))]
extern crate gpui_fast_backend as gpui;
#[cfg(all(feature = "gpui-kit", not(feature = "gpui-fast")))]
extern crate gpui_kit_backend as gpui;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use gpui::{Context, Image, ImageFormat as GpuiImageFormat, ImageSource, Task};
use gpui_image_core::ImageBuffer;

pub use gpui::ImageFormat;
pub use gpui_image_core::{EncodableFormat, EncodedFormat, EncodedImage};

/// Counter for bridge-allocated image ids. GPUI keys its texture cache by id,
/// so every [`still_image`] gets a fresh one; re-displaying the same bytes
/// without caching is a cache miss by design (see [`ImageCache`]).
static NEXT_IMAGE_ID: AtomicU64 = AtomicU64::new(1);

/// Wrap already-encoded bytes so GPUI's `img()` can display them.
///
/// Each call mints a fresh image id. Callers that re-render the same bytes
/// should keep the returned [`ImageSource`] in an [`ImageCache`] instead of
/// calling this on every frame.
pub fn still_image(bytes: Vec<u8>, format: GpuiImageFormat) -> ImageSource {
    ImageSource::Image(Arc::new(Image {
        format,
        bytes,
        id: NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed),
    }))
}

/// Map a core encoding to the GPUI image format the renderer understands.
pub fn gpui_format(format: EncodedFormat) -> GpuiImageFormat {
    match format {
        EncodedFormat::Png => GpuiImageFormat::Png,
        EncodedFormat::Jpeg => GpuiImageFormat::Jpeg,
        EncodedFormat::Gif => GpuiImageFormat::Gif,
        EncodedFormat::WebP => GpuiImageFormat::Webp,
        EncodedFormat::Bmp => GpuiImageFormat::Bmp,
        EncodedFormat::Tiff => GpuiImageFormat::Tiff,
        EncodedFormat::Svg => GpuiImageFormat::Svg,
    }
}

/// Turn core pipeline output into something `img()` can display.
///
/// A free function rather than `From<EncodedImage>`: both the trait and the
/// target type are foreign here, so the impl would break the orphan rule.
/// SVG passthroughs map to [`GpuiImageFormat::Svg`], which GPUI renders itself.
pub fn image_source(encoded: EncodedImage) -> ImageSource {
    let format = gpui_format(encoded.format());
    still_image(encoded.into_bytes(), format)
}

/// In-memory LRU memo from an application key to a display-ready
/// [`ImageSource`].
///
/// The cache owns no loading policy: fetching bytes (disk, network, asset) is
/// the caller's job; the cache only remembers what the bridge already built,
/// typically thumbnails or otherwise derived images that are expensive to
/// re-encode. It needs no GPUI `App`: entries are plain data.
///
/// At most [`ImageCache::capacity`] entries are held; a lookup or insert
/// refreshes an entry's recency, and inserting past the capacity evicts the
/// least recently used one.
pub struct ImageCache {
    entries: HashMap<String, CacheEntry>,
    capacity: usize,
    clock: u64,
}

struct CacheEntry {
    source: ImageSource,
    last_used: u64,
}

impl ImageCache {
    /// Create an empty cache with the default capacity ([`128`] entries).
    pub fn new() -> Self {
        Self::with_capacity(128)
    }

    /// Create an empty cache holding at most `capacity` entries.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity: capacity.max(1),
            clock: 0,
        }
    }

    /// The maximum number of entries the cache may hold.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Total size in bytes of the cached image payloads.
    pub fn total_bytes(&self) -> usize {
        self.entries
            .values()
            .filter_map(|entry| match &entry.source {
                ImageSource::Image(image) => Some(image.bytes.len()),
                _ => None,
            })
            .sum()
    }

    /// Mark the entry as used now, returning its stamp.
    fn touch(&mut self, key: &str) -> Option<u64> {
        self.clock += 1;
        let stamp = self.clock;
        self.entries.get_mut(key).map(|entry| {
            entry.last_used = stamp;
            stamp
        })
    }

    /// Look up a cached source without building it.
    pub fn get(&mut self, key: &str) -> Option<ImageSource> {
        self.touch(key)?;
        Some(self.entries[key].source.clone())
    }

    /// Return the cached source for `key`, building and storing it on a miss.
    pub fn get_or_insert(&mut self, key: &str, make: impl FnOnce() -> ImageSource) -> ImageSource {
        if let Some(source) = self.get(key) {
            return source;
        }
        let source = make();
        self.insert(key.to_owned(), source.clone());
        source
    }

    /// Store a source, evicting the least recently used entry past the
    /// capacity. Returns the previous source for the key, if any.
    pub fn insert(&mut self, key: impl Into<String>, source: ImageSource) -> Option<ImageSource> {
        let key = key.into();
        self.touch(&key);
        if let Some(entry) = self.entries.get_mut(&key) {
            return Some(std::mem::replace(&mut entry.source, source));
        }
        while self.entries.len() >= self.capacity {
            self.evict_one();
        }
        self.clock += 1;
        self.entries.insert(
            key,
            CacheEntry {
                source,
                last_used: self.clock,
            },
        );
        None
    }

    /// Drop the least recently used entry.
    fn evict_one(&mut self) {
        if let Some(victim) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
        {
            self.entries.remove(&victim);
        }
    }

    /// Drop the entry for `key`, returning it if present.
    pub fn remove(&mut self, key: &str) -> Option<ImageSource> {
        self.entries.remove(key).map(|entry| entry.source)
    }

    /// Number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

/// What to do with fetched bytes before they reach the renderer.
///
/// A `LoadRequest` is the pure, executor-agnostic half of [`ImageLoader`]:
/// it turns fetched bytes into display-ready [`EncodedImage`] bytes without
/// touching GPUI, so it is unit-testable without an `App`. The async half
/// ([`ImageLoader::load`]) only fetches on a background thread and applies
/// this request there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadRequest {
    max_edge: Option<u32>,
    auto_orient: bool,
    format: EncodableFormat,
}

impl LoadRequest {
    /// Display bytes unchanged apart from re-encoding to PNG.
    pub fn new() -> Self {
        Self {
            max_edge: None,
            auto_orient: true,
            format: EncodableFormat::Png,
        }
    }

    /// Constrain the longest edge to `max_edge`, keeping the aspect ratio.
    /// `None` disables scaling. Non-positive values clamp to `1`.
    pub fn with_max_edge(mut self, max_edge: Option<u32>) -> Self {
        self.max_edge = max_edge;
        self
    }

    /// Whether the EXIF orientation tag is applied after decoding.
    /// Defaults to `true`, which is what phone photos need.
    pub fn with_auto_orient(mut self, auto_orient: bool) -> Self {
        self.auto_orient = auto_orient;
        self
    }

    /// Target encoding handed to the bridge. Defaults to PNG.
    pub fn with_format(mut self, format: EncodableFormat) -> Self {
        self.format = format;
        self
    }

    /// The longest-edge cap, if any.
    pub fn max_edge(self) -> Option<u32> {
        self.max_edge
    }

    /// Whether the EXIF orientation tag is applied after decoding.
    pub fn auto_orient(self) -> bool {
        self.auto_orient
    }

    /// The target encoding handed to the bridge.
    pub fn format(self) -> EncodableFormat {
        self.format
    }

    /// Decode `bytes`, then orient, thumbnail and re-encode per this request.
    pub fn process(self, bytes: &[u8]) -> Result<EncodedImage, gpui_image_core::Error> {
        let mut buffer = ImageBuffer::decode(bytes)?;
        if self.auto_orient {
            buffer = buffer.auto_orient();
        }
        if let Some(max_edge) = self.max_edge {
            buffer = buffer.thumbnail(max_edge);
        }
        buffer.to_encoded(self.format)
    }
}

impl Default for LoadRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Why an [`ImageLoader`] load failed.
///
/// Fetch failures (unreadable file, failed download) originate in the
/// caller-supplied future; processing failures (unknown format, corrupt
/// bytes) come from [`LoadRequest::process`]. Views only consume the
/// display string inside [`LoadStatus::Failed`], which keeps that snapshot
/// cloneable.
#[derive(Debug)]
pub enum LoadError {
    /// The fetch future failed before decoding started.
    Fetch(String),
    /// Bytes arrived but [`LoadRequest::process`] rejected them.
    Process(gpui_image_core::Error),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Fetch(message) => write!(f, "cannot fetch image: {message}"),
            LoadError::Process(error) => write!(f, "cannot process image: {error}"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LoadError::Fetch(_) => None,
            LoadError::Process(error) => Some(error),
        }
    }
}

/// Point-in-time snapshot of one loader key.
///
/// Returned by [`ImageLoader::status`] and [`ImageLoader::load`]; views
/// match on it to pick between the bitmap, a loading placeholder and a
/// failure fallback.
///
/// `Debug` names the variant only: [`ImageSource`] itself carries a
/// non-`Send` opaquely-captured closure in one variant and implements
/// neither `Debug` nor `Send`.
#[derive(Clone)]
pub enum LoadStatus {
    /// A display-ready source is cached under the key.
    Ready(ImageSource),
    /// A fetch is running; a later frame observes `Ready` or `Failed`.
    Pending,
    /// The last fetch for the key failed; the message is display-oriented.
    /// Sticky: [`ImageLoader::load`] keeps reporting it until
    /// [`ImageLoader::retry`] starts a new fetch.
    Failed(String),
    /// Nothing is cached, fetching, or failed for the key yet.
    /// Call [`ImageLoader::load`] to start.
    Missing,
}

impl fmt::Debug for LoadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadStatus::Ready(_) => f.write_str("Ready(..)"),
            LoadStatus::Pending => f.write_str("Pending"),
            LoadStatus::Failed(message) => f.debug_tuple("Failed").field(message).finish(),
            LoadStatus::Missing => f.write_str("Missing"),
        }
    }
}

/// Async image loading over the [`ImageCache`].
///
/// The loader is main-thread `Entity` state: the result cache stays a plain
/// [`ImageCache`] with no locks, while each fetch runs on GPUI's background
/// executor and reports back through `Context::spawn` plus `notify`. Views
/// keep the `Entity<ImageLoader>`, call [`ImageLoader::load`] during render,
/// match the returned [`LoadStatus`], and observe the loader so the
/// completion `notify` re-renders them.
///
/// Render-loop safety: `load` is idempotent per frame: a second call for a
/// pending key starts no new work, a cached key clones its source, and a
/// failed key stays failed until [`ImageLoader::retry`].
///
/// ```ignore
/// // Inside a view holding `loader: Entity<ImageLoader>`:
/// let status = loader.update(cx, |loader, cx| {
///     loader.load("avatar-42", LoadRequest::new(), fetch_avatar(42), cx)
/// });
/// ```
pub struct ImageLoader {
    cache: ImageCache,
    pending: HashSet<String>,
    tasks: HashMap<String, Task<()>>,
    errors: HashMap<String, String>,
}

impl ImageLoader {
    /// Create an empty loader with the default cache capacity.
    pub fn new() -> Self {
        Self {
            cache: ImageCache::new(),
            pending: HashSet::new(),
            tasks: HashMap::new(),
            errors: HashMap::new(),
        }
    }

    /// Create an empty loader whose result cache holds at most `capacity`
    /// entries.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            cache: ImageCache::with_capacity(capacity),
            pending: HashSet::new(),
            tasks: HashMap::new(),
            errors: HashMap::new(),
        }
    }

    /// The maximum number of cached entries.
    pub fn capacity(&self) -> usize {
        self.cache.capacity()
    }

    /// Number of cached entries (pending and failed keys excluded).
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Whether the result cache holds nothing.
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Number of keys with a fetch in flight.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Whether `key` currently has a fetch in flight.
    pub fn is_pending(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    /// Look up a cached source without starting any work.
    pub fn cached(&mut self, key: &str) -> Option<ImageSource> {
        self.cache.get(key)
    }

    /// The last failure message for `key`, if its latest fetch failed.
    pub fn error(&self, key: &str) -> Option<&str> {
        self.errors.get(key).map(String::as_str)
    }

    /// Snapshot the current state of `key` without starting any work.
    pub fn status(&mut self, key: &str) -> LoadStatus {
        if let Some(source) = self.cache.get(key) {
            return LoadStatus::Ready(source);
        }
        if self.pending.contains(key) {
            return LoadStatus::Pending;
        }
        if let Some(message) = self.errors.get(key) {
            return LoadStatus::Failed(message.clone());
        }
        LoadStatus::Missing
    }

    /// Reserve `key` for an externally driven fetch.
    ///
    /// Returns `false` without changing anything when the key is already
    /// cached or pending (first writer wins); otherwise records the key as
    /// pending, clears any sticky failure, and returns `true` so the caller
    /// knows it owns the fetch. Pair with [`ImageLoader::finish_load`].
    /// [`ImageLoader::load`] is the GPUI-driven equivalent that also spawns
    /// the task.
    pub fn begin_load(&mut self, key: &str) -> bool {
        if self.cache.get(key).is_some() || self.pending.contains(key) {
            return false;
        }
        self.errors.remove(key);
        self.pending.insert(key.to_owned());
        true
    }

    /// Apply the outcome of the fetch reserved by [`ImageLoader::begin_load`]
    /// or started by [`ImageLoader::load`]: success enters the LRU cache and
    /// clears any sticky failure, failure replaces the sticky message.
    /// Unknown keys (already cancelled or removed) are still recorded when
    /// successful, so late completions never lose pixels.
    pub fn finish_load(&mut self, key: &str, result: Result<ImageSource, LoadError>) {
        self.pending.remove(key);
        self.tasks.remove(key);
        match result {
            Ok(source) => {
                self.errors.remove(key);
                self.cache.insert(key.to_owned(), source);
            }
            Err(error) => {
                self.errors.insert(key.to_owned(), error.to_string());
            }
        }
    }

    /// Return the cached source for `key`, fetching it in the background on
    /// a miss. `fetch` runs on the background executor and must be `Send`;
    /// [`LoadRequest`] processing runs on the same thread, so `render` never
    /// blocks on decode. Completion writes through the cache and notifies
    /// observers of this entity.
    ///
    /// A failed key stays failed until [`ImageLoader::retry`]: repeated calls
    /// report [`LoadStatus::Failed`] without spawning new work.
    pub fn load(
        &mut self,
        key: &str,
        request: LoadRequest,
        fetch: impl Future<Output = Result<Vec<u8>, String>> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> LoadStatus {
        if let Some(source) = self.cache.get(key) {
            return LoadStatus::Ready(source);
        }
        if self.pending.contains(key) {
            return LoadStatus::Pending;
        }
        if let Some(message) = self.errors.get(key) {
            return LoadStatus::Failed(message.clone());
        }
        let owned = key.to_owned();
        let task_key = owned.clone();
        let task = cx.spawn(async move |this, cx| {
            // Fetch plus core processing runs on the background executor:
            // both are `Send`, while `ImageSource` is not (its `Custom`
            // variant holds a non-`Send` closure), so the bridge conversion
            // back into an `ImageSource` happens here on the main thread.
            let processed = cx
                .background_executor()
                .spawn(async move {
                    let bytes = match fetch.await {
                        Ok(bytes) => bytes,
                        Err(message) => return Err(LoadError::Fetch(message)),
                    };
                    request.process(&bytes).map_err(LoadError::Process)
                })
                .await;
            let result = match processed {
                Ok(encoded) => Ok(image_source(encoded)),
                Err(error) => Err(error),
            };
            this.update(cx, |loader, cx| {
                loader.finish_load(&task_key, result);
                cx.notify();
            })
            .ok();
        });
        self.pending.insert(owned.clone());
        self.tasks.insert(owned, task);
        LoadStatus::Pending
    }

    /// Clear a sticky failure and start over as [`ImageLoader::load`].
    /// Cached and pending keys behave exactly like `load`.
    pub fn retry(
        &mut self,
        key: &str,
        request: LoadRequest,
        fetch: impl Future<Output = Result<Vec<u8>, String>> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> LoadStatus {
        self.errors.remove(key);
        self.load(key, request, fetch, cx)
    }

    /// Cancel the in-flight fetch for `key`, if any. Cached sources and
    /// sticky failures are kept.
    pub fn cancel(&mut self, key: &str) {
        self.pending.remove(key);
        self.tasks.remove(key);
    }

    /// Cancel any in-flight fetch for `key` and drop its cached source and
    /// sticky failure, if present.
    pub fn remove(&mut self, key: &str) {
        self.cancel(key);
        self.cache.remove(key);
        self.errors.remove(key);
    }

    /// Cancel every in-flight fetch and drop the cache and failure table.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.tasks.clear();
        self.cache.clear();
        self.errors.clear();
    }
}

impl Default for ImageLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_source() -> ImageSource {
        still_image(vec![1, 2, 3], GpuiImageFormat::Png)
    }

    fn image_id(source: &ImageSource) -> Option<u64> {
        match source {
            ImageSource::Image(image) => Some(image.id),
            _ => None,
        }
    }

    #[test]
    fn test_still_image_carries_bytes_and_format() {
        let bytes = vec![137, 80, 78, 71];
        let source = still_image(bytes.clone(), GpuiImageFormat::Png);
        match source {
            ImageSource::Image(image) => {
                assert_eq!(image.bytes, bytes);
                assert_eq!(image.format, GpuiImageFormat::Png);
            }
            _ => panic!("expected ImageSource::Image"),
        }
    }

    #[test]
    fn test_still_image_mints_unique_ids() {
        let first = image_id(&png_source()).expect("image id");
        let second = image_id(&png_source()).expect("image id");
        assert_ne!(first, second);
    }

    #[test]
    fn test_image_source_converts_with_mapped_format() {
        for (encoded_format, gpui_format) in [
            (EncodedFormat::Png, GpuiImageFormat::Png),
            (EncodedFormat::Jpeg, GpuiImageFormat::Jpeg),
            (EncodedFormat::Gif, GpuiImageFormat::Gif),
            (EncodedFormat::WebP, GpuiImageFormat::Webp),
            (EncodedFormat::Bmp, GpuiImageFormat::Bmp),
            (EncodedFormat::Tiff, GpuiImageFormat::Tiff),
            (EncodedFormat::Svg, GpuiImageFormat::Svg),
        ] {
            let encoded = EncodedImage::passthrough(vec![9, 9], encoded_format);
            let source = image_source(encoded);
            match source {
                ImageSource::Image(image) => {
                    assert_eq!(image.format, gpui_format);
                    assert_eq!(image.bytes, vec![9, 9]);
                }
                _ => panic!("expected ImageSource::Image"),
            }
        }
    }

    #[test]
    fn test_cache_builds_once_and_reuses() {
        let mut cache = ImageCache::new();
        assert!(cache.is_empty());

        let mut builds = 0;
        let first = cache.get_or_insert("thumb", || {
            builds += 1;
            png_source()
        });
        let second = cache.get_or_insert("thumb", || {
            builds += 1;
            png_source()
        });
        assert_eq!(builds, 1);
        assert_eq!(image_id(&first), image_id(&second));
        assert_eq!(cache.len(), 1);

        assert!(cache.get("missing").is_none());
        cache.remove("thumb");
        assert!(cache.is_empty());
        cache.insert("thumb", png_source());
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn test_cache_evicts_least_recently_used() {
        let mut cache = ImageCache::with_capacity(2);
        cache.insert("a", png_source());
        cache.insert("b", png_source());

        // Touching "a" makes "b" the victim; inserting "c" evicts "b".
        assert!(cache.get("a").is_some());
        cache.insert("c", png_source());
        assert!(cache.get("a").is_some());
        assert!(cache.get("b").is_none());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.len(), 2);

        // Replacing an existing key evicts nothing.
        cache.insert("a", png_source());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn test_total_bytes_sums_image_payloads() {
        let mut cache = ImageCache::with_capacity(2);
        cache.insert("a", still_image(vec![0; 10], GpuiImageFormat::Png));
        cache.insert("b", still_image(vec![0; 32], GpuiImageFormat::Jpeg));
        assert_eq!(cache.total_bytes(), 42);
        cache.remove("a");
        assert_eq!(cache.total_bytes(), 32);
    }

    fn tiny_png(width: u32, height: u32) -> Vec<u8> {
        let pixels = vec![128; (width * height * 4) as usize];
        gpui_image_core::ImageBuffer::from_rgba8(width, height, pixels)
            .expect("procedural pixels match their dimensions")
            .encode(EncodableFormat::Png)
            .expect("encode procedural png")
    }

    #[test]
    fn test_load_request_defaults() {
        let request = LoadRequest::new();
        assert_eq!(request.max_edge(), None);
        assert!(request.auto_orient());
        assert_eq!(request.format(), EncodableFormat::Png);
        assert_eq!(LoadRequest::default(), request);
    }

    #[test]
    fn test_load_request_processes_round_trip() {
        let bytes = tiny_png(12, 8);
        let request = LoadRequest::new().with_max_edge(Some(6));
        let encoded = request.process(&bytes).expect("process png");
        assert_eq!(encoded.format(), EncodedFormat::Png);
        let decoded = gpui_image_core::ImageBuffer::decode(encoded.bytes()).expect("decode result");
        assert_eq!(decoded.dimensions(), (6, 4));
    }

    #[test]
    fn test_load_request_rejects_garbage() {
        assert!(LoadRequest::new().process(b"not an image").is_err());
        assert!(LoadRequest::new().process(&[]).is_err());
    }

    #[test]
    fn test_load_error_messages() {
        assert!(!LoadError::Fetch("gone".to_owned()).to_string().is_empty());
        let error = match LoadRequest::new().process(b"not an image") {
            Ok(_) => panic!("garbage is rejected"),
            Err(error) => error,
        };
        assert!(!LoadError::Process(error).to_string().is_empty());
    }

    #[test]
    fn test_loader_begin_finish_status() {
        let mut loader = ImageLoader::with_capacity(2);
        assert!(matches!(loader.status("a"), LoadStatus::Missing));
        assert_eq!(loader.pending_count(), 0);

        assert!(loader.begin_load("a"));
        assert!(!loader.begin_load("a"));
        assert!(loader.is_pending("a"));
        assert_eq!(loader.pending_count(), 1);
        assert!(matches!(loader.status("a"), LoadStatus::Pending));

        loader.finish_load("a", Ok(png_source()));
        assert!(!loader.is_pending("a"));
        assert!(matches!(loader.status("a"), LoadStatus::Ready(_)));
        assert!(loader.cached("a").is_some());
        // A cached key needs no new fetch.
        assert!(!loader.begin_load("a"));
    }

    #[test]
    fn test_loader_failure_is_sticky_and_retryable() {
        let mut loader = ImageLoader::new();
        assert!(loader.begin_load("a"));
        loader.finish_load("a", Err(LoadError::Fetch("gone".to_owned())));
        assert_eq!(loader.error("a"), Some("cannot fetch image: gone"));
        assert!(matches!(loader.status("a"), LoadStatus::Failed(_)));

        // The sync reservation path re-arms a failed key, like `retry` does.
        assert!(loader.begin_load("a"));
        assert!(loader.error("a").is_none());
        loader.finish_load("a", Ok(png_source()));
        assert!(matches!(loader.status("a"), LoadStatus::Ready(_)));
    }

    #[test]
    fn test_loader_cancel_remove_clear() {
        let mut loader = ImageLoader::new();
        assert!(loader.begin_load("a"));
        loader.cancel("a");
        assert!(!loader.is_pending("a"));
        assert!(matches!(loader.status("a"), LoadStatus::Missing));

        assert!(loader.begin_load("a"));
        loader.finish_load("a", Ok(png_source()));
        // Cancelling a ready key keeps its pixels.
        loader.cancel("a");
        assert!(matches!(loader.status("a"), LoadStatus::Ready(_)));

        loader.remove("a");
        assert!(matches!(loader.status("a"), LoadStatus::Missing));
        assert!(loader.is_empty());

        assert!(loader.begin_load("b"));
        loader.finish_load("b", Err(LoadError::Fetch("gone".to_owned())));
        loader.clear();
        assert!(loader.is_empty());
        assert_eq!(loader.pending_count(), 0);
        assert!(loader.error("b").is_none());
    }

    #[test]
    fn test_loader_evicts_through_result_cache() {
        let mut loader = ImageLoader::with_capacity(1);
        assert_eq!(loader.capacity(), 1);
        assert!(loader.begin_load("a"));
        loader.finish_load("a", Ok(png_source()));
        assert_eq!(loader.len(), 1);
        assert!(loader.begin_load("b"));
        loader.finish_load("b", Ok(png_source()));
        assert!(matches!(loader.status("a"), LoadStatus::Missing));
        assert!(matches!(loader.status("b"), LoadStatus::Ready(_)));
    }
}
