pub mod notify;
pub mod screenshot;
pub mod sound;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use image::ImageFormat;

use crate::config::AppPaths;
use crate::domain::MediaKind;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Platform command used to open a local file or URL in the user's default handler.
pub fn system_open_command() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

/// Manages on-disk caching of stickers, avatars, and chat images under XDG cache directories.
#[derive(Clone)]
pub struct MediaCacheManager {
    inner: Arc<MediaCacheInner>,
}

struct MediaCacheInner {
    paths: AppPaths,
    http: reqwest::Client,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

/// Build the LINE Sticker CDN URL for an Android PNG sticker asset.
pub fn sticker_cdn_url(sticker_id: &str) -> String {
    format!(
        "https://stickershop.line-scdn.net/stickershop/v1/sticker/{sticker_id}/android/sticker.png"
    )
}

/// Normalize a LINE profile/group `picture_path` into a downloadable HTTPS avatar URL.
pub fn avatar_cdn_url(picture_path: &str) -> String {
    let trimmed = picture_path.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    format!("https://obs.line-scdn.net{normalized}/preview")
}

/// Sanitize a cache key so it only contains ASCII alphanumeric characters, `-`, or `_`.
/// Prevents path traversal (e.g. `../`) and invalid filename characters.
pub fn sanitize_key(raw: &str) -> String {
    if raw.is_empty() {
        return "unknown".to_string();
    }
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Sanitize an optional user/server-provided filename so it cannot traverse directories,
/// start with a dot, or contain path separators or control characters.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    // Take only the trailing path segment if separators are present.
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned: String = tail
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    let trimmed = cleaned.trim_start_matches(['.', '_']).trim_end_matches('.');
    if trimmed.is_empty() {
        None
    } else {
        // Limit length to keep filenames well within Linux NAME_MAX (255 bytes).
        let limited: String = trimmed.chars().take(120).collect();
        Some(limited)
    }
}

impl MediaCacheManager {
    /// Construct a new `MediaCacheManager` with a configured HTTP client.
    pub fn new(paths: AppPaths) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .context("failed to build HTTP client for MediaCacheManager")?;

        Ok(Self {
            inner: Arc::new(MediaCacheInner {
                paths,
                http,
                in_flight: Arc::new(Mutex::new(HashSet::new())),
            }),
        })
    }

    /// Return the local directory used for cached and captured chat images.
    pub fn images_dir(&self) -> &Path {
        &self.inner.paths.images_dir
    }

    /// Return the deterministic cache path for a sticker PNG.
    pub fn sticker_cache_path(&self, sticker_id: &str) -> PathBuf {
        self.inner
            .paths
            .stickers_dir
            .join(format!("{}.png", sanitize_key(sticker_id)))
    }

    /// Return the existing cached sticker PNG path if one already exists and is non-empty.
    pub fn existing_sticker_path(&self, sticker_id: &str) -> Option<PathBuf> {
        let candidate = self.sticker_cache_path(sticker_id);
        is_non_empty_file(&candidate).then_some(candidate)
    }

