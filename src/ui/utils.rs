// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use std::sync::atomic::{AtomicBool, Ordering};

/// Background of the selected row in lists.
pub const SELECTION_BG: Color = Color::Rgb(41, 46, 66);
/// Muted foreground for de-emphasized text (merged patches, old quotes).
pub const DIM_FG: Color = Color::Rgb(86, 95, 137);
/// Background of the tab bar and status bar.
pub const BAR_BG: Color = Color::Rgb(26, 27, 38);

/// Symbols used across the UI. Every icon is one column wide.
pub struct Icons {
    pub unread: &'static str,
    pub encrypted: &'static str,
    pub flagged: &'static str,
    pub replied: &'static str,
    pub forwarded: &'static str,
    pub home: &'static str,
    pub email: &'static str,
    pub compose: &'static str,
    pub modified: &'static str,
    pub ok: &'static str,
    pub error: &'static str,
}

/// Plain Unicode symbols, available in any font.
const UNICODE_ICONS: Icons = Icons {
    unread: "●",
    encrypted: "⚷",
    flagged: "★",
    replied: "↩",
    forwarded: "→",
    home: "≡",
    email: "✉",
    compose: "✎",
    modified: "●",
    ok: "✔",
    error: "✘",
};

/// Nerd Font (Font Awesome) glyphs.
const NERD_ICONS: Icons = Icons {
    unread: "\u{f111}",    // fa-circle
    encrypted: "\u{f023}", // fa-lock
    flagged: "\u{f005}",   // fa-star
    replied: "\u{f112}",   // fa-reply
    forwarded: "\u{f064}", // fa-share
    home: "\u{f01c}",      // fa-inbox
    email: "\u{f0e0}",     // fa-envelope
    compose: "\u{f040}",   // fa-pencil
    modified: "\u{f111}",  // fa-circle
    ok: "\u{f00c}",        // fa-check
    error: "\u{f00d}",     // fa-times
};

/// Whether Nerd Font icons are enabled; set once at startup.
static NERD_FONTS: AtomicBool = AtomicBool::new(false);

/// Whether links are emitted as OSC 8 hyperlinks; set once at startup.
static HYPERLINKS: AtomicBool = AtomicBool::new(true);

/// Enable or disable OSC 8 hyperlinks.
pub fn set_hyperlinks(enabled: bool) {
    HYPERLINKS.store(enabled, Ordering::Relaxed);
}

/// Whether links are emitted as OSC 8 hyperlinks.
pub fn hyperlinks() -> bool {
    HYPERLINKS.load(Ordering::Relaxed)
}

/// Select the icon set returned by `icons()`.
pub fn set_nerd_fonts(enabled: bool) {
    NERD_FONTS.store(enabled, Ordering::Relaxed);
}

/// The icon set for the given choice.
pub fn icons_for(nerd_fonts: bool) -> &'static Icons {
    if nerd_fonts {
        &NERD_ICONS
    } else {
        &UNICODE_ICONS
    }
}

/// The icon set selected at startup.
pub fn icons() -> &'static Icons {
    icons_for(NERD_FONTS.load(Ordering::Relaxed))
}

/// Draw a vertical scrollbar on the right edge of `area` for a view showing
/// `height` of `total` rows starting at `offset`. Nothing is drawn when all
/// rows fit.
pub fn render_scrollbar(
    frame: &mut ratatui::Frame,
    area: Rect,
    total: usize,
    height: usize,
    offset: usize,
) {
    if total <= height {
        return;
    }
    let mut state = ScrollbarState::new(total - height + 1)
        .viewport_content_length(height)
        .position(offset);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("│"))
        .track_style(Style::default().fg(Color::DarkGray))
        .thumb_symbol("┃")
        .thumb_style(Style::default().fg(Color::Gray));
    frame.render_stateful_widget(scrollbar, area, &mut state);
}

/// Fit a string into exactly `width` chars: pad with spaces if shorter, or
/// truncate with `…` if longer.
pub fn fit_string(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let char_count = s.chars().count();
    if char_count <= width {
        let mut out = s.to_string();
        out.extend(std::iter::repeat_n(' ', width - char_count));
        out
    } else {
        let mut out: String = s.chars().take(width - 1).collect();
        out.push('…');
        out
    }
}

/// Truncate a string to a certain length, adding '...' char if it overbounds.
pub fn truncate_string(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut chars = s.chars();
    let mut out = String::with_capacity(max + 1);
    for _ in 0..max {
        match chars.next() {
            Some(c) => out.push(c),
            None => return out,
        }
    }
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(i: &Icons) -> [&'static str; 11] {
        [
            i.unread,
            i.encrypted,
            i.flagged,
            i.replied,
            i.forwarded,
            i.home,
            i.email,
            i.compose,
            i.modified,
            i.ok,
            i.error,
        ]
    }

    #[test]
    fn icons_are_single_column() {
        use ratatui::text::Span;
        for nerd in [false, true] {
            for icon in all(icons_for(nerd)) {
                assert_eq!(Span::raw(icon).width(), 1, "{icon:?} (nerd: {nerd})");
            }
        }
    }

    #[test]
    fn icons_default_to_unicode() {
        assert_eq!(icons_for(false).flagged, "★");
        assert_eq!(icons_for(true).flagged, "\u{f005}");
    }

    #[test]
    fn truncate_string_zero_width_is_empty() {
        assert_eq!(truncate_string("hello", 0), "");
    }

    #[test]
    fn truncate_string_adds_ellipsis() {
        assert_eq!(truncate_string("hello", 3), "he…");
        assert_eq!(truncate_string("hi", 3), "hi");
    }
}
