use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use egui::{vec2, Color32, ColorImage, Context, Image, Label, Response, RichText, Sense, TextureHandle, TextureOptions, Ui, UiBuilder};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::ShapeContext;
use swash::FontRef;
use tracing::{info, warn};
use unicode_segmentation::UnicodeSegmentation;

const JUMBO_EMOJI_SIZE: f32 = 32.0;
const MAX_EMOJI_CACHE_ENTRIES: usize = 512;

/// Segment of a single line split into contiguous plain text and individual emoji graphemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextRun<'a> {
    Text(&'a str),
    Emoji(&'a str),
}

/// On-demand full-color OS emoji rasterizer and GPU texture cache powered by `swash`
/// and system `NotoColorEmoji.ttf` (CBDT/CBLC color bitmap strikes).
pub struct ColorEmojiCache {
    font_bytes: Option<Vec<u8>>,
    shape_ctx: ShapeContext,
    scale_ctx: ScaleContext,
    textures: HashMap<String, Option<TextureHandle>>,
    order: VecDeque<String>,
}

impl Default for ColorEmojiCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ColorEmojiCache {
    /// Discover `NotoColorEmoji.ttf` from standard Ubuntu/Linux paths and load its bytes once.
    pub fn new() -> Self {
        let mut candidates = vec![PathBuf::from(
            "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
        )];

        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates.push(home.join(".local/share/fonts/NotoColorEmoji.ttf"));
        }

        candidates.push(PathBuf::from("/usr/share/fonts/noto/NotoColorEmoji.ttf"));
        #[cfg(target_os = "macos")]
        {
            candidates.push(PathBuf::from("/System/Library/Fonts/Apple Color Emoji.ttc"));
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                candidates.push(home.join("Library/Fonts/NotoColorEmoji.ttf"));
            }
        }

        let mut font_bytes = None;
        for path in candidates {
            if !path.is_file() {
                continue;
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    info!(
                        path = %path.display(),
                        size_bytes = bytes.len(),
                        "Loaded OS color emoji font for swash rasterizer"
                    );
                    font_bytes = Some(bytes);
                    break;
                }
                Err(err) => {
                    warn!(
                        path = %path.display(),
                        error = %err,
                        "Failed to read candidate color emoji font"
                    );
                }
            }
        }

        if font_bytes.is_none() {
            warn!("NotoColorEmoji.ttf not found; falling back to vector symbol fonts");
        }

        Self {
            font_bytes,
            shape_ctx: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
            textures: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Clear all cached emoji textures (e.g. on logout or media cache reset).
    pub fn clear(&mut self) {
        self.textures.clear();
        self.order.clear();
    }

    fn insert_cached(&mut self, key: String, value: Option<TextureHandle>) {
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.textures.entry(key.clone())
        {
            e.insert(value);
            return;
        }
        while self.textures.len() >= MAX_EMOJI_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.textures.remove(&oldest);
            } else {
                self.textures.clear();
                break;
            }
        }
        self.order.push_back(key.clone());
        self.textures.insert(key, value);
    }

    /// Return `true` when an OS color emoji font was discovered and loaded into memory.
    pub fn is_available(&self) -> bool {
        self.font_bytes.is_some()
    }

    /// Shape and rasterize a single emoji grapheme cluster into an RGBA8 [`ColorImage`].
    ///
    /// Returns `None` if no color emoji font is available, shaping does not resolve to a
    /// supported color glyph, or the glyph has no valid bitmap/color representation.
    pub fn rasterize_color_emoji(&mut self, grapheme: &str) -> Option<ColorImage> {
        let bytes = self.font_bytes.as_deref()?;
        let font = FontRef::from_index(bytes, 0)?;

        let mut shaper = self.shape_ctx.builder(font).build();
        shaper.add_str(grapheme);

        let mut glyph_ids: Vec<u16> = Vec::new();
        shaper.shape_with(|cluster| {
            for glyph in cluster.glyphs {
                glyph_ids.push(glyph.id);
            }
        });

        // Require a single non-zero glyph ID (handles single emojis and GSUB-ligated
        // ZWJ, flag, skin-tone, and variation-selector sequences). Skip unligated
        // multi-glyph sequences cleanly so we never show half-rendered broken emojis.
        if glyph_ids.len() != 1 || glyph_ids[0] == 0 {
            return None;
        }

        let glyph_id = glyph_ids[0];
        let mut scaler = self.scale_ctx.builder(font).size(64.0).build();
        let img = Render::new(&[
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::ColorOutline(0),
        ])
        .render(&mut scaler, glyph_id)?;

        let width = img.placement.width as usize;
        let height = img.placement.height as usize;
        if width == 0 || height == 0 {
            return None;
        }
        if img.content != swash::scale::image::Content::Color {
            return None;
        }
        if img.data.len() != width * height * 4 {
            return None;
        }

        Some(ColorImage::from_rgba_unmultiplied([width, height], &img.data))
    }

    /// Retrieve or lazily rasterize and upload a GPU texture for `grapheme`.
    ///
    /// Unsupported graphemes are negative-cached (`None`) so shaping only happens once.
    pub fn get_or_load_texture(&mut self, ctx: &Context, grapheme: &str) -> Option<TextureHandle> {
        if let Some(cached) = self.textures.get(grapheme) {
            return cached.clone();
        }

        let handle = self.rasterize_color_emoji(grapheme).map(|color_image| {
            ctx.load_texture(
                format!("emoji:{grapheme}"),
                color_image,
                TextureOptions::LINEAR,
            )
        });
        self.insert_cached(grapheme.to_owned(), handle.clone());
        handle
    }
}

