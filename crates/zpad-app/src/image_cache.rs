//! Downscaled cache for raster images embedded in Markdown.
//!
//! The Markdown source stays the document of record: this module never edits
//! a file or a link. For an oversized local raster image, `prepare` decodes it
//! once, downsizes it to the display cap, and stores a PNG in a shared cache
//! directory. Everything else (small images, SVG, unknown or corrupt formats,
//! and images above the decode budget) is reported to the caller, which keeps
//! rendering the original link.
//!
//! The cache key is derived from the canonical source path, the file length,
//! and the modification time, so editing an image produces a new entry instead
//! of a stale hit. `prune` bounds the directory to a byte budget, deleting the
//! oldest files first.

use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Longest side of a cached preview, in pixels.
pub const MAX_DISPLAY_PX: u32 = 1512;

/// Images with more pixels than this are never decoded.
pub const MAX_DECODE_PX: u64 = 24_000_000;

/// Largest local image file accepted, matching the preview's 10 MB limit.
pub const MAX_LOCAL_BYTES: u64 = 10 << 20;

/// Largest remote response body accepted. Larger downloads are aborted
/// before they can consume memory or fill the cache.
pub const MAX_REMOTE_BYTES: u64 = 10 << 20;

/// Total size `prepare` leaves in the cache directory (64 MiB).
pub const MAX_CACHE_BYTES: u64 = 64 << 20;

/// Overall deadline for one remote image download, including its body.
pub const REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns a path that can be shown in place of `path`.
///
/// * Images whose longest side is already at most [`MAX_DISPLAY_PX`] are
///   returned unchanged; no cache directory is touched.
/// * Larger images within [`MAX_DECODE_PX`] are downscaled (aspect ratio
///   preserved, Lanczos3) and saved as PNG in `cache_dir`. The cache file is
///   reused when the source is unchanged.
/// * `None` means the file is not a decodable raster image (SVG, unknown
///   format, unreadable header, or a failed decode), or it is too large to
///   decode safely. Callers must keep the original link in that case.
pub fn prepare(path: &Path, cache_dir: &Path) -> Option<PathBuf> {
    let Ok(metadata) = fs::metadata(path) else {
        return None;
    };
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > MAX_LOCAL_BYTES {
        return None;
    }
    // Read only the header first; this rejects SVG and unknown formats before
    // a single pixel is decoded.
    let (width, height) = image::image_dimensions(path).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    if !needs_resize(width, height) {
        return Some(path.to_path_buf());
    }
    if !should_process(width, height) {
        // Over the decode budget. The caller keeps the original link.
        return None;
    }

    let key = cache_key(
        path,
        metadata.len(),
        metadata.modified().unwrap_or(UNIX_EPOCH),
    );
    let cached = cache_dir.join(key);
    if is_reusable(&cached) {
        return Some(cached);
    }

    fs::create_dir_all(cache_dir).ok()?;
    let source = decode(path)?;
    let (target_width, target_height) = scaled_dimensions(width, height);
    let resized = source.resize_exact(
        target_width,
        target_height,
        image::imageops::FilterType::Lanczos3,
    );

    let temp = temp_path(cache_dir, &cached);
    if resized
        .save_with_format(&temp, image::ImageFormat::Png)
        .is_err()
    {
        let _ = fs::remove_file(&temp);
        return None;
    }
    if fs::rename(&temp, &cached).is_err() {
        // A concurrent writer with the same key may have published first;
        // its contents are equivalent for this source version.
        let _ = fs::remove_file(&temp);
        if !is_reusable(&cached) {
            return None;
        }
    }

    prune(cache_dir, MAX_CACHE_BYTES);
    Some(cached)
}

/// The cache file for `url`, if a completed download is present.
pub fn remote_cached(url: &str, cache_dir: &Path) -> Option<PathBuf> {
    let cached = cache_dir.join(remote_key(url));
    is_reusable(&cached).then_some(cached)
}

