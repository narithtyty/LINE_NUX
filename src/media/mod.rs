pub mod notify;
pub mod screenshot;
pub mod sound;

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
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

const MAX_CACHE_KEY_BYTES: usize = 64;
const MAX_CACHE_FILENAME_BYTES: usize = 140;
const MAX_SAVE_FILENAME_BYTES: usize = 200;
const MAX_TMP_BASE_BYTES: usize = 180;
const MAX_PRESERVED_EXT_BYTES: usize = 20;
pub const MAX_CDN_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;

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

/// Return `true` if `sticker_id` is a non-empty ASCII decimal identifier.
pub fn is_valid_sticker_id(sticker_id: &str) -> bool {
    let trimmed = sticker_id.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit())
}

/// Return `true` when `host` belongs to an expected LINE CDN domain.
pub fn is_allowed_line_cdn_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "line-scdn.net" | "line.naver.jp" | "line.me"
    ) || normalized.ends_with(".line-scdn.net")
        || normalized.ends_with(".line.naver.jp")
        || normalized.ends_with(".line.me")
}

/// Return `true` when `url` uses `https://` without userinfo and targets an allowed LINE CDN host.
pub fn is_allowed_line_cdn_url(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    url.host_str().is_some_and(is_allowed_line_cdn_host)
}

/// Build the LINE Sticker CDN URL for an Android PNG sticker asset.
/// Rejects non-digit `sticker_id` values to prevent URL path injection.
pub fn sticker_cdn_url(sticker_id: &str) -> Result<String> {
    let trimmed = sticker_id.trim();
    if !is_valid_sticker_id(trimmed) {
        bail!("invalid sticker_id: expected ASCII digits");
    }
    Ok(format!(
        "https://stickershop.line-scdn.net/stickershop/v1/sticker/{trimmed}/android/sticker.png"
    ))
}

/// Normalize a LINE profile/group `picture_path` into a validated downloadable HTTPS avatar URL.
/// Full URLs must use `https://` targeting an allowed LINE CDN host (`*.line-scdn.net`,
/// `*.line.naver.jp`, `*.line.me`); relative paths map to `https://obs.line-scdn.net/{path}/preview`.
pub fn avatar_cdn_url(picture_path: &str) -> Result<String> {
    let trimmed = picture_path.trim();
    if trimmed.is_empty() {
        bail!("empty avatar picture_path");
    }
    if trimmed.contains("://") {
        let parsed = reqwest::Url::parse(trimmed)
            .with_context(|| format!("invalid avatar URL: {trimmed}"))?;
        if !is_allowed_line_cdn_url(&parsed) {
            bail!("disallowed avatar URL host or scheme: {trimmed}");
        }
        return Ok(parsed.to_string());
    }
    if trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '@' | '\\'))
    {
        bail!("invalid relative avatar path: {trimmed}");
    }
    let normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    let url = format!("https://obs.line-scdn.net{normalized}/preview");
    let parsed = reqwest::Url::parse(&url)
        .with_context(|| format!("invalid normalized avatar URL: {url}"))?;
    if !is_allowed_line_cdn_url(&parsed) {
        bail!("disallowed normalized avatar URL: {url}");
    }
    Ok(url)
}

/// Sanitize a cache key so it only contains ASCII alphanumeric characters, `-`, or `_`,
/// capped to [`MAX_CACHE_KEY_BYTES`] bytes so cache paths stay within Linux `NAME_MAX`.
/// Prevents path traversal (e.g. `../`) and invalid filename characters.
pub fn sanitize_key(raw: &str) -> String {
    if raw.is_empty() {
        return "unknown".to_string();
    }
    raw.chars()
        .take(MAX_CACHE_KEY_BYTES)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_preserving_ext(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if let Some((stem, ext)) = s.rsplit_once('.') {
        if !stem.is_empty() && !ext.is_empty() && ext.len() <= MAX_PRESERVED_EXT_BYTES {
            let suffix_len = 1 + ext.len();
            if max_bytes > suffix_len {
                let stem_budget = max_bytes - suffix_len;
                let truncated_stem =
                    truncate_utf8(stem, stem_budget).trim_end_matches(|c: char| c == '.' || c.is_whitespace());
                if !truncated_stem.is_empty() {
                    return format!("{truncated_stem}.{ext}");
                }
            }
        }
    }
    truncate_utf8(s, max_bytes).to_string()
}

fn is_unsafe_unicode_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0E31}' | '\u{0E34}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}' | '\u{0300}'..='\u{036F}'
    )
}

