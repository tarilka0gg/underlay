/// How a picture is drawn. Styles with an image layer need kitty graphics; see
/// [`Style::fallback`] for terminals without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Style {
    /// Coloured letters by brightness (` .:-=+*#%@`).
    Ascii,
    /// `| / - \ +` on outlines, the brightness ramp elsewhere.
    Edge,
    /// Braille, 2x4 dots per cell, ordered dither, one colour per cell.
    Braille,
    /// Each cell split into two colours (background and foreground) with a Braille mask.
    Hybrid,
    /// Half blocks `▀`: two full-colour pixels per cell.
    Half,
    /// Outline letters on edges, Braille everywhere else.
    Mix,
    /// Letters on top, Braille dots under them.
    OverBraille,
    /// Letters on top, half-size ASCII under them.
    OverMini,
    /// Outline letters only on edges, Braille dots under them.
    EdgeBraille,
    /// Outline letters only on edges, half-size ASCII under them.
    EdgeMini,
    /// Braille dots on top, big dim letters under them.
    BrailleLetters,
    /// Half-size ASCII alone.
    Mini,
    /// The picture itself as an image, no text.
    Image,
}

impl Style {
    pub const ALL: [Style; 13] = [
        Style::OverMini,
        Style::Mini,
        Style::OverBraille,
        Style::EdgeMini,
        Style::EdgeBraille,
        Style::BrailleLetters,
        Style::Image,
        Style::Ascii,
        Style::Edge,
        Style::Braille,
        Style::Mix,
        Style::Hybrid,
        Style::Half,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Style::Ascii => "ascii",
            Style::Edge => "edge",
            Style::Braille => "braille",
            Style::Hybrid => "hybrid",
            Style::Half => "half",
            Style::Mix => "mix",
            Style::OverBraille => "over-braille",
            Style::OverMini => "over-mini",
            Style::EdgeBraille => "edge-braille",
            Style::EdgeMini => "edge-mini",
            Style::BrailleLetters => "braille-letters",
            Style::Mini => "mini",
            Style::Image => "image",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Style::Ascii => "letters by brightness",
            Style::Edge => "outline letters on edges, ramp elsewhere",
            Style::Braille => "Braille dots, one colour per cell",
            Style::Hybrid => "two colours per cell with a Braille mask",
            Style::Half => "half blocks, two pixels per cell",
            Style::Mix => "outline letters on edges, Braille elsewhere",
            Style::OverBraille => "letters over Braille dots",
            Style::OverMini => "letters over half-size letters",
            Style::EdgeBraille => "outline letters over Braille dots",
            Style::EdgeMini => "outline letters over half-size letters",
            Style::BrailleLetters => "Braille over big dim letters",
            Style::Mini => "half-size letters alone",
            Style::Image => "the picture as an image",
        }
    }

    /// Parses a name from [`Style::name`]; the demo's older names are accepted too.
    pub fn from_name(name: &str) -> Option<Style> {
        let name = name.trim().to_ascii_lowercase();
        let alias = match name.as_str() {
            "over-small" | "ascii+mini" => "over-mini",
            "edge-small" | "edge+mini" => "edge-mini",
            "small" => "mini",
            "ascii+dots" => "over-braille",
            "hd" | "pixel" => "image",
            other => other,
        };
        Style::ALL.into_iter().find(|style| style.name() == alias)
    }

    /// Whether the style draws an image layer (needs kitty graphics).
    pub fn has_layer(self) -> bool {
        matches!(
            self,
            Style::OverBraille
                | Style::OverMini
                | Style::EdgeBraille
                | Style::EdgeMini
                | Style::BrailleLetters
                | Style::Mini
                | Style::Image
        )
    }

    /// The nearest text-only style, for terminals without kitty graphics.
    pub fn fallback(self) -> Style {
        match self {
            Style::OverBraille | Style::OverMini | Style::Mini => Style::Ascii,
            Style::EdgeBraille | Style::EdgeMini => Style::Edge,
            Style::BrailleLetters => Style::Braille,
            Style::Image => Style::Half,
            text => text,
        }
    }

    pub fn next(self) -> Style {
        let i = Style::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Style::ALL[(i + 1) % Style::ALL.len()]
    }

    pub fn previous(self) -> Style {
        let i = Style::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Style::ALL[(i + Style::ALL.len() - 1) % Style::ALL.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_old_names_still_parse() {
        for style in Style::ALL {
            assert_eq!(Style::from_name(style.name()), Some(style));
        }
        assert_eq!(Style::from_name("over-small"), Some(Style::OverMini));
        assert_eq!(Style::from_name("small"), Some(Style::Mini));
        assert_eq!(Style::from_name("nope"), None);
    }

    #[test]
    fn fallbacks_are_text_only_and_the_cycle_visits_every_style() {
        let mut style = Style::OverMini;
        for _ in 0..Style::ALL.len() {
            assert!(!style.fallback().has_layer(), "{style:?}");
            assert_eq!(style.next().previous(), style);
            style = style.next();
        }
        assert_eq!(style, Style::OverMini);
    }
}
