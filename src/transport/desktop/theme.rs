//! Graphite workshop palette, lifted from Waku's token layer.
//! Color is reserved for meaning. Coral is the wordmark and live pulses, not chrome.

// gpui-kit facade aliases (mechanical shim — call sites keep gpui:: / gpui_component:: paths).
use gpui_kit as gpui;
use gpui_kit::component as gpui_component;

use gpui::{hsla, px, rgb, App, Hsla};
use gpui_component::{Theme, ThemeMode};

/// Reading column width, matching Waku's transcript/composer measure.
pub const CONTENT_MAX_WIDTH: f32 = 720.0;

/// Left rail: workspace + session navigation + search.
pub const SIDEBAR_WIDTH: f32 = 248.0;

/// Right rail: collapsible runtime details (tasks/tools/context/memory/route).
pub const PANEL_WIDTH: f32 = 300.0;

pub fn apply(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    {
        let theme = Theme::global_mut(cx);
        theme.font_size = px(14.);
        theme.radius = px(8.);
        theme.radius_lg = px(13.);
        theme.background = canvas();
        theme.foreground = text();
        theme.muted = raised();
        theme.muted_foreground = text_secondary();
        theme.border = border();
        theme.primary = inverse();
        theme.primary_foreground = on_inverse();
        theme.accent = accent();
        theme.accent_foreground = on_inverse();
        theme.secondary = raised();
        theme.secondary_foreground = text();
        theme.danger = error();
        theme.warning = warning();
        theme.success = success();
        theme.info = info();
        theme.sidebar = sidebar();
        theme.sidebar_foreground = text();
        theme.sidebar_border = sidebar_border();
        theme.sidebar_accent = overlay();
        theme.sidebar_accent_foreground = text();
        theme.popover = raised();
        theme.popover_foreground = text();
        theme.input = composer();
        theme.title_bar = canvas();
        theme.ring = accent();
        theme.selection = overlay_strong();
        Theme::sync_base(cx);
    }
}

pub fn canvas() -> Hsla {
    rgb(0x1A1A1A).into()
}

pub fn sidebar() -> Hsla {
    rgb(0x181818).into()
}

pub fn surface() -> Hsla {
    rgb(0x1A1A1A).into()
}

pub fn raised() -> Hsla {
    rgb(0x232323).into()
}

pub fn composer() -> Hsla {
    rgb(0x212121).into()
}

pub fn overlay() -> Hsla {
    hsla(220.0 / 360.0, 0.10, 0.90, 0.05)
}

pub fn overlay_strong() -> Hsla {
    hsla(220.0 / 360.0, 0.10, 0.90, 0.09)
}

pub fn text() -> Hsla {
    rgb(0xE2E2E2).into()
}

pub fn text_soft() -> Hsla {
    rgb(0xE2E2E2).into()
}

pub fn text_secondary() -> Hsla {
    rgb(0xA3A3A3).into()
}

pub fn text_muted() -> Hsla {
    rgb(0x7D7D7D).into()
}

pub fn text_ghost() -> Hsla {
    rgb(0x575757).into()
}

pub fn accent() -> Hsla {
    rgb(0xE2795B).into()
}

pub fn inverse() -> Hsla {
    rgb(0xE7E9EC).into()
}

pub fn on_inverse() -> Hsla {
    rgb(0x17181C).into()
}

pub fn live() -> Hsla {
    rgb(0x68BEA6).into()
}

pub fn success() -> Hsla {
    rgb(0x62C987).into()
}

pub fn warning() -> Hsla {
    rgb(0xE0B36A).into()
}

pub fn error() -> Hsla {
    rgb(0xE2726A).into()
}

pub fn info() -> Hsla {
    rgb(0x76A6D2).into()
}

pub fn border() -> Hsla {
    hsla(220.0 / 360.0, 0.10, 0.90, 0.07)
}

pub fn sidebar_border() -> Hsla {
    hsla(0.0, 0.0, 0.16, 1.0)
}

pub fn code() -> Hsla {
    rgb(0xE0A882).into()
}

#[allow(dead_code)]
pub fn path() -> Hsla {
    rgb(0xE0A882).into()
}

#[cfg(test)]
pub fn status_color(status: crate::runtime::conversation::ConversationStatus) -> Hsla {
    use crate::runtime::conversation::ConversationStatus;
    match status {
        ConversationStatus::Running => live(),
        ConversationStatus::Completed => success(),
        ConversationStatus::Failed => error(),
        ConversationStatus::Cancelled | ConversationStatus::Interrupted => warning(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::conversation::ConversationStatus;

    #[test]
    fn semantic_outcomes_stay_distinct() {
        assert_ne!(
            status_color(ConversationStatus::Running),
            status_color(ConversationStatus::Completed)
        );
        assert_ne!(
            status_color(ConversationStatus::Completed),
            status_color(ConversationStatus::Failed)
        );
        assert_ne!(
            status_color(ConversationStatus::Failed),
            status_color(ConversationStatus::Cancelled)
        );
    }
}
