use ratatui::style::Color;

/// UI2 palette: Catppuccin Mocha. Field names are kept close to their UI1
/// predecessors where the underlying token concept is unchanged (e.g.
/// `bg_base`, `accent`, `state_*`); fields whose meaning shifted with the
/// flat/borderless redesign are renamed to match (`bg_mantle`, `bg_surface0`,
/// `separator`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Theme {
    /// Base (#1e1e2e): terminal/pane default background.
    pub bg_base: Color,
    /// Mantle (#181825): sidebar, tab strip, bottom bar, which-key panel,
    /// diff header/footer/file-list background.
    pub bg_mantle: Color,
    /// Surface0 (#313244): selected/highlighted row band.
    pub bg_surface0: Color,
    /// Surface1 (#45475a): pane-to-pane separator column.
    pub separator: Color,
    /// Text (#cdd6f4): primary foreground.
    pub text_primary: Color,
    /// Overlay1 (#7f849c): subtext/muted foreground.
    pub text_muted: Color,
    /// Overlay0 (#6c7086): weaker muted foreground (e.g. idle state).
    pub text_muted_weak: Color,
    /// Blue (#89b4fa): accent — focus bar, active tab pill, which-key keys.
    pub accent: Color,
    /// Mauve (#cba6f7): secondary accent — cwd/branch-like info.
    pub accent2: Color,
    pub state_working: Color,
    pub state_blocked: Color,
    pub state_done: Color,
    /// Sapphire (#74c7ec): informational accents (diff hunk headers, etc).
    pub info: Color,
    pub bg_add_tint: Color,
    pub bg_del_tint: Color,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Token {
    rgb: (u8, u8, u8),
    indexed: u8,
}

const BG_BASE: Token = Token {
    rgb: (0x1e, 0x1e, 0x2e),
    indexed: 235,
};
const BG_MANTLE: Token = Token {
    rgb: (0x18, 0x18, 0x25),
    indexed: 234,
};
const BG_SURFACE0: Token = Token {
    rgb: (0x31, 0x32, 0x44),
    indexed: 237,
};
const SEPARATOR: Token = Token {
    rgb: (0x45, 0x47, 0x5a),
    indexed: 239,
};
const TEXT_PRIMARY: Token = Token {
    rgb: (0xcd, 0xd6, 0xf4),
    indexed: 189,
};
const TEXT_MUTED: Token = Token {
    rgb: (0x7f, 0x84, 0x9c),
    indexed: 103,
};
const TEXT_MUTED_WEAK: Token = Token {
    rgb: (0x6c, 0x70, 0x86),
    indexed: 243,
};
const ACCENT: Token = Token {
    rgb: (0x89, 0xb4, 0xfa),
    indexed: 111,
};
const ACCENT2: Token = Token {
    rgb: (0xcb, 0xa6, 0xf7),
    indexed: 183,
};
const STATE_WORKING: Token = Token {
    rgb: (0xf9, 0xe2, 0xaf),
    indexed: 223,
};
const STATE_BLOCKED: Token = Token {
    rgb: (0xf3, 0x8b, 0xa8),
    indexed: 211,
};
const STATE_DONE: Token = Token {
    rgb: (0xa6, 0xe3, 0xa1),
    indexed: 151,
};
const INFO: Token = Token {
    rgb: (0x74, 0xc7, 0xec),
    indexed: 117,
};
const BG_ADD_TINT: Token = Token {
    rgb: (0x28, 0x39, 0x2f),
    indexed: 236,
};
const BG_DEL_TINT: Token = Token {
    rgb: (0x3b, 0x28, 0x37),
    indexed: 236,
};

#[cfg(test)]
const TOKENS: [Token; 15] = [
    BG_BASE,
    BG_MANTLE,
    BG_SURFACE0,
    SEPARATOR,
    TEXT_PRIMARY,
    TEXT_MUTED,
    TEXT_MUTED_WEAK,
    ACCENT,
    ACCENT2,
    STATE_WORKING,
    STATE_BLOCKED,
    STATE_DONE,
    INFO,
    BG_ADD_TINT,
    BG_DEL_TINT,
];