    /// Return the existing cached image path for `message_id` if one already exists and is non-empty.
    pub fn existing_image_path(&self, message_id: &str) -> Option<PathBuf> {
        let safe = sanitize_key(message_id);
        for ext in ["png", "jpg", "webp"] {
            let candidate = self.inner.paths.images_dir.join(format!("{safe}.{ext}"));
            if is_non_empty_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// Return the existing cached video preview thumbnail for `message_id` if present and non-empty.
    pub fn existing_video_preview_path(&self, message_id: &str) -> Option<PathBuf> {
        let safe = sanitize_key(message_id);
        for ext in ["png", "jpg", "webp"] {
            let candidate = self
                .inner
                .paths
                .images_dir
                .join(format!("vprev_{safe}.{ext}"));
            if is_non_empty_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// Return the deterministic local cache path for a media attachment of `kind`.
    pub fn media_file_path(
        &self,
        message_id: &str,
        kind: MediaKind,
        suggested_filename: Option<&str>,
    ) -> PathBuf {
        let safe_id = sanitize_key(message_id);
        match kind {
            MediaKind::Video => self.inner.paths.files_dir.join(format!("{safe_id}.mp4")),
            MediaKind::Audio => self.inner.paths.files_dir.join(format!("{safe_id}.m4a")),
            MediaKind::File => {
                if let Some(safe_name) = suggested_filename.and_then(sanitize_filename) {
                    self.inner
                        .paths
                        .files_dir
                        .join(format!("{safe_id}_{safe_name}"))
                } else {
                    self.inner.paths.files_dir.join(format!("{safe_id}.bin"))
                }
            }
            MediaKind::Image => self.inner.paths.images_dir.join(format!("{safe_id}.jpg")),
            MediaKind::VideoPreview => self
                .inner
                .paths
                .images_dir
                .join(format!("vprev_{safe_id}.jpg")),
        }
    }

    /// Return an existing non-empty cached media path for `message_id` and `kind` if available.
    pub fn existing_media_file_path(
        &self,
        message_id: &str,
        kind: MediaKind,
        suggested_filename: Option<&str>,
    ) -> Option<PathBuf> {
        match kind {
            MediaKind::Image => self.existing_image_path(message_id),
            MediaKind::VideoPreview => self.existing_video_preview_path(message_id),
            MediaKind::Video | MediaKind::Audio | MediaKind::File => {
                let candidate = self.media_file_path(message_id, kind, suggested_filename);
                is_non_empty_file(&candidate).then_some(candidate)
            }
        }
    }

    /// Return the deterministic cache path for a user/group avatar.
    pub fn avatar_cache_path(&self, mid: &str) -> PathBuf {
        self.inner
            .paths
            .avatars_dir
            .join(format!("{}.jpg", sanitize_key(mid)))
    }

    /// Attempt to claim an in-flight download key. Returns `true` if claimed, `false` if already running.
    pub fn try_claim(&self, key: &str) -> bool {
        match self.inner.in_flight.lock() {
            Ok(mut set) => set.insert(key.to_string()),
            Err(poisoned) => poisoned.into_inner().insert(key.to_string()),
        }
    }

    /// Release a previously claimed in-flight download key.
    pub fn release(&self, key: &str) {
        match self.inner.in_flight.lock() {
            Ok(mut set) => {
                set.remove(key);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(key);
            }
        }
    }

    /// Ensure a sticker PNG is cached on disk, downloading from the LINE Sticker CDN if absent.
    pub async fn ensure_sticker(&self, sticker_id: &str) -> Result<PathBuf> {
        let dest = self.sticker_cache_path(sticker_id);
        if is_non_empty_file(&dest) {
            return Ok(dest);
        }

        let url = sticker_cdn_url(sticker_id);
        let bytes = self.download_bytes(&url).await?;
        write_atomic(&dest, &bytes).await?;
        Ok(dest)
    }

    /// Ensure a user/group avatar is cached on disk, downloading from `url` if absent.
    pub async fn ensure_avatar(&self, mid: &str, url: &str) -> Result<PathBuf> {
        let dest = self.avatar_cache_path(mid);
        if is_non_empty_file(&dest) {
            return Ok(dest);
        }

        let resolved_url = avatar_cdn_url(url);
        let bytes = self.download_bytes(&resolved_url).await?;
        write_atomic(&dest, &bytes).await?;
        Ok(dest)
    }

    /// Save downloaded image bytes into `images_dir` with an extension detected from the image header.
    pub async fn save_image_bytes(&self, message_id: &str, bytes: &[u8]) -> Result<PathBuf> {
        if bytes.is_empty() {
            bail!("cannot save empty image payload for message {message_id}");
        }

        let ext = match image::guess_format(bytes) {
            Ok(ImageFormat::Png) => "png",
            Ok(ImageFormat::WebP) => "webp",
            _ => "jpg",
        };
        let dest = self
            .inner
            .paths
            .images_dir
            .join(format!("{}.{ext}", sanitize_key(message_id)));
        write_atomic(&dest, bytes).await?;
        Ok(dest)
    }

    /// Save downloaded video preview thumbnail bytes into `images_dir` with detected extension.
    pub async fn save_video_preview(&self, message_id: &str, bytes: &[u8]) -> Result<PathBuf> {
        if bytes.is_empty() {
            bail!("cannot save empty video preview payload for message {message_id}");
        }

        let ext = match image::guess_format(bytes) {
            Ok(ImageFormat::Png) => "png",
            Ok(ImageFormat::WebP) => "webp",
            _ => "jpg",
        };
        let dest = self
            .inner
            .paths
            .images_dir
            .join(format!("vprev_{}.{ext}", sanitize_key(message_id)));
        write_atomic(&dest, bytes).await?;
        Ok(dest)
    }

    /// Save downloaded media bytes (video, audio, file, image, or video preview) atomically.
    pub async fn save_media_file(
        &self,
        message_id: &str,
        kind: MediaKind,
        suggested_filename: Option<&str>,
        bytes: &[u8],
    ) -> Result<PathBuf> {
        if bytes.is_empty() {
            bail!("cannot save empty media payload for message {message_id}");
        }

        match kind {
            MediaKind::Image => self.save_image_bytes(message_id, bytes).await,
            MediaKind::VideoPreview => self.save_video_preview(message_id, bytes).await,
            MediaKind::Video | MediaKind::Audio | MediaKind::File => {
                let dest = self.media_file_path(message_id, kind, suggested_filename);
                write_atomic(&dest, bytes).await?;
                Ok(dest)
            }
        }
    }

    /// Copy an outgoing user-selected image into `images_dir` so cached display continues working
    /// even if the original file is moved or deleted.
    pub async fn copy_outgoing_image(&self, message_id: &str, src: &Path) -> Result<PathBuf> {
        let bytes = tokio::fs::read(src)
            .await
            .with_context(|| format!("failed to read outgoing image {}", src.display()))?;
        self.save_image_bytes(message_id, &bytes).await
    }

    async fn download_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self
            .inner
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("failed to GET media from {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("media download failed with HTTP {} for {url}", status.as_u16());
        }
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("failed to read media response body from {url}"))?;
        if bytes.is_empty() {
            bail!("media download returned empty body for {url}");
        }
        Ok(bytes.to_vec())
    }
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

pub(crate) async fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("media destination path has no parent directory")?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("failed to create media cache dir {}", parent.display()))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "media".to_string());
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    tokio::fs::write(&tmp_path, bytes)
        .await
        .with_context(|| format!("failed to write temp media file {}", tmp_path.display()))?;

