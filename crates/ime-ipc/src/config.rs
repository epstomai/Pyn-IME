//! Persistent user configuration schema shared by `ime-server`, `ime-tsf`, and `ime-settings`.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
#[cfg(windows)]
use windows_core::PCWSTR;

#[cfg(windows)]
use crate::pipe::to_wide_null;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Auto,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateLayout {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighlightStyle {
    #[default]
    Subtle,
    Inverted,
}

/// Which Shift key toggles Chinese/English when tapped alone (only when `shift_toggle` is on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShiftToggleKey {
    #[default]
    Both,
    Left,
    Right,
}

/// Fuzzy-pinyin rules offered by the settings UIs: `(id, label)`. The ids are the stable
/// config/wire values and are exactly the ids accepted by `ime_core::pinyin::FuzzyRules::from_ids`.
pub const FUZZY_RULES: &[(&str, &str)] = &[
    ("z_zh", "z = zh"),
    ("c_ch", "c = ch"),
    ("s_sh", "s = sh"),
    ("n_l", "n = l"),
    ("f_h", "f = h"),
    ("r_l", "r = l"),
    ("an_ang", "an = ang"),
    ("en_eng", "en = eng"),
    ("in_ing", "in = ing"),
    ("ian_iang", "ian = iang"),
    ("uan_uang", "uan = uang"),
];

/// File names inside [`data_dir`].
pub const CONFIG_FILE: &str = "config.json";
pub const USER_DICT_FILE: &str = "user_dict.tsv";
pub const SERVER_LOG_FILE: &str = "server.log";
/// User phrases in Rime `custom_phrase.txt` format (`text<TAB>code[<TAB>weight]`).
pub const CUSTOM_PHRASES_FILE: &str = "custom_phrases.txt";

/// Per-user data directory: `%LOCALAPPDATA%\Pyn`, or the current directory when unset.
pub fn data_dir() -> PathBuf {
    match std::env::var("LOCALAPPDATA") {
        Ok(local_app_data) if !local_app_data.is_empty() => PathBuf::from(local_app_data).join("Pyn"),
        _ => PathBuf::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImeConfig {
    pub theme: ThemeMode,
    pub layout: CandidateLayout,
    pub highlight_style: HighlightStyle,
    /// Custom candidate-highlight accent color as `#RRGGBB`; empty keeps the monochrome default.
    pub accent_color: String,
    pub font_family: String,
    pub font_size: i32,
    pub selected_weight: u16,
    pub page_size: usize,
    pub show_preedit_caret: bool,
    pub show_mode_toast: bool,
    pub default_chinese_punct: bool,
    pub smart_english_punct: bool,
    pub underscore_halfwidth: bool,
    pub shift_toggle: bool,
    pub initial_upper_english: bool,
    pub learning_enabled: bool,
    pub cs_ai_boost: bool,
    pub auto_check_updates: bool,
    /// Keep ranking with learned words but stop recording new ones (tray "暂停学习").
    /// `learning_enabled = false` still switches learned words off entirely.
    pub learning_paused: bool,
    /// Enabled fuzzy-pinyin rule ids from [`FUZZY_RULES`]; empty = exact pinyin only.
    pub fuzzy_rules: Vec<String>,
    /// Correct common pinyin typos (adjacent keys, swapped letters). Off by default.
    pub typo_correction: bool,
    /// Built-in quick candidates: `rq` / `sj` / `xq` (date, time, weekday) and `v` + digits
    /// (Chinese numerals).
    pub quick_input: bool,
    /// Candidates from the user's [`CUSTOM_PHRASES_FILE`].
    pub custom_phrases: bool,
    /// Which Shift key toggles Chinese/English (only when `shift_toggle` is on).
    pub shift_toggle_key: ShiftToggleKey,
    /// While composing, `;` and `'` select the 2nd and 3rd candidates (`'` then no longer
    /// separates syllables).
    pub semicolon_quote_select: bool,
    /// While composing, `,` and `.` page the candidates instead of committing punctuation.
    pub comma_period_paging: bool,
}

impl Default for ImeConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Auto,
            layout: CandidateLayout::Horizontal,
            highlight_style: HighlightStyle::Subtle,
            accent_color: String::new(),
            font_family: String::new(),
            font_size: 15,
            selected_weight: 400,
            page_size: 5,
            show_preedit_caret: true,
            show_mode_toast: true,
            default_chinese_punct: true,
            smart_english_punct: true,
            underscore_halfwidth: true,
            shift_toggle: true,
            initial_upper_english: true,
            learning_enabled: true,
            cs_ai_boost: false,
            auto_check_updates: true,
            learning_paused: false,
            fuzzy_rules: Vec::new(),
            typo_correction: false,
            quick_input: true,
            custom_phrases: true,
            shift_toggle_key: ShiftToggleKey::Both,
            semicolon_quote_select: false,
            comma_period_paging: false,
        }
    }
}

