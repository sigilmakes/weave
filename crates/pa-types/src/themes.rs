//! Bundled theme definitions (pure data, the product theme files verbatim), shared by the TUI's
//! theme loader (pa-tui) and the session HTML exporter (pa-core); a theme's `export` section
//! carries the export page's background overrides. Only the built-ins are data here; custom theme
//! discovery and behavior belong to the consuming crates.

/// The bundled theme names, in builtin resolution order.
pub const BUILTIN_THEME_NAMES: [&str; 3] = ["weave", "dark", "light"];

/// The default bundled theme.
pub const DEFAULT_THEME_NAME: &str = "weave";

/// The default theme's pre-rename name, still accepted when read from settings.
pub const LEGACY_DEFAULT_THEME_NAME: &str = "prime";

/// The `weave` theme file (Weave's default, dark-first).
pub const WEAVE_THEME_JSON: &str = include_str!("../themes/weave.json");
pub const DARK_THEME_JSON: &str = include_str!("../themes/dark.json");
pub const LIGHT_THEME_JSON: &str = include_str!("../themes/light.json");

/// The bundled theme file for `name`, when `name` is a built-in theme. The
/// legacy default name resolves to the same file, so stored settings keep
/// working.
#[must_use]
pub fn builtin_theme_json(name: &str) -> Option<&'static str> {
    match name {
        "weave" | "prime" => Some(WEAVE_THEME_JSON),
        "dark" => Some(DARK_THEME_JSON),
        "light" => Some(LIGHT_THEME_JSON),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled files parse as JSON objects with a name and colors, each
    /// advertising the theme name it is looked up by.
    #[test]
    fn builtin_theme_files_parse_and_match_their_names() {
        for name in BUILTIN_THEME_NAMES {
            let raw = builtin_theme_json(name).unwrap();
            let value: serde_json::Value = serde_json::from_str(raw).expect("valid JSON");
            assert_eq!(value["name"], *name);
            assert!(value["colors"].is_object(), "{name} has colors");
        }
    }

    /// A settings file written before the rename names the default theme `prime`;
    /// that name keeps resolving to the default palette file.
    #[test]
    fn the_legacy_default_theme_name_resolves_to_the_default_palette() {
        assert_eq!(
            builtin_theme_json(LEGACY_DEFAULT_THEME_NAME),
            builtin_theme_json(DEFAULT_THEME_NAME)
        );
    }
}