/// Sanitize a filename for safe UI display (strips path prefixes, control characters,
/// and BiDi/zero-width Unicode format characters while preserving spaces, Thai, and extension).
pub fn display_file_name(raw: &str) -> Option<String> {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = tail
        .chars()
        .filter(|c| !c.is_control() && !is_unsafe_unicode_format_char(*c))
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Resolve the best display filename for a file attachment, falling back to the cached local
/// path (with `{safe_id}_` prefix stripped and generic `{safe_id}.bin` ignored) when `file_name`
/// is empty or sanitizes to empty.
pub fn resolve_display_file_name(
    message_id: &str,
    file_name: &str,
    local_path: Option<&Path>,
) -> Option<String> {
    if let Some(clean) = display_file_name(file_name) {
        return Some(clean);
    }

    let raw_name = local_path?.file_name()?.to_string_lossy();
    let safe_id = sanitize_key(message_id);
    let generic_bin = format!("{safe_id}.bin");
    if raw_name == generic_bin {
        return None;
    }

    let prefix = format!("{safe_id}_");
    let candidate = raw_name.strip_prefix(&prefix).unwrap_or(raw_name.as_ref());
    display_file_name(candidate)
}

/// Extract the uppercased file extension from a displayable filename (excluding dotfiles,
/// trailing dots, and extensions exceeding [`MAX_PRESERVED_EXT_BYTES`]).
pub fn file_extension(file_name: &str) -> Option<String> {
    let clean = display_file_name(file_name)?;
    let ext = Path::new(&clean).extension()?.to_str()?.trim();
    (!ext.is_empty() && ext.len() <= MAX_PRESERVED_EXT_BYTES)
        .then(|| ext.to_ascii_uppercase())
}

/// Return a compact (up to 4-char) uppercase extension badge for UI cards, falling back to `"FILE"`.
pub fn file_extension_badge(file_name: &str) -> String {
    file_extension(file_name)
        .map(|ext| ext.chars().take(4).collect::<String>())
        .unwrap_or_else(|| "FILE".to_string())
}

/// Sanitize an optional user/server-provided filename so it cannot traverse directories,
/// start with a dot, or contain path separators or control characters.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    // Take only the trailing path segment if separators are present.
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned: String = tail
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || is_combining_mark(c) || c == '-' || c == '_' || c == '.' {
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
        // Enforce UTF-8 byte limit so `{safe_id}_{name}` + temp suffix always fits
        // within Linux NAME_MAX (255 bytes), even for Thai/CJK filenames.
        let limited = truncate_preserving_ext(trimmed, MAX_CACHE_FILENAME_BYTES);
        (!limited.is_empty()).then_some(limited)
    }
}

/// Sanitize a filename suggested to the user in a Save-As dialog while preserving spaces
/// and valid Unicode/Thai characters.
pub fn sanitize_save_filename(raw: &str) -> Option<String> {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let filtered: String = tail
        .chars()
        .filter(|c| !c.is_control() && !is_unsafe_unicode_format_char(*c))
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    let mut cleaned = filtered
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        None
    } else {
        let limited = truncate_preserving_ext(trimmed, MAX_SAVE_FILENAME_BYTES);
        let limited = limited.trim_matches(|c: char| c == '.' || c.is_whitespace());
        (!limited.is_empty()).then(|| limited.to_string())
    }
}

