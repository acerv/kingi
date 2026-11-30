// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use super::app::{App, MoveMode, Pane, SearchMode, SendMode, Tab, filter_labels};
use crate::core::config;
use crate::core::maildir::{Maildir, SortOrder};
use crate::ui::utils;
use crate::ui::{editor, email, threads};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, HighlightSpacing, LineGauge, List, ListItem, ListState, Paragraph, Tabs,
};

pub fn draw_startup(frame: &mut ratatui::Frame, label: &str, current: usize, total: usize) {
    let area = frame.area();
    let w = 50u16.min(area.width);
    let x = area.width.saturating_sub(w) / 2;
    let y = area.height / 2;

    let ratio = if total == 0 {
        1.0
    } else {
        (current + 1) as f64 / total as f64
    };
    let pct = (ratio * 100.0) as u16;

    frame.render_widget(
        Paragraph::new(format!(" {label}")).style(Style::default().fg(Color::DarkGray)),
        ratatui::layout::Rect::new(x, y, w, 1),
    );
    frame.render_widget(
        LineGauge::default()
            .filled_style(Style::default().fg(Color::Cyan))
            .unfilled_style(Style::default().fg(Color::DarkGray))
            .ratio(ratio)
            .label(format!("{pct}%")),
        ratatui::layout::Rect::new(x, y + 1, w, 1),
    );
}

pub fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    let titles: Vec<Line> = std::iter::once(Line::from(format!(" {} Kingi ", utils::icons().home)))
        .chain(app.tabs.iter().map(tab_title))
        .collect();
    // Titles are drawn back to back (no divider or padding).
    app.hit.tab_bar = chunks[0];
    app.hit.content = chunks[1];
    app.hit.tabs.clear();
    let mut x = chunks[0].x;
    for t in &titles {
        let w = t.width() as u16;
        app.hit.tabs.push((x, x.saturating_add(w)));
        x = x.saturating_add(w);
    }
    let tab_bar = Tabs::new(titles)
        .select(app.current_tab)
        .style(Style::default().bg(utils::BAR_BG).fg(Color::Gray))
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        )
        .divider("")
        .padding("", "");
    frame.render_widget(tab_bar, chunks[0]);

    if app.current_tab == 0 {
        draw_main(frame, chunks[1], app);
    } else if let Some(tab) = app.tabs.get_mut(app.current_tab.saturating_sub(1)) {
        match tab {
            Tab::Email(ev, _) => email::draw(frame, chunks[1], ev),
            Tab::Compose(ed, _, _) => editor::draw(frame, chunks[1], ed),
        }
    }

    draw_statusbar(frame, chunks[2], app);
    draw_toast(frame, app);
    draw_move_popup(frame, app);
    draw_send_popup(frame, app);
    draw_error_popup(frame, app);

    if let Some(ref mut hv) = app.help {
        hv.draw(frame, area);
    }
}

/// Title of an email or compose tab: icon, truncated subject and, for
/// compose tabs with unsaved changes, a `●` marker.
fn tab_title(tab: &Tab) -> Line<'static> {
    let (icon, title, modified) = match tab {
        Tab::Email(ev, _) => (utils::icons().email, ev.subject(), false),
        Tab::Compose(ed, _, _) => {
            let t = ed.title();
            (
                utils::icons().compose,
                if t.is_empty() { "Compose" } else { t },
                ed.is_modified(),
            )
        }
    };
    let mut spans = vec![Span::raw(format!(
        " {icon} {} ",
        utils::truncate_string(title, 20)
    ))];
    if modified {
        spans.push(Span::styled(
            format!("{} ", utils::icons().modified),
            Style::default().fg(Color::Yellow),
        ));
    }
    Line::from(spans)
}

pub fn sidebar_row_for_mailbox(accounts: &[config::Account], target_mb: usize) -> Option<usize> {
    let mut mb_idx = 0;
    let mut row = 0;
    for acct in accounts {
        if acct.mailboxes.is_empty() {
            continue;
        }
        if row > 0 {
            row += 1;
        }
        row += 1;
        for _ in &acct.mailboxes {
            if mb_idx == target_mb {
                return Some(row);
            }
            mb_idx += 1;
            row += 1;
        }
    }
    None
}

