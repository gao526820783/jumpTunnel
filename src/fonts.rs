use std::borrow::Cow;
use std::sync::Arc;

use eframe::egui::{FontData, FontDefinitions, FontFamily};

/// Candidate system CJK fonts, in priority order, per platform.
/// egui's built-in fonts (Ubuntu/Hack) do not contain Chinese glyphs, so without
/// injecting one of these the UI renders every Chinese character as a tofu box.
pub fn cjk_font_candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
        ]
    }
}

/// Returns egui font definitions with the first available system CJK font appended
/// as a fallback to both proportional and monospace families.
/// Returns `None` when no CJK font is found so the caller keeps egui's defaults.
pub fn cjk_font_definitions() -> Option<FontDefinitions> {
    let (name, path) = cjk_font_candidates()
        .iter()
        .find_map(|path| std::fs::read(path).ok().map(|bytes| (*path, bytes)))?;
    let mut fonts = FontDefinitions::default();
    let key = format!("cjk:{name}");
    fonts.font_data.insert(
        key.clone(),
        Arc::new(FontData {
            font: Cow::Owned(path),
            index: 0,
            tweak: Default::default(),
        }),
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push(key.clone());
    }
    Some(fonts)
}

#[cfg(test)]
mod tests {
    use super::{cjk_font_candidates, cjk_font_definitions};
    use eframe::egui::FontFamily;

    #[test]
    fn candidates_include_cjk_font_files() {
        let candidates = cjk_font_candidates();
        assert!(!candidates.is_empty());
        assert!(
            candidates
                .iter()
                .all(|p| p.ends_with(".ttf") || p.ends_with(".ttc") || p.ends_with(".otf"))
        );
    }

    #[test]
    fn cjk_font_is_fallback_after_builtins() {
        if let Some(defs) = cjk_font_definitions() {
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                let chain = defs.families.get(&family).expect("font family exists");
                assert!(chain.len() >= 2, "builtin font must stay primary");
                assert!(chain.last().expect("fallback exists").starts_with("cjk:"));
            }
        }
    }
}
