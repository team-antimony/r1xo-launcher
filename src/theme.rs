// SPDX-License-Identifier: GPL-3.0-only
//! Declarative TOML theme engine, WCAG 2.1 contrast validator, and CSS custom-property emitter.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const BUILTIN_DEFAULT_TOML: &str = include_str!("../themes/default.toml");
const BUILTIN_ANON_TOML: &str = include_str!("../themes/anon.toml");

/// RGB color serialized as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HexColor(pub [u8; 3]);

impl HexColor {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b])
    }

    pub fn from_hex(s: &str) -> Result<Self, String> {
        let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
        if hex.len() != 6 {
            return Err(format!("expected 6 hex digits, got '{s}'"));
        }
        let r = u8::from_str_radix(&hex[0..2], 16).map_err(|e| e.to_string())?;
        let g = u8::from_str_radix(&hex[2..4], 16).map_err(|e| e.to_string())?;
        let b = u8::from_str_radix(&hex[4..6], 16).map_err(|e| e.to_string())?;
        Ok(Self([r, g, b]))
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0[0], self.0[1], self.0[2])
    }

    pub fn relative_luminance(self) -> f32 {
        fn channel(v: u8) -> f32 {
            let c = f32::from(v) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.0[0]) + 0.7152 * channel(self.0[1]) + 0.0722 * channel(self.0[2])
    }
}

impl Serialize for HexColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for HexColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// WCAG 2.1 contrast ratio in `[1.0, 21.0]`.
pub fn contrast_ratio(fg: HexColor, bg: HexColor) -> f32 {
    let l1 = fg.relative_luminance();
    let l2 = bg.relative_luminance();
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Compact,
    #[default]
    Comfortable,
}