/// Validates, downscales and caches one downloaded remote image.
///
/// The body must already be limited to [`MAX_REMOTE_BYTES`]; this function
/// additionally rejects images over [`MAX_DECODE_PX`] before decoding and
/// normalizes every accepted image to a PNG no larger than
/// [`MAX_DISPLAY_PX`] on its longest side. SVG, unknown formats and corrupt
/// data return `None` so the preview can show the alt text instead.
pub fn store_remote(bytes: &[u8], url: &str, cache_dir: &Path) -> Option<PathBuf> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_REMOTE_BYTES {
        return None;
    }
    let cached = cache_dir.join(remote_key(url));
    if is_reusable(&cached) {
        return Some(cached);
    }
    let dimensions = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    let (width, height) = dimensions;
    if width == 0 || height == 0 || !within_decode_budget(width, height) {
        return None;
    }
    fs::create_dir_all(cache_dir).ok()?;
    let source = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let resized = if needs_resize(width, height) {
        let (target_width, target_height) = scaled_dimensions(width, height);
        source.resize_exact(
            target_width,
            target_height,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        source
    };

    let temp = temp_path(cache_dir, &cached);
    if resized
        .save_with_format(&temp, image::ImageFormat::Png)
        .is_err()
    {
        let _ = fs::remove_file(&temp);
        return None;
    }
    if fs::rename(&temp, &cached).is_err() {
        let _ = fs::remove_file(&temp);
        if !is_reusable(&cached) {
            return None;
        }
    }
    prune(cache_dir, MAX_CACHE_BYTES);
    Some(cached)
}

fn remote_key(url: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    MAX_DISPLAY_PX.hash(&mut hasher);
    MAX_REMOTE_BYTES.hash(&mut hasher);
    format!("remote-{:016x}.png", hasher.finish())
}

/// Deletes files in `cache_dir`, oldest modification time first, until the
/// total size is at most `max_bytes`. Directories and other non-file entries
/// are never removed. The directory is created when missing.
pub fn prune(cache_dir: &Path, max_bytes: u64) {
    let _ = fs::create_dir_all(cache_dir);
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };

    let mut files: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        // `DirEntry::file_type` and `DirEntry::metadata` do not follow
        // symlinks, so links to files outside the cache count as non-files.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        total = total.saturating_add(metadata.len());
        files.push((
            metadata.modified().unwrap_or(UNIX_EPOCH),
            entry.path(),
            metadata.len(),
        ));
    }
    if total <= max_bytes {
        return;
    }

    // Oldest first; the path tie-break keeps runs deterministic on file
    // systems with coarse modification timestamps.
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path, len) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Whether a header-reported size is worth decoding and caching.
fn should_process(width: u32, height: u32) -> bool {
    needs_resize(width, height) && within_decode_budget(width, height)
}

fn needs_resize(width: u32, height: u32) -> bool {
    width.max(height) > MAX_DISPLAY_PX
}

fn within_decode_budget(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) <= MAX_DECODE_PX
}

/// Target size with the aspect ratio preserved and both sides at most
/// [`MAX_DISPLAY_PX`]. The longest side lands exactly on the cap.
fn scaled_dimensions(width: u32, height: u32) -> (u32, u32) {
    if width >= height {
        (MAX_DISPLAY_PX, scaled_side(height, width))
    } else {
        (scaled_side(width, height), MAX_DISPLAY_PX)
    }
}

fn scaled_side(side: u32, longest: u32) -> u32 {
    let scaled =
        (u64::from(side) * u64::from(MAX_DISPLAY_PX) + u64::from(longest) / 2) / u64::from(longest);
    u32::try_from(scaled)
        .unwrap_or(MAX_DISPLAY_PX)
        .clamp(1, MAX_DISPLAY_PX)
}

/// Deterministic cache file name for one version of one source image.
///
/// `DefaultHasher` is deterministic for a fixed Rust release (the std docs do
/// not promise this across releases) and the workspace pins its toolchain.
/// A hash collision between versions is also guarded by the explicit length
/// suffix, so two files with different sizes cannot share a name.
fn cache_key(path: &Path, len: u64, modified: SystemTime) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let modified_nanos = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    canonical.hash(&mut hasher);
    len.hash(&mut hasher);
    modified_nanos.hash(&mut hasher);
    // Include the cap so changing MAX_DISPLAY_PX never reuses old sizes.
    MAX_DISPLAY_PX.hash(&mut hasher);
    format!("{:016x}-{len:x}.png", hasher.finish())
}

