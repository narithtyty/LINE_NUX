use std::path::PathBuf;
use std::sync::Arc;

use egui::{Context, FontData, FontDefinitions, FontFamily};
use tracing::{info, warn};

const THAI_FONT_KEY: &str = "thai_system_font";

const VECTOR_FALLBACK_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoEmoji-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

/// Discover an installed Ubuntu/Linux Thai font and vector symbol/emoji fallback fonts,
/// registering them in `egui` for both `Proportional` and `Monospace` families.
///
/// Priority order: Noto Sans Thai -> IBM Plex Sans Thai -> Noto Sans -> TLWG -> System.
///
/// Returns the resolved font file name when a Thai font was successfully loaded.
pub fn configure_thai_fonts(ctx: &Context) -> Option<String> {
    let mut user_fonts: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        user_fonts.push(home.join(".local/share/fonts"));
        #[cfg(target_os = "macos")]
        user_fonts.push(home.join("Library/Fonts"));
    }

    // 1. Noto Sans Thai
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansThaiUI-Regular.ttf"),
    ];
    for dir in &user_fonts {
        candidates.push(dir.join("NotoSansThai-Regular.ttf"));
        candidates.push(dir.join("ThaiFontKit-notosansthai-NotoSansThai[wdth,wght].ttf"));
    }

    // 2. IBM Plex Sans Thai
    candidates.push(PathBuf::from(
        "/usr/share/fonts/truetype/ibm-plex/IBMPlexSansThai-Regular.ttf",
    ));
    candidates.push(PathBuf::from(
        "/usr/share/fonts/opentype/ibm-plex/IBMPlexSansThai-Regular.otf",
    ));
    candidates.push(PathBuf::from(
        "/usr/share/fonts/truetype/IBMPlexSansThai-Regular.ttf",
    ));
    for dir in &user_fonts {
        candidates.push(dir.join("IBMPlexSansThai-Regular.ttf"));
        candidates.push(dir.join("ThaiFontKit-ibmplexsansthai-IBMPlexSansThai-Regular.ttf"));
    }

    // 3. Other user-installed Thai fonts
    for dir in &user_fonts {
        candidates.push(dir.join("ThaiFontKit-krub-Krub-Regular.ttf"));
        candidates.push(dir.join("ThaiFontKit-sarabun-Sarabun-Regular.ttf"));
    }

    // 4. TLWG system Thai fonts (Linux)
    candidates.push(PathBuf::from("/usr/share/fonts/truetype/tlwg/Loma.ttf"));
    candidates.push(PathBuf::from("/usr/share/fonts/truetype/tlwg/Garuda.ttf"));
    candidates.push(PathBuf::from("/usr/share/fonts/truetype/tlwg/Norasi.ttf"));

    // 5. macOS built-in Thai fonts
    // ThonburiUI ships OpenType GSUB/GPOS tables (correct mark positioning), whereas
    // Supplemental/Thonburi.ttc is legacy AAT-only and its combining marks have spacing
    // advances. Prefer ThonburiUI so Thai vowels/tone marks shape correctly.
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/System/Library/Fonts/ThonburiUI.ttc"));
        candidates.push(PathBuf::from("/System/Library/Fonts/Supplemental/ThonburiUI.ttc"));
        candidates.push(PathBuf::from("/System/Library/Fonts/Supplemental/Thonburi.ttc"));
        candidates.push(PathBuf::from("/System/Library/Fonts/Supplemental/Ayuthaya.ttc"));
        candidates.push(PathBuf::from("/System/Library/Fonts/Supplemental/Sathu.ttc"));
        candidates.push(PathBuf::from("/Library/Fonts/NotoSansThai-Regular.ttf"));
    }

    let mut fonts = FontDefinitions::default();
    let mut thai_font_label: Option<String> = None;

    for path in candidates {
        if !path.is_file() {
            continue;
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                fonts
                    .font_data
                    .insert(THAI_FONT_KEY.to_owned(), Arc::new(FontData::from_owned(bytes)));

                if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
                    // Keep egui's default Latin font at index 0, insert Thai immediately after
                    // so Thai glyphs render cleanly alongside crisp Latin glyphs.
                    let insert_idx = usize::from(!prop.is_empty());
                    prop.insert(insert_idx, THAI_FONT_KEY.to_owned());
                }
                if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
                    mono.push(THAI_FONT_KEY.to_owned());
                }

                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                info!(font = %label, path = %path.display(), "Loaded Thai font for egui");
                thai_font_label = Some(label);
                break;
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to read candidate Thai font");
            }
        }
    }

    if thai_font_label.is_none() {
        warn!("No Thai system font found in standard Ubuntu paths; Thai glyphs may render as tofu");
    }

    let mut loaded_fallbacks: Vec<String> = Vec::new();
    #[allow(unused_mut)]
    let mut fallback_candidates: Vec<&str> = VECTOR_FALLBACK_CANDIDATES.to_vec();
    #[cfg(target_os = "macos")]
    fallback_candidates.extend_from_slice(&[
        "/System/Library/Fonts/Apple Color Emoji.ttc",
        "/System/Library/Fonts/Apple Symbols.ttf",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/Library/Fonts/NotoSansThai-Regular.ttf",
    ]);
    for candidate in fallback_candidates {
        let path = PathBuf::from(candidate);
        if !path.is_file() {
            continue;
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                let key = format!("fallback_symbol_{}", loaded_fallbacks.len());
                fonts
                    .font_data
                    .insert(key.clone(), Arc::new(FontData::from_owned(bytes)));

                // Append after Latin & Thai so fallback vector symbols never override them.
                if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
                    prop.push(key.clone());
                }
                if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
                    mono.push(key);
                }

                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                loaded_fallbacks.push(label);
            }
            Err(err) => {
                warn!(
                    path = %path.display(),
                    error = %err,
                    "Failed to read candidate vector fallback font"
                );
            }
        }
    }

    if !loaded_fallbacks.is_empty() {
        info!(
            fonts = ?loaded_fallbacks,
            "Loaded vector symbol/emoji fallback fonts for egui"
        );
    }

    if thai_font_label.is_some() || !loaded_fallbacks.is_empty() {
        ctx.set_fonts(fonts);
    }

    thai_font_label
}