/// Compute a clean, user-friendly default filename for saving a media attachment.
pub fn suggested_save_filename(
    kind: MediaKind,
    message_id: &str,
    original_name: Option<&str>,
    cached_path: Option<&Path>,
) -> String {
    if let Some(name) = original_name.and_then(sanitize_save_filename) {
        return name;
    }

    if let Some(raw_name) = cached_path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    {
        let candidate = if kind == MediaKind::File {
            let prefix = format!("{}_", sanitize_key(message_id));
            raw_name.strip_prefix(&prefix).unwrap_or(raw_name)
        } else {
            raw_name
        };
        if let Some(clean) = sanitize_save_filename(candidate) {
            return clean;
        }
    }

    let safe_id = sanitize_key(message_id);
    match kind {
        MediaKind::Image => format!("{safe_id}.jpg"),
        MediaKind::VideoPreview => format!("vprev_{safe_id}.jpg"),
        MediaKind::Video => format!("{safe_id}.mp4"),
        MediaKind::Audio => format!("{safe_id}.m4a"),
        MediaKind::File => format!("{safe_id}.bin"),
    }
}

/// Return the user's Downloads directory (falling back to home directory) if available.
pub fn default_save_directory() -> Option<PathBuf> {
    let user_dirs = directories::UserDirs::new()?;
    if let Some(dl) = user_dirs.download_dir() {
        if dl.is_dir() {
            return Some(dl.to_path_buf());
        }
    }
    let home = user_dirs.home_dir();
    home.is_dir().then(|| home.to_path_buf())
}

fn is_same_file(src: &Path, dest: &Path) -> bool {
    if !dest.exists() {
        return false;
    }
    if let (Ok(c_src), Ok(c_dest)) = (std::fs::canonicalize(src), std::fs::canonicalize(dest)) {
        if c_src == c_dest {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(m_src), Ok(m_dest)) = (std::fs::metadata(src), std::fs::metadata(dest)) {
            if m_src.dev() == m_dest.dev() && m_src.ino() == m_dest.ino() {
                return true;
            }
        }
    }
    false
}

/// Atomically copy `src` to `dest` via a sibling temporary file, fsync, and rename.
///
/// Guards against self-copy truncation when `src` and `dest` refer to the same file.
pub fn copy_file_atomic(src: &Path, dest: &Path) -> Result<()> {
    if !is_non_empty_file(src) && !src.is_file() {
        bail!("ไม่พบไฟล์ต้นทางในแคช: {}", src.display());
    }
    if dest.is_dir() {
        bail!("ปลายทางเป็นโฟลเดอร์ ไม่สามารถเขียนทับเป็นไฟล์ได้: {}", dest.display());
    }
    if is_same_file(src, dest) {
        return Ok(());
    }
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("ไม่สามารถสร้างโฟลเดอร์ {}", parent.display()))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let raw_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "media".to_string());
    let base_name = truncate_utf8(&raw_name, MAX_TMP_BASE_BYTES);
    let tmp_path = parent.join(format!(".{base_name}.{}.{seq}.tmp", std::process::id()));

    let mut reader = File::open(src)
        .with_context(|| format!("ไม่สามารถเปิดไฟล์ต้นทาง {}", src.display()))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .with_context(|| format!("ไม่สามารถสร้างไฟล์ชั่วคราว {}", tmp_path.display()))?;

    let copy_res = (|| -> Result<()> {
        io::copy(&mut reader, &mut writer)
            .with_context(|| format!("ไม่สามารถคัดลอกข้อมูลไปยัง {}", tmp_path.display()))?;
        writer
            .sync_all()
            .with_context(|| format!("ไม่สามารถซิงก์ข้อมูลไฟล์ {}", tmp_path.display()))?;
        drop(writer);
        std::fs::rename(&tmp_path, dest).with_context(|| {
            format!(
                "ไม่สามารถย้ายไฟล์ {} ไปยัง {}",
                tmp_path.display(),
                dest.display()
            )
        })?;
        Ok(())
    })();

    if copy_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    copy_res
}