/// Inverse of `sidebar_row_for_mailbox`: the mailbox index shown at `row`,
/// or `None` for account headers and blank separator rows.
pub fn mailbox_for_sidebar_row(accounts: &[config::Account], row: usize) -> Option<usize> {
    let mut mb_idx = 0;
    let mut current = 0;
    for acct in accounts.iter().filter(|a| !a.mailboxes.is_empty()) {
        if current > 0 {
            current += 1; // blank separator
        }
        current += 1; // account header
        for _ in &acct.mailboxes {
            if current == row {
                return Some(mb_idx);
            }
            mb_idx += 1;
            current += 1;
        }
    }
    None
}

/// Block with a top border and `title`, used to separate and label the
/// panes of the main view. The active pane is drawn in the accent color.
fn pane_block(title: Line<'static>, active: bool) -> Block<'static> {
    let (border, title_style) = if active {
        (
            Style::default().fg(Color::Cyan),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::Gray),
        )
    };
    Block::default()
        .borders(Borders::TOP)
        .border_style(border)
        .title(title.patch_style(title_style))
}

/// Title of the thread list: mailbox label and unread count.
fn thread_list_title(label: &str, unread: usize) -> Line<'static> {
    let mut spans = vec![Span::raw(format!(" {label} "))];
    if unread > 0 {
        spans.push(Span::styled(
            format!("· {unread} unread "),
            Style::default().fg(Color::Green),
        ));
    }
    Line::from(spans)
}

pub fn draw_main(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &mut App) {
    // Counting unread emails walks the whole mailbox: do it once per frame
    // for both the sidebar and the thread list title.
    let unread: Vec<usize> = app.maildirs.iter().map(Maildir::unread_count).collect();
    let items = sidebar_items(&app.config.accounts, &unread, &app.threads);
    app.sidebar_width = app.sidebar_width.max(sidebar_width(&items));
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(app.sidebar_width), Constraint::Min(0)])
        .split(area);
    let (list_area, preview_area) = if app.show_preview {
        let split =
            Layout::vertical([Constraint::Percentage(40), Constraint::Min(5)]).split(chunks[1]);
        (split[0], split[1])
    } else {
        (chunks[1], ratatui::layout::Rect::default())
    };

    // The sidebar's top border joins the thread list's with a `┬`.
    let sidebar_block = pane_block(Line::from(" Mailboxes "), false)
        .borders(Borders::TOP | Borders::RIGHT)
        .border_set(ratatui::symbols::border::Set {
            top_right: "┬",
            ..ratatui::symbols::border::PLAIN
        });
    let sidebar_inner = sidebar_block.inner(chunks[0]);
    frame.render_widget(sidebar_block, chunks[0]);
    app.hit.sidebar = sidebar_inner;
    app.sidebar_state.select(sidebar_row_for_mailbox(
        &app.config.accounts,
        app.current_mb,
    ));
    draw_sidebar(frame, sidebar_inner, &mut app.sidebar_state, items);

    let label = app
        .mailboxes
        .get(app.current_mb)
        .map_or("", |m| m.label.as_str());
    let mut list_block = pane_block(
        thread_list_title(label, unread.get(app.current_mb).copied().unwrap_or(0)),
        app.focus == Pane::List,
    );
    if let Some((pos, total)) = app.threads.get(app.current_mb).and_then(|tv| tv.position()) {
        list_block = list_block.title_top(
            Line::styled(
                format!(" {pos}/{total} "),
                Style::default().fg(Color::DarkGray),
            )
            .right_aligned(),
        );
    }
    let list_inner = list_block.inner(list_area);
    frame.render_widget(list_block, list_area);
    app.hit.threads = list_inner;
    if let Some(tv) = app.threads.get_mut(app.current_mb) {
        threads::draw(frame, list_inner, tv);
    }

    app.hit.preview = preview_area;
    if app.show_preview {
        draw_preview(frame, preview_area, app);
    }
}

/// Draw the preview of the selected email below the thread list.
fn draw_preview(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &mut App) {
    app.refresh_preview();
    let block = pane_block(Line::from(" Preview "), app.focus == Pane::Preview);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    match &mut app.preview {
        Some((_, Some(ev))) => email::draw(frame, inner, ev),
        Some((_, None)) => frame.render_widget(
            Paragraph::new(" Cannot load this email").style(Style::default().fg(Color::Red)),
            inner,
        ),
        None => {}
    }
}

/// Sidebar width bounds; within them it fits the widest entry.
const SIDEBAR_MIN_WIDTH: u16 = 16;
const SIDEBAR_MAX_WIDTH: u16 = 40;

/// Width fitting the widest sidebar entry plus the selection bar, the
/// right border and one column of padding.
fn sidebar_width(items: &[ListItem]) -> u16 {
    let widest = items.iter().map(ListItem::width).max().unwrap_or(0);
    (widest as u16)
        .saturating_add(3)
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
}

