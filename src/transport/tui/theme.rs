use ratatui::style::{Color, Modifier, Style};

/// Semantic palette for the chat TUI.
///
/// The terminal owns the canvas. MiuMiu adds a small neutral hierarchy and
/// reserves color for identity, live work, and outcomes. Keeping these roles
/// here prevents the transcript, composer, and overlays from inventing their
/// own meanings for the same colors.
#[derive(Debug, Clone, Copy)]
pub(super) struct Theme {
    pub(super) canvas_bg: Color,
    pub(super) text: Color,
    pub(super) text_soft: Color,
    pub(super) text_muted: Color,
    pub(super) user: Color,
    pub(super) assistant: Color,
    pub(super) live: Color,
    pub(super) success: Color,
    pub(super) warning: Color,
    pub(super) error: Color,
    pub(super) info: Color,
    pub(super) accent: Color,
    pub(super) accent_text: Color,
    pub(super) surface: Color,
    pub(super) surface_active: Color,
    pub(super) border: Color,
    pub(super) border_active: Color,
    pub(super) code: Color,
    pub(super) path: Color,
}

pub(super) const THEME: Theme = Theme {
    canvas_bg: Color::Rgb(15, 15, 16),
    text: Color::Gray,
    text_soft: Color::White,
    text_muted: Color::DarkGray,
    // Warm coral is MiuMiu's signature, intentionally distinct from Grok's
    // monochrome user accent and TokyoNight violet assistant accent.
    user: Color::Rgb(238, 143, 124),
    assistant: Color::Gray,
    live: Color::Rgb(104, 190, 166),
    success: Color::Rgb(130, 186, 122),
    warning: Color::Rgb(222, 178, 99),
    error: Color::Rgb(226, 113, 126),
    info: Color::Rgb(118, 166, 210),
    accent: Color::Rgb(238, 143, 124),
    accent_text: Color::Black,
    surface: Color::Rgb(24, 24, 25),
    surface_active: Color::Rgb(38, 35, 35),
    border: Color::Rgb(65, 65, 68),
    border_active: Color::Rgb(238, 143, 124),
    code: Color::Rgb(112, 185, 178),
    path: Color::Rgb(222, 160, 102),
};

impl Theme {
    pub(super) fn canvas(self) -> Style {
        Style::default().fg(self.text).bg(self.canvas_bg)
    }

    pub(super) fn muted(self) -> Style {
        Style::default().fg(self.text_muted)
    }

    pub(super) fn label(self) -> Style {
        Style::default()
            .fg(self.text_soft)
            .add_modifier(Modifier::BOLD)
    }

    pub(super) fn selected(self) -> Style {
        Style::default()
            .fg(self.accent_text)
            .bg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub(super) fn composer(self, focused: bool) -> Style {
        Style::default().fg(if focused {
            self.border_active
        } else {
            self.border
        })
    }

    pub(super) fn status(self, status: crate::runtime::conversation::ConversationStatus) -> Color {
        use crate::runtime::conversation::ConversationStatus;
        match status {
            ConversationStatus::Running => self.live,
            ConversationStatus::Completed => self.success,
            ConversationStatus::Failed => self.error,
            ConversationStatus::Cancelled | ConversationStatus::Interrupted => self.warning,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::conversation::ConversationStatus;

    #[test]
    fn semantic_outcomes_have_distinct_colors() {
        assert_ne!(THEME.status(ConversationStatus::Running), THEME.success);
        assert_ne!(THEME.success, THEME.warning);
        assert_ne!(THEME.warning, THEME.error);
    }
}