impl MediaCacheManager {
    /// Construct a new `MediaCacheManager` with a configured HTTP client.
    pub fn new(paths: AppPaths) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 3 {
                    attempt.error("too many redirects")
                } else if is_allowed_line_cdn_url(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("blocked unsafe redirect")
                }
            }))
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

    /// Return the configured [`AppPaths`] backing this cache manager.
    pub fn paths(&self) -> &AppPaths {
        &self.inner.paths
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
        let url = sticker_cdn_url(sticker_id)?;
        let dest = self.sticker_cache_path(sticker_id.trim());
        if is_non_empty_file(&dest) {
            return Ok(dest);
        }

        let bytes = self.download_bytes(&url).await?;
        write_atomic(&dest, &bytes).await?;
        Ok(dest)
    }

    /// Ensure a user/group avatar is cached on disk, downloading from `url` if absent.
    pub async fn ensure_avatar(&self, mid: &str, url: &str) -> Result<PathBuf> {
        let resolved_url = avatar_cdn_url(url)?;
        let dest = self.avatar_cache_path(mid);
        if is_non_empty_file(&dest) {
            return Ok(dest);
        }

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
        let parsed = reqwest::Url::parse(url)
            .with_context(|| format!("invalid media download URL: {url}"))?;
        if !is_allowed_line_cdn_url(&parsed) {
            bail!("blocked media download from disallowed URL: {url}");
        }
        let mut resp = self
            .inner
            .http
            .get(parsed)
            .send()
            .await
            .with_context(|| format!("failed to GET media from {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("media download failed with HTTP {} for {url}", status.as_u16());
        }
        if let Some(content_len) = resp.content_length() {
            if content_len > MAX_CDN_DOWNLOAD_BYTES as u64 {
                bail!(
                    "media download exceeds size limit ({content_len} > {MAX_CDN_DOWNLOAD_BYTES} bytes) for {url}"
                );
            }
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .with_context(|| format!("failed to read media response body from {url}"))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_CDN_DOWNLOAD_BYTES {
                bail!(
                    "media download exceeded size limit ({MAX_CDN_DOWNLOAD_BYTES} bytes) for {url}"
                );
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            bail!("media download returned empty body for {url}");
        }
        Ok(buf)
    }
}

/// Return `true` when `path` exists as a regular file with non-zero length.
pub fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Return `true` if `path` has an executable, script, or active-content extension that
/// should NOT be launched directly via `xdg-open`.
pub fn is_risky_open_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "desktop"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "csh"
            | "ksh"
            | "appimage"
            | "run"
            | "bin"
            | "elf"
            | "so"
            | "py"
            | "pl"
            | "rb"
            | "php"
            | "js"
            | "mjs"
            | "cjs"
            | "html"
            | "htm"
            | "xhtml"
            | "svg"
            | "svgz"
            | "exe"
            | "msi"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "jar"
            | "jnlp"
            | "scr"
            | "com"
            | "hta"
            | "lnk"
            | "url"
    )
}

/// Outcome returned by [`open_path_safely`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFileOutcome {
    /// Opened the file directly via `xdg-open`.
    Opened,
    /// File had a risky extension; opened its containing directory instead.
    OpenedParentForSafety(String),
}