/// Build the sidebar entries: one header per account followed by its
/// mailboxes with unread counts and active filter markers.
pub fn sidebar_items(
    accounts: &[config::Account],
    unread: &[usize],
    threads: &[threads::ThreadsView],
) -> Vec<ListItem<'static>> {
    let mut items: Vec<ListItem> = Vec::new();
    let mut mb_idx = 0;

    for acct in accounts {
        if acct.mailboxes.is_empty() {
            continue;
        }
        if !items.is_empty() {
            items.push(ListItem::new(Line::from("")));
        }
        items.push(ListItem::new(Line::from(Span::styled(
            acct.name.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))));

        for m in &acct.mailboxes {
            let i = mb_idx;
            mb_idx += 1;
            let unread = unread.get(i).copied().unwrap_or(0);
            let tv = threads.get(i);
            let (text, style) = if unread > 0 {
                (
                    format!(" {} ({})", m.label, unread),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                (format!(" {}", m.label), Style::default())
            };
            let mut spans = vec![Span::styled(text, style)];
            if tv.is_some_and(|tv| tv.is_unread_only()) {
                spans.push(Span::styled(" [u]", Style::default().fg(Color::Yellow)));
            }
            if tv.is_some_and(|tv| tv.is_flagged_only()) {
                spans.push(Span::styled(" [f]", Style::default().fg(Color::Red)));
            }
            items.push(ListItem::new(Line::from(spans)));
        }
    }
    items
}

pub fn draw_sidebar(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    state: &mut ListState,
    items: Vec<ListItem<'static>>,
) {
    if let Some(sel) = state.selected()
        && sel.saturating_sub(1) < state.offset()
    {
        *state.offset_mut() = sel.saturating_sub(1);
    }

    let widget = List::new(items)
        .highlight_style(
            Style::default()
                .bg(utils::SELECTION_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(Span::styled("▌", Style::default().fg(Color::Cyan)))
        .highlight_spacing(HighlightSpacing::Always);

    frame.render_stateful_widget(widget, area, state);
}

/// Braille spinner frames for background activity.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Spinner frame for the given time, advancing every 100 ms.
fn spinner_frame(millis: u128) -> &'static str {
    SPINNER[(millis / 100) as usize % SPINNER.len()]
}

/// Label and color of the mode block at the left of the status bar.
fn status_mode(app: &App) -> (&'static str, Color) {
    let typing = matches!(app.search, SearchMode::Typing(_))
        || matches!(app.sender_search, SearchMode::Typing(_));
    if typing {
        return ("SEARCH", Color::Yellow);
    }
    match app.current_tab.checked_sub(1).and_then(|i| app.tabs.get(i)) {
        None => ("NORMAL", Color::Blue),
        Some(Tab::Email(..)) => ("READ", Color::Green),
        Some(Tab::Compose(..)) => ("COMPOSE", Color::Magenta),
    }
}

/// Append a status segment, preceded by a separator when not the first.
fn push_segment(spans: &mut Vec<Span<'static>>, text: String, style: Style) {
    if !spans.is_empty() {
        spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    }
    spans.push(Span::styled(text, style));
}

/// Segments describing the active filters of the current mailbox.
fn filter_segments(app: &App) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mb = app.current_mb;
    let chip = Style::default().fg(Color::Yellow);
    if let Some(tv) = app.threads.get(mb) {
        if tv.is_unread_only() {
            push_segment(&mut spans, "unread".into(), chip);
        }
        if tv.is_flagged_only() {
            push_segment(&mut spans, "flagged".into(), chip);
        }
        if let Some(q) = tv.search() {
            push_segment(
                &mut spans,
                format!("search: {}", utils::truncate_string(q, 30)),
                chip,
            );
        }
        if let Some(q) = tv.sender_search() {
            push_segment(
                &mut spans,
                format!("from: {}", utils::truncate_string(q, 30)),
                chip,
            );
        }
    }
    if app
        .maildirs
        .get(mb)
        .is_some_and(|md| md.sort_order() == SortOrder::Ascending)
    {
        push_segment(&mut spans, "sort: asc".into(), chip);
    }
    spans
}