/// Fast heuristic checking whether an extended grapheme cluster may be an emoji.
///
/// Pure ASCII (except keycap sequences containing `U+20E3` or `U+FE0F`) and Thai script
/// (`U+0E00..=U+0E7F`) immediately return `false`.
pub fn is_potential_emoji_grapheme(grapheme: &str) -> bool {
    if grapheme.is_empty() || grapheme.is_ascii() {
        return false;
    }

    if grapheme.chars().all(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c)) {
        return false;
    }

    grapheme.chars().any(is_emoji_codepoint)
}

fn is_emoji_codepoint(c: char) -> bool {
    matches!(
        c,
        '\u{1F000}'..='\u{1FAFF}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{231A}'..='\u{23FF}'
            | '\u{2B05}'..='\u{2B55}'
            | '\u{203C}'
            | '\u{2049}'
            | '\u{2139}'
            | '\u{2194}'..='\u{21AA}'
            | '\u{3030}'
            | '\u{303D}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{FE0F}'
            | '\u{200D}'
            | '\u{20E3}'
    )
}

/// Split a single line into contiguous plain-text slices and individual emoji graphemes,
/// preserving multi-codepoint emoji clusters (ZWJ, flags, skin tones) and Thai clusters.
pub fn split_text_and_emoji(line: &str) -> Vec<TextRun<'_>> {
    let mut runs = Vec::new();
    let mut text_start: Option<usize> = None;
    let mut text_end: usize = 0;

    for (idx, grapheme) in line.grapheme_indices(true) {
        if is_potential_emoji_grapheme(grapheme) {
            if let Some(start) = text_start.take() {
                runs.push(TextRun::Text(&line[start..text_end]));
            }
            runs.push(TextRun::Emoji(grapheme));
        } else {
            if text_start.is_none() {
                text_start = Some(idx);
            }
            text_end = idx + grapheme.len();
        }
    }

    if let Some(start) = text_start {
        runs.push(TextRun::Text(&line[start..text_end]));
    }

    runs
}

/// If trimming whitespace leaves only 1 to 3 potential emoji graphemes (and no regular text),
/// return those emoji slices so short emoji-only messages can render at jumbo size.
pub fn extract_jumbo_emojis(text: &str) -> Option<Vec<&str>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut emojis = Vec::new();
    for grapheme in trimmed.graphemes(true) {
        if grapheme.chars().all(char::is_whitespace) {
            continue;
        }
        if !is_potential_emoji_grapheme(grapheme) {
            return None;
        }
        emojis.push(grapheme);
        if emojis.len() > 3 {
            return None;
        }
    }

    if emojis.is_empty() {
        None
    } else {
        Some(emojis)
    }
}