impl ImeConfig {
    pub fn normalized(mut self) -> Self {
        self.font_size = self.font_size.clamp(12, 22);
        self.page_size = self.page_size.clamp(3, 9);
        self.selected_weight = if self.selected_weight <= 450 {
            400
        } else if self.selected_weight <= 550 {
            500
        } else {
            600
        };
        self.font_family = self.font_family.trim().to_owned();
        self.accent_color = parse_hex_color(&self.accent_color)
            .map(format_hex_color)
            .unwrap_or_default();
        let mut fuzzy: Vec<String> = self
            .fuzzy_rules
            .iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| FUZZY_RULES.iter().any(|(known, _)| known == id))
            .collect();
        fuzzy.sort();
        fuzzy.dedup();
        self.fuzzy_rules = fuzzy;
        self
    }

    /// Parsed accent color, or `None` for the default monochrome highlight.
    pub fn accent_rgb(&self) -> Option<Rgb8> {
        parse_hex_color(&self.accent_color)
    }

    pub fn default_config_path() -> PathBuf {
        data_dir().join(CONFIG_FILE)
    }

    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<Self>(&raw)
                .unwrap_or_default()
                .normalized(),
            Err(_) => Self::default(),
        }
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let norm = self.clone().normalized();
        let json = serde_json::to_string_pretty(&norm)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json encode: {e}")))?;
        let tmp_path = path.with_extension("json.tmp");
        std::fs::write(&tmp_path, json)?;
        #[cfg(windows)]
        {
            let wide_src = to_wide_null(&tmp_path.to_string_lossy());
            let wide_dst = to_wide_null(&path.to_string_lossy());
            unsafe {
                MoveFileExW(
                    PCWSTR(wide_src.as_ptr()),
                    PCWSTR(wide_dst.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
            .map_err(|e| io::Error::from_raw_os_error(e.code().0))
        }
        #[cfg(not(windows))]
        {
            std::fs::rename(&tmp_path, path)
        }
    }
}

/// Plain `(r, g, b)` triple used by the shared accent-color helpers.
pub type Rgb8 = (u8, u8, u8);

/// Accent presets offered by the settings UIs: `(label, #RRGGBB)`.
pub const ACCENT_PRESETS: &[(&str, &str)] = &[
    ("蓝", "#2563EB"),
    ("靛", "#4F46E5"),
    ("紫", "#9333EA"),
    ("粉", "#DB2777"),
    ("红", "#DC2626"),
    ("橙", "#EA580C"),
    ("绿", "#16A34A"),
    ("青", "#0D9488"),
];

/// Accepts `#RGB`, `#RRGGBB`, with or without the leading `#`.
pub fn parse_hex_color(raw: &str) -> Option<Rgb8> {
    let hex = raw.trim().trim_start_matches('#');
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let nib = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).ok();
    match hex.len() {
        3 => Some((nib(0)? * 17, nib(1)? * 17, nib(2)? * 17)),
        6 => Some((
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
        )),
        _ => None,
    }
}

pub fn format_hex_color(c: Rgb8) -> String {
    format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2)
}

