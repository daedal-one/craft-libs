//! Live reader for COSMIC desktop system theme and toolkit configuration
//! (`~/.config/cosmic/com.system76.CosmicTheme.*` and `com.system76.CosmicTk`).
//!
//! Reads COSMIC's resolved `Dark` and `Light` theme surfaces, accent, status colors,
//! corner radii, dark/light mode, and interface density so `craft.cosmic` follows the
//! active COSMIC desktop settings live.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::color::Rgba;
use super::ramp::Mode;
use super::theme::{Pins, ShapeSeed, Size, ThemeDef};
use super::tokens::{ColorToken, RadiusSet};

/// Minimum interval between filesystem mtime checks for live COSMIC config changes.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

fn cosmic_config_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        dirs.push(PathBuf::from(xdg).join("cosmic"));
    } else if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        dirs.push(PathBuf::from(home).join(".config/cosmic"));
    }
    dirs.push(PathBuf::from("/etc/cosmic"));
    dirs
}

fn read_cosmic_file(rel: &str) -> Option<String> {
    for dir in cosmic_config_dirs() {
        let path = dir.join(rel);
        if let Ok(text) = std::fs::read_to_string(path) {
            return Some(text);
        }
    }
    None
}

/// Returns whether a COSMIC desktop configuration directory exists on this system.
pub fn is_cosmic_available() -> bool {
    if std::env::var("CRAFT_FORCE_COSMIC").ok().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return true;
    }
    if std::env::var("XDG_CURRENT_DESKTOP").ok().is_some_and(|d| d.to_ascii_uppercase().contains("COSMIC")) {
        return true;
    }
    cosmic_config_dirs().iter().any(|d| d.join("com.system76.CosmicTheme.Mode").exists() || d.join("com.system76.CosmicTheme.Dark").exists())
}

/// Returns whether the unified COSMIC suite profile should normalize per-app theme,
/// size, and style overrides across all ArtCraft applications.
pub fn is_cosmic_unified() -> bool {
    if std::env::var("CRAFT_UNIFIED_COSMIC").ok().is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false")) {
        return false;
    }
    is_cosmic_available()
}

/// Reads COSMIC's current dark/light mode from `com.system76.CosmicTheme.Mode/v1/is_dark`.
pub fn read_cosmic_is_dark() -> Option<bool> {
    let text = read_cosmic_file("com.system76.CosmicTheme.Mode/v1/is_dark")?;
    match text.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Reads COSMIC's interface density from `com.system76.CosmicTk/v1/interface_density`.
pub fn read_cosmic_density() -> Option<Size> {
    let text = read_cosmic_file("com.system76.CosmicTk/v1/interface_density")?;
    let t = text.trim();
    if t.contains("Compact") {
        Some(Size::Compact)
    } else if t.contains("Standard") || t.contains("Spacious") {
        Some(Size::Comfortable)
    } else {
        None
    }
}

fn parse_f32_after(text: &str, key: &str) -> Option<f32> {
    let idx = text.find(key)?;
    let rest = &text[idx + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let end = after.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+')).unwrap_or(after.len());
    if end == 0 {
        return None;
    }
    after[..end].parse::<f32>().ok()
}

/// Parses the first `(red: .., green: .., blue: .. [, alpha: ..])` tuple in `text`.
fn parse_ron_rgba(text: &str) -> Option<Rgba> {
    let r = parse_f32_after(text, "red")?.clamp(0.0, 1.0);
    let g = parse_f32_after(text, "green")?.clamp(0.0, 1.0);
    let b = parse_f32_after(text, "blue")?.clamp(0.0, 1.0);
    let a = parse_f32_after(text, "alpha").unwrap_or(1.0).clamp(0.0, 1.0);
    Some(Rgba([
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
        (a * 255.0).round() as u8,
    ]))
}

/// Extracts the parenthesized slice belonging to `field_name: (...)` in a RON struct.
fn extract_field_block<'a>(text: &'a str, field_name: &str) -> Option<&'a str> {
    let mut search_from = 0;
    while let Some(pos) = text[search_from..].find(field_name) {
        let abs = search_from + pos;
        let prev_ok = abs == 0 || !text.as_bytes()[abs - 1].is_ascii_alphanumeric() && text.as_bytes()[abs - 1] != b'_';
        let after_name = &text[abs + field_name.len()..];
        let trimmed = after_name.trim_start();
        if prev_ok && let Some(after_colon) = trimmed.strip_prefix(':') {
            let after_colon = after_colon.trim_start();
            let open_rel = after_colon.find('(')?;
            let start = after_colon.as_ptr() as usize - text.as_ptr() as usize + open_rel;
            let mut depth = 0usize;
            for (i, ch) in text[start..].char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(&text[start..=start + i]);
                        }
                    }
                    _ => {}
                }
            }
            return Some(&text[start..]);
        }
        search_from = abs + field_name.len();
    }
    None
}