    if let Err(err) = tokio::fs::rename(&tmp_path, dest).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err).with_context(|| {
            format!(
                "failed to atomically rename {} to {}",
                tmp_path.display(),
                dest.display()
            )
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageBuffer, Rgba};

    use super::*;

    fn test_paths(tmp: &Path) -> AppPaths {
        AppPaths::from_base_dirs(tmp.join("data"), tmp.join("cache"), tmp.join("config"))
    }

    #[test]
    fn sanitize_key_blocks_path_traversal_and_special_chars() {
        assert_eq!(sanitize_key("../../etc/passwd"), "______etc_passwd");
        assert_eq!(sanitize_key("msg_123-abc"), "msg_123-abc");
        assert_eq!(sanitize_key("a/b\\c:d?e"), "a_b_c_d_e");
        assert_eq!(sanitize_key(""), "unknown");
        assert!(!sanitize_key("../secret").contains(".."));
        assert!(!sanitize_key("../secret").contains('/'));
    }

    #[test]
    fn cdn_url_formatters_work() {
        assert_eq!(
            sticker_cdn_url("1988"),
            "https://stickershop.line-scdn.net/stickershop/v1/sticker/1988/android/sticker.png"
        );
        assert_eq!(
            avatar_cdn_url("/0hAbCdEf"),
            "https://obs.line-scdn.net/0hAbCdEf/preview"
        );
        assert_eq!(
            avatar_cdn_url("0hAbCdEf"),
            "https://obs.line-scdn.net/0hAbCdEf/preview"
        );
        assert_eq!(
            avatar_cdn_url("https://example.com/pic.jpg"),
            "https://example.com/pic.jpg"
        );
    }

    #[tokio::test]
    async fn save_image_bytes_detects_png_and_supports_lookup_and_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;

        let manager = MediaCacheManager::new(paths.clone())?;

        // Encode a small 4x4 PNG in memory using the `image` crate.
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(4, 4, Rgba([6, 199, 85, 255]));
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)?;

        let saved = manager.save_image_bytes("../img_1", &png_bytes).await?;
        assert!(saved.starts_with(&paths.images_dir));
        assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(std::fs::read(&saved)?, png_bytes);

        let found = manager.existing_image_path("../img_1");
        assert_eq!(found, Some(saved.clone()));

        // Verify copy_outgoing_image caches a separate copy.
        let copied = manager.copy_outgoing_image("out_2", &saved).await?;
        assert!(copied.starts_with(&paths.images_dir));
        assert_eq!(copied.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(std::fs::read(&copied)?, png_bytes);

        // Verify in-flight deduplication claim/release.
        assert!(manager.try_claim("img:out_2"));
        assert!(!manager.try_claim("img:out_2"));
        manager.release("img:out_2");
        assert!(manager.try_claim("img:out_2"));

        Ok(())
    }

    #[tokio::test]
    async fn save_media_file_and_filename_sanitization_block_traversal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let manager = MediaCacheManager::new(paths.clone())?;

        // Filename sanitization must neutralize path traversal and hidden dotfiles.
        assert_eq!(sanitize_filename("../../evil.sh").as_deref(), Some("evil.sh"));
        assert_eq!(sanitize_filename(".."), None);
        assert_eq!(sanitize_filename(".secret"), Some("secret".to_string()));
        assert_eq!(
            sanitize_filename("report..2026.pdf").as_deref(),
            Some("report_2026.pdf")
        );

        let saved_file = manager
            .save_media_file(
                "../msg_42",
                MediaKind::File,
                Some("../../evil.sh"),
                b"safe payload",
            )
            .await?;
        assert_eq!(saved_file.parent(), Some(paths.files_dir.as_path()));
        assert!(!saved_file.to_string_lossy().contains(".."));
        assert_eq!(std::fs::read(&saved_file)?, b"safe payload");
        assert_eq!(
            manager.existing_media_file_path("../msg_42", MediaKind::File, Some("../../evil.sh")),
            Some(saved_file)
        );

        let saved_video = manager
            .save_media_file("vid_1", MediaKind::Video, None, b"mp4bytes")
            .await?;
        assert_eq!(saved_video, paths.files_dir.join("vid_1.mp4"));
        assert_eq!(
            manager.existing_media_file_path("vid_1", MediaKind::Video, None),
            Some(saved_video)
        );

        let saved_audio = manager
            .save_media_file("aud_1", MediaKind::Audio, None, b"m4abytes")
            .await?;
        assert_eq!(saved_audio, paths.files_dir.join("aud_1.m4a"));

        // Video preview saved into images_dir with `vprev_` prefix and detected PNG extension.
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(2, 2, Rgba([10, 20, 30, 255]));
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)?;
        let saved_prev = manager.save_video_preview("vid_1", &png_bytes).await?;
        assert_eq!(saved_prev, paths.images_dir.join("vprev_vid_1.png"));
        assert_eq!(manager.existing_video_preview_path("vid_1"), Some(saved_prev));

        Ok(())
    }
}