/// Measure the natural (unwrapped) width of a line when rendered through the custom
/// color-emoji path of [`render_rich_emoji_text`]. Returns `None` when the plain
/// `Label` fast path would be used instead.
pub fn measure_color_emoji_text_width(
    ui: &Ui,
    text: &str,
    emoji_size: f32,
    max_width: f32,
    cache: &mut ColorEmojiCache,
) -> Option<f32> {
    let ctx = ui.ctx().clone();
    let has_emoji_candidate = text.chars().any(is_emoji_codepoint);
    let has_color_emoji = cache.is_available()
        && has_emoji_candidate
        && text.graphemes(true).any(|g| {
            is_potential_emoji_grapheme(g) && cache.get_or_load_texture(&ctx, g).is_some()
        });
    if !has_color_emoji {
        return None;
    }

    if let Some(jumbo_emojis) = extract_jumbo_emojis(text) {
        let all_resolved = jumbo_emojis
            .iter()
            .all(|em| cache.get_or_load_texture(&ctx, em).is_some());
        if all_resolved {
            let count = jumbo_emojis.len() as f32;
            return Some(count * JUMBO_EMOJI_SIZE + (count - 1.0).max(0.0) * 4.0);
        }
    }

    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let avail = max_width.max(1.0);
    let mut max_row_width = 0.0_f32;
    for line in text.split('\n') {
        let mut row_width = 0.0_f32;
        let mut push_item = |width: f32| {
            let width = width.min(avail);
            if row_width > 0.0 && row_width + width > avail {
                max_row_width = max_row_width.max(row_width);
                row_width = width;
            } else {
                row_width += width;
            }
        };
        for run in split_text_and_emoji(line) {
            match run {
                TextRun::Emoji(_) => push_item(emoji_size),
                TextRun::Text(chunk) => {
                    for token in chunk.split_inclusive(' ') {
                        let token_width = ui.fonts(|fonts| {
                            fonts
                                .layout_no_wrap(token.to_owned(), font_id.clone(), Color32::WHITE)
                                .size()
                                .x
                        });
                        push_item(token_width);
                    }
                }
            }
        }
        max_row_width = max_row_width.max(row_width);
    }
    Some(max_row_width)
}

fn union_response(acc: &mut Option<Response>, next: Response) {
    *acc = Some(match acc.take() {
        Some(prev) => prev.union(next),
        None => next,
    });
}