/// Spawn `xdg-open <target>` and reap the child process on a lightweight detached thread
/// so no zombie (`<defunct>`) processes accumulate.
pub fn spawn_reaped_xdg_open(target: &std::ffi::OsStr) -> Result<()> {
    let opener = system_open_command();
    let mut child = std::process::Command::new(opener)
        .arg(target)
        .spawn()
        .with_context(|| {
            format!(
                "failed to launch {opener} for {}",
                Path::new(target).display()
            )
        })?;
    let _ = std::thread::Builder::new()
        .name("xdg-open-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Safely open a local file via `xdg-open`.
///
/// - Verifies the target exists as a regular file.
/// - Canonicalizes/absolutizes the path so it never begins with `-` (preventing flag injection).
/// - For risky executable/script/active-content extensions, opens the parent directory instead
///   and returns [`OpenFileOutcome::OpenedParentForSafety`].
pub fn open_path_safely(path: &Path) -> Result<OpenFileOutcome> {
    if !is_non_empty_file(path) && !path.is_file() {
        bail!("ไม่พบไฟล์ในแคช อาจถูกลบหรือล้างแคชไปแล้ว");
    }

    let abs_path = std::fs::canonicalize(path).or_else(|_| {
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            std::env::current_dir().map(|cwd| cwd.join(path))
        }
    })?;

    if abs_path.to_string_lossy().starts_with('-') {
        bail!("เส้นทางไฟล์ไม่ปลอดภัย: {}", abs_path.display());
    }

    let risky_ext = if is_risky_open_extension(&abs_path) {
        abs_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
    } else if is_risky_open_extension(path) {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
    } else {
        None
    };

    if let Some(ext) = risky_ext {
        let parent = abs_path.parent().unwrap_or_else(|| Path::new("/"));
        spawn_reaped_xdg_open(parent.as_os_str())?;
        return Ok(OpenFileOutcome::OpenedParentForSafety(ext));
    }

    spawn_reaped_xdg_open(abs_path.as_os_str())?;
    Ok(OpenFileOutcome::Opened)
}

pub(crate) async fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("failed to create media cache dir {}", parent.display()))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let raw_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "media".to_string());
    let file_name = truncate_utf8(&raw_name, MAX_TMP_BASE_BYTES);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await
        .with_context(|| format!("failed to create temp media file {}", tmp_path.display()))?;

    let write_res = async {
        tokio::io::AsyncWriteExt::write_all(&mut file, bytes)
            .await
            .with_context(|| format!("failed to write temp media file {}", tmp_path.display()))?;
        file.sync_all()
            .await
            .with_context(|| format!("failed to sync temp media file {}", tmp_path.display()))?;
        drop(file);
        tokio::fs::rename(&tmp_path, dest).await.with_context(|| {
            format!(
                "failed to atomically rename {} to {}",
                tmp_path.display(),
                dest.display()
            )
        })?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
    }
    write_res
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
            sticker_cdn_url("1988").unwrap(),
            "https://stickershop.line-scdn.net/stickershop/v1/sticker/1988/android/sticker.png"
        );
        assert_eq!(
            avatar_cdn_url("/0hAbCdEf").unwrap(),
            "https://obs.line-scdn.net/0hAbCdEf/preview"
        );
        assert_eq!(
            avatar_cdn_url("0hAbCdEf").unwrap(),
            "https://obs.line-scdn.net/0hAbCdEf/preview"
        );
        assert_eq!(
            avatar_cdn_url("https://profile.line-scdn.net/0hAbCdEf").unwrap(),
            "https://profile.line-scdn.net/0hAbCdEf"
        );
        assert_eq!(
            avatar_cdn_url("https://obs.line.naver.jp/r/talk/p/abc").unwrap(),
            "https://obs.line.naver.jp/r/talk/p/abc"
        );
        assert_eq!(
            avatar_cdn_url("https://cdn.line.me/pic.jpg").unwrap(),
            "https://cdn.line.me/pic.jpg"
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

    #[tokio::test]
    async fn sanitize_filename_handles_long_thai_utf8_within_linux_name_max() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let manager = MediaCacheManager::new(paths.clone())?;

        // 100 Thai characters = ~300 UTF-8 bytes before truncation.
        let long_thai = format!("{}.pdf", "รายงานการประชุมประจำเดือน".repeat(4));
        assert!(long_thai.len() > 255);

        let sanitized = sanitize_filename(&long_thai).expect("sanitized name");
        assert!(sanitized.len() <= MAX_CACHE_FILENAME_BYTES);
        assert!(sanitized.ends_with(".pdf"));
        assert!(std::str::from_utf8(sanitized.as_bytes()).is_ok());

        let saved = manager
            .save_media_file(
                "12345678901234567890",
                MediaKind::File,
                Some(&long_thai),
                b"thai pdf bytes",
            )
            .await?;
        assert!(saved.is_file());
        assert_eq!(std::fs::read(&saved)?, b"thai pdf bytes");
        assert!(saved.file_name().unwrap().len() <= 255);
        Ok(())
    }

    #[test]
    fn sanitize_save_filename_and_suggested_name_preserve_thai_and_spaces() {
        assert_eq!(
            sanitize_save_filename("../../รายงาน 2026.pdf").as_deref(),
            Some("รายงาน 2026.pdf")
        );
        assert_eq!(
            sanitize_save_filename("  ..foo..bar\0\n.txt.  ").as_deref(),
            Some("foo_bar.txt")
        );
        assert_eq!(sanitize_save_filename("..."), None);
        assert_eq!(sanitize_save_filename("   \t\n  "), None);
        assert_eq!(
            sanitize_save_filename("invoice\u{202E}fdp.sh").as_deref(),
            Some("invoicefdp.sh")
        );
        assert_eq!(
            sanitize_save_filename("a\u{200B}b\u{FEFF}c:d*e?f\"g<h>i|j.pdf").as_deref(),
            Some("abc_d_e_f_g_h_i_j.pdf")
        );
        assert_eq!(sanitize_key(&"x".repeat(200)).len(), MAX_CACHE_KEY_BYTES);

        let long_thai_save = format!("{}.docx", "เอกสารสัญญาเช่าอาคารสำนักงาน".repeat(4));
        let limited = sanitize_save_filename(&long_thai_save).expect("limited save name");
        assert!(limited.len() <= MAX_SAVE_FILENAME_BYTES);
        assert!(limited.ends_with(".docx"));

        // Prefer original name.
        assert_eq!(
            suggested_save_filename(
                MediaKind::File,
                "msg_99",
                Some("สรุปยอด ขาย.xlsx"),
                Some(Path::new("/tmp/msg_99_fallback.xlsx")),
            ),
            "สรุปยอด ขาย.xlsx"
        );

        // Strip `{msg_id}_` prefix when falling back to cached path for File.
        assert_eq!(
            suggested_save_filename(
                MediaKind::File,
                "msg/99",
                None,
                Some(Path::new("/tmp/msg_99_report.pdf")),
            ),
            "report.pdf"
        );

        // Keep filename for Image/Video/Audio cache fallback.
        assert_eq!(
            suggested_save_filename(
                MediaKind::Image,
                "img_1",
                None,
                Some(Path::new("/tmp/img_1.png")),
            ),
            "img_1.png"
        );

        // Extension fallbacks when neither original nor cache path is available.
        assert_eq!(
            suggested_save_filename(MediaKind::Image, "m1", None, None),
            "m1.jpg"
        );
        assert_eq!(
            suggested_save_filename(MediaKind::VideoPreview, "m1", None, None),
            "vprev_m1.jpg"
        );
        assert_eq!(
            suggested_save_filename(MediaKind::Video, "m1", None, None),
            "m1.mp4"
        );
        assert_eq!(
            suggested_save_filename(MediaKind::Audio, "m1", None, None),
            "m1.m4a"
        );
        assert_eq!(
            suggested_save_filename(MediaKind::File, "m1", None, None),
            "m1.bin"
        );
    }

    #[test]
    fn copy_file_atomic_copies_overwrites_and_guards_self_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("src.bin");
        let dest = tmp.path().join("nested").join("dest.bin");
        let original = b"important content 12345";
        std::fs::write(&src, original)?;

        // Normal copy into non-existent nested dir.
        copy_file_atomic(&src, &dest)?;
        assert_eq!(std::fs::read(&dest)?, original);

        // Overwrite existing different file.
        std::fs::write(&dest, b"old")?;
        copy_file_atomic(&src, &dest)?;
        assert_eq!(std::fs::read(&dest)?, original);

        // Self-copy must NOT truncate or corrupt the file.
        copy_file_atomic(&src, &src)?;
        assert_eq!(std::fs::read(&src)?, original);

        // Missing source returns Err and leaves no temp file.
        let missing = tmp.path().join("missing.bin");
        let bad_dest = tmp.path().join("bad_dest.bin");
        assert!(copy_file_atomic(&missing, &bad_dest).is_err());
        assert!(!bad_dest.exists());

        // Destination being a directory fails fast.
        let dir_dest = tmp.path().join("a_dir");
        std::fs::create_dir_all(&dir_dest)?;
        assert!(copy_file_atomic(&src, &dir_dest).is_err());

        // Trailing dots/spaces in stem before extension truncation must not create "..".
        let tricky = format!("{}{}.pdf", "a".repeat(132), " . . . ");
        let truncated = truncate_preserving_ext(&tricky, MAX_CACHE_FILENAME_BYTES);
        assert!(!truncated.contains(".."));
        assert!(truncated.ends_with(".pdf"));

        // Ensure no leftover `.tmp` files in temp directory.
        for entry in std::fs::read_dir(tmp.path())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "leftover temp file: {name}");
        }
        Ok(())
    }

    #[test]
    fn sanitize_filename_preserves_thai_and_latin_combining_marks() {
        let thai = "สัญญาเช่า_กู้เงิน_2026.pdf";
        assert_eq!(sanitize_filename(thai).as_deref(), Some(thai));
        assert_eq!(
            sanitize_filename("../../รายงานประจำเดือน.docx").as_deref(),
            Some("รายงานประจำเดือน.docx")
        );
        // Combining acute accent (U+0301) is preserved.
        let decomposed = "cafe\u{0301}.txt";
        assert_eq!(sanitize_filename(decomposed).as_deref(), Some(decomposed));
        // Path traversal / separators / spaces still neutralized.
        assert_eq!(
            sanitize_filename("a/b\\c d..e.pdf").as_deref(),
            Some("c_d_e.pdf")
        );
    }

    #[test]
    fn display_file_name_strips_bidi_control_and_path_prefixes() {
        assert_eq!(
            display_file_name("../../รายงาน 2026.pdf").as_deref(),
            Some("รายงาน 2026.pdf")
        );
        assert_eq!(
            display_file_name(r"C:\Users\alice\Docs\invoice (1).pdf").as_deref(),
            Some("invoice (1).pdf")
        );
        assert_eq!(
            display_file_name("invoice\u{202E}fdp.sh").as_deref(),
            Some("invoicefdp.sh")
        );
        assert_eq!(
            display_file_name("  \u{200B}ไฟล์ ทดสอบ\0\n.xlsx  ").as_deref(),
            Some("ไฟล์ ทดสอบ.xlsx")
        );
        assert_eq!(display_file_name("   \u{202E}\u{FEFF}  "), None);
        assert_eq!(display_file_name(""), None);
    }

    #[test]
    fn resolve_display_file_name_prefers_primary_then_cache_and_ignores_generic_bin() {
        assert_eq!(
            resolve_display_file_name(
                "msg_1",
                "report.pdf",
                Some(Path::new("/cache/msg_1_other.bin")),
            )
            .as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            resolve_display_file_name(
                "msg/1",
                "   ",
                Some(Path::new("/cache/msg_1_รายงาน.pdf")),
            )
            .as_deref(),
            Some("รายงาน.pdf")
        );
        assert_eq!(
            resolve_display_file_name("msg_1", "", Some(Path::new("/cache/msg_1.bin"))),
            None
        );
        assert_eq!(
            resolve_display_file_name("msg_1", "", Some(Path::new("/cache/custom.docx")))
                .as_deref(),
            Some("custom.docx")
        );
        assert_eq!(resolve_display_file_name("msg_1", "", None), None);
    }

    #[test]
    fn file_extension_and_badge_handle_edge_cases() {
        assert_eq!(file_extension("report.pdf").as_deref(), Some("PDF"));
        assert_eq!(file_extension("a.b.pdf").as_deref(), Some("PDF"));
        assert_eq!(file_extension(".env"), None);
        assert_eq!(file_extension("foo."), None);
        assert_eq!(file_extension("Makefile"), None);
        assert_eq!(file_extension("data.jsonl").as_deref(), Some("JSONL"));
        assert_eq!(
            file_extension(&format!("file.{}", "x".repeat(MAX_PRESERVED_EXT_BYTES + 1))),
            None
        );

        assert_eq!(file_extension_badge("report.pdf"), "PDF");
        assert_eq!(file_extension_badge("data.jsonl"), "JSON");
        assert_eq!(file_extension_badge("Makefile"), "FILE");
        assert_eq!(file_extension_badge(".env"), "FILE");
        assert_eq!(file_extension_badge("foo."), "FILE");
        assert_eq!(file_extension_badge(""), "FILE");
    }

    #[test]
    fn risky_open_extension_blocks_executables_scripts_and_active_content() {
        for risky in [
            "evil.desktop",
            "MALICIOUS.DESKTOP",
            "run.sh",
            "script.bash",
            "payload.zsh",
            "tool.AppImage",
            "page.html",
            "page.HTM",
            "vector.svg",
            "vector.svgz",
            "installer.exe",
            "installer.msi",
            "script.py",
            "script.js",
            "macro.vbs",
            "app.jar",
            "link.lnk",
            "site.url",
            "cmd.bat",
            "ps.ps1",
        ] {
            assert!(
                is_risky_open_extension(Path::new(risky)),
                "expected {risky} to be classified as risky"
            );
        }

        for safe in [
            "report.pdf",
            "photo.png",
            "photo.JPG",
            "budget.xlsx",
            "archive.zip",
            "doc.docx",
            "notes.txt",
            "video.mp4",
            "audio.m4a",
            "Makefile",
            ".bashrc",
        ] {
            assert!(
                !is_risky_open_extension(Path::new(safe)),
                "expected {safe} to be classified as safe"
            );
        }
    }

    #[test]
    fn open_path_safely_rejects_missing_files() {
        let missing = Path::new("/nonexistent_line_nux_test_dir/does_not_exist.pdf");
        assert!(open_path_safely(missing).is_err());
    }

    #[tokio::test]
    async fn sticker_and_avatar_cdn_validation_rejects_untrusted_inputs() -> Result<()> {
        for bad_sticker in ["", "   ", "abc", "../1988", "1988/evil", "1988?foo=1", "-5"] {
            assert!(
                sticker_cdn_url(bad_sticker).is_err(),
                "expected sticker_cdn_url({bad_sticker:?}) to fail"
            );
        }
        for bad_avatar in [
            "",
            "   ",
            "http://obs.line-scdn.net/0hAbCdEf",
            "https://example.com/pic.jpg",
            "https://evil-line-scdn.net/pic.jpg",
            "https://line-scdn.net.evil.com/pic.jpg",
            "https://user:pass@obs.line-scdn.net/pic.jpg",
            "ftp://obs.line-scdn.net/pic.jpg",
            "../../etc/passwd",
            "/0hAbCdEf?x=1",
            "/0hAbCdEf#frag",
        ] {
            assert!(
                avatar_cdn_url(bad_avatar).is_err(),
                "expected avatar_cdn_url({bad_avatar:?}) to fail"
            );
        }

        let tmp = tempfile::tempdir()?;
        let paths = test_paths(tmp.path());
        paths.ensure_dirs()?;
        let manager = MediaCacheManager::new(paths)?;
        assert!(manager.ensure_sticker("../1988").await.is_err());
        assert!(manager
            .ensure_avatar("u1", "https://example.com/evil.jpg")
            .await
            .is_err());
        assert!(manager
            .ensure_avatar("u1", "http://obs.line-scdn.net/0hAbCdEf")
            .await
            .is_err());
        Ok(())
    }
}