/// Right-aligned segments: background activity and help hint.
fn right_segments(app: &App, millis: u128) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let activity = Style::default().fg(Color::Cyan);
    if app.is_sending() {
        push_segment(
            &mut spans,
            format!("{} sending", spinner_frame(millis)),
            activity,
        );
    } else if app.is_syncing() {
        push_segment(
            &mut spans,
            format!("{} syncing", spinner_frame(millis)),
            activity,
        );
    } else if let Some(ref err) = app.sync_error {
        push_segment(
            &mut spans,
            format!(
                "{} {}",
                utils::icons().error,
                utils::truncate_string(err, 40)
            ),
            Style::default().fg(Color::Red),
        );
    }
    push_segment(
        &mut spans,
        "? help".into(),
        Style::default().fg(Color::DarkGray),
    );
    spans.push(Span::raw(" "));
    spans
}

fn draw_statusbar(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());

    let (label, color) = status_mode(app);
    let mut left = vec![
        Span::styled(
            format!(" {label} "),
            Style::default()
                .bg(color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];

    let typing = match (&app.search, &app.sender_search) {
        (SearchMode::Typing(input), _) => Some(('/', input)),
        (_, SearchMode::Typing(input)) => Some(('\\', input)),
        _ => None,
    };
    if let Some((prefix, input)) = typing {
        left.push(Span::styled(
            format!("{prefix}{input}"),
            Style::default().fg(Color::Yellow),
        ));
        left.push(Span::styled(
            " ",
            Style::default().add_modifier(Modifier::REVERSED),
        ));
    } else if app.current_tab == 0 {
        left.extend(filter_segments(app));
    }

    let right = Line::from(right_segments(app, millis));
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(right.width() as u16)])
        .split(area);
    let bar = Style::default().bg(utils::BAR_BG);
    frame.render_widget(Paragraph::new(Line::from(left)).style(bar), chunks[0]);
    frame.render_widget(Paragraph::new(right).style(bar), chunks[1]);
}

fn draw_move_popup(frame: &mut ratatui::Frame, app: &App) {
    let MoveMode::Active {
        selected,
        ref labels,
        thread,
        ref filter,
    } = app.move_mode
    else {
        return;
    };

    let target = if thread { "Move thread to" } else { "Move to" };
    let title = match filter {
        Some(f) => format!(" {target} /{f}_ "),
        None => format!(" {target} "),
    };
    let mut items: Vec<String> = filter_labels(labels, filter.as_deref())
        .into_iter()
        .map(|i| labels[i].clone())
        .collect();
    if items.is_empty() {
        items.push("No matches".to_string());
    }
    draw_list_popup(frame, &title, &items, selected);
}

/// Draw the toast notification, if any, right-aligned above the status bar.
fn draw_toast(frame: &mut ratatui::Frame, app: &App) {
    let Some(toast) = &app.toast else {
        return;
    };
    let area = frame.area();
    if area.height < 3 {
        return;
    }
    let line = Line::from(vec![
        Span::styled(
            format!(" {} ", utils::icons().ok),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(utils::truncate_string(
            &toast.message,
            area.width.saturating_sub(6) as usize,
        )),
        Span::raw(" "),
    ]);
    let width = (line.width() as u16).min(area.width);
    let rect = ratatui::layout::Rect::new(
        area.x + area.width - width,
        area.y + area.height - 2,
        width,
        1,
    );
    frame.render_widget(ratatui::widgets::Clear, rect);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(utils::SELECTION_BG)),
        rect,
    );
}

fn draw_send_popup(frame: &mut ratatui::Frame, app: &App) {
    let SendMode::Active {
        selected,
        ref actions,
    } = app.send_mode
    else {
        return;
    };

    let labels: Vec<String> = actions.iter().map(|a| a.label().to_string()).collect();
    draw_list_popup(frame, " Send message? ", &labels, selected);
}

