//! Reads active COSMIC desktop theme overrides (`~/.config/cosmic/com.system76.CosmicTheme.*`)
//! so `craft.cosmic` follows the user's live COSMIC accent color and corner roundness.

use std::path::PathBuf;

use super::color::Rgba;
use super::theme::ThemeDef;

fn cosmic_config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("cosmic"));
    }
    std::env::var("HOME").ok().filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".config/cosmic"))
}

/// Parses a COSMIC RON color file containing `red: <f32>, green: <f32>, blue: <f32>` (0.0..=1.0).
fn parse_ron_rgb(text: &str) -> Option<Rgba> {
    let extract = |key: &str| -> Option<f32> {
        let idx = text.find(key)?;
        let rest = &text[idx + key.len()..];
        let colon = rest.find(':')?;
        let after = rest[colon + 1..].trim_start();
        let end = after.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+')).unwrap_or(after.len());
        after[..end].parse::<f32>().ok()
    };
    let r = extract("red")?.clamp(0.0, 1.0);
    let g = extract("green")?.clamp(0.0, 1.0);
    let b = extract("blue")?.clamp(0.0, 1.0);
    Some(Rgba::rgb((r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8))
}

/// Reads the user's COSMIC dark/light accent color from `cosmic-config` on disk, if configured.
pub fn read_cosmic_accent() -> Option<Rgba> {
    let base = cosmic_config_dir()?;
    let is_dark = std::fs::read_to_string(base.join("com.system76.CosmicTheme.Mode/v1/is_dark"))
        .ok()
        .map(|s| s.trim() != "false")
        .unwrap_or(true);
    let primary = if is_dark { "com.system76.CosmicTheme.Dark/v1/accent" } else { "com.system76.CosmicTheme.Light/v1/accent" };
    let fallback = if is_dark { "com.system76.CosmicTheme.Light/v1/accent" } else { "com.system76.CosmicTheme.Dark/v1/accent" };

    std::fs::read_to_string(base.join(primary))
        .or_else(|_| std::fs::read_to_string(base.join(fallback)))
        .ok()
        .and_then(|text| parse_ron_rgb(&text))
}

/// Applies any live COSMIC desktop overrides (accent color) onto the `craft.cosmic` built-in.
pub(crate) fn apply_live_overrides(theme: ThemeDef) -> ThemeDef {
    match read_cosmic_accent() {
        Some(accent) => theme.with_accent(accent),
        None => theme,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cosmic_ron_srgb() {
        let sample = "Some((\n    red: 0.3882353,\n    green: 0.8156863,\n    blue: 0.8745098,\n))";
        let color = parse_ron_rgb(sample);
        assert_eq!(color, Some(Rgba::rgb(99, 208, 223)));
    }
}