/// Extracts a named RGBA color field from a COSMIC RON struct (e.g. `base: (red: .., green: .., blue: ..)`).
fn extract_named_rgba(text: &str, field_name: &str) -> Option<Rgba> {
    extract_field_block(text, field_name).and_then(parse_ron_rgba)
}

/// Extracts the first float from a COSMIC corner-radius field such as `radius_s: (8.0, 8.0, 8.0, 8.0)` or `radius_s: 8.0`.
fn extract_radius_field(text: &str, field_name: &str) -> Option<f32> {
    let idx = text.find(field_name)?;
    let rest = text[idx + field_name.len()..].trim_start().strip_prefix(':')?.trim_start();
    let num_start = rest.trim_start_matches(['(', ' ', '\n', '\r', '\t']);
    let end = num_start.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(num_start.len());
    if end == 0 {
        return None;
    }
    num_start[..end].parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// Composites `fg` over opaque `bg` so surface pins remain opaque (required by `craft-theme`).
fn composite_over(fg: Rgba, bg: Rgba) -> Rgba {
    let a = f32::from(fg.0[3]) / 255.0;
    if a >= 0.999 {
        return Rgba([fg.0[0], fg.0[1], fg.0[2], 255]);
    }
    let blend = |f: u8, b: u8| -> u8 { (f32::from(f) * a + f32::from(b) * (1.0 - a)).round().clamp(0.0, 255.0) as u8 };
    Rgba([blend(fg.0[0], bg.0[0]), blend(fg.0[1], bg.0[1]), blend(fg.0[2], bg.0[2]), 255])
}

fn with_alpha(c: Rgba, alpha: u8) -> Rgba {
    Rgba([c.0[0], c.0[1], c.0[2], alpha])
}

fn set_pin(pins: &mut Pins, path: &str, color: Rgba) {
    if let Some(token) = ColorToken::from_path(path) {
        pins.colors.insert(token, color);
    }
}

/// Reads COSMIC's active accent color (prefers current mode's `accent` file).
pub fn read_cosmic_accent() -> Option<Rgba> {
    let is_dark = read_cosmic_is_dark().unwrap_or(true);
    let primary = if is_dark { "com.system76.CosmicTheme.Dark/v1/accent" } else { "com.system76.CosmicTheme.Light/v1/accent" };
    let fallback = if is_dark { "com.system76.CosmicTheme.Light/v1/accent" } else { "com.system76.CosmicTheme.Dark/v1/accent" };
    read_cosmic_file(primary)
        .or_else(|| read_cosmic_file(fallback))
        .and_then(|text| extract_named_rgba(&text, "base").or_else(|| parse_ron_rgba(&text)))
        .map(|c| with_alpha(c, 255))
}

fn apply_mode_from_cosmic(theme: &mut ThemeDef, mode: Mode) {
    let ns = match mode {
        Mode::Dark => "com.system76.CosmicTheme.Dark/v1",
        Mode::Light => "com.system76.CosmicTheme.Light/v1",
    };
    let builder_ns = match mode {
        Mode::Dark => "com.system76.CosmicTheme.Dark.Builder/v1",
        Mode::Light => "com.system76.CosmicTheme.Light.Builder/v1",
    };

    let bg_text = read_cosmic_file(&format!("{ns}/background"));
    let primary_text = read_cosmic_file(&format!("{ns}/primary"));
    let secondary_text = read_cosmic_file(&format!("{ns}/secondary"));
    let accent_text = read_cosmic_file(&format!("{ns}/accent"));
    let destructive_text = read_cosmic_file(&format!("{ns}/destructive"));
    let warning_text = read_cosmic_file(&format!("{ns}/warning"));
    let success_text = read_cosmic_file(&format!("{ns}/success"));

    let builder_bg = read_cosmic_file(&format!("{builder_ns}/bg_color")).and_then(|t| parse_ron_rgba(&t));
    let builder_primary = read_cosmic_file(&format!("{builder_ns}/primary_container_bg")).and_then(|t| parse_ron_rgba(&t));
    let builder_secondary = read_cosmic_file(&format!("{builder_ns}/secondary_container_bg")).and_then(|t| parse_ron_rgba(&t));
    let builder_accent = read_cosmic_file(&format!("{builder_ns}/accent")).and_then(|t| parse_ron_rgba(&t));

    let bg_base = bg_text
        .as_deref()
        .and_then(|t| extract_named_rgba(t, "base"))
        .or(builder_bg)
        .map(|c| with_alpha(c, 255));

    let fallback_bg = bg_base.unwrap_or_else(|| match mode {
        Mode::Dark => Rgba::rgb(32, 32, 32),
        Mode::Light => Rgba::rgb(245, 245, 245),
    });

    let primary_base = primary_text
        .as_deref()
        .and_then(|t| extract_named_rgba(t, "base"))
        .or(builder_primary)
        .map(|c| composite_over(c, fallback_bg));

    let secondary_base = secondary_text
        .as_deref()
        .and_then(|t| extract_named_rgba(t, "base"))
        .or(builder_secondary)
        .map(|c| composite_over(c, fallback_bg));

    let accent_base = accent_text
        .as_deref()
        .and_then(|t| extract_named_rgba(t, "base").or_else(|| parse_ron_rgba(t)))
        .or(builder_accent)
        .map(|c| with_alpha(c, 255));

    let accent_on = accent_text.as_deref().and_then(|t| extract_named_rgba(t, "on")).map(|c| with_alpha(c, 255));
    let accent_border = accent_text.as_deref().and_then(|t| extract_named_rgba(t, "border"));
    let accent_selected = accent_text.as_deref().and_then(|t| extract_named_rgba(t, "selected"));

    let primary_comp = primary_text.as_deref().and_then(|t| extract_field_block(t, "component"));
    let hover = primary_comp.and_then(|c| extract_named_rgba(c, "hover")).map(|c| composite_over(c, primary_base.unwrap_or(fallback_bg)));
    let pressed = primary_comp.and_then(|c| extract_named_rgba(c, "pressed")).map(|c| composite_over(c, primary_base.unwrap_or(fallback_bg)));
    let border = primary_comp.and_then(|c| extract_named_rgba(c, "border")).map(|c| composite_over(c, primary_base.unwrap_or(fallback_bg)));
    let divider = primary_text
        .as_deref()
        .and_then(|t| extract_named_rgba(t, "divider"))
        .or_else(|| bg_text.as_deref().and_then(|t| extract_named_rgba(t, "divider")))
        .map(|c| composite_over(c, fallback_bg));

    let text_on_bg = bg_text.as_deref().and_then(|t| extract_named_rgba(t, "on")).map(|c| with_alpha(c, 255));

    let bad = destructive_text.as_deref().and_then(|t| extract_named_rgba(t, "base").or_else(|| parse_ron_rgba(t))).map(|c| with_alpha(c, 255));
    let warn = warning_text.as_deref().and_then(|t| extract_named_rgba(t, "base").or_else(|| parse_ron_rgba(t))).map(|c| with_alpha(c, 255));
    let good = success_text.as_deref().and_then(|t| extract_named_rgba(t, "base").or_else(|| parse_ron_rgba(t))).map(|c| with_alpha(c, 255));

    // Update mode seeds so derived tokens harmonize with COSMIC's palette.
    let mode_seeds = match mode {
        Mode::Dark => &mut theme.mode_seeds.dark,
        Mode::Light => &mut theme.mode_seeds.light,
    };
    if let Some(a) = accent_base {
        mode_seeds.accent = Some(a);
    }
    if let Some(p) = primary_base.or(bg_base) {
        mode_seeds.neutral = Some(p);
    }
    if let Some(c) = bad {
        mode_seeds.status.bad = Some(c);
    }
    if let Some(c) = warn {
        mode_seeds.status.warn = Some(c);
    }
    if let Some(c) = good {
        mode_seeds.status.good = Some(c);
    }

    let pins = match mode {
        Mode::Dark => &mut theme.pins.dark,
        Mode::Light => &mut theme.pins.light,
    };

    if let Some(bg) = bg_base {
        set_pin(pins, "surface.background", bg);
        set_pin(pins, "surface.canvas", bg);
    }
    if let Some(p) = primary_base {
        set_pin(pins, "surface.panel", p);
    }
    if let Some(s) = secondary_base {
        set_pin(pins, "surface.chrome", s);
        set_pin(pins, "surface.sunken", s);
    } else if let Some(bg) = bg_base {
        set_pin(pins, "surface.chrome", bg);
    }
    if let Some(a) = accent_base {
        set_pin(pins, "accent.solid", a);
        set_pin(pins, "accent.soft", accent_selected.unwrap_or_else(|| with_alpha(a, if mode == Mode::Dark { 0x38 } else { 0x28 })));
        set_pin(pins, "accent.border", accent_border.unwrap_or_else(|| with_alpha(a, 0x88)));
    }
    if let Some(on) = accent_on {
        set_pin(pins, "text.on_accent", on);
    }
    if let Some(on) = text_on_bg {
        set_pin(pins, "text.normal", on);
        set_pin(pins, "caption.close_text", on);
    }
    if let Some(h) = hover {
        set_pin(pins, "state.hover", h);
        set_pin(pins, "caption.close_hover", h);
    }
    if let Some(p) = pressed {
        set_pin(pins, "state.pressed", p);
    }
    if let Some(b) = border {
        set_pin(pins, "line.border", b);
        set_pin(pins, "line.control_edge", b);
    }
    if let Some(d) = divider {
        set_pin(pins, "line.divider", d);
    }
    if let Some(c) = bad {
        set_pin(pins, "status.bad.fg", c);
    }
    if let Some(c) = warn {
        set_pin(pins, "status.warn.fg", c);
    }
}

fn apply_radii_from_cosmic(theme: &mut ThemeDef) {
    let is_dark = read_cosmic_is_dark().unwrap_or(true);
    let primary = if is_dark { "com.system76.CosmicTheme.Dark/v1/corner_radii" } else { "com.system76.CosmicTheme.Light/v1/corner_radii" };
    let fallback = if is_dark { "com.system76.CosmicTheme.Light/v1/corner_radii" } else { "com.system76.CosmicTheme.Dark/v1/corner_radii" };
    let Some(text) = read_cosmic_file(primary).or_else(|| read_cosmic_file(fallback)) else {
        return;
    };
    let r_xs = extract_radius_field(&text, "radius_xs");
    let r_s = extract_radius_field(&text, "radius_s");
    let r_m = extract_radius_field(&text, "radius_m");
    let r_l = extract_radius_field(&text, "radius_l");
    if r_xs.is_none() && r_s.is_none() && r_m.is_none() && r_l.is_none() {
        return;
    }
    let shape = theme.shape.get_or_insert(ShapeSeed {
        radius: None,
        radius_offset: None,
        button_radius: None,
        edge: None,
        knob: None,
        wells: None,
        grip: None,
        locator: None,
    });
    let mut radius = shape.radius.unwrap_or(RadiusSet {
        sm: 4.0,
        control: 8.0,
        surface: 12.0,
        window: 16.0,
        panel: 12.0,
        button: 8.0,
        pill: 999.0,
    });
    if let Some(v) = r_xs {
        radius.sm = v;
    }
    if let Some(v) = r_s {
        radius.control = v;
        radius.button = v;
    }
    if let Some(v) = r_m {
        radius.panel = v;
        radius.surface = v;
    }
    if let Some(v) = r_l {
        radius.window = v;
    }
    shape.radius = Some(radius);
}

/// Applies all available COSMIC desktop system overrides (both dark & light palettes,
/// accent, status colors, and corner radii) onto a `craft.cosmic` [`ThemeDef`].
pub(crate) fn apply_live_overrides(mut theme: ThemeDef) -> ThemeDef {
    apply_mode_from_cosmic(&mut theme, Mode::Dark);
    apply_mode_from_cosmic(&mut theme, Mode::Light);
    apply_radii_from_cosmic(&mut theme);
    theme
}

fn hash_mtime(hasher: &mut DefaultHasher, path: &Path) {
    if let Ok(meta) = std::fs::metadata(path)
        && let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
    {
        dur.as_secs().hash(hasher);
        dur.subsec_nanos().hash(hasher);
        meta.len().hash(hasher);
    }
}

fn compute_disk_fingerprint() -> u64 {
    let mut hasher = DefaultHasher::new();
    const WATCHED: &[&str] = &[
        "com.system76.CosmicTheme.Mode/v1/is_dark",
        "com.system76.CosmicTheme.Dark/v1/background",
        "com.system76.CosmicTheme.Dark/v1/primary",
        "com.system76.CosmicTheme.Dark/v1/secondary",
        "com.system76.CosmicTheme.Dark/v1/accent",
        "com.system76.CosmicTheme.Dark/v1/corner_radii",
        "com.system76.CosmicTheme.Light/v1/background",
        "com.system76.CosmicTheme.Light/v1/primary",
        "com.system76.CosmicTheme.Light/v1/secondary",
        "com.system76.CosmicTheme.Light/v1/accent",
        "com.system76.CosmicTheme.Light/v1/corner_radii",
        "com.system76.CosmicTk/v1/interface_density",
    ];
    for dir in cosmic_config_dirs() {
        for rel in WATCHED {
            hash_mtime(&mut hasher, &dir.join(rel));
        }
    }
    hasher.finish()
}

struct LiveCache {
    last_checked: Instant,
    fingerprint: u64,
    theme: Option<Arc<ThemeDef>>,
}

static LIVE_CACHE: Mutex<Option<LiveCache>> = Mutex::new(None);
static LIVE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns a monotonically-changing fingerprint of the COSMIC theme files on disk,
/// throttled to poll the filesystem at most once every 500 ms.
pub fn cosmic_config_generation() -> u64 {
    let now = Instant::now();
    let Ok(mut guard) = LIVE_CACHE.lock() else {
        return LIVE_GENERATION.load(Ordering::Relaxed);
    };
    if let Some(cache) = guard.as_ref()
        && now.duration_since(cache.last_checked) < POLL_INTERVAL
    {
        return LIVE_GENERATION.load(Ordering::Relaxed);
    }
    let fp = compute_disk_fingerprint();
    let changed = guard.as_ref().is_none_or(|c| c.fingerprint != fp);
    if changed {
        let next = LIVE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        *guard = Some(LiveCache { last_checked: now, fingerprint: fp, theme: None });
        next
    } else {
        if let Some(cache) = guard.as_mut() {
            cache.last_checked = now;
        }
        LIVE_GENERATION.load(Ordering::Relaxed)
    }
}

/// Returns the live `craft.cosmic` [`ThemeDef`], rebuilt automatically whenever COSMIC
/// settings files on disk change.
pub fn live_cosmic_theme() -> Arc<ThemeDef> {
    let _ = cosmic_config_generation();
    if let Ok(mut guard) = LIVE_CACHE.lock()
        && let Some(cache) = guard.as_mut()
    {
        if let Some(theme) = &cache.theme {
            return Arc::clone(theme);
        }
        let base = super::builtins::builtins()
            .iter()
            .find(|t| t.id.as_str() == "craft.cosmic")
            .cloned()
            .unwrap_or_else(|| super::builtins::suite_default().clone());
        let built = Arc::new(apply_live_overrides(base));
        cache.theme = Some(Arc::clone(&built));
        return built;
    }
    Arc::new(super::builtins::suite_default().clone())
}

/// Resolves live COSMIC tokens for `dark` (or the active COSMIC desktop mode if `None`)
/// using the canonical suite `AppSizes::default()` and COSMIC's live interface density.
///
/// Legacy app adapters (`PhotoCraft`, `WordCraft`) can read these tokens so raw-egui
/// or legacy-painted surfaces match `craft-ui-contract` exactly.
pub fn live_cosmic_tokens(dark: Option<bool>) -> super::tokens::Tokens {
    let mode = match dark.or_else(read_cosmic_is_dark) {
        Some(true) | None => Mode::Dark,
        Some(false) => Mode::Light,
    };
    let density = read_cosmic_density().unwrap_or_default();
    let appearance = crate::Appearance {
        mode,
        contrast: crate::Contrast::Standard,
        size: density,
        text_size: crate::TextSize::default(),
        reduced_motion: false,
    };
    let theme = live_cosmic_theme();
    super::resolve::resolve(&theme, appearance, None).tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cosmic_ron_srgb() {
        let sample = "Some((\n    red: 0.3882353,\n    green: 0.8156863,\n    blue: 0.8745098,\n))";
        let color = parse_ron_rgba(sample);
        assert_eq!(color, Some(Rgba::rgb(99, 208, 223)));
    }

    #[test]
    fn parses_cosmic_container_and_component() {
        let primary = r#"(
            base: (red: 0.16, green: 0.16, blue: 0.18, alpha: 1.0),
            component: (
                base: (red: 0.2, green: 0.2, blue: 0.22, alpha: 1.0),
                hover: (red: 1.0, green: 1.0, blue: 1.0, alpha: 0.1),
                pressed: (red: 1.0, green: 1.0, blue: 1.0, alpha: 0.2),
                border: (red: 0.3, green: 0.3, blue: 0.35, alpha: 1.0),
            ),
            divider: (red: 0.25, green: 0.25, blue: 0.27, alpha: 1.0),
            on: (red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0),
        )"#;
        assert_eq!(extract_named_rgba(primary, "base"), Some(Rgba::rgb(41, 41, 46)));
        let comp = extract_field_block(primary, "component").unwrap();
        assert_eq!(extract_named_rgba(comp, "border"), Some(Rgba::rgb(77, 77, 89)));
        assert_eq!(extract_named_rgba(primary, "divider"), Some(Rgba::rgb(64, 64, 69)));
    }

    #[test]
    fn parses_cosmic_corner_radii() {
        let ron = "(radius_0: (0.0, 0.0, 0.0, 0.0), radius_xs: (4.0, 4.0, 4.0, 4.0), radius_s: (8.0, 8.0, 8.0, 8.0), radius_m: (12.0, 12.0, 12.0, 12.0), radius_l: (16.0, 16.0, 16.0, 16.0))";
        assert_eq!(extract_radius_field(ron, "radius_xs"), Some(4.0));
        assert_eq!(extract_radius_field(ron, "radius_s"), Some(8.0));
        assert_eq!(extract_radius_field(ron, "radius_m"), Some(12.0));
        assert_eq!(extract_radius_field(ron, "radius_l"), Some(16.0));
    }
}