pub fn draw_list_popup(frame: &mut ratatui::Frame, title: &str, items: &[String], selected: usize) {
    use ratatui::widgets::Clear;

    let max_label = items.iter().map(|l| l.len()).max().unwrap_or(10);
    let popup_w = (max_label as u16 + 8).clamp(22, 40);
    let popup_h = items.len() as u16 + 4;

    let area = frame.area();
    let x = area.width.saturating_sub(popup_w) / 2;
    let y = area.height.saturating_sub(popup_h) / 2;
    let popup_area =
        ratatui::layout::Rect::new(x, y, popup_w.min(area.width), popup_h.min(area.height));

    frame.render_widget(Clear, popup_area);

    let block = Block::default().borders(Borders::ALL).title(Span::styled(
        title.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    let inner_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);

    let list_items: Vec<ListItem> = items
        .iter()
        .map(|l| ListItem::new(format!(" {l} ")))
        .collect();

    let mut state = ListState::default();
    state.select(Some(selected));

    let list = List::new(list_items)
        .highlight_style(
            Style::default()
                .bg(utils::SELECTION_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(Span::styled("▌", Style::default().fg(Color::Cyan)))
        .highlight_spacing(HighlightSpacing::Always);

    frame.render_stateful_widget(list, inner_chunks[1], &mut state);
}

fn draw_error_popup(frame: &mut ratatui::Frame, app: &App) {
    if let Some(err) = &app.status_error {
        use ratatui::widgets::{Clear, Wrap};

        let area = frame.area();
        let popup_w = 80u16.min(area.width.saturating_sub(4));
        let popup_h = 20u16.min(area.height.saturating_sub(4));

        let x = area.width.saturating_sub(popup_w) / 2;
        let y = area.height.saturating_sub(popup_h) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, popup_w, popup_h);

        frame.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red))
            .title(Span::styled(
                " Error ",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                " Press any key to dismiss ",
                Style::default().fg(Color::DarkGray),
            ));

        let paragraph = Paragraph::new(err.as_str())
            .block(block)
            .wrap(Wrap { trim: false });

        frame.render_widget(paragraph, popup_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinner_advances_every_100ms_and_wraps() {
        assert_eq!(spinner_frame(0), SPINNER[0]);
        assert_eq!(spinner_frame(99), SPINNER[0]);
        assert_eq!(spinner_frame(100), SPINNER[1]);
        assert_eq!(spinner_frame(1000), SPINNER[0]);
    }

    fn account(name: &str, n: usize) -> config::Account {
        config::Account {
            name: name.to_string(),
            dir: std::path::PathBuf::new(),
            mailboxes: (0..n)
                .map(|i| config::Mailbox {
                    label: format!("{name}{i}"),
                    path: String::new(),
                    markers: false,
                    notifications: false,
                })
                .collect(),
            smtp: config::Smtp {
                host: String::new(),
                port: 0,
                username: String::new(),
                name: None,
                password: String::new(),
            },
        }
    }

    #[test]
    fn sidebar_row_mapping_round_trips() {
        let accounts = [account("a", 2), account("empty", 0), account("b", 3)];
        for mb in 0..5 {
            let row = sidebar_row_for_mailbox(&accounts, mb).unwrap();
            assert_eq!(mailbox_for_sidebar_row(&accounts, row), Some(mb));
        }
        // Rows: 0 "a", 1-2 mailboxes, 3 blank, 4 "b", 5-7 mailboxes.
        assert_eq!(mailbox_for_sidebar_row(&accounts, 0), None);
        assert_eq!(mailbox_for_sidebar_row(&accounts, 3), None);
        assert_eq!(mailbox_for_sidebar_row(&accounts, 4), None);
        assert_eq!(mailbox_for_sidebar_row(&accounts, 8), None);
    }

    #[test]
    fn sidebar_width_fits_widest_entry_within_bounds() {
        let items = |labels: &[&str]| -> Vec<ListItem<'static>> {
            labels
                .iter()
                .map(|l| ListItem::new(Line::from(l.to_string())))
                .collect()
        };
        assert_eq!(sidebar_width(&[]), SIDEBAR_MIN_WIDTH);
        assert_eq!(sidebar_width(&items(&["a", "bb"])), SIDEBAR_MIN_WIDTH);
        assert_eq!(sidebar_width(&items(&["x", &"y".repeat(20)])), 23);
        assert_eq!(
            sidebar_width(&items(&[&"z".repeat(100)])),
            SIDEBAR_MAX_WIDTH
        );
    }

    #[test]
    fn sidebar_items_include_unread_count_and_filters() {
        use crate::core::thread::{Email, EmailThread};
        use std::cell::RefCell;
        use std::rc::Rc;
        let accounts = [account("acct", 1)];
        let unread = Rc::new(EmailThread {
            parent: Email::new(
                "a",
                None,
                "",
                "",
                None,
                std::path::PathBuf::from("/mb/new/a"),
            ),
            replies: RefCell::new(Vec::new()),
        });
        let mut tv = threads::ThreadsView::new(Rc::new(RefCell::new(vec![unread])));
        tv.toggle_unread();
        let items = sidebar_items(&accounts, &[], &[tv]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].width(), " acct0 [u]".len());
    }

    #[test]
    fn push_segment_separates_segments() {
        let mut spans = Vec::new();
        push_segment(&mut spans, "a".into(), Style::default());
        push_segment(&mut spans, "b".into(), Style::default());
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "a │ b");
    }
}