impl Density {
    pub const fn spacing_px(self) -> u32 {
        match self {
            Self::Compact => 8,
            Self::Comfortable => 12,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeColors {
    pub bg_top: HexColor,
    pub bg_bottom: HexColor,
    pub panel: HexColor,
    pub panel_line: HexColor,
    pub border: HexColor,

    pub field: HexColor,
    pub field_line: HexColor,
    pub field_hot: HexColor,
    pub select: HexColor,
    pub select_line: HexColor,

    pub accent: HexColor,
    pub logo_accent: HexColor,

    pub primary: HexColor,
    pub primary_hot: HexColor,
    pub primary_down: HexColor,
    pub primary_off: HexColor,
    pub primary_text: HexColor,

    pub secondary: HexColor,
    pub secondary_hot: HexColor,
    pub secondary_line: HexColor,

    pub text: HexColor,
    pub text_secondary: HexColor,
    pub text_dim: HexColor,
    pub text_faint: HexColor,

    pub ok: HexColor,
    pub bad: HexColor,
    pub warn: HexColor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeMetrics {
    pub card_rounding: f32,
    pub button_rounding: f32,
    pub input_rounding: f32,
    pub border_width: f32,
    #[serde(default)]
    pub density: Density,
    #[serde(default = "default_font_scale")]
    pub font_scale: f32,
}

const fn default_font_scale() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemePack {
    pub name: String,
    pub id: String,
    pub dark: bool,
    pub colors: ThemeColors,
    pub metrics: ThemeMetrics,
}

impl ThemePack {
    pub fn builtin_default() -> Self {
        Self::from_toml(BUILTIN_DEFAULT_TOML).expect("built-in default.toml must be valid")
    }

    pub fn builtin_anon() -> Self {
        Self::from_toml(BUILTIN_ANON_TOML).expect("built-in anon.toml must be valid")
    }

    pub fn from_toml(src: &str) -> Result<Self, String> {
        toml::from_str::<Self>(src).map_err(|e| format!("invalid theme TOML: {e}"))
    }

    pub fn export_toml(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("failed to serialize theme: {e}"))
    }

    /// Check key text (>= 4.5:1) and UI border/accent (>= 3.0:1) pairs.
    pub fn wcag_warnings(&self) -> Vec<String> {
        let c = &self.colors;
        let text_pairs = [
            ("text on panel", c.text, c.panel),
            ("text in input field", c.text, c.field),
            ("dim text on panel", c.text_dim, c.panel),
            ("primary button text", c.primary_text, c.primary),
        ];
        let ui_pairs = [
            ("panel border on bg", c.border, c.bg_top),
            ("input border on panel", c.field_line, c.panel),
            ("accent on panel", c.accent, c.panel),
        ];

        let mut warnings = Vec::new();
        for (label, fg, bg) in text_pairs {
            let ratio = contrast_ratio(fg, bg);
            if ratio < 4.5 {
                warnings.push(format!("{label}: {ratio:.2}:1 (< 4.5:1 AA)"));
            }
        }
        for (label, fg, bg) in ui_pairs {
            let ratio = contrast_ratio(fg, bg);
            if ratio < 3.0 {
                warnings.push(format!("{label}: {ratio:.2}:1 (< 3.0:1 UI)"));
            }
        }
        warnings
    }

    /// Emit `:root { ... }` CSS custom properties for the WebView.
    pub fn to_css_vars(&self) -> String {
        let c = &self.colors;
        let m = &self.metrics;
        let mut css = String::from(":root {\n");
        let pairs = [
            ("--bg-top", c.bg_top.to_hex()),
            ("--bg-bottom", c.bg_bottom.to_hex()),
            ("--panel", c.panel.to_hex()),
            ("--panel-line", c.panel_line.to_hex()),
            ("--border", c.border.to_hex()),
            ("--field", c.field.to_hex()),
            ("--field-line", c.field_line.to_hex()),
            ("--field-hot", c.field_hot.to_hex()),
            ("--select", c.select.to_hex()),
            ("--select-line", c.select_line.to_hex()),
            ("--accent", c.accent.to_hex()),
            ("--logo-accent", c.logo_accent.to_hex()),
            ("--primary", c.primary.to_hex()),
            ("--primary-hot", c.primary_hot.to_hex()),
            ("--primary-down", c.primary_down.to_hex()),
            ("--primary-off", c.primary_off.to_hex()),
            ("--primary-text", c.primary_text.to_hex()),
            ("--secondary", c.secondary.to_hex()),
            ("--secondary-hot", c.secondary_hot.to_hex()),
            ("--secondary-line", c.secondary_line.to_hex()),
            ("--text", c.text.to_hex()),
            ("--text-secondary", c.text_secondary.to_hex()),
            ("--text-dim", c.text_dim.to_hex()),
            ("--text-faint", c.text_faint.to_hex()),
            ("--ok", c.ok.to_hex()),
            ("--bad", c.bad.to_hex()),
            ("--warn", c.warn.to_hex()),
        ];
        for (k, v) in pairs {
            let _ = writeln!(css, "{k}: {v};");
        }
        let _ = writeln!(css, "--card-rounding: {:.1}px;", m.card_rounding.clamp(0.0, 24.0));
        let _ = writeln!(css, "--button-rounding: {:.1}px;", m.button_rounding.clamp(0.0, 24.0));
        let _ = writeln!(css, "--input-rounding: {:.1}px;", m.input_rounding.clamp(0.0, 24.0));
        let _ = writeln!(css, "--border-width: {:.1}px;", m.border_width.clamp(1.0, 3.0));
        let _ = writeln!(css, "--font-scale: {:.2};", m.font_scale.clamp(0.8, 1.5));
        let _ = writeln!(css, "  --density-pad: {}px;\n}}", m.density.spacing_px());
        css
    }
}

/// Built-in + user-installed TOML theme packs.
#[derive(Debug, Clone)]
pub struct ThemeRegistry {
    packs: BTreeMap<String, ThemePack>,
}

impl Default for ThemeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ThemeRegistry {
    pub fn new() -> Self {
        let mut packs = BTreeMap::new();
        let def = ThemePack::builtin_default();
        let anon = ThemePack::builtin_anon();
        packs.insert(def.id.clone(), def);
        packs.insert(anon.id.clone(), anon);
        Self { packs }
    }

    /// Hot-load `*.toml` themes from `<staging>/themes/`. Invalid files are skipped with diagnostics.
    pub fn load_dir(&mut self, dir: &Path) -> Vec<String> {
        let mut errors = Vec::new();
        let Ok(entries) = fs::read_dir(dir) else {
            return errors;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            match fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|raw| ThemePack::from_toml(&raw))
            {
                Ok(pack) => {
                    self.packs.insert(pack.id.clone(), pack);
                }
                Err(err) => errors.push(format!("{}: {err}", path.display())),
            }
        }
        errors
    }

    pub fn get(&self, id: &str) -> Option<&ThemePack> {
        self.packs.get(id)
    }

    pub fn get_or_default(&self, id: &str) -> ThemePack {
        self.packs
            .get(id)
            .cloned()
            .unwrap_or_else(ThemePack::builtin_default)
    }

    pub fn list(&self) -> Vec<&ThemePack> {
        self.packs.values().collect()
    }

    pub fn save_custom(&mut self, dir: &Path, pack: ThemePack) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("create themes dir: {e}"))?;
        let safe_id: String = pack
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_id.is_empty() {
            return Err("theme id must contain alphanumeric characters".to_owned());
        }
        let path = dir.join(format!("{safe_id}.toml"));
        let content = pack.export_toml()?;
        fs::write(&path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
        self.packs.insert(pack.id.clone(), pack);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_themes_parse_and_pass_wcag() {
        let def = ThemePack::builtin_default();
        assert_eq!(def.id, "default");
        assert!(def.dark);
        assert_eq!(def.colors.accent, HexColor::new(0x2f, 0x80, 0xff));
        assert!(def.wcag_warnings().is_empty(), "default warnings: {:?}", def.wcag_warnings());
        assert!(def.to_css_vars().contains("--accent: #2f80ff;"));

        let anon = ThemePack::builtin_anon();
        assert_eq!(anon.id, "anon");
        assert!(!anon.dark);
        assert!(anon.wcag_warnings().is_empty(), "anon warnings: {:?}", anon.wcag_warnings());
    }

    #[test]
    fn contrast_ratio_extremes_and_roundtrip() {
        let black = HexColor::from_hex("#000000").unwrap();
        let white = HexColor::from_hex("#ffffff").unwrap();
        let ratio = contrast_ratio(white, black);
        assert!((ratio - 21.0).abs() < 0.05, "expected ~21:1, got {ratio}");

        let def = ThemePack::builtin_default();
        let exported = def.export_toml().unwrap();
        let reparsed = ThemePack::from_toml(&exported).unwrap();
        assert_eq!(reparsed.colors.primary, def.colors.primary);
        assert_eq!(reparsed.metrics.card_rounding, def.metrics.card_rounding);
    }
}