/// Render chat text with full-color OS emoji textures when present, falling back to a single
/// native selectable `egui::Label` when no color emojis appear (preserving 100% drag-select).
pub fn render_rich_emoji_text(
    ui: &mut Ui,
    text: &str,
    text_color: Color32,
    emoji_size: f32,
    cache: &mut ColorEmojiCache,
) -> Response {
    let ctx = ui.ctx().clone();
    // Fast path: most messages contain no emoji code points at all, so avoid
    // grapheme segmentation and cache lookups for plain text/Thai messages.
    let has_emoji_candidate = text.chars().any(is_emoji_codepoint);
    let has_color_emoji = cache.is_available()
        && has_emoji_candidate
        && text.graphemes(true).any(|g| {
            is_potential_emoji_grapheme(g) && cache.get_or_load_texture(&ctx, g).is_some()
        });

    if !has_color_emoji {
        return ui.add(
            Label::new(RichText::new(text).color(text_color))
                .wrap()
                .selectable(true),
        );
    }

    // Jumbo emoji path for 1..=3 emoji-only messages.
    if let Some(jumbo_emojis) = extract_jumbo_emojis(text) {
        let mut resolved_textures = Vec::with_capacity(jumbo_emojis.len());
        let mut all_resolved = true;
        for em in &jumbo_emojis {
            if let Some(tex) = cache.get_or_load_texture(&ctx, em) {
                resolved_textures.push(tex);
            } else {
                all_resolved = false;
                break;
            }
        }

        if all_resolved {
            let scope = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| {
                let mut combined: Option<Response> = None;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for tex in &resolved_textures {
                        let r = ui.add(
                            Image::new((tex.id(), vec2(JUMBO_EMOJI_SIZE, JUMBO_EMOJI_SIZE)))
                                .fit_to_exact_size(vec2(JUMBO_EMOJI_SIZE, JUMBO_EMOJI_SIZE))
                                .sense(Sense::click()),
                        );
                        union_response(&mut combined, r);
                    }
                });
                combined
            });

            return match scope.inner {
                Some(child) => scope.response.union(child),
                None => scope.response,
            };
        }
    }

    // Mixed text + inline color emoji path.
    let line_height = ui.text_style_height(&egui::TextStyle::Body);
    let scope = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| {
        let mut combined: Option<Response> = None;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for line in text.split('\n') {
                if line.is_empty() {
                    ui.add_space(line_height * 0.5);
                    continue;
                }

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    for run in split_text_and_emoji(line) {
                        match run {
                            TextRun::Emoji(em) => {
                                let r = if let Some(tex) = cache.get_or_load_texture(&ctx, em) {
                                    ui.add(
                                        Image::new((tex.id(), vec2(emoji_size, emoji_size)))
                                            .fit_to_exact_size(vec2(emoji_size, emoji_size))
                                            .sense(Sense::click()),
                                    )
                                } else {
                                    ui.add(
                                        Label::new(RichText::new(em).color(text_color))
                                            .selectable(true),
                                    )
                                };
                                union_response(&mut combined, r);
                            }
                            TextRun::Text(chunk) => {
                                for token in chunk.split_inclusive(' ') {
                                    let r = ui.add(
                                        Label::new(RichText::new(token).color(text_color))
                                            .wrap()
                                            .selectable(true),
                                    );
                                    union_response(&mut combined, r);
                                }
                            }
                        }
                    }
                });
            }
        });
        combined
    });

    match scope.inner {
        Some(child) => scope.response.union(child),
        None => scope.response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_text_and_emoji_preserves_thai_and_zwj_sequences() {
        assert!(!is_potential_emoji_grapheme("น้ำ"));
        assert!(!is_potential_emoji_grapheme("ก"));
        assert!(!is_potential_emoji_grapheme("1"));
        assert!(!is_potential_emoji_grapheme("#"));
        assert!(!is_potential_emoji_grapheme("*"));
        assert!(is_potential_emoji_grapheme("1️⃣"));
        assert!(is_potential_emoji_grapheme("🦀"));
        assert!(is_potential_emoji_grapheme("🇹🇭"));
        assert!(is_potential_emoji_grapheme("👨‍👩‍👧‍👦"));
        assert!(is_potential_emoji_grapheme("❤️"));

        let runs = split_text_and_emoji("น้ำดื่ม 123#* 🦀 🇹🇭 👨‍👩‍👧‍👦 ❤️ ok");
        assert_eq!(
            runs,
            vec![
                TextRun::Text("น้ำดื่ม 123#* "),
                TextRun::Emoji("🦀"),
                TextRun::Text(" "),
                TextRun::Emoji("🇹🇭"),
                TextRun::Text(" "),
                TextRun::Emoji("👨‍👩‍👧‍👦"),
                TextRun::Text(" "),
                TextRun::Emoji("❤️"),
                TextRun::Text(" ok"),
            ]
        );

        assert_eq!(extract_jumbo_emojis("🫶🔥"), Some(vec!["🫶", "🔥"]));
        assert_eq!(extract_jumbo_emojis("  🦀 🇹🇭 👨‍👩‍👧‍👦  "), Some(vec!["🦀", "🇹🇭", "👨‍👩‍👧‍👦"]));
        assert_eq!(extract_jumbo_emojis("🦀🔥🇹🇭❤️"), None);
        assert_eq!(extract_jumbo_emojis("น้ำดื่ม 🦀"), None);
        assert_eq!(extract_jumbo_emojis("   "), None);
    }

    #[test]
    fn color_emoji_cache_enforces_cap_and_clear() {
        let mut cache = ColorEmojiCache {
            font_bytes: None,
            shape_ctx: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
            textures: HashMap::new(),
            order: VecDeque::new(),
        };

        for i in 0..(MAX_EMOJI_CACHE_ENTRIES + 25) {
            cache.insert_cached(format!("e{i}"), None);
        }

        assert_eq!(cache.textures.len(), MAX_EMOJI_CACHE_ENTRIES);
        assert_eq!(cache.order.len(), MAX_EMOJI_CACHE_ENTRIES);
        assert!(!cache.textures.contains_key("e0"));
        assert!(!cache.textures.contains_key("e24"));
        assert!(cache.textures.contains_key("e25"));
        assert!(cache
            .textures
            .contains_key(&format!("e{}", MAX_EMOJI_CACHE_ENTRIES + 24)));

        cache.clear();
        assert!(cache.textures.is_empty());
        assert!(cache.order.is_empty());
    }

    #[test]
    fn rasterizes_ubuntu_noto_color_emoji_when_installed() {
        let noto_path = PathBuf::from("/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf");
        if !noto_path.is_file() {
            return;
        }

        let mut cache = ColorEmojiCache::new();
        assert!(cache.is_available());

        for emoji in ["🦀", "🔥", "🇹🇭", "❤️", "🎉", "☕️", "🫶", "👨‍👩‍👧‍👦", "👍🏽"] {
            let img = cache
                .rasterize_color_emoji(emoji)
                .unwrap_or_else(|| panic!("expected NotoColorEmoji rasterization for {emoji}"));
            assert!(
                img.size[0] > 0 && img.size[1] > 0,
                "expected non-zero dimensions for {emoji}, got {:?}",
                img.size
            );
        }
    }
}