/// Linear blend from `a` (t = 0) to `b` (t = 1).
pub fn mix_rgb(a: Rgb8, b: Rgb8, t: f32) -> Rgb8 {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| ((x as f32) + ((y as f32) - (x as f32)) * t).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

/// WCAG relative luminance.
pub fn relative_luminance(c: Rgb8) -> f32 {
    let lin = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.040_45 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
}

pub fn contrast_ratio(a: Rgb8, b: Rgb8) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Pushes `fg` toward black or white (whichever is farther from `bg`) until it reaches `ratio`.
pub fn ensure_contrast(fg: Rgb8, bg: Rgb8, ratio: f32) -> Rgb8 {
    if contrast_ratio(fg, bg) >= ratio {
        return fg;
    }
    let target = if contrast_ratio((0, 0, 0), bg) >= contrast_ratio((255, 255, 255), bg) {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    for step in 1..=20 {
        let c = mix_rgb(fg, target, step as f32 / 20.0);
        if contrast_ratio(c, bg) >= ratio {
            return c;
        }
    }
    target
}

/// Text color (near-white or near-black) that reads best on `bg`.
pub fn readable_on(bg: Rgb8) -> Rgb8 {
    let light = (0xFF, 0xFF, 0xFF);
    let dark = (0x0A, 0x0A, 0x0A);
    if contrast_ratio(light, bg) >= contrast_ratio(dark, bg) {
        light
    } else {
        dark
    }
}

/// Candidate-window colors that change when a custom accent is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentHighlight {
    pub sel_bg: Rgb8,
    pub sel_border: Option<Rgb8>,
    pub sel_fg: Rgb8,
    pub sel_index: Rgb8,
    pub caret: Rgb8,
    /// Panel outline lightly tinted toward the accent.
    pub border: Rgb8,
    /// Tinted "中" mode badge.
    pub badge_bg: Rgb8,
    pub badge_border: Rgb8,
    pub badge_fg: Rgb8,
    /// Solid accent fill (English mode badge, primary buttons) and its text color.
    pub solid_bg: Rgb8,
    pub solid_fg: Rgb8,
}

/// Derives the selected-candidate pill and caret colors from an accent so that
/// text stays readable for any user-picked color in both light and dark panels.
pub fn accent_highlight(
    accent: Rgb8,
    panel_bg: Rgb8,
    panel_border: Rgb8,
    is_light: bool,
    style: HighlightStyle,
) -> AccentHighlight {
    let caret = ensure_contrast(accent, panel_bg, 3.0);
    let (tint_t, edge_t) = if is_light { (0.10, 0.38) } else { (0.20, 0.48) };
    let badge_bg = mix_rgb(panel_bg, accent, tint_t);
    let common = AccentHighlight {
        sel_bg: panel_bg,
        sel_border: None,
        sel_fg: accent,
        sel_index: accent,
        caret,
        border: mix_rgb(panel_border, accent, if is_light { 0.30 } else { 0.40 }),
        badge_bg,
        badge_border: mix_rgb(panel_bg, accent, edge_t),
        badge_fg: ensure_contrast(accent, badge_bg, 4.5),
        solid_bg: accent,
        solid_fg: readable_on(accent),
    };
    match style {
        HighlightStyle::Subtle => {
            let (bg_t, border_t) = if is_light { (0.10, 0.42) } else { (0.20, 0.55) };
            let sel_bg = mix_rgb(panel_bg, accent, bg_t);
            let sel_fg = ensure_contrast(accent, sel_bg, 4.5);
            AccentHighlight {
                sel_bg,
                sel_border: Some(mix_rgb(panel_bg, accent, border_t)),
                sel_fg,
                sel_index: mix_rgb(sel_fg, sel_bg, 0.30),
                ..common
            }
        }
        HighlightStyle::Inverted => {
            let sel_fg = readable_on(accent);
            AccentHighlight {
                sel_bg: accent,
                sel_border: None,
                sel_fg,
                sel_index: mix_rgb(sel_fg, accent, 0.35),
                ..common
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_color_parsing_and_normalization() {
        assert_eq!(parse_hex_color("#2563eb"), Some((0x25, 0x63, 0xEB)));
        assert_eq!(parse_hex_color("f0a"), Some((0xFF, 0x00, 0xAA)));
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("#GG0000"), None);
        assert_eq!(parse_hex_color(""), None);

        let mut cfg = ImeConfig {
            accent_color: " 2563eb ".into(),
            ..ImeConfig::default()
        };
        assert_eq!(cfg.clone().normalized().accent_color, "#2563EB");
        cfg.accent_color = "blue".into();
        assert_eq!(cfg.normalized().accent_color, "");

        let legacy = r#"{"theme":"dark"}"#;
        let parsed = serde_json::from_str::<ImeConfig>(legacy).unwrap().normalized();
        assert!(parsed.accent_rgb().is_none());
    }

    #[test]
    fn accent_highlight_keeps_text_readable() {
        let white = (0xFF, 0xFF, 0xFF);
        let black = (0x0A, 0x0A, 0x0A);
        for &(_, hex) in ACCENT_PRESETS.iter().chain([("", "#FFFF00"), ("", "#111111")].iter()) {
            let accent = parse_hex_color(hex).unwrap();
            for (bg, light) in [(white, true), (black, false)] {
                for style in [HighlightStyle::Subtle, HighlightStyle::Inverted] {
                    let hl = accent_highlight(accent, bg, bg, light, style);
                    assert!(contrast_ratio(hl.sel_fg, hl.sel_bg) >= 4.4, "{hex} {light} {style:?}");
                    assert!(contrast_ratio(hl.badge_fg, hl.badge_bg) >= 4.4, "{hex} badge {light}");
                    assert!(contrast_ratio(hl.solid_fg, hl.solid_bg) >= 3.0, "{hex} solid");
                    assert!(contrast_ratio(hl.caret, bg) >= 2.9, "{hex} caret {light}");
                }
            }
        }
    }

    #[test]
    fn legacy_json_without_cs_ai_boost_defaults_to_false() {
        let legacy = r#"{"theme":"auto","layout":"horizontal","page_size":5,"learning_enabled":true}"#;
        let parsed = serde_json::from_str::<ImeConfig>(legacy).unwrap().normalized();
        assert!(!parsed.cs_ai_boost);
        assert!(parsed.smart_english_punct);
        assert!(parsed.underscore_halfwidth);
        assert!(parsed.learning_enabled);
        assert_eq!(parsed.page_size, 5);
    }
}