fn decode(path: &Path) -> Option<image::DynamicImage> {
    image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()
}

fn is_reusable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.len() > 0)
        .unwrap_or(false)
}

/// Unique sibling of the final cache file, so the move into place is atomic
/// and a crash never leaves a half-written PNG at the published name.
fn temp_path(cache_dir: &Path, cached: &Path) -> PathBuf {
    let stem = cached
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("image");
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    cache_dir.join(format!(".{stem}.{pid}.{unique}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Minimal RAII temporary directory; zpad-app has no `tempfile` dev
    /// dependency and this file must not add one.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "zpad-image-cache-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 80, 120, 255]));
        image
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    /// CRC-32 (IEEE) as used by PNG chunks.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    /// Rewrites the IHDR dimensions of a real PNG in place (with a valid CRC)
    /// so a tiny file reports a huge size without allocating the image.
    fn patch_png_dimensions(bytes: &mut [u8], width: u32, height: u32) {
        assert_eq!(&bytes[12..16], b"IHDR");
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
    }

    #[test]
    fn small_image_returns_original_path() {
        let dir = TempDir::new("small");
        let source = dir.path().join("small.png");
        write_png(&source, 640, 480);
        let cache = dir.path().join("cache");

        assert_eq!(prepare(&source, &cache), Some(source.clone()));
        assert!(!cache.exists(), "small images must not create a cache");
    }

    #[test]
    fn large_image_is_resized_into_the_cache() {
        let dir = TempDir::new("large");
        let source = dir.path().join("wide.png");
        write_png(&source, 2_000, 1_000);
        let cache = dir.path().join("cache");

        let prepared = prepare(&source, &cache).expect("large image should be cached");
        assert_ne!(prepared, source);
        assert_eq!(prepared.parent(), Some(cache.as_path()));
        assert_eq!(
            prepared.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );

        let (width, height) = image::image_dimensions(&prepared).unwrap();
        assert_eq!((width, height), (MAX_DISPLAY_PX, 756));
        assert!(cache.is_dir());
    }

    #[test]
    fn cache_names_are_deterministic_and_versioned() {
        let dir = TempDir::new("deterministic");
        let source = dir.path().join("photo.png");
        write_png(&source, 2_400, 1_600);
        let cache = dir.path().join("cache");

        let first = prepare(&source, &cache).unwrap();
        let second = prepare(&source, &cache).unwrap();
        assert_eq!(first, second, "unchanged source must reuse the cache entry");

        let metadata = fs::metadata(&source).unwrap();
        let len = metadata.len();
        let modified = metadata.modified().unwrap();
        let base = cache_key(&source, len, modified);
        assert_ne!(base, cache_key(&source, len + 1, modified));
        assert_ne!(
            base,
            cache_key(&source, len, modified + Duration::from_secs(1))
        );
    }

    #[test]
    fn prune_deletes_oldest_files_until_under_budget() {
        let dir = TempDir::new("prune");
        let cache = dir.path();
        let nested = cache.join("nested");
        fs::create_dir(&nested).unwrap();

        let mut paths = Vec::new();
        for index in 0..3 {
            let path = cache.join(format!("{index}.png"));
            fs::write(&path, [0u8; 10]).unwrap();
            std::thread::sleep(Duration::from_millis(10));
            paths.push(path);
        }

        prune(cache, 20);
        assert!(!paths[0].exists(), "oldest file should be removed first");
        assert!(paths[1].exists());
        assert!(paths[2].exists());
        assert!(nested.is_dir(), "directories must never be deleted");

        // Mirrors `prune`: only regular files count toward the budget.
        let total: u64 = fs::read_dir(cache)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
            })
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum();
        assert!(total <= 20);
    }

    #[test]
    fn prune_creates_a_missing_cache_directory() {
        let dir = TempDir::new("prune-create");
        let cache = dir.path().join("missing");
        prune(&cache, MAX_CACHE_BYTES);
        assert!(cache.is_dir());
    }

    #[test]
    fn decode_budget_rejects_oversize_images_without_decoding() {
        assert!(!should_process(MAX_DISPLAY_PX, MAX_DISPLAY_PX));
        assert!(should_process(MAX_DISPLAY_PX + 1, 1));
        assert!(should_process(6_000, 4_000)); // exactly 24 MP
        assert!(!should_process(6_001, 4_000)); // just over 24 MP
        assert!(!should_process(8_000, 8_000));

        assert_eq!(scaled_dimensions(8_000, 4_000), (1512, 756));
        assert_eq!(scaled_dimensions(4_000, 8_000), (756, 1512));
        assert_eq!(scaled_dimensions(10_000, 1), (1512, 1));
    }

    #[test]
    fn prepare_rejects_an_oversized_header_without_decoding() {
        let dir = TempDir::new("oversized");
        let small = dir.path().join("template.png");
        write_png(&small, 4, 4);
        let mut bytes = fs::read(&small).unwrap();
        patch_png_dimensions(&mut bytes, 7_000, 4_000);
        let source = dir.path().join("huge.png");
        fs::write(&source, &bytes).unwrap();

        // The header alone proves the source is over the decode budget.
        assert_eq!(image::image_dimensions(&source).unwrap(), (7_000, 4_000));
        let cache = dir.path().join("cache");
        assert_eq!(prepare(&source, &cache), None);
        assert!(!cache.exists(), "rejected sources must not reach the cache");
    }

    #[test]
    fn undecodable_and_svg_sources_are_rejected() {
        let dir = TempDir::new("reject");
        let cache = dir.path().join("cache");

        let svg = dir.path().join("icon.svg");
        fs::write(&svg, "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
        assert_eq!(prepare(&svg, &cache), None);

        let broken = dir.path().join("broken.png");
        fs::write(&broken, b"not a png").unwrap();
        assert_eq!(prepare(&broken, &cache), None);
        assert!(!cache.exists());
    }

    #[test]
    fn local_files_over_the_size_cap_are_rejected() {
        let dir = TempDir::new("local-cap");
        let source = dir.path().join("big.png");
        fs::write(&source, vec![0u8; MAX_LOCAL_BYTES as usize + 1]).unwrap();
        let cache = dir.path().join("cache");
        assert_eq!(prepare(&source, &cache), None);
        assert!(!cache.exists());
    }

    #[test]
    fn remote_images_are_normalized_to_the_display_cap() {
        let dir = TempDir::new("remote");
        let cache = dir.path().join("cache");
        let source = dir.path().join("wide.png");
        write_png(&source, 1_600, 120);
        let bytes = fs::read(&source).unwrap();

        let cached = store_remote(&bytes, "https://example.com/wide.png", &cache)
            .expect("remote image should be cached");
        assert_eq!(cached.parent(), Some(cache.as_path()));
        let (width, height) = image::image_dimensions(&cached).unwrap();
        assert_eq!(width, MAX_DISPLAY_PX);
        assert!(height > 0 && height < 120);

        assert_eq!(
            remote_cached("https://example.com/wide.png", &cache),
            Some(cached.clone())
        );
        assert_eq!(remote_cached("https://example.com/other.png", &cache), None);
        assert_eq!(
            store_remote(&bytes, "https://example.com/wide.png", &cache),
            Some(cached),
            "unchanged remote URLs reuse their cache entry"
        );
    }

    #[test]
    fn remote_body_and_dimension_limits_are_enforced() {
        let dir = TempDir::new("remote-limits");
        let cache = dir.path().join("cache");

        let too_large = vec![0u8; MAX_REMOTE_BYTES as usize + 1];
        assert_eq!(
            store_remote(&too_large, "https://example.com/too-large.png", &cache),
            None
        );

        let small = dir.path().join("template.png");
        write_png(&small, 4, 4);
        let mut bytes = fs::read(&small).unwrap();
        patch_png_dimensions(&mut bytes, 7_000, 4_000);
        assert_eq!(
            store_remote(&bytes, "https://example.com/huge.png", &cache),
            None
        );
        assert!(!cache.exists(), "rejected downloads must not be cached");
    }
}