impl Theme {
    pub fn detect() -> Self {
        let truecolor = std::env::var("COLORTERM")
            .map(|value| matches!(value.as_str(), "truecolor" | "24bit"))
            .unwrap_or(false);
        Self::from_truecolor(truecolor)
    }

    pub fn from_truecolor(truecolor: bool) -> Self {
        Self {
            bg_base: color(BG_BASE, truecolor),
            bg_mantle: color(BG_MANTLE, truecolor),
            bg_surface0: color(BG_SURFACE0, truecolor),
            separator: color(SEPARATOR, truecolor),
            text_primary: color(TEXT_PRIMARY, truecolor),
            text_muted: color(TEXT_MUTED, truecolor),
            text_muted_weak: color(TEXT_MUTED_WEAK, truecolor),
            accent: color(ACCENT, truecolor),
            accent2: color(ACCENT2, truecolor),
            state_working: color(STATE_WORKING, truecolor),
            state_blocked: color(STATE_BLOCKED, truecolor),
            state_done: color(STATE_DONE, truecolor),
            info: color(INFO, truecolor),
            bg_add_tint: color(BG_ADD_TINT, truecolor),
            bg_del_tint: color(BG_DEL_TINT, truecolor),
        }
    }

    #[cfg(test)]
    pub fn token_count() -> usize {
        TOKENS.len()
    }
}

fn color(token: Token, truecolor: bool) -> Color {
    if truecolor {
        let (r, g, b) = token.rgb;
        Color::Rgb(r, g, b)
    } else {
        Color::Indexed(token.indexed)
    }
}

/// General-Unicode glyphs used by the flat/borderless UI2 look. No Nerd Font
/// glyphs: everything here renders with a plain monospace + Unicode font.
pub mod glyph {
    /// Focus indicator (pane left edge) and the diff viewer's current-hunk
    /// rail — both use the same "left one-eighth block" glyph in `accent`.
    pub const RAIL: &str = "▎";
    pub const DOT: &str = "●";
    pub const CHECK: &str = "✓";
    pub const BLOCKED: &str = "⛔";
    pub const IDLE: &str = "○";
    /// Pane-to-pane separator column.
    pub const VERTICAL: &str = "│";
    /// Sidebar tab item bullet.
    pub const BULLET: &str = "·";
    /// Sidebar fold/collapse hint (bottom-right corner).
    pub const COLLAPSE: &str = "«";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_theme_covers_all_tokens() {
        let theme = Theme::from_truecolor(false);
        let colors = [
            theme.bg_base,
            theme.bg_mantle,
            theme.bg_surface0,
            theme.separator,
            theme.text_primary,
            theme.text_muted,
            theme.text_muted_weak,
            theme.accent,
            theme.accent2,
            theme.state_working,
            theme.state_blocked,
            theme.state_done,
            theme.info,
            theme.bg_add_tint,
            theme.bg_del_tint,
        ];
        assert_eq!(colors.len(), Theme::token_count());
        assert!(
            colors
                .iter()
                .all(|color| matches!(color, Color::Indexed(_)))
        );
    }

    #[test]
    fn truecolor_theme_covers_all_tokens() {
        let theme = Theme::from_truecolor(true);
        let colors = [
            theme.bg_base,
            theme.bg_mantle,
            theme.bg_surface0,
            theme.separator,
            theme.text_primary,
            theme.text_muted,
            theme.text_muted_weak,
            theme.accent,
            theme.accent2,
            theme.state_working,
            theme.state_blocked,
            theme.state_done,
            theme.info,
            theme.bg_add_tint,
            theme.bg_del_tint,
        ];
        assert_eq!(colors.len(), Theme::token_count());
        assert!(
            colors
                .iter()
                .all(|color| matches!(color, Color::Rgb(_, _, _)))
        );
    }
}
