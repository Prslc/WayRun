pub const FALLBACK_GLYPH: &str = "app";

/// The glyphs compiled in from `assets/icons/`, keyed by the bare name a
/// `builtin:` spec carries; the NOTICE sits beside them.
pub(super) const GLYPHS: &[(&str, &[u8])] = &[
    (FALLBACK_GLYPH, include_bytes!("../../assets/icons/app.svg")),
    (
        "calculator",
        include_bytes!("../../assets/icons/calculator.svg"),
    ),
    ("copy", include_bytes!("../../assets/icons/copy.svg")),
    ("file", include_bytes!("../../assets/icons/file.svg")),
    ("folder", include_bytes!("../../assets/icons/folder.svg")),
    ("lock", include_bytes!("../../assets/icons/lock.svg")),
    ("logout", include_bytes!("../../assets/icons/logout.svg")),
    ("open", include_bytes!("../../assets/icons/open.svg")),
    ("power", include_bytes!("../../assets/icons/power.svg")),
    ("reboot", include_bytes!("../../assets/icons/reboot.svg")),
    ("reveal", include_bytes!("../../assets/icons/reveal.svg")),
    ("suspend", include_bytes!("../../assets/icons/suspend.svg")),
    (
        "terminal",
        include_bytes!("../../assets/icons/terminal.svg"),
    ),
];

/// The bytes for `name`, falling back to the app glyph so every row draws one.
pub(super) fn glyph(name: &str) -> &'static [u8] {
    let bytes = |name: &str| GLYPHS.iter().find(|(n, _)| *n == name).map(|(_, b)| *b);
    bytes(name)
        .or_else(|| bytes(FALLBACK_GLYPH))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::str::from_utf8;

    use super::*;

    #[test]
    fn every_glyph_is_a_colourful_svg() {
        for (name, bytes) in GLYPHS {
            let text = from_utf8(bytes).unwrap();
            assert!(
                text.contains("<svg") && !text.contains("currentColor"),
                "{name} is not a colourful svg"
            );
        }
    }

    #[test]
    fn an_unknown_name_falls_back_to_the_app_glyph() {
        assert_eq!(glyph("definitely-not-a-glyph"), glyph("app"));
    }

    #[test]
    fn the_notice_names_every_glyph() {
        let notice = include_str!("../../assets/icons/NOTICE");
        for (name, _) in GLYPHS {
            assert!(
                notice
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some(*name)),
                "NOTICE does not name the {name} glyph"
            );
        }
    }
}
