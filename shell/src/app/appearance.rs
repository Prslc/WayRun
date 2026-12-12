use std::time::Instant;

use wayrun_core::wire::ThemeConfig;
use wayrun_ui::config::{AppearanceConfig, ColorOverrides, Mode};
use wayrun_ui::theme::{Theme, parse_hex};

use super::State;

impl State {
    /// The `theme.toml` config changed. Recompute the theme and the derived
    /// geometry; the caller repaints the whole frame.
    pub fn apply_appearance(&mut self, config: AppearanceConfig, now: Instant) {
        self.presentation.apply_appearance(config);
        self.presentation.snap_to(self.content_height(), now);
    }

    /// The core's system theme changed, with the mode whose palette it holds.
    pub fn set_system_theme(&mut self, config: &ThemeConfig) {
        let (theme, mode) = system_theme(config);
        self.presentation.set_system_theme(theme, mode);
    }
}

fn system_theme(config: &ThemeConfig) -> (Theme, Mode) {
    let mode = match config.mode.as_deref() {
        Some("light") => Mode::Light,
        _ => Mode::Dark,
    };
    let colors = ColorOverrides {
        primary: config.primary.as_deref().and_then(parse_hex),
        fg: config.fg.as_deref().and_then(parse_hex),
        container: config.container.as_deref().and_then(parse_hex),
        dim: None,
    };
    (Theme::overlay(Theme::default(), &colors), mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_colors_fall_back_independently() {
        let config = ThemeConfig {
            mode: None,
            primary: Some("#123456".into()),
            on_primary: None,
            bg: None,
            fg: Some("nonsense".into()),
            container: None,
        };
        let (theme, _) = system_theme(&config);
        assert_eq!(theme.primary, [0x12, 0x34, 0x56]);
        assert_eq!(theme.fg, Theme::default().fg);
        assert_eq!(theme.container, Theme::default().container);
    }

    #[test]
    fn the_core_mode_names_map_to_a_table() {
        for (mode, expected) in [
            (Some("light"), Mode::Light),
            (Some("dark"), Mode::Dark),
            (None, Mode::Dark),
            (Some("sepia"), Mode::Dark),
        ] {
            let config = serde_json::from_value(serde_json::json!({ "mode": mode })).unwrap();
            assert_eq!(system_theme(&config).1, expected);
        }
    }
}
